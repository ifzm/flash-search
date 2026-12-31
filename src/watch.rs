//! FSEvents watcher: turns directory-level change notifications into index
//! overlay mutations (add / update / delete) and appends them to the journal.

use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Mutex, OnceLock, Arc};

use crate::crawl::NO_PARENT;
use crate::index::{IndexView, LiveIndex, KIND_DIR};
use crate::overlay::{self, Overlay};
use crate::server::{write_state, Journal, Shared};
use crate::sys::{BulkEntry, BulkReader, Kind};

// FSEvents constants
const FLAG_NO_DEFER: u32 = 0x0000_0002;
const FLAG_WATCH_ROOT: u32 = 0x0000_0004;

const EV_MUST_SCAN_SUBDIRS: u32 = 0x0000_0001;
const EV_USER_DROPPED: u32 = 0x0000_0002;
const EV_KERNEL_DROPPED: u32 = 0x0000_0004;
const EV_IDS_WRAPPED: u32 = 0x0000_0008;
const EV_ROOT_CHANGED: u32 = 0x0000_0020;

pub const SINCE_NOW: u64 = 0xFFFF_FFFF_FFFF_FFFF;
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[repr(C)]
struct FSEventStreamContext {
    version: libc::c_long,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> *const c_void>,
}

type FSCallback = extern "C" fn(
    stream: *const c_void,
    info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
);

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn FSEventStreamCreate(
        allocator: *const c_void,
        callback: FSCallback,
        context: *const FSEventStreamContext,
        paths_to_watch: *const c_void,
        since_when: u64,
        latency: f64,
        flags: u32,
    ) -> *mut c_void;
    fn FSEventStreamScheduleWithRunLoop(stream: *mut c_void, run_loop: *mut c_void, mode: *const c_void);
    fn FSEventStreamStart(stream: *mut c_void) -> u8;
    pub fn FSEventsGetCurrentEventId() -> u64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopRun();
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFStringCreateWithCString(alloc: *const c_void, s: *const c_char, encoding: u32) -> *const c_void;
    fn CFArrayCreate(
        alloc: *const c_void,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const c_void,
    ) -> *const c_void;
    static kCFTypeArrayCallBacks: c_void;
}

/// Start the FSEvents stream on a dedicated thread. The callback needs `Shared`
/// to stay alive; the thread owns an `Arc` clone for that purpose.
static TX: OnceLock<Mutex<mpsc::Sender<Vec<(Vec<u8>, u32, u64)>>>> = OnceLock::new();

pub fn spawn(shared: Arc<Shared>, since_when: u64) {
    // FSEvents callback only enqueues; a worker coalesces and applies. This
    // keeps the callback fast so the kernel/client never sees UserDropped
    // just because directory relisting takes a while during heavy churn.
    let (tx, rx) = mpsc::channel::<Vec<(Vec<u8>, u32, u64)>>();
    let _ = TX.set(Mutex::new(tx));
    let worker_shared = shared.clone();
    let _ = std::thread::Builder::new().name("me-watch-worker".into()).spawn(move || {
        while let Ok(first) = rx.recv() {
            let mut events = first;
            while let Ok(more) = rx.try_recv() {
                events.extend(more);
            }
            process_events(&worker_shared, events);
        }
    });
    let roots: Vec<String> = shared.roots.clone();
    std::thread::Builder::new()
        .name("me-watch".into())
        .spawn(move || unsafe {
            let mut cfs: Vec<*const c_void> = Vec::with_capacity(roots.len());
            for r in &roots {
                if let Ok(c) = CString::new(r.as_str()) {
                    let cf = CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), CF_STRING_ENCODING_UTF8);
                    if !cf.is_null() {
                        cfs.push(cf);
                    }
                }
            }
            if cfs.is_empty() {
                eprintln!("[me] watcher: no usable roots");
                return;
            }
            let arr = CFArrayCreate(
                std::ptr::null(),
                cfs.as_ptr(),
                cfs.len() as isize,
                &kCFTypeArrayCallBacks as *const c_void,
            );
            let info = Arc::as_ptr(&shared) as *mut c_void;
            let ctx = FSEventStreamContext {
                version: 0,
                info,
                retain: None,
                release: None,
                copy_description: None,
            };
            let stream = FSEventStreamCreate(
                std::ptr::null(),
                fs_callback,
                &ctx,
                arr,
                since_when,
                0.15,
                FLAG_WATCH_ROOT | FLAG_NO_DEFER,
            );
            if stream.is_null() {
                eprintln!("[me] watcher: FSEventStreamCreate failed");
                return;
            }
            FSEventStreamScheduleWithRunLoop(stream, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
            if FSEventStreamStart(stream) == 0 {
                eprintln!("[me] watcher: FSEventStreamStart failed");
                return;
            }
            shared.paused.store(false, Ordering::Relaxed);
            eprintln!("[me] watcher: started, since event id {}", since_when);
            CFRunLoopRun();
        })
        .expect("spawn watcher thread");
}

extern "C" fn fs_callback(
    _stream: *const c_void,
    info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
) {
    // Reborrow the Arc that the watcher thread owns for the life of the stream.
    let shared: Arc<Shared> = unsafe {
        Arc::increment_strong_count(info as *const Shared);
        Arc::from_raw(info as *const Shared)
    };
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        handle_events(&shared, num_events, event_paths, event_flags, event_ids);
    }));
    if r.is_err() {
        eprintln!("[me] watcher: callback panicked (swallowed)");
    }
}

unsafe fn handle_events(
    _shared: &Arc<Shared>,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
) {
    if num_events == 0 || event_paths.is_null() {
        return;
    }
    let pp = event_paths as *const *const c_char;
    let mut events: Vec<(Vec<u8>, u32, u64)> = Vec::with_capacity(num_events);
    for i in 0..num_events {
        let p = *pp.add(i);
        if p.is_null() {
            continue;
        }
        let bytes = CStr::from_ptr(p).to_bytes().to_vec();
        let flags = *event_flags.add(i);
        let id = *event_ids.add(i);
        events.push((bytes, flags, id));
    }
    if events.is_empty() {
        return;
    }
    if let Some(tx) = TX.get() {
        if let Ok(g) = tx.lock() {
            let _ = g.send(events);
        }
    }
}

fn process_events(shared: &Arc<Shared>, events: Vec<(Vec<u8>, u32, u64)>) {
    let mut max_id = 0u64;
    for (_, _, id) in &events {
        if *id > max_id {
            max_id = *id;
        }
    }
    if shared.rebuilding.load(Ordering::SeqCst) {
        let mut g = shared.pending_events.lock().unwrap();
        if g.len() < 200_000 {
            g.extend(events);
        } else if !events.is_empty() {
            shared.rescan_needed.store(true, Ordering::Relaxed);
        }
        return;
    }
    let n_events = events.len();
    apply_batch(shared, &events);
    crate::server::maybe_rotate_journal(shared);
    if n_events >= 32 {
        // Return allocator pages cached by the per-directory diff maps after a
        // burst instead of letting them sit in the resident footprint.
        crate::index::release_free_pages();
    }
    if max_id > 0 {
        shared.last_event_id.store(max_id, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let last = shared.last_state_write_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= 1000
            && shared
                .last_state_write_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            write_state(shared, max_id);
        }
    }
}

/// Coalesce dropped-event bursts into one background rescan. Waits for the
/// burst to settle first so a `cargo build` that floods FSEvents does not
/// rebuild while directories are still being written; retries if a rebuild is
/// already running or rate-limited.
fn schedule_rescan(shared: &Arc<Shared>) {
    use std::sync::atomic::AtomicBool;
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let sh = shared.clone();
    let _ = std::thread::Builder::new()
        .name("me-rescan".into())
        .spawn(move || {
            for _ in 0..20 {
                std::thread::sleep(std::time::Duration::from_secs(3));
                if !sh.rescan_needed.load(Ordering::Relaxed) {
                    break;
                }
                if crate::server::trigger_rebuild(&sh, "rescan") {
                    break;
                }
            }
            RUNNING.store(false, Ordering::SeqCst);
            if sh.rescan_needed.load(Ordering::Relaxed) {
                schedule_rescan(&sh);
            }
        });
}

/// Apply a batch of raw FSEvents `(path, flags, id)` tuples to the live index.
/// Shallow paths go first so a newly created directory exists before its
/// contents are processed.
pub fn apply_batch(shared: &Arc<Shared>, events: &[(Vec<u8>, u32, u64)]) {
    if shared.paused.load(Ordering::Relaxed) {
        return;
    }
    let mut order: Vec<&(Vec<u8>, u32, u64)> = events.iter().collect();
    order.sort_by_key(|(p, _, _)| p.iter().filter(|&&b| b == b'/').count());

    let holder = shared.holder();
    let base = holder.view();
    let roots: Vec<String> = shared.roots.clone();
    let t0 = std::time::Instant::now();
    let mut applied = 0usize;
    let mut journal = shared.journal.lock().unwrap();
    for (path, flags, _) in order {
        // The daemon's own writes (journal, state, endpoint) must never come
        // back as index events, or the watcher feeds itself.
        if path.starts_with(&shared.data_dir) {
            continue;
        }
        if flags
            & (EV_MUST_SCAN_SUBDIRS | EV_USER_DROPPED | EV_KERNEL_DROPPED | EV_IDS_WRAPPED | EV_ROOT_CHANGED)
            != 0
        {
            shared.rescan_needed.store(true, Ordering::Relaxed);
            eprintln!(
                "[me] watcher: dropped events ({:#x}) at {:?}; scheduling background rescan",
                flags,
                String::from_utf8_lossy(path)
            );
            schedule_rescan(shared);
            continue;
        }
        let (root_idx, rel) = match resolve_root(&roots, path) {
            Some(v) => v,
            None => continue,
        };
        apply_dir_change(shared, &base, &mut journal, root_idx, path, &rel);
        applied += 1;
    }
    journal.flush();
    shared.journal_bytes.store(journal.bytes, Ordering::Relaxed);
    // Surface backlog: a slow batch means feedback latency grows for everyone.
    let el = t0.elapsed();
    if el.as_millis() >= 150 || applied >= 64 {
        eprintln!(
            "[me] watcher: {} events ({} dirs) in {:.0}ms",
            events.len(),
            applied,
            el.as_secs_f64() * 1000.0
        );
    }
}

/// Longest root prefix match. Returns `(root index, path components relative
/// to that root)`.
fn resolve_root<'a>(roots: &[String], path: &'a [u8]) -> Option<(usize, Vec<&'a [u8]>)> {
    let mut best: Option<(usize, usize)> = None; // (root idx, prefix len)
    for (i, r) in roots.iter().enumerate() {
        let rb = r.as_bytes();
        let ok = if rb == b"/" {
            path.first() == Some(&b'/')
        } else {
            path.len() >= rb.len()
                && &path[..rb.len()] == rb
                && (path.len() == rb.len() || path[rb.len()] == b'/')
        };
        if ok {
            match best {
                Some((_, blen)) if blen >= rb.len() => {}
                _ => best = Some((i, rb.len())),
            }
        }
    }
    let (ri, blen) = best?;
    let rest = if blen == 1 && &roots[ri] == "/" {
        &path[1..]
    } else if path.len() > blen {
        &path[blen + 1..]
    } else {
        &path[path.len()..]
    };
    let comps: Vec<&[u8]> = if rest.is_empty() {
        Vec::new()
    } else {
        rest.split(|&b| b == b'/').filter(|c| !c.is_empty()).collect()
    };
    Some((ri, comps))
}

struct Listed {
    name: Vec<u8>,
    kind: u8,
    size: u64,
    mtime: u32,
}

fn kb(k: Kind) -> u8 {
    match k {
        Kind::Dir => crate::index::KIND_DIR,
        Kind::File => crate::index::KIND_FILE,
        Kind::Symlink => crate::index::KIND_LINK,
        Kind::Other => crate::index::KIND_OTHER,
    }
}

fn list_dir(path: &[u8]) -> std::io::Result<Vec<Listed>> {
    let mut c = Vec::with_capacity(path.len() + 1);
    c.extend_from_slice(path);
    c.push(0);
    let fd = unsafe {
        libc::open(
            c.as_ptr() as *const libc::c_char,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut reader = BulkReader::new();
    let mut out: Vec<Listed> = Vec::new();
    let res = reader.read_dir(fd, |e: &BulkEntry<'_>| {
        out.push(Listed {
            name: e.name.to_vec(),
            kind: kb(e.kind),
            size: e.size,
            mtime: e.mtime.clamp(0, i64::from(u32::MAX)) as u32,
        });
    });
    unsafe { libc::close(fd) };
    res.map(|_| out)
}

/// Find the entry id of a directory given its path components below a root.
fn find_dir(base: &IndexView, ov: &Overlay, root: u16, comps: &[&[u8]]) -> Option<u32> {
    let mut parent = NO_PARENT;
    for comp in comps {
        let nid = {
            let lv = LiveIndex { base: *base, ov };
            lv.lookup_name(comp)?
        };
        let mut found: Option<u32> = None;
        if nid < ov.base_n_names {
            for &eid in base.entries_for_name(nid) {
                let e = &base.entries[eid as usize];
                if e.parent == parent && e.root == root && !ov.is_deleted(eid) {
                    found = Some(eid);
                    break;
                }
            }
        }
        if found.is_none() {
            if let Some(v) = ov.extra_entries.get(&nid) {
                for &eid in v {
                    if ov.is_deleted(eid) {
                        continue;
                    }
                    let e = overlay::raw_entry(base, ov, eid);
                    if e.parent == parent && e.root == root {
                        found = Some(eid);
                        break;
                    }
                }
            }
        }
        let eid = found?;
        let e = overlay::live_entry(base, ov, eid)?;
        if e.kind != KIND_DIR {
            return None;
        }
        parent = eid;
    }
    Some(parent)
}

fn apply_dir_change(
    shared: &Shared,
    base: &IndexView,
    journal: &mut Journal,
    root_idx: usize,
    path: &[u8],
    rel: &[&[u8]],
) {
    let root = root_idx as u16;
    let listed = list_dir(path);

    // Fast path for a deleted directory: nothing to list.
    let mut ov = shared.overlay.write().unwrap();
    let parent = if rel.is_empty() {
        NO_PARENT
    } else {
        match find_dir(base, &ov, root, rel) {
            Some(p) => p,
            None => {
                // Unknown directory (its creation might not be indexed yet):
                // if it exists on disk, ask for a rebuild only when it has
                // contents; otherwise ignore.
                return;
            }
        }
    };

    match listed {
        Ok(children) => {
            let existing: Vec<(u32, u32)> = {
                let lv = LiveIndex { base: *base, ov: &ov };
                lv.live_children(parent, root)
            };
            let mut by_name: HashMap<u32, u32> = HashMap::with_capacity(existing.len());
            for &(nid, eid) in &existing {
                by_name.insert(nid, eid);
            }
            let mut seen: HashSet<u32> = HashSet::with_capacity(children.len());

            for c in &children {
                let nid = ov.resolve_name(base, &c.name);
                if let Some(&eid) = by_name.get(&nid) {
                    seen.insert(eid);
                    if ov.is_deleted(eid) {
                        ov.revive(base, eid);
                        journal.append(&overlay::enc_revive(eid));
                    }
                    if ov.differs(base, eid, c.mtime, c.size) {
                        ov.update(eid, c.mtime, c.size);
                        journal.append(&overlay::enc_update(eid, c.mtime, c.size));
                    }
                } else {
                    let eid = ov.add_entry(parent, root, nid, c.kind, c.size, c.mtime);
                    journal.append(&overlay::enc_add(parent, root, c.kind, c.mtime, c.size, &c.name));
                    seen.insert(eid);
                    by_name.insert(nid, eid);
                }
            }
            for (_, eid) in existing {
                if !seen.contains(&eid) {
                    delete_subtree(base, &mut ov, eid, journal);
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if parent != NO_PARENT {
                delete_subtree(base, &mut ov, parent, journal);
            }
        }
        Err(_) => { /* permission or transient: leave as is */ }
    }
}

fn delete_subtree(base: &IndexView, ov: &mut Overlay, eid: u32, journal: &mut Journal) {
    let mut stack = vec![eid];
    while let Some(cur) = stack.pop() {
        if ov.is_deleted(cur) {
            continue;
        }
        let e = overlay::raw_entry(base, ov, cur);
        if e.kind == KIND_DIR {
            for &c in base.base_children(cur) {
                if !ov.is_deleted(c) {
                    stack.push(c);
                }
            }
            if let Some(v) = ov.children_added.get(&cur) {
                for &c in v {
                    if !ov.is_deleted(c) {
                        stack.push(c);
                    }
                }
            }
        }
        if ov.delete(base, cur) {
            journal.append(&overlay::enc_delete(cur));
        }
    }
}
