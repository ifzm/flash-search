//! Local HTTP API for the uTools plugin (and anything else that wants to talk
//! to the index). Loopback only, bearer token, read-only endpoints.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::index::{unix_now, BuiltIndex, IndexView, MappedIndex};
use crate::query::{search, Query};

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

pub struct Shared {
    pub index: IndexHolder,
    pub token: String,
    pub started: Instant,
    pub queries: AtomicU64,
    pub latencies_ns: Mutex<Vec<u64>>,
}

fn home_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
}

pub fn data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("ME_DATA_DIR") {
        return PathBuf::from(d);
    }
    home_dir().join("Library/Application Support/mac-everything")
}

pub fn index_path() -> PathBuf {
    data_dir().join("index.bin")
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

fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn handle(mut stream: TcpStream, shared: &Shared) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 8192];
    let mut n = 0usize;
    loop {
        match stream.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => {
                n += k;
                if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") || n == buf.len() {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&buf[..n]);
    let mut lines = head.split("\r\n");
    let req_line = match lines.next() {
        Some(l) => l,
        None => return,
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    if method != "GET" {
        return respond(&mut stream, "405 Method Not Allowed", r#"{"error":"method"}"#);
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };

    // Auth: Authorization: Bearer <token>
    let mut authed = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("authorization") {
                let v = v.trim();
                if let Some(tok) = v.strip_prefix("Bearer ") {
                    authed = tok == shared.token;
                }
            }
        }
    }
    if !authed {
        return respond(&mut stream, "401 Unauthorized", r#"{"error":"unauthorized"}"#);
    }

    let view = shared.index.view();
    let meta = view.meta;
    match path {
        "/health" => {
            let mut s = String::new();
            s.push_str("{\"ok\":true,\"version\":\"");
            s.push_str(env!("CARGO_PKG_VERSION"));
            s.push_str("\",\"entries\":");
            s.push_str(&meta.total().to_string());
            s.push_str(",\"names\":");
            s.push_str(&view.n_names().to_string());
            s.push_str(",\"built_at\":");
            s.push_str(&meta.built_at.to_string());
            s.push_str(",\"index_age_s\":");
            s.push_str(&unix_now().saturating_sub(meta.built_at).to_string());
            s.push_str(",\"build_ms\":");
            s.push_str(&(meta.crawl_nanos / 1_000_000).to_string());
            s.push_str(",\"unreadable_dirs\":");
            s.push_str(&meta.unreadable.to_string());
            s.push_str(",\"roots\":[");
            for (i, r) in view.roots.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                s.push('"');
                json_escape(&mut s, r);
                s.push('"');
            }
            s.push_str("]}");
            respond(&mut stream, "200 OK", &s);
        }
        "/stats" => {
            let rss = rss_bytes() as f64 / 1e6;
            let lats = shared.latencies_ns.lock().unwrap();
            let (p50, p95) = percentiles(&lats);
            let mut s = format!(
                "{{\"rss_mb\":{:.1},\"uptime_s\":{},\"queries\":{},\"p50_ms\":{:.2},\"p95_ms\":{:.2}}}",
                rss,
                shared.started.elapsed().as_secs(),
                shared.queries.load(Ordering::Relaxed),
                p50 / 1e6,
                p95 / 1e6
            );
            s.push('\n');
            respond(&mut stream, "200 OK", &s);
        }
        "/search" => {
            let qraw = query_param(query, "q").unwrap_or_default();
            let limit: usize = query_param(query, "limit")
                .and_then(|v| v.parse().ok())
                .unwrap_or(20)
                .clamp(1, 200);
            let q = Query::parse(&qraw, home_dir().to_str());
            let res = search(&view, &q, limit);
            shared.queries.fetch_add(1, Ordering::Relaxed);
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
            respond(&mut stream, "200 OK", &s);
        }
        _ => respond(&mut stream, "404 Not Found", r#"{"error":"not_found"}"#),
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

fn rss_bytes() -> u64 {
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        ru.ru_maxrss as u64
    }
}

// ---------------------------------------------------------------------------
// Server lifecycle
// ---------------------------------------------------------------------------

/// Take an exclusive lock; returns None if another instance already holds it.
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
    let _lock = acquire_single_instance(&dir);

    let idx_path = index_path();
    let token = random_token();

    let holder = if rebuild || !idx_path.exists() {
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
        // Keep the freshly built index in memory; no need to map it back.
        IndexHolder::Built(built)
    } else {
        IndexHolder::Mapped(MappedIndex::open(&idx_path)?)
    };

    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let port = listener.local_addr()?.port();

    let shared = std::sync::Arc::new(Shared {
        index: holder,
        token: token.clone(),
        started: Instant::now(),
        queries: AtomicU64::new(0),
        latencies_ns: Mutex::new(Vec::new()),
    });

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
        eprintln!("[me] listening on 127.0.0.1:{} (endpoint: {})", port, ep_path.display());
    }

    let mut handles = Vec::new();
    for _ in 0..3 {
        let shared = shared.clone();
        let listener = listener.try_clone()?;
        handles.push(std::thread::spawn(move || {
            for conn in listener.incoming() {
                match conn {
                    Ok(s) => handle(s, &shared),
                    Err(_) => continue,
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    Ok(())
}

fn chmod_600(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// Poll the endpoint file (used by clients/tests).
#[allow(dead_code)]
pub fn read_endpoint() -> Option<(u16, String)> {
    let s = std::fs::read_to_string(endpoint_path()).ok()?;
    let port = s.split("\"port\":").nth(1)?.split([',', '}']).next()?.trim().parse().ok()?;
    let token = s.split("\"token\":\"").nth(1)?.split('"').next()?.to_string();
    Some((port, token))
}
