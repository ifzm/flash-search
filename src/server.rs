//! Local HTTP API + daemon lifecycle: index load, journal replay, watcher.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::index::{unix_now, BuiltIndex, IndexView, LiveIndex, MappedIndex};
use crate::overlay::{self, Overlay};
use crate::query::{search, Query};
use crate::watch;

pub enum IndexHolder {
    Built(BuiltIndex),
    Mapped(MappedIndex),
}

impl IndexHolder {
    pub fn view(&self) -> IndexView<'_> {
        match self {
            IndexHolder::Built(b) => b.view(),
            IndexHolder::Mapped(m) => m.view(),
        }
    }
}

pub struct Journal {
    pub file: Option<std::fs::File>,
    pub bytes: u64,
}

impl Journal {
    pub fn append(&mut self, rec: &[u8]) {
        if let Some(f) = self.file.as_mut() {
            if f.write_all(rec).is_ok() {
                self.bytes += rec.len() as u64;
            }
        }
    }
    pub fn flush(&mut self) {
        if let Some(f) = self.file.as_mut() {
            let _ = f.flush();
        }
    }
}

pub struct Shared {
    /// Swappable so a background rebuild can replace the base index without
    /// stopping the service.
    pub index: RwLock<Arc<IndexHolder>>,
    pub overlay: RwLock<Overlay>,
    pub journal: Mutex<Journal>,
    pub paused: AtomicBool,
    pub rebuilding: AtomicBool,
    /// Events that arrived while a rebuild was in flight; replayed afterwards.
    pub pending_events: Mutex<Vec<(Vec<u8>, u32, u64)>>,
    pub last_rebuild_unix: AtomicU64,
    pub rescan_needed: AtomicBool,
    pub last_event_id: AtomicU64,
    /// Wall-clock ms of the last `state.txt` write (throttled to 1/s).
    pub last_state_write_ms: AtomicU64,
    pub journal_bytes: AtomicU64,
    pub roots: Vec<String>,
    /// Absolute path of the daemon's data dir, to skip its own events.
    pub data_dir: Vec<u8>,
    pub token: String,
    pub started: Instant,
    pub queries: AtomicU64,
    pub latencies_ns: Mutex<Vec<u64>>,
}

impl Shared {
    pub fn holder(&self) -> Arc<IndexHolder> {
        self.index.read().unwrap().clone()
    }
}

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

pub fn data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("ME_DATA_DIR") {
        return PathBuf::from(d);
    }
    let base = home_dir().join("Library/Application Support");
    let new = base.join("Flash Search");
    let old = base.join("mac-everything");
    if old.exists() && !new.join("index.bin").exists() {
        // new may have been pre-created empty by the installer (log dir)
        if new.exists() {
            let _ = std::fs::remove_dir(&new);
        }
        if !new.exists() {
            let _ = std::fs::rename(&old, &new);
        }
    }
    new
}

pub fn index_path() -> PathBuf {
    data_dir().join("index.bin")
}

pub fn journal_path() -> PathBuf {
    data_dir().join("journal.bin")
}

pub fn state_path() -> PathBuf {
    data_dir().join("state.txt")
}


/// Current journal segment size that triggers a rotation (default 32MB).
pub fn journal_segment_limit() -> u64 {
    let mb = std::env::var("ME_JOURNAL_SEG_MB")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(32.0);
    (mb * 1024.0 * 1024.0) as u64
}

/// Total archived journal bytes that trigger a compaction rebuild (default 128MB).
pub fn journal_archive_limit() -> u64 {
    let mb = std::env::var("ME_JOURNAL_ARCHIVE_MB")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(128.0);
    (mb * 1024.0 * 1024.0) as u64
}

/// Archived journal segments (`journal.<n>.bin`), sorted by index.
pub fn journal_segments(dir: &Path) -> Vec<(u32, PathBuf)> {
    let mut out: Vec<(u32, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if let Some(rest) = name.strip_prefix("journal.") {
                if let Some(num) = rest.strip_suffix(".bin") {
                    if let Ok(n) = num.parse::<u32>() {
                        out.push((n, e.path()));
                    }
                }
            }
        }
    }
    out.sort_by_key(|(n, _)| *n);
    out
}

pub fn journal_archived_bytes(dir: &Path) -> u64 {
    journal_segments(dir)
        .iter()
        .filter_map(|(_, p)| std::fs::metadata(p).ok().map(|m| m.len()))
        .sum()
}

pub fn remove_journal_archives(dir: &Path) {
    for (_, p) in journal_segments(dir) {
        let _ = std::fs::remove_file(p);
    }
}

/// Rotate the active journal into an immutable archive segment when it hits
/// the segment limit. This is the incremental compaction: no crawl and no
/// index rewrite. A full background rebuild is only scheduled when the total
/// archived volume or the overlay gets large.
pub fn maybe_rotate_journal(shared: &Arc<Shared>) {
    let limit = journal_segment_limit();
    {
        let j = shared.journal.lock().unwrap();
        if j.bytes < limit {
            return;
        }
    }
    let dir = data_dir();
    let mut segs = journal_segments(&dir);
    let next = segs.iter().map(|(n, _)| *n).max().unwrap_or(0) + 1;
    let mut j = shared.journal.lock().unwrap();
    if j.bytes < limit {
        return;
    }
    // Make the segment durable before sealing it (one sync per ~32MB, rare).
    if let Some(f) = j.file.as_ref() {
        let _ = f.sync_data();
    }
    let dst = dir.join(format!("journal.{}.bin", next));
    if std::fs::rename(journal_path(), &dst).is_err() {
        return;
    }
    j.file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(journal_path())
        .ok();
    j.bytes = 0;
    shared.journal_bytes.store(0, Ordering::Relaxed);
    write_state(shared, shared.last_event_id.load(Ordering::Relaxed));
    let archived: u64 = segs
        .iter()
        .filter_map(|(_, p)| std::fs::metadata(p).ok().map(|m| m.len()))
        .sum::<u64>()
        + std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
    segs.push((next, dst));
    let overlay_big = {
        let ov = shared.overlay.read().unwrap();
        ov.entries.len() > 60_000 || ov.names.len() > 40_000
    };
    drop(j);
    if archived > journal_archive_limit() || overlay_big {
        // Fold the accumulated segments into a fresh base in the background.
        trigger_rebuild(shared, "journal");
    }
}

pub fn rebuild_flag_path() -> PathBuf {
    data_dir().join("rebuild.flag")
}

pub fn endpoint_path() -> PathBuf {
    data_dir().join("endpoint.json")
}

pub fn random_token() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    }
    let mut s = String::with_capacity(32);
    for b in buf {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

// ---------------------------------------------------------------------------
// Watcher state file: "<last_event_id> <journal_bytes>"
// ---------------------------------------------------------------------------

fn read_state() -> (u64, u64) {
    let s = std::fs::read_to_string(state_path()).unwrap_or_default();
    let mut it = s.split_whitespace();
    let id = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let jl = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    (id, jl)
}

/// Persist the watcher's position. Called from the watcher thread after each
/// batch; `last_event_id` is the highest event id applied.
pub fn write_state(shared: &Shared, last_event_id: u64) {
    let jb = shared.journal_bytes.load(Ordering::Relaxed);
    let tmp = state_path().with_extension("tmp");
    let _ = std::fs::write(&tmp, format!("{} {}\n", last_event_id, jb));
    let _ = std::fs::rename(&tmp, state_path());
}

// ---------------------------------------------------------------------------
// Tiny JSON helpers (no serde dependency)
// ---------------------------------------------------------------------------

fn json_escape(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
}

fn kind_name(k: u8) -> &'static str {
    match k {
        crate::index::KIND_DIR => "dir",
        crate::index::KIND_FILE => "file",
        crate::index::KIND_LINK => "link",
        _ => "other",
    }
}

// ---------------------------------------------------------------------------
// URL decoding
// ---------------------------------------------------------------------------

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                let h = (hex(b[i + 1]) << 4) | hex(b[i + 2]);
                out.push(h);
                i += 3;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => 0,
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        if it.next() == Some(key) {
            return Some(url_decode(it.next().unwrap_or("")));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Request handling
// ---------------------------------------------------------------------------

#[inline]
fn find_header_end(b: &[u8]) -> Option<usize> {
    b.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Write a complete HTTP/1.1 response (head + body) into `out`.
#[inline]
fn write_response(out: &mut Vec<u8>, status: &str, body: &str) {
    out.clear();
    out.extend_from_slice(b"HTTP/1.1 ");
    out.extend_from_slice(status.as_bytes());
    out.extend_from_slice(
        b"\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: ",
    );
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    let mut n = body.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&tmp[i..]);
    out.extend_from_slice(b"\r\nCache-Control: no-store\r\n\r\n");
    out.extend_from_slice(body.as_bytes());
}

/// Persistent connection handler: one thread per client connection, multiple
/// sequential requests per connection (uTools keeps a keep-alive agent).
fn handle_conn(mut stream: TcpStream, shared: Arc<Shared>) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];
    let mut out: Vec<u8> = Vec::with_capacity(2048);
    loop {
        let head_end = loop {
            if let Some(p) = find_header_end(&buf) {
                break p;
            }
            match stream.read(&mut tmp) {
                Ok(0) => return,
                Ok(k) => buf.extend_from_slice(&tmp[..k]),
                Err(_) => return,
            }
            if buf.len() > 64 * 1024 {
                return;
            }
        };
        let (method, target, close_req, authed) = {
            let head = match std::str::from_utf8(&buf[..head_end]) {
                Ok(h) => h,
                Err(_) => return,
            };
            let mut lines = head.split("\r\n");
            let req_line = lines.next().unwrap_or("");
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let target = parts.next().unwrap_or("/").to_string();
            let mut close_req = false;
            let mut authed = false;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let v = v.trim();
                    if k.eq_ignore_ascii_case("authorization") {
                        if let Some(t) = v.strip_prefix("Bearer ") {
                            authed = t == shared.token;
                        }
                    } else if k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close") {
                        close_req = true;
                    }
                }
            }
            (method, target, close_req, authed)
        };
        buf.drain(..head_end + 4);
        let (path, query) = match target.split_once('?') {
            Some((p, q)) => (p, q),
            None => (target.as_str(), ""),
        };
        if !authed {
            write_response(&mut out, "401 Unauthorized", r#"{"error":"unauthorized"}"#);
        } else if method != "GET" {
            write_response(&mut out, "405 Method Not Allowed", r#"{"error":"method"}"#);
        } else {
            dispatch(&mut out, path, query, &shared);
        }
        if stream.write_all(&out).is_err() {
            return;
        }
        if close_req {
            return;
        }
    }
}

fn dispatch(out: &mut Vec<u8>, path: &str, query: &str, shared: &Arc<Shared>) {
    let holder = shared.holder();
    let base = holder.view();
    let meta = *base.meta;
    let ov_len = shared.overlay.read().unwrap().entries.len();

    match path {
        "/health" => {
            let mut s = String::new();
            s.push_str("{\"ok\":true,\"version\":\"");
            s.push_str(env!("CARGO_PKG_VERSION"));
            s.push_str("\",\"entries\":");
            s.push_str(&(meta.total() + ov_len as u64).to_string());
            s.push_str(",\"names\":");
            s.push_str(&base.n_names().to_string());
            s.push_str(",\"built_at\":");
            s.push_str(&meta.built_at.to_string());
            s.push_str(",\"index_age_s\":");
            s.push_str(&unix_now().saturating_sub(meta.built_at).to_string());
            s.push_str(",\"build_ms\":");
            s.push_str(&(meta.crawl_nanos / 1_000_000).to_string());
            s.push_str(",\"unreadable_dirs\":");
            s.push_str(&meta.unreadable.to_string());
            s.push_str(",\"overlay_entries\":");
            s.push_str(&ov_len.to_string());
            s.push_str(",\"overlay_names\":");
            s.push_str(&shared.overlay.read().unwrap().names.len().to_string());
            s.push_str(",\"journal_bytes\":");
            s.push_str(&shared.journal_bytes.load(Ordering::Relaxed).to_string());
            s.push_str(",\"paused\":");
            s.push_str(if shared.paused.load(Ordering::Relaxed) { "true" } else { "false" });
            s.push_str(",\"rescan_needed\":");
            s.push_str(if shared.rescan_needed.load(Ordering::Relaxed) { "true" } else { "false" });
            s.push_str(",\"rebuilding\":");
            s.push_str(if shared.rebuilding.load(Ordering::Relaxed) { "true" } else { "false" });
            s.push_str(",\"last_event_id\":");
            s.push_str(&shared.last_event_id.load(Ordering::Relaxed).to_string());
            s.push_str(",\"roots\":[");
            for (i, r) in base.roots.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                s.push('"');
                json_escape(&mut s, r);
                s.push('"');
            }
            s.push_str("]}");
            write_response(out, "200 OK", &s);
        }
        "/stats" => {
            let rss = rss_bytes() as f64 / 1e6;
            let rss_peak = rss_peak_bytes() as f64 / 1e6;
            let footprint = footprint_bytes() as f64 / 1e6;
            let lats = shared.latencies_ns.lock().unwrap();
            let (p50, p95) = percentiles(&lats);
            let s = format!(
                "{{\"rss_mb\":{:.1},\"footprint_mb\":{:.1},\"rss_peak_mb\":{:.1},\"uptime_s\":{},\"queries\":{},\"p50_ms\":{:.2},\"p95_ms\":{:.2}}}",
                rss,
                footprint,
                rss_peak,
                shared.started.elapsed().as_secs(),
                shared.queries.load(Ordering::Relaxed),
                p50 / 1e6,
                p95 / 1e6
            );
            write_response(out, "200 OK", &s);
        }
        "/rebuild" => {
            let started = trigger_rebuild(shared, "http");
            let body = if started { r#"{"rebuilding":true}"# } else { r#"{"rebuilding":false,"reason":"already running"}"# };
            write_response(out, "200 OK", body);
        }
        "/pause" => {
            shared.paused.store(true, Ordering::Relaxed);
            write_response(out, "200 OK", r#"{"paused":true}"#);
        }
        "/resume" => {
            shared.paused.store(false, Ordering::Relaxed);
            write_response(out, "200 OK", r#"{"paused":false}"#);
        }
        "/search" => {
            let qraw = query_param(query, "q").unwrap_or_default();
            let limit: usize = query_param(query, "limit")
                .and_then(|v| v.parse().ok())
                .unwrap_or(20)
                .clamp(1, 200);
            let q = Query::parse(&qraw, home_dir().to_str());
            let ov = shared.overlay.read().unwrap();
            let live = LiveIndex { base, ov: &ov };
            let res = search(&live, &q, limit);
            drop(ov);
            drop(holder);
            let qn = shared.queries.fetch_add(1, Ordering::Relaxed) + 1;
            if qn % 512 == 0 {
                // Periodically return freed query buffers to the OS.
                crate::index::release_free_pages();
            }
            {
                let mut l = shared.latencies_ns.lock().unwrap();
                if l.len() < 4096 {
                    l.push(res.took_ns as u64);
                }
            }
            let mut s = String::with_capacity(1024);
            s.push_str("{\"took_ms\":");
            s.push_str(&format!("{:.3}", res.took_ns as f64 / 1e6));
            s.push_str(",\"total\":");
            s.push_str(&res.total.to_string());
            s.push_str(",\"names\":");
            s.push_str(&res.names_matched.to_string());
            s.push_str(",\"hits\":[");
            for (i, h) in res.hits.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                s.push_str("{\"name\":\"");
                json_escape(&mut s, &h.name);
                s.push_str("\",\"path\":\"");
                json_escape(&mut s, &h.path);
                s.push_str("\",\"kind\":\"");
                s.push_str(kind_name(h.kind));
                s.push_str("\",\"size\":");
                s.push_str(&h.size.to_string());
                s.push_str(",\"mtime\":");
                s.push_str(&h.mtime.to_string());
                s.push('}');
            }
            s.push_str("]}");
            write_response(out, "200 OK", &s);
        }
        _ => write_response(out, "404 Not Found", r#"{"error":"not_found"}"#),
    }
}
fn percentiles(v: &[u64]) -> (f64, f64) {
    if v.is_empty() {
        return (0.0, 0.0);
    }
    let mut s = v.to_vec();
    s.sort_unstable();
    let p50 = s[s.len() / 2] as f64;
    let p95 = s[(s.len() * 95 / 100).min(s.len() - 1)] as f64;
    (p50, p95)
}

/// Current resident set size (bytes) via `mach_task_basic_info`.
fn rss_bytes() -> u64 {
    unsafe {
        let mut info: libc::mach_task_basic_info = std::mem::zeroed();
        let mut count = (std::mem::size_of::<libc::mach_task_basic_info>()
            / std::mem::size_of::<libc::natural_t>()) as libc::mach_msg_type_number_t;
        let kr = libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            &mut info as *mut libc::mach_task_basic_info as libc::task_info_t,
            &mut count,
        );
        if kr == libc::KERN_SUCCESS {
            info.resident_size as u64
        } else {
            0
        }
    }
}

/// Physical footprint (bytes): what Activity Monitor reports and what actually
/// counts against memory pressure. Excludes clean file-backed mmap pages.
fn footprint_bytes() -> u64 {
    // `task_vm_info` (flavor TASK_VM_INFO = 22). libc does not expose the
    // struct on Apple targets; layout matches <mach/task_info.h> (rev1+).
    #[repr(C)]
    struct TaskVmInfo {
        virtual_size: u64,
        region_count: i32,
        page_size: i32,
        resident_size: u64,
        resident_size_peak: u64,
        device: u64,
        device_peak: u64,
        internal: u64,
        internal_peak: u64,
        external: u64,
        external_peak: u64,
        reusable: u64,
        reusable_peak: u64,
        purgeable_volatile_pmap: u64,
        purgeable_volatile_resident: u64,
        purgeable_volatile_virtual: u64,
        compressed: u64,
        compressed_peak: u64,
        compressed_lifetime: u64,
        phys_footprint: u64,
        min_address: u64,
        max_address: u64,
        tail: [u64; 40],
    }
    const TASK_VM_INFO: u32 = 22;
    unsafe {
        let mut info: TaskVmInfo = std::mem::zeroed();
        let mut count = (std::mem::size_of::<TaskVmInfo>()
            / std::mem::size_of::<libc::natural_t>()) as libc::mach_msg_type_number_t;
        let kr = libc::task_info(
            libc::mach_task_self(),
            TASK_VM_INFO,
            &mut info as *mut TaskVmInfo as libc::task_info_t,
            &mut count,
        );
        if kr == libc::KERN_SUCCESS {
            info.phys_footprint
        } else {
            0
        }
    }
}

/// Peak resident set size since start (`getrusage.ru_maxrss`, bytes on macOS).
fn rss_peak_bytes() -> u64 {
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        ru.ru_maxrss as u64
    }
}

// ---------------------------------------------------------------------------
// Server lifecycle
// ---------------------------------------------------------------------------

pub fn acquire_single_instance(dir: &Path) -> Option<std::fs::File> {
    std::fs::create_dir_all(dir).ok()?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(dir.join("instance.lock"))
        .ok()?;
    use std::os::fd::AsRawFd;
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Some(f)
    } else {
        None
    }
}

/// Build the index if needed, then serve until killed.
pub fn run(port: u16, rebuild: bool, extra_roots: &[String], quiet: bool) -> std::io::Result<()> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let _lock = match acquire_single_instance(&dir) {
        Some(f) => f,
        None => {
            eprintln!("[me] another instance is already running");
            return Ok(());
        }
    };

    let idx_path = index_path();
    let jpath = journal_path();
    let token = random_token();

    let flag = rebuild_flag_path();
    let (saved_id, saved_jlen) = read_state();
    // Journals are archived in ~32MB segments instead of forcing a full
    // rebuild on rotation; only an oversized segment or too many archive
    // bytes trigger a compacting rebuild.
    let mut rebuild = rebuild
        || flag.exists()
        || !idx_path.exists()
        || saved_jlen > journal_segment_limit()
        || journal_archived_bytes(&dir) > journal_archive_limit();
    let _ = std::fs::remove_file(&flag);
    // Open the mapped index up front: an old-format or corrupted file must
    // lead to a rebuild, not to a crash loop.
    let mut mapped: Option<MappedIndex> = None;
    if !rebuild {
        match MappedIndex::open(&idx_path) {
            Ok(m) => mapped = Some(m),
            Err(e) => {
                eprintln!("[me] index unusable ({}), rebuilding", e);
                rebuild = true;
            }
        }
    }

    let mut since_when;
    let holder = if rebuild {
        let since = unsafe { watch::FSEventsGetCurrentEventId() };
        if !quiet {
            eprintln!("[me] building index (this happens once)...");
        }
        let roots = crate::default_roots_for(extra_roots);
        let opts = crate::default_opts_for(&roots);
        let t0 = Instant::now();
        let built = BuiltIndex::build(&roots, &opts);
        let view = built.view();
        let meta = *view.meta;
        if !quiet {
            eprintln!(
                "[me] indexed {} entries in {:.2}s; saving {}",
                meta.total(),
                t0.elapsed().as_secs_f64(),
                idx_path.display()
            );
        }
        built.save(&idx_path)?;
        // Fresh base: no journal to replay.
        let _ = std::fs::write(&jpath, b"");
        remove_journal_archives(&dir);
        let _ = std::fs::write(state_path(), format!("{} 0\n", since));
        since_when = since;
        // Reopen read-only mapped: keeps idle RSS at ~mmap-working-set instead
        // of pinning the full built index in memory.
        drop(built);
        crate::index::release_free_pages();
        IndexHolder::Mapped(MappedIndex::open(&idx_path)?)
    } else {
        since_when = if saved_id == 0 { watch::SINCE_NOW } else { saved_id };
        IndexHolder::Mapped(mapped.take().expect("mapped index opened above"))
    };

    // Replay journal into the overlay.
    let view = holder.view();
    let base_entries = view.entries.len() as u32;
    let base_names = view.n_names() as u32;
    let mut ov = Overlay::new(base_entries, base_names);
    let mut journal_bytes = 0u64;
    if !rebuild {
        // Replay archived segments in order, then the active journal.
        for (_, seg) in journal_segments(&dir) {
            if let Ok(bytes) = std::fs::read(&seg) {
                let consumed = overlay::replay(&bytes, &view, &mut ov);
                if consumed != bytes.len() {
                    eprintln!(
                        "[me] startup: archive {} truncated ({} of {} bytes)",
                        seg.display(),
                        consumed,
                        bytes.len()
                    );
                }
            }
        }
        if let Ok(bytes) = std::fs::read(&jpath) {
            let valid = bytes.len().min(saved_jlen as usize);
            let consumed = overlay::replay(&bytes[..valid], &view, &mut ov);
            journal_bytes = consumed as u64;
            if consumed != bytes.len() {
                // Drop a torn tail so the journal stays parseable.
                if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&jpath) {
                    let _ = f.set_len(consumed as u64);
                }
            }
        }
    }
    let jfile = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&jpath)?;
    let roots: Vec<String> = view.roots.to_vec();
    use std::os::unix::ffi::OsStrExt;
    let data_dir_bytes: Vec<u8> = dir.as_os_str().as_bytes().to_vec();

    let shared = Arc::new(Shared {
        index: RwLock::new(Arc::new(holder)),
        overlay: RwLock::new(ov),
        journal: Mutex::new(Journal {
            file: Some(jfile),
            bytes: journal_bytes,
        }),
        paused: AtomicBool::new(false),
        rebuilding: AtomicBool::new(false),
        pending_events: Mutex::new(Vec::new()),
        last_rebuild_unix: AtomicU64::new(0),
        rescan_needed: AtomicBool::new(false),
        last_event_id: AtomicU64::new(if since_when == watch::SINCE_NOW { 0 } else { since_when }),
        last_state_write_ms: AtomicU64::new(0),
        journal_bytes: AtomicU64::new(journal_bytes),
        roots,
        data_dir: data_dir_bytes,
        token: token.clone(),
        started: Instant::now(),
        queries: AtomicU64::new(0),
        latencies_ns: Mutex::new(Vec::new()),
    });

    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let port = listener.local_addr()?.port();

    // Publish endpoint for clients.
    let ep = format!(
        "{{\"port\":{},\"token\":\"{}\",\"pid\":{}}}",
        port,
        token,
        std::process::id()
    );
    let ep_path = endpoint_path();
    std::fs::write(&ep_path, ep)?;
    let _ = chmod_600(&ep_path);
    if !quiet {
        eprintln!(
            "[me] listening on 127.0.0.1:{} (journal {} bytes replayed, {} overlay entries)",
            port,
            journal_bytes,
            shared.overlay.read().unwrap().entries.len()
        );
    }

    // Start watching after the endpoint is up, so a failed watcher never
    // blocks serving.
    watch::spawn(shared.clone(), since_when);

    let accept_shared = shared.clone();
    std::thread::Builder::new()
        .name("me-accept".into())
        .spawn(move || {
            for conn in listener.incoming() {
                match conn {
                    Ok(s) => {
                        let sh = accept_shared.clone();
                        let _ = std::thread::Builder::new()
                            .name("me-conn".into())
                            .stack_size(256 * 1024)
                            .spawn(move || handle_conn(s, sh));
                    }
                    Err(_) => continue,
                }
            }
        })
        .expect("accept thread");
    loop {
        std::thread::park();
    }
}

// ---------------------------------------------------------------------------
// Background rebuild + atomic swap
// ---------------------------------------------------------------------------

/// Kick off a full rebuild on a background thread. Returns false when a rebuild
/// is already in flight. `rescan`-triggered rebuilds are rate limited so a
/// burst of dropped events cannot spin.
pub fn trigger_rebuild(shared: &Arc<Shared>, reason: &str) -> bool {
    if reason == "rescan" {
        let now = unix_now();
        let last = shared.last_rebuild_unix.load(Ordering::Relaxed);
        if now.saturating_sub(last) < 30 {
            return false;
        }
    }
    if shared
        .rebuilding
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    shared.last_rebuild_unix.store(unix_now(), Ordering::Relaxed);
    let shared = shared.clone();
    let reason = reason.to_string();
    std::thread::Builder::new()
        .name("me-rebuild".into())
        .spawn(move || {
            do_rebuild(&shared, &reason);
            shared.rebuilding.store(false, Ordering::SeqCst);
            // Events dropped while rebuilding (or while replaying) need one
            // more pass; the rate limit inside trigger_rebuild prevents spins.
            if shared.rescan_needed.load(Ordering::Relaxed) {
                trigger_rebuild(&shared, "rescan");
            }
        })
        .expect("spawn rebuild thread");
    true
}

fn do_rebuild(shared: &Arc<Shared>, reason: &str) {
    let since = unsafe { watch::FSEventsGetCurrentEventId() };
    let roots = shared.roots.clone();
    let opts = crate::default_opts_for(&roots);
    let t0 = Instant::now();
    let built = if reason == "journal" {
        // Journal segments / overlay accumulated: fold the live in-memory view
        // into a fresh base without re-crawling the filesystem.
        eprintln!("[me] compact started (merge live index, no crawl)");
        let holder = shared.index.read().unwrap().clone();
        let ov = shared.overlay.read().unwrap();
        let live = LiveIndex {
            base: holder.view(),
            ov: &ov,
        };
        BuiltIndex::from_live(&live, roots.clone())
    } else {
        eprintln!("[me] rebuild started ({})", reason);
        BuiltIndex::build(&roots, &opts)
    };
    let meta = built.meta;
    let path = index_path();
    if let Err(e) = built.save(&path) {
        eprintln!("[me] rebuild: save failed: {}", e);
        return;
    }
    let new_n_entries = built.entries.len() as u32;
    let new_n_names = built.arena_off.len() as u32 - 1;
    // Swap in a read-only mmap of the saved file instead of keeping the whole
    // built index (~700MB) resident; queries only need the mapped pages.
    let mapped = match MappedIndex::open(&path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[me] rebuild: reopen failed: {}", e);
            return;
        }
    };
    drop(built);
    crate::index::release_free_pages();

    // Reset journal, overlay and base index together. Queries take the
    // overlay read lock, so nothing observes a half-swapped state.
    {
        let mut j = shared.journal.lock().unwrap();
        let _ = std::fs::write(journal_path(), b"");
        let dd = data_dir();
        remove_journal_archives(&dd);
        j.file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(journal_path())
            .ok();
        j.bytes = 0;
    }
    {
        let mut ov = shared.overlay.write().unwrap();
        *ov = Overlay::new(new_n_entries, new_n_names);
        *shared.index.write().unwrap() = Arc::new(IndexHolder::Mapped(mapped));
    }
    shared.journal_bytes.store(0, Ordering::Relaxed);
    shared.rescan_needed.store(false, Ordering::Relaxed);
    shared.last_event_id.store(since, Ordering::Relaxed);
    write_state(shared, since);
    // Return the freed build buffers' pages to the OS (macOS keeps MADV_FREE
    // pages resident until pressure otherwise).
    crate::index::release_free_pages();
    eprintln!(
        "[me] rebuild done in {:.2}s: {} entries ({} names)",
        t0.elapsed().as_secs_f64(),
        meta.total(),
        new_n_names
    );
    drop(meta);

    // Replay the events that arrived while we were crawling.
    let mut max_id = since;
    loop {
        let pending: Vec<(Vec<u8>, u32, u64)> = {
            let mut g = shared.pending_events.lock().unwrap();
            if g.is_empty() {
                break;
            }
            std::mem::take(&mut *g)
        };
        for (_, _, id) in &pending {
            if *id > max_id {
                max_id = *id;
            }
        }
        watch::apply_batch(shared, &pending);
    }
    if max_id > since {
        shared.last_event_id.store(max_id, Ordering::Relaxed);
        write_state(shared, max_id);
    }
}

fn chmod_600(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// Read `{port, token}` from the endpoint file (used by tests / CLI).
#[allow(dead_code)]
pub fn read_endpoint() -> Option<(u16, String)> {
    let s = std::fs::read_to_string(endpoint_path()).ok()?;
    let port = s.split("\"port\":").nth(1)?.split([',', '}']).next()?.trim().parse().ok()?;
    let token = s.split("\"token\":\"").nth(1)?.split('"').next()?.to_string();
    Some((port, token))
}
