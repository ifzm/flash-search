//! Parallel directory crawler built on `getattrlistbulk`.
//!
//! Design notes
//! ------------
//! - One task per directory. Workers share only a queue; each keeps a local
//!   DFS stack and its own entry vector / name table, so the hot path has no
//!   per-entry locking at all.
//! - **Directory fds travel with the task.** On macOS an `open(2)` by path
//!   costs ~250 us on a machine with a TCC/security layer (measured), while
//!   `openat(parent_fd, name)` costs ~3.5 us. So a worker opens each child
//!   directory with `openat` while the parent fd is still hot and hands the
//!   already-open fd to whoever picks up the child task. `O_DIRECTORY` fds are
//!   tiny; the local DFS stack keeps the number of in-flight fds bounded, and
//!   `openat` failures (EMFILE) fall back to path-based opening.
//! - Entry ids are `(worker << LOCAL_BITS) | index` while crawling and are
//!   densified at the end, together with the merged name tables.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use crate::index::{Entry, KIND_DIR, KIND_FILE, KIND_LINK, KIND_OTHER};
use crate::sys::{BulkEntry, BulkReader, Kind};

pub const NO_PARENT: u32 = u32::MAX;

/// Bits reserved for the per-worker entry index: 32 workers * 67M entries.
pub const LOCAL_BITS: u32 = 26;
pub const LOCAL_MASK: u32 = (1 << LOCAL_BITS) - 1;
pub const MAX_WORKERS: u32 = 32;

#[derive(Clone, Debug)]
pub struct CrawlOpts {
    /// Absolute path prefixes that are never descended into.
    pub skip_prefixes: Vec<Vec<u8>>,
    /// Directory names that are skipped wherever they appear.
    pub skip_names: HashSet<Vec<u8>>,
    /// 0 = unlimited.
    pub max_depth: u32,
}

impl Default for CrawlOpts {
    fn default() -> Self {
        let names: [&[u8]; 7] = [
            b".Spotlight-V100",
            b".fseventsd",
            b".DocumentRevisions-V100",
            b".TemporaryItems",
            b".Trashes",
            b".vol",
            b".MobileBackups",
        ];
        CrawlOpts {
            skip_prefixes: vec![
                b"/System/Volumes".to_vec(),
                b"/Volumes".to_vec(),
                b"/dev".to_vec(),
                b"/net".to_vec(),
                b"/home".to_vec(),
                b"/cores".to_vec(),
                b"/private/var/vm".to_vec(),
                b"/private/var/folders".to_vec(),
            ],
            skip_names: names.iter().map(|n| n.to_vec()).collect(),
            max_depth: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CrawlStats {
    pub dirs: u64,
    pub files: u64,
    pub links: u64,
    pub other: u64,
    pub unreadable_dirs: u64,
    /// Directories opened by absolute path because no fd was carried along.
    pub path_opens: u64,
    pub nanos: u128,
    pub threads: u32,
}

impl CrawlStats {
    pub fn total(&self) -> u64 {
        self.dirs + self.files + self.links + self.other
    }
}

pub struct CrawlResult {
    /// Dense entry ids; `entries[i].parent` indexes into this same vector.
    pub entries: Vec<Entry>,
    /// Dense unique name table; `Entry::name` indexes into this.
    pub names: Vec<std::sync::Arc<str>>,
    pub stats: CrawlStats,
}

struct Task {
    /// Encoded id of the directory's own entry (`0` for roots).
    id: u32,
    root: u16,
    depth: u32,
    is_root: bool,
    /// Absolute path, kept for skip rules and path-based fallback.
    path: Box<[u8]>,
    /// Already-open directory fd, when `openat` succeeded in the parent.
    fd: Option<OwnedFd>,
}

#[derive(Default)]
struct Queue {
    tasks: VecDeque<Task>,
    /// Tasks created but not yet finished: queued globally, sitting in some
    /// worker's local stack, or being processed right now.
    pending: i64,
}

struct State {
    queue: Mutex<Queue>,
    cv: Condvar,
    /// Skip prefixes per root, with prefixes at or above the root removed.
    root_skips: Vec<Vec<Vec<u8>>>,
    skip_names: HashSet<Vec<u8>>,
    max_depth: u32,
}

struct WorkerOut {
    entries: Vec<Entry>,
    names: Vec<std::sync::Arc<str>>,
    counts: [u64; 7],
}

impl State {
    fn next_task(&self, local: &mut Vec<Task>) -> Option<Task> {
        if let Some(t) = local.pop() {
            return Some(t);
        }
        let mut g = self.queue.lock().unwrap();
        loop {
            // Steal a small batch so siblings stay together.
            let mut n = 0;
            while n < 4 {
                match g.tasks.pop_front() {
                    Some(t) => {
                        local.push(t);
                        n += 1;
                    }
                    None => break,
                }
            }
            if !local.is_empty() {
                return local.pop();
            }
            if g.pending == 0 {
                return None;
            }
            g = self.cv.wait(g).unwrap();
        }
    }

    /// A task finished; `k` new tasks were created and are already sitting in
    /// some local stack.
    fn finish_task(&self, created: i64) {
        let mut g = self.queue.lock().unwrap();
        g.pending += created - 1;
        if g.pending == 0 {
            self.cv.notify_all();
        }
    }
}

/// Bump the fd soft limit so carrying fds on tasks does not run into the
/// default 256 limit.
pub fn raise_fd_limit() {
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
            return;
        }
        let target = 65536u64;
        let max = if rl.rlim_max == libc::RLIM_INFINITY {
            target
        } else {
            rl.rlim_max.min(target)
        };
        if rl.rlim_cur < max {
            rl.rlim_cur = max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
        }
    }
}

fn open_by_path(path: &[u8]) -> io::Result<OwnedFd> {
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
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

/// `openat(dirfd, name)` where `name` is not NUL-terminated.
#[inline]
fn open_at(dirfd: RawFd, name: &[u8]) -> io::Result<OwnedFd> {
    // NAME_MAX is 255; keep the buffer on the stack.
    let mut buf = [0u8; 256];
    let n = name.len();
    if n == 0 || n >= buf.len() {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    buf[..n].copy_from_slice(name);
    let fd = unsafe {
        libc::openat(
            dirfd,
            buf.as_ptr() as *const libc::c_char,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

pub fn default_threads() -> u32 {
    if let Ok(v) = std::env::var("FS_THREADS") {
        if let Ok(n) = v.parse::<u32>() {
            if n > 0 {
                return n.min(MAX_WORKERS);
            }
        }
    }
    let n = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4);
    n.clamp(1, 10)
}

#[inline]
fn kind_code(k: Kind) -> u8 {
    match k {
        Kind::Dir => KIND_DIR,
        Kind::File => KIND_FILE,
        Kind::Symlink => KIND_LINK,
        Kind::Other => KIND_OTHER,
    }
}

/// Crawl `roots` (absolute paths, no trailing slash except `/`).
pub fn crawl(roots: &[String], opts: &CrawlOpts) -> CrawlResult {
    let t0 = Instant::now();
    let n_threads = default_threads();

    // Per root: skip prefixes that actually apply. A prefix that is the root
    // itself or one of its ancestors must not cut off the root's contents.
    let root_skips: Vec<Vec<Vec<u8>>> = roots
        .iter()
        .map(|r| {
            let rb = r.as_bytes();
            opts.skip_prefixes
                .iter()
                .filter(|p| !rb.starts_with(p.as_slice()))
                .cloned()
                .collect()
        })
        .collect();

    let state = State {
        queue: Mutex::new(Queue {
            tasks: roots
                .iter()
                .enumerate()
                .map(|(i, r)| Task {
                    id: 0,
                    root: i as u16,
                    depth: 0,
                    is_root: true,
                    path: r.as_bytes().into(),
                    fd: None,
                })
                .collect(),
            pending: roots.len() as i64,
        }),
        cv: Condvar::new(),
        root_skips,
        skip_names: opts.skip_names.clone(),
        max_depth: opts.max_depth,
    };

    let outs: Vec<WorkerOut> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(n_threads as usize);
        for wid in 0..n_threads {
            let state = &state;
            handles.push(scope.spawn(move || worker(wid, state)));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("crawler worker panicked"))
            .collect()
    });

    // Workers are joined; hand their freed pages back before the merge arrays
    // are allocated so the crawl's peaks do not stack.
    crate::index::release_free_pages();
    // ---- finalize: merge name tables, densify ids --------------------------
    let mut global: HashMap<std::sync::Arc<str>, u32> = HashMap::with_capacity(1 << 20);
    let mut gnames: Vec<std::sync::Arc<str>> = Vec::with_capacity(1 << 20);
    let mut maps: Vec<Vec<u32>> = Vec::with_capacity(outs.len());
    for out in &outs {
        let mut m = Vec::with_capacity(out.names.len());
        for name in &out.names {
            let id = match global.get(&**name) {
                Some(&id) => id,
                None => {
                    let id = gnames.len() as u32;
                    gnames.push(name.clone());
                    global.insert(name.clone(), id);
                    id
                }
            };
            m.push(id);
        }
        maps.push(m);
    }
    drop(global);

    let mut bases: Vec<u32> = Vec::with_capacity(outs.len() + 1);
    let mut total = 0u32;
    for out in &outs {
        bases.push(total);
        total += out.entries.len() as u32;
    }
    bases.push(total);

    // Sum counters before consuming the worker outputs so each worker's entry
    // buffer is freed as soon as its entries have been copied.
    let mut counts = [0u64; 7];
    for out in &outs {
        for i in 0..7 {
            counts[i] += out.counts[i];
        }
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(total as usize);
    for (w, out) in outs.into_iter().enumerate() {
        for e in &out.entries {
            let mut copy = *e;
            copy.name = maps[w][e.name as usize];
            copy.parent = if e.parent == NO_PARENT {
                NO_PARENT
            } else {
                let pw = (e.parent >> LOCAL_BITS) as usize;
                bases[pw] + (e.parent & LOCAL_MASK)
            };
            entries.push(copy);
        }
    }
    debug_assert_eq!(entries.len(), total as usize);

    CrawlResult {
        entries,
        names: gnames,
        stats: CrawlStats {
            dirs: counts[0],
            files: counts[1],
            links: counts[2],
            other: counts[3],
            unreadable_dirs: counts[4],
            path_opens: counts[5],
            nanos: t0.elapsed().as_nanos(),
            threads: n_threads,
        },
    }
}

fn worker(wid: u32, state: &State) -> WorkerOut {
    let mut reader = BulkReader::new();
    let mut entries: Vec<Entry> = Vec::with_capacity(1 << 14);
    let mut names: Vec<std::sync::Arc<str>> = Vec::with_capacity(1 << 12);
    let mut name_map: HashMap<std::sync::Arc<str>, u32> = HashMap::with_capacity(1 << 12);
    let mut counts = [0u64; 7];
    let mut local: Vec<Task> = Vec::with_capacity(32);
    let mut children: Vec<Task> = Vec::with_capacity(16);
    let mut path_buf: Vec<u8> = Vec::with_capacity(512);
    let mut check_buf: Vec<u8> = Vec::with_capacity(512);

    while let Some(task) = state.next_task(&mut local) {
        let parent = if task.is_root { NO_PARENT } else { task.id };
        let skips: &[Vec<u8>] = &state.root_skips[task.root as usize];
        children.clear();

        // Resolve the directory fd: carried along, or opened by path as a
        // fallback (roots, or when the parent hit EMFILE).
        let mut owned_fallback: Option<OwnedFd> = None;
        let fd: Option<RawFd> = match task.fd.as_ref() {
            Some(f) => Some(f.as_raw_fd()),
            None => match open_by_path(&task.path) {
                Ok(f) => {
                    counts[5] += 1;
                    owned_fallback = Some(f);
                    owned_fallback.as_ref().map(|f| f.as_raw_fd())
                }
                Err(_) => None,
            },
        };

        match fd {
            Some(dirfd) => {
                let res = reader.read_dir(dirfd, |e: &BulkEntry<'_>| {
                    let name_id = intern_local(&mut names, &mut name_map, e.name);
                    let pos = entries.len() as u32;
                    let id = (wid << LOCAL_BITS) | pos;
                    entries.push(Entry {
                        name: name_id,
                        parent,
                        mtime: e.mtime.clamp(0, i64::from(u32::MAX)) as u32,
                        root: task.root,
                        kind: kind_code(e.kind),
                        flags: 0,
                        size: e.size,
                    });
                    match e.kind {
                        Kind::Dir => {
                            counts[0] += 1;
                            if state.max_depth != 0 && task.depth >= state.max_depth {
                                return;
                            }
                            if state.skip_names.contains(e.name) {
                                return;
                            }
                            check_buf.clear();
                            check_buf.extend_from_slice(&task.path);
                            if task.path.as_ref() != b"/" {
                                check_buf.push(b'/');
                            }
                            check_buf.extend_from_slice(e.name);
                            if skips.iter().any(|p| check_buf.starts_with(p)) {
                                return;
                            }
                            path_buf.clear();
                            path_buf.extend_from_slice(&check_buf);
                            let cfd = open_at(dirfd, e.name).ok();
                            children.push(Task {
                                id,
                                root: task.root,
                                depth: task.depth + 1,
                                is_root: false,
                                path: path_buf.as_slice().into(),
                                fd: cfd,
                            });
                        }
                        Kind::File => counts[1] += 1,
                        Kind::Symlink => counts[2] += 1,
                        Kind::Other => counts[3] += 1,
                    }
                });
                if res.is_err() {
                    counts[4] += 1;
                }
            }
            None => {
                counts[4] += 1;
            }
        }
        drop(owned_fallback);
        drop(task.fd);

        let k = children.len() as i64;
        for c in children.drain(..) {
            local.push(c);
        }
        // Deep local stacks keep fds bounded and locality high, but a single
        // huge subtree must not pin one worker: spill the oldest half to the
        // shared queue so idle workers can pick it up.
        const LOCAL_CAP: usize = 192;
        if local.len() > LOCAL_CAP {
            let spill = local.len() - LOCAL_CAP / 2;
            let mut g = state.queue.lock().unwrap();
            let was_empty = g.tasks.is_empty();
            for t in local.drain(..spill) {
                g.tasks.push_back(t);
            }
            drop(g);
            if was_empty {
                state.cv.notify_all();
            } else {
                state.cv.notify_one();
            }
        }
        state.finish_task(k);
    }

    WorkerOut {
        entries,
        names,
        counts,
    }
}

#[inline]
fn intern_local(
    names: &mut Vec<std::sync::Arc<str>>,
    map: &mut HashMap<std::sync::Arc<str>, u32>,
    bytes: &[u8],
) -> u32 {
    let owned: String;
    let s: &str = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => {
            owned = String::from_utf8_lossy(bytes).into_owned();
            &owned
        }
    };
    if let Some(&id) = map.get(s) {
        return id;
    }
    let id = names.len() as u32;
    let arc: std::sync::Arc<str> = std::sync::Arc::from(s);
    names.push(arc.clone());
    map.insert(arc, id);
    id
}
