//! me-ui: a very light native launcher for mac-everything (CPUI, CPU-rendered).
//! Talks to the existing `me serve` daemon over the loopback HTTP API.

use cpui::{
    App, AppControl, Color, CursorIcon, IconName, Key, KeyCode, Options, Shortcut, Ui, Window,
};
use cpui_desktop::{Acquired, Event as ScEvent, GlobalShortcuts, SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod dock {
    use std::ffi::c_char;
    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut std::ffi::c_void;
        fn sel_registerName(name: *const c_char) -> *mut std::ffi::c_void;
        fn objc_msgSend();
    }
    pub fn set_dock_visible(visible: bool) {
        unsafe {
            let cls = objc_getClass(b"NSApplication\0".as_ptr() as *const c_char);
            if cls.is_null() { return; }
            let sel_shared = sel_registerName(b"sharedApplication\0".as_ptr() as *const c_char);
            let f_shared: extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let app = f_shared(cls, sel_shared);
            if app.is_null() { return; }
            let sel_policy = sel_registerName(b"setActivationPolicy:\0".as_ptr() as *const c_char);
            let f_policy: extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, isize) -> bool =
                std::mem::transmute(objc_msgSend as *const ());
            // 0 = NSApplicationActivationPolicyRegular, 1 = Accessory
            let _ = f_policy(app, sel_policy, if visible { 0 } else { 1 });
        }
    }
}
#[cfg(not(target_os = "macos"))]
mod dock {
    pub fn set_dock_visible(_visible: bool) {}
}

const WIN_W: f32 = 780.0;
const LIST_PAD: f32 = 12.0;
const EMPTY_H: f32 = 116.0;
/// Transparent margin around the panel so its outer shadow can render.
const SHADOW_M: f32 = 32.0;
const H_COMPACT: f32 = 95.0;
const H_EXPANDED: f32 = 523.0;
const H_EMPTY: f32 = 211.0;
const SET_W: f32 = 600.0;
const SET_H: f32 = 372.0;
const WIN_W_WIDE: f32 = SET_W + 2.0 * SHADOW_M;
const H_SETTINGS: f32 = SET_H + 2.0 * SHADOW_M;
const ROW_H: f32 = 54.0;
const LIST_H: f32 = 404.0;
const DEFAULT_LIMIT: usize = 200;
const DEFAULT_PLACEHOLDER: &str = "搜索文件名…  试试 in:Downloads · type:dir · ext:pdf · ^config";

fn data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("FS_DATA_DIR") {
        return PathBuf::from(d);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    let base = PathBuf::from(&home).join("Library/Application Support");
    let new = base.join("Flash Search");
    let old = base.join("mac-everything");
    if old.exists() && !new.join("index.bin").exists() {
        if new.exists() {
            let _ = std::fs::remove_dir(&new);
        }
        if !new.exists() {
            let _ = std::fs::rename(&old, &new);
        }
    }
    new
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

struct Endpoint {
    port: u16,
    token: String,
}

fn read_endpoint() -> Option<Endpoint> {
    let raw = std::fs::read_to_string(data_dir().join("endpoint.json")).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    Some(Endpoint {
        port: v.get("port")?.as_u64()? as u16,
        token: v.get("token")?.as_str()?.to_string(),
    })
}

fn http_get(ep: &Endpoint, path: &str) -> Result<String, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], ep.port));
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(250))
        .map_err(|e| format!("connect: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        path, ep.token
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::with_capacity(4096);
    s.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| "bad response".to_string())?;
    if !head.starts_with("HTTP/1.1 200") {
        let line = head.lines().next().unwrap_or("?");
        return Err(line.to_string());
    }
    Ok(body.to_string())
}

#[derive(Clone, Default)]
struct Hit {
    name: String,
    path: String,
    kind: String,
    size: u64,
}

fn parse_hits(body: &str) -> Option<(Vec<Hit>, u64, f64)> {
    let v: Value = serde_json::from_str(body).ok()?;
    let total = v.get("total")?.as_u64()?;
    let took = v.get("took_ms").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let mut hits = Vec::new();
    if let Some(arr) = v.get("hits").and_then(|h| h.as_array()) {
        for h in arr {
            hits.push(Hit {
                name: h.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                path: h.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                kind: h.get("kind").and_then(|x| x.as_str()).unwrap_or("file").to_string(),
                size: h.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
            });
        }
    }
    Some((hits, total, took))
}

fn fmt_size(b: u64) -> String {
    if b < 1024 {
        format!("{} B", b)
    } else if b < 1024 * 1024 {
        format!("{:.1} KB", b as f64 / 1024.0)
    } else if b < 1024 * 1024 * 1024 {
        format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", b as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn fmt_int(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn is_cloud_path(p: &str) -> bool {
    p.contains("/Library/CloudStorage/") || p.contains("/Library/Mobile Documents/")
}

fn open_path(path: &str, reveal: bool) {
    let mut cmd = std::process::Command::new("open");
    if reveal {
        cmd.arg("-R");
    }
    cmd.arg(path);
    let _ = cmd.spawn();
}

fn copy_text(text: &str) {
    if let Ok(mut child) = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

fn match_ranges(name: &str, terms: &[String]) -> Vec<(usize, usize)> {
    if terms.is_empty() || name.is_empty() { return Vec::new(); }
    let low = name.to_ascii_lowercase();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for t in terms {
        if t.is_empty() { continue; }
        let mut from = 0usize;
        while from < low.len() {
            let Some(pos) = low[from..].find(t.as_str()) else { break; };
            let a = from + pos; let b = a + t.len();
            out.push((a, b)); from = b.max(a + 1);
        }
    }
    out.sort();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (a, b) in out {
        if let Some(last) = merged.last_mut() {
            if a <= last.1 { last.1 = last.1.max(b); continue; }
        }
        merged.push((a, b));
    }
    merged
}
fn query_terms(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in raw.split_whitespace() {
        if tok.contains(':') { continue; }
        let t = tok.trim_matches('"').trim_start_matches('!').trim_start_matches('^').trim_end_matches('$');
        if !t.is_empty() { out.push(t.to_ascii_lowercase()); }
    }
    out
}
fn file_icon(name: &str) -> IconName {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "xls" | "xlsx" | "csv" | "numbers" | "tsv" => IconName::Table,
        "md" | "markdown" => IconName::FileMarkdown,
        "rs" | "js" | "ts" | "tsx" | "jsx" | "py" | "go" | "c" | "h" | "cpp" | "java" | "swift" | "html" | "css" | "jsonc" => IconName::FileCode,
        "json" => IconName::FileJson,
        "yml" | "yaml" | "toml" | "ini" | "cfg" | "conf" | "plist" => IconName::FileConfig,
        "zip" | "gz" | "tgz" | "tar" | "7z" | "rar" | "dmg" | "pkg" | "xz" | "bz2" => IconName::FileArchive,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "heic" | "icns" | "tiff" => IconName::FileImage,
        "mp4" | "mov" | "avi" | "mkv" | "webm" | "flv" | "m4v" => IconName::FileVideo,
        "mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg" => IconName::FileAudio,
        "sh" | "zsh" | "bash" | "fish" | "command" => IconName::FileShell,
        "lock" => IconName::FileLock,
        "ttf" | "otf" | "woff" | "woff2" => IconName::FileFont,
        "pdf" | "doc" | "docx" | "pages" | "rtf" | "txt" | "log" => IconName::FileText,
        _ => IconName::FileText,
    }
}

#[derive(Clone, Copy)]
struct Palette {
    app_dark: bool,
    panel: Color,
    border: Color,
    text: Color,
    muted: Color,
    faint: Color,
    accent: Color,
    accent_soft: Color,
    row_sel: Color,
    row_hover: Color,
    row_sel_border: Color,
    kbd: Color,
    dir_fg: Color,
    file_fg: Color,
    link_fg: Color,
    danger: Color,
}

impl Palette {
    fn for_ui(ui: &Ui<'_>) -> Palette {
        if ui.theme().is_dark() {
            Palette {
                app_dark: true,
                panel: Color::hex(0x15181f),
                border: Color::hex(0x2c303a),
                text: Color::hex(0xf5f6f8),
                muted: Color::hex(0x9aa3b2),
                faint: Color::hex(0x5f6877),
                accent: Color::hex(0x5aa7ff),
                accent_soft: Color::hex(0x1b2a3f),
                row_sel: Color::hex(0x1d2b3e),
                row_hover: Color::hex(0x1c2029),
                row_sel_border: Color::hex(0x365b88),
                kbd: Color::hex(0x232833),
                dir_fg: Color::hex(0xffc46b),
                file_fg: Color::hex(0xb9c2d0),
                link_fg: Color::hex(0x7fd6c7),
                danger: Color::hex(0xff7373),
            }
        } else {
            Palette {
                app_dark: false,
                panel: Color::hex(0xfbfbfd),
                border: Color::hex(0xd9dde5),
                text: Color::hex(0x1b1c1f),
                muted: Color::hex(0x5f6673),
                faint: Color::hex(0x9aa1ad),
                accent: Color::hex(0x0a7cff),
                accent_soft: Color::hex(0xe3eefc),
                row_sel: Color::hex(0xe4effd),
                row_hover: Color::hex(0xf1f3f6),
                row_sel_border: Color::hex(0xa9cdf8),
                kbd: Color::hex(0xe9ebef),
                dir_fg: Color::hex(0xc77c0a),
                file_fg: Color::hex(0x4a5361),
                link_fg: Color::hex(0x0f8f7e),
                danger: Color::hex(0xd64545),
            }
        }
    }
}

struct Stats {
    entries: u64,
    disk_mb: f64,
    mem_mb: f64,
    rebuilding: bool,
    daemon_ok: bool,
    err: String,
}

impl Default for Stats {
    fn default() -> Self {
        Stats {
            entries: 0,
            disk_mb: 0.0,
            mem_mb: 0.0,
            rebuilding: false,
            daemon_ok: false,
            err: String::new(),
        }
    }
}

struct SearchReq {
    seq: u64,
    query: String,
    limit: usize,
}
struct SearchResp {
    seq: u64,
    res: Result<(Vec<Hit>, u64, f64), String>,
}

fn settings_options() -> Options {
    Options::new("Flash Search 设置")
        .app_id("com.flashsearch.app")
        .size(WIN_W_WIDE, H_SETTINGS)
        .decorations(false)
        .transparent(true)
        .resizable(false)
        .centered()
        .focused(true)
        .visible(true)
}

#[derive(Clone)]
struct SettingsSnapshot {
    shortcut_key: String,
    placeholder: String,
    show_index: bool,
    limit: usize,
    show_disk: bool,
    show_mem: bool,
    show_dock: bool,
}

struct FlashUi {
    shortcuts: GlobalShortcuts,
    tray: Option<Tray>,
    tray_tried: bool,
    woke: bool,
    positioned: bool,
    logo: Option<cpui::Bitmap>,
    about_icon: Option<cpui::Bitmap>,
    had_focus: bool,
    hide_after_open: bool,
    blur_since: Option<Instant>,
    terms: Vec<String>,
    limit: usize,
    shortcut_key: String,
    placeholder: String,
    settings_msg: String,
    settings_section: usize,
    recording_shortcut: bool,
    auto_settings: bool,
    settings_orig: Option<SettingsSnapshot>,
    instance: Option<SingleInstance>,
    shortcut_label: String,
    query: String,
    searched: String,
    results: Vec<Hit>,
    total: u64,
    selected: usize,
    last_ms: Option<f64>,
    lat: Vec<f64>,
    stats: Stats,
    last_poll: Instant,
    last_spawn: Instant,
    spawn_found: bool,
    win_h: f32,
    scroll_to: Option<usize>,
    focus_input: bool,
    menu_action: Option<(usize, u8)>,
    show_index: bool,
    show_disk: bool,
    show_mem: bool,
    show_dock: bool,
    dock_applied: Option<bool>,
    seq: u64,
    pending_seq: Option<u64>,
    req_tx: std::sync::mpsc::Sender<SearchReq>,
    resp_rx: std::sync::mpsc::Receiver<SearchResp>,
    req_rx: Option<std::sync::mpsc::Receiver<SearchReq>>,
    resp_tx: Option<std::sync::mpsc::Sender<SearchResp>>,
}

impl FlashUi {
    fn new(shortcuts: GlobalShortcuts) -> FlashUi {
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let (resp_tx, resp_rx) = std::sync::mpsc::channel();
        FlashUi {
            shortcuts,
            tray: None,
            tray_tried: false,
            woke: false,
            positioned: false,
            logo: cpui::Bitmap::from_png(include_bytes!("logo-128.png")).ok(),
            about_icon: cpui::Bitmap::from_png(include_bytes!("../../assets/icon-256.png")).ok(),
            had_focus: false,
            hide_after_open: false,
            blur_since: None,
            terms: Vec::new(),
            limit: DEFAULT_LIMIT,
            shortcut_key: String::new(),
            placeholder: DEFAULT_PLACEHOLDER.to_string(),
            settings_msg: String::new(),
            settings_section: 0,
            recording_shortcut: false,
            auto_settings: false,
            settings_orig: None,
            instance: None,
            shortcut_label: String::new(),
            query: String::new(),
            searched: String::new(),
            results: Vec::new(),
            total: 0,
            selected: 0,
            last_ms: None,
            lat: Vec::new(),
            stats: Stats::default(),
            last_poll: Instant::now() - Duration::from_secs(5),
            last_spawn: Instant::now() - Duration::from_secs(10),
            spawn_found: true,
            win_h: H_COMPACT,
            scroll_to: None,
            focus_input: false,
            menu_action: None,
            show_index: true,
            show_disk: true,
            show_mem: true,
            show_dock: true,
            dock_applied: None,
            seq: 0,
            pending_seq: None,
            req_tx,
            resp_rx,
            req_rx: Some(req_rx),
            resp_tx: Some(resp_tx),
        }
    }

    fn try_spawn_daemon(&mut self) {
        if self.last_spawn.elapsed() < Duration::from_secs(3) {
            return;
        }
        self.last_spawn = Instant::now();
        let exe = std::env::current_exe().ok();
        let mut cands: Vec<PathBuf> = Vec::new();
        // Prefer the daemon bundled next to this executable (app bundle build),
        // so renamed apps never spawn an older standalone binary.
        if let Some(e) = &exe {
            if let Some(dir) = e.parent() {
                cands.push(dir.join("flashsearch"));
                cands.push(dir.join("../Resources/flashsearch"));
            }
        }
        if let Ok(b) = std::env::var("FS_BIN") {
            cands.push(PathBuf::from(b));
        }
        if let Ok(home) = std::env::var("HOME") {
            cands.push(PathBuf::from(home).join(".local/bin/flashsearch"));
        }
        if let Some(e) = exe.as_ref() {
            // dev build: ui/target/release/flashsearch-ui -> <repo>/target/release/flashsearch
            if let Some(repo) = e.parent().and_then(|p| p.parent()).and_then(|p| p.parent()).and_then(|p| p.parent()) {
                cands.push(repo.join("target/release/flashsearch"));
            }
        }
        for c in cands {
            if c.is_file() {
                let ok = std::process::Command::new(&c)
                    .args(["serve", "--quiet"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .is_ok();
                self.spawn_found = ok;
                if !ok {
                    eprintln!("[flashsearch-ui] 无法启动 daemon: {}", c.display());
                }
                return;
            }
        }
        self.spawn_found = false;
    }

    fn poll_stats(&mut self) {
        self.last_poll = Instant::now();
        let Some(ep) = read_endpoint() else {
            self.stats.daemon_ok = false;
            self.stats.err = "无法读取 endpoint.json".into();
            self.try_spawn_daemon();
            return;
        };
        let health = match http_get(&ep, "/health") {
            Ok(b) => b,
            Err(e) => {
                self.stats.daemon_ok = false;
                self.stats.err = e;
                self.try_spawn_daemon();
                return;
            }
        };
        let stats_body = http_get(&ep, "/stats").unwrap_or_default();
        let hv: Value = serde_json::from_str(&health).unwrap_or(Value::Null);
        let sv: Value = serde_json::from_str(&stats_body).unwrap_or(Value::Null);
        let journal = hv.get("journal_bytes").and_then(|x| x.as_u64()).unwrap_or(0);
        let idx = std::fs::metadata(data_dir().join("index.bin")).map(|m| m.len()).unwrap_or(0);
        let disk = (idx + journal) as f64 / 1_048_576.0;
        self.spawn_found = true;
        self.stats = Stats {
            entries: hv.get("entries").and_then(|x| x.as_u64()).unwrap_or(0),
            disk_mb: disk,
            mem_mb: sv.get("footprint_mb").and_then(|x| x.as_f64()).unwrap_or(0.0),
            rebuilding: hv.get("rebuilding").and_then(|x| x.as_bool()).unwrap_or(false),
            daemon_ok: true,
            err: String::new(),
        };
    }

    fn start_search(&mut self) {
        self.searched = self.query.clone();
        let q = self.query.trim().to_string();
        if q.is_empty() {
            self.terms.clear();
            self.results.clear();
            self.total = 0;
            self.selected = 0;
            self.last_ms = None;
            self.pending_seq = None;
            return;
        }
        self.terms = query_terms(&q);
        self.seq += 1;
        let seq = self.seq;
        self.pending_seq = Some(seq);
        let _ = self.req_tx.send(SearchReq { seq, query: q, limit: self.limit });
    }

    fn poll_search(&mut self) {
        while let Ok(r) = self.resp_rx.try_recv() {
            if Some(r.seq) != self.pending_seq {
                continue;
            }
            self.pending_seq = None;
            match r.res {
                Ok((hits, total, took)) => {
                    self.results = hits;
                    self.total = total;
                    self.selected = 0;
                    self.scroll_to = Some(0);
                    self.last_ms = Some(took);
                    self.lat.push(took);
                    if self.lat.len() > 60 {
                        self.lat.remove(0);
                    }
                    self.stats.daemon_ok = true;
                }
                Err(e) => {
                    self.stats.daemon_ok = false;
                    self.stats.err = e;
                    self.try_spawn_daemon();
                }
            }
        }
    }

    fn save_config(&self) {
        let v = serde_json::json!({"shortcut": self.shortcut_key, "limit": self.limit, "show_index": self.show_index, "show_disk": self.show_disk, "show_mem": self.show_mem, "show_dock": self.show_dock, "placeholder": self.placeholder});
        let _ = std::fs::write(data_dir().join("ui-config.json"), serde_json::to_string_pretty(&v).unwrap_or_default());
    }
    fn change_shortcut(&mut self, key: &str) {
        let old_sc = Shortcut::parse(&self.shortcut_key).or_else(|| Shortcut::parse("ctrl-alt-space"));
        let Some(new_sc) = Shortcut::parse(key) else { self.settings_msg = format!("无效快捷键：{key}"); return; };
        if let Some(o) = old_sc { self.shortcuts.unregister(o); }
        match self.shortcuts.register(new_sc, "呼出 Flash Search") {
            Ok(()) => {
                self.shortcut_key = key.to_string();
                self.shortcut_label = shortcut_label(key);
                self.settings_msg = format!("已切换到 {}", self.shortcut_label);
                self.save_config();
            }
            Err(e) => {
                if let Some(o) = old_sc { let _ = self.shortcuts.register(o, "呼出 Flash Search"); }
                self.settings_msg = format!("{key} 注册失败（可能被占用）：{e}");
            }
        }
    }
    fn settings_ui(&mut self, ui: &mut Ui<'_>) {
        let pressed: Vec<Shortcut> = ui.input().shortcuts.clone();
        if self.last_poll.elapsed() >= Duration::from_millis(1000) {
            self.poll_stats();
        }
        if self.settings_orig.is_none() {
            self.settings_orig = Some(SettingsSnapshot {
                shortcut_key: self.shortcut_key.clone(),
                placeholder: self.placeholder.clone(),
                limit: self.limit,
                show_index: self.show_index,
                show_disk: self.show_disk,
                show_mem: self.show_mem,
                show_dock: self.show_dock,
            });
        }
        let p = Palette::for_ui(ui);
        let mut section = self.settings_section;
        let mut new_key: Option<String> = None;
        let cur_key = self.shortcut_key.clone();
        let cur_limit = self.limit;
        let mut placeholder_text = self.placeholder.clone();
        let msg = self.settings_msg.clone();
        let mut recording = self.recording_shortcut;
        let mut new_limit: Option<usize> = None;
        let mut show_index = self.show_index;
        let mut show_disk = self.show_disk;
        let mut show_mem = self.show_mem;
        let mut show_dock = self.show_dock;
        let mut close = false;
        let mut cancel = false;
        let shadow_col = Color::hex(0x000000).alpha(if p.app_dark { 0.55 } else { 0.22 });
        ui.column().w_fill().h_fill().p(SHADOW_M).children(|ui| {
            ui.row()
                .w_fill()
                .h_fill()
                .bg(p.panel)
                .rounded(14.0)
                .border(1.0, p.border)
                .shadow(24.0, 8.0, shadow_col)
                .children(|ui| {
                    // ---- sidebar ----
                    ui.column()
                        .w(164.0)
                        .h_fill()
                        .p(14.0)
                        .gap(4.0)
                        .children(|ui| {
                            ui.row().px(6.0).pb(8.0).gap(6.0).items_center().children(|ui| {
                                ui.text("设置").text_color(p.text).text_size(14.0).font_semibold();
                            });
                            for (idx, label, icon) in [(0usize, "快捷键", IconName::Keyboard), (1, "搜索结果", IconName::Search), (2, "状态栏", IconName::PanelBottom), (3, "入口", IconName::Compass), (4, "关于", IconName::Info)] {
                                let active = section == idx;
                                let (_, nav) = ui
                                    .row()
                                    .w_fill()
                                    .h(30.0)
                                    .px(8.0)
                                    .items_center()
                                    .rounded(6.0)
                                    .bg(if active { p.accent_soft } else { p.panel })
                                    .hover(|s| s.bg(if active { p.accent_soft } else { p.row_hover }))
                                    .children_with_response(|ui| {
                                        ui.row().gap(7.0).items_center().children(|ui| {
                                            ui.icon(icon)
                                                .size(14.0)
                                                .text_color(if active { p.accent } else { p.muted });
                                            ui.text(label)
                                                .text_color(if active { p.accent } else { p.muted })
                                                .text_size(12.5)
                                                .font_medium();
                                        });
                                    });
                                if nav.hovered() {
                                    ui.set_cursor(CursorIcon::Pointer);
                                }
                                if nav.clicked() {
                                    section = idx;
                                }
                            }
                        });
                    ui.column().w(0.5).h_fill().bg(p.border);
                    // ---- content ----
                    ui.column()
                        .w_fill()
                        .h_fill()
                        .p(20.0)
                        .gap(10.0)
                        .children(|ui| {
                            let title = ["快捷键", "搜索结果", "状态栏", "入口", "关于"][section.min(4)];
                            ui.text(title).text_color(p.text).text_size(14.0).font_semibold();
                            match section {
                                0 => {
                                    ui.text("全局呼出").text_color(p.muted).text_size(12.0);
                                    ui.column().gap(6.0).children(|ui| {
                                        for (key, label) in [("ctrl-alt-space", "⌃⌥ Space"), ("alt-shift-space", "⌥⇧ Space"), ("cmd-shift-space", "⌘⇧ Space")] {
                                            let active = cur_key == key;
                                            let (_, opt) = ui
                                                .row()
                                                .w_fill()
                                                .h(32.0)
                                                .px(10.0)
                                                .gap(8.0)
                                                .items_center()
                                                .rounded(7.0)
                                                .bg(if active { p.accent_soft } else { p.panel })
                                                .border(1.0, if active { p.row_sel_border } else { p.border })
                                                .hover(|s| s.bg(if active { p.accent_soft } else { p.row_hover }))
                                                .children_with_response(|ui| {
                                                    ui.text(if active { "●" } else { "○" })
                                                        .text_color(if active { p.accent } else { p.faint })
                                                        .text_size(9.0);
                                                    ui.text(label)
                                                        .text_color(if active { p.text } else { p.muted })
                                                        .text_size(12.5);
                                                });
                                            if opt.hovered() { ui.set_cursor(CursorIcon::Pointer); }
                                            if opt.clicked() { new_key = Some(key.to_string()); recording = false; }
                                        }
                                    });
                                    ui.text("自定义").text_color(p.muted).text_size(12.0);
                                    let cur_label = shortcut_label(&self.shortcut_key);
                                    let (_, rec) = ui
                                        .row()
                                        .w_fill()
                                        .h(32.0)
                                        .px(10.0)
                                        .gap(8.0)
                                        .items_center()
                                        .rounded(7.0)
                                        .bg(if recording { p.accent_soft } else { p.panel })
                                        .border(1.0, if recording { p.row_sel_border } else { p.border })
                                        .hover(|s| s.bg(if recording { p.accent_soft } else { p.row_hover }))
                                        .children_with_response(|ui| {
                                            ui.icon(IconName::Keyboard)
                                                .size(14.0)
                                                .text_color(if recording { p.accent } else { p.muted });
                                            ui.text(if recording { "请按下新的快捷键组合…" } else { "录制快捷键" })
                                                .text_color(if recording { p.accent } else { p.text })
                                                .text_size(12.5);
                                            ui.spacer();
                                            if recording {
                                                ui.text("Esc 取消").text_color(p.muted).text_size(11.0).truncate();
                                            } else {
                                                ui.text(cur_label).text_color(p.muted).text_size(11.5).mono().truncate();
                                            }
                                        });
                                    if rec.hovered() { ui.set_cursor(CursorIcon::Pointer); }
                                    if rec.clicked() { recording = !recording; }
                                }
                                1 => {
                                    ui.text("每次返回的最大条目数").text_color(p.muted).text_size(12.0);
                                    ui.row().gap(8.0).children(|ui| {
                                        for n in [100usize, 200, 500] {
                                            let active = cur_limit == n;
                                            let (_, opt) = ui
                                                .row()
                                                .h(30.0)
                                                .px(14.0)
                                                .items_center()
                                                .rounded(7.0)
                                                .bg(if active { p.accent_soft } else { p.panel })
                                                .border(1.0, if active { p.row_sel_border } else { p.border })
                                                .hover(|s| s.bg(if active { p.accent_soft } else { p.row_hover }))
                                                .children_with_response(|ui| {
                                                    ui.text(format!("{n} 条"))
                                                        .text_color(if active { p.accent } else { p.muted })
                                                        .text_size(12.5)
                                                        .font_medium();
                                                });
                                            if opt.hovered() { ui.set_cursor(CursorIcon::Pointer); }
                                            if opt.clicked() { new_limit = Some(n); }
                                        }
                                    });
                                    ui.text("输入框提示文案").text_color(p.muted).text_size(12.0);
                                    ui.text_input(&mut placeholder_text)
                                        .placeholder(DEFAULT_PLACEHOLDER)
                                        .w_fill()
                                        .h(30.0)
                                        .small();
                                }
                                2 => {
                                    ui.text("状态条显示项").text_color(p.muted).text_size(12.0);
                                    let idx_txt = format!("{} 条", fmt_int(self.stats.entries));
                                    let disk_txt = format!("{:.1} MB", self.stats.disk_mb);
                                    let mem_txt = format!("{:.1} MB", self.stats.mem_mb);
                                    for (label, val, actual) in [
                                        ("索引数", &mut show_index, idx_txt),
                                        ("磁盘占用", &mut show_disk, disk_txt),
                                        ("内存占用", &mut show_mem, mem_txt),
                                    ] {
                                        let on = *val;
                                        let (_, row) = ui
                                            .row()
                                            .w_fill()
                                            .h(30.0)
                                            .px(4.0)
                                            .gap(8.0)
                                            .items_center()
                                            .rounded(6.0)
                                            .hover(|s| s.bg(p.row_hover))
                                            .children_with_response(|ui| {
                                                ui.row()
                                                    .w(16.0)
                                                    .h(16.0)
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(4.0)
                                                    .bg(if on { p.accent } else { p.panel })
                                                    .border(1.0, if on { p.accent } else { p.border })
                                                    .children(|ui| {
                                                        if on {
                                                            ui.text("✓").text_color(Color::hex(0x0b1118)).text_size(10.5).font_bold();
                                                        }
                                                    });
                                                ui.text(label).text_color(p.text).text_size(12.5);
                                                ui.spacer();
                                                ui.text(actual)
                                                    .text_color(p.faint)
                                                    .text_size(11.5)
                                                    .mono()
                                                    .truncate();
                                            });
                                        if row.hovered() { ui.set_cursor(CursorIcon::Pointer); }
                                        if row.clicked() { *val = !on; }
                                    }
                                }
                                3 => {
                                    ui.text("额外入口").text_color(p.muted).text_size(12.0);
                                    let on = show_dock;
                                    let (_, row) = ui
                                        .row()
                                        .w_fill()
                                        .h(30.0)
                                        .px(4.0)
                                        .gap(8.0)
                                        .items_center()
                                        .rounded(6.0)
                                        .hover(|s| s.bg(p.row_hover))
                                        .children_with_response(|ui| {
                                            ui.row()
                                                .w(16.0)
                                                .h(16.0)
                                                .items_center()
                                                .justify_center()
                                                .rounded(4.0)
                                                .bg(if on { p.accent } else { p.panel })
                                                .border(1.0, if on { p.accent } else { p.border })
                                                .children(|ui| {
                                                    if on {
                                                        ui.text("✓").text_color(Color::hex(0x0b1118)).text_size(10.5).font_bold();
                                                    }
                                                });
                                            ui.text("在 Dock 显示图标").text_color(p.text).text_size(12.5);
                                        });
                                    if row.hovered() { ui.set_cursor(CursorIcon::Pointer); }
                                    if row.clicked() { show_dock = !on; }
                                }
                                4 => {
                                    ui.column().w_fill().items_center().gap(8.0).pt(18.0).children(|ui| {
                                        if let Some(ic) = self.about_icon.as_ref() {
                                            ui.image(ic).w(84.0).h(84.0);
                                        }
                                        ui.text("Flash Search").text_color(p.text).text_size(18.0).font_bold();
                                        ui.text("闪电搜索 · 极速全盘文件搜索").text_color(p.muted).text_size(12.0);
                                        ui.text(format!("版本 {}  ·  MIT License  ·  Rust + CPUI", env!("CARGO_PKG_VERSION")))
                                            .text_color(p.faint)
                                            .text_size(11.5);
                                        let (_, link) = ui
                                            .row()
                                            .mt(6.0)
                                            .px(10.0)
                                            .h(30.0)
                                            .items_center()
                                            .rounded(7.0)
                                            .bg(p.kbd)
                                            .hover(|s| s.bg(p.row_hover))
                                            .children_with_response(|ui| {
                                                ui.icon(IconName::GitBranch)
                                                    .size(14.0)
                                                    .text_color(p.muted);
                                                ui.text("github.com/ifzm/flash-search")
                                                    .text_color(p.accent)
                                                    .text_size(12.0)
                                                    .mono();
                                            });
                                        if link.hovered() { ui.set_cursor(CursorIcon::Pointer); }
                                        if link.clicked() {
                                            let _ = std::process::Command::new("open")
                                                .arg("https://github.com/ifzm/flash-search")
                                                .spawn();
                                        }
                                    });
                                }
                                _ => {}
                            }
                            if !msg.is_empty() {
                                ui.text(msg).text_color(p.accent).text_size(11.0).truncate();
                            }
                            ui.spacer();
                            ui.row().w_fill().justify_end().gap(8.0).children(|ui| {
                                let (_, cancel_btn) = ui
                                    .row()
                                    .h(28.0)
                                    .px(14.0)
                                    .items_center()
                                    .rounded(7.0)
                                    .bg(p.kbd)
                                    .border(1.0, p.border)
                                    .hover(|s| s.bg(p.row_hover))
                                    .children_with_response(|ui| {
                                        ui.text("取消").text_color(p.muted).text_size(12.0).font_medium();
                                    });
                                if cancel_btn.hovered() { ui.set_cursor(CursorIcon::Pointer); }
                                if cancel_btn.clicked() { cancel = true; }
                                let (_, done) = ui
                                    .row()
                                    .h(28.0)
                                    .px(14.0)
                                    .items_center()
                                    .rounded(7.0)
                                    .bg(p.accent)
                                    .hover(|s| s.opacity(0.92))
                                    .children_with_response(|ui| {
                                        ui.text("完成").text_color(Color::hex(0x0b1118)).text_size(12.0).font_semibold();
                                    });
                                if done.hovered() { ui.set_cursor(CursorIcon::Pointer); }
                                if done.clicked() { close = true; }
                            });
                        });
                });
        });
        if recording && new_key.is_none() {
            let mut captured: Option<String> = None;
            let mut abort = false;
            for sc in &pressed {
                let mods = sc.mods;
                if matches!(sc.key, KeyCode::Named(Key::Escape)) && !mods.cmd && !mods.ctrl && !mods.alt && !mods.shift {
                    abort = true;
                    break;
                }
                let is_f = matches!(sc.key, KeyCode::Named(k) if key_name(k).map(|n| n.len() > 1 && n.starts_with('f')).unwrap_or(false));
                if mods.cmd || mods.ctrl || mods.alt || is_f {
                    if let Some(txt) = encode_shortcut(sc) {
                        captured = Some(txt);
                    }
                }
            }
            if abort {
                recording = false;
            } else if let Some(txt) = captured {
                new_key = Some(txt);
                recording = false;
            }
        }
        self.recording_shortcut = recording;
        if section != self.settings_section { self.settings_section = section; }
        if cancel {
            if let Some(orig) = self.settings_orig.take() {
                if orig.shortcut_key != self.shortcut_key {
                    if let Some(sc) = Shortcut::parse(&self.shortcut_key) {
                        self.shortcuts.unregister(sc);
                    }
                    self.shortcut_key = orig.shortcut_key.clone();
                    self.shortcut_label = shortcut_label(&self.shortcut_key);
                    if let Some(sc) = Shortcut::parse(&self.shortcut_key) {
                        let _ = self.shortcuts.register(sc, "呼出 Flash Search");
                    }
                }
                self.limit = orig.limit;
                self.placeholder = orig.placeholder;
                self.show_index = orig.show_index;
                self.show_disk = orig.show_disk;
                self.show_mem = orig.show_mem;
                if self.show_dock != orig.show_dock {
                    self.show_dock = orig.show_dock;
                    self.dock_applied = None;
                }
                self.settings_msg.clear();
                self.save_config();
            }
            self.recording_shortcut = false;
            ui.close_window();
            return;
        }
        if let Some(k) = new_key { self.change_shortcut(&k); }
        if let Some(n) = new_limit { self.limit = n; self.settings_msg = format!("结果上限已设为 {n} 条"); self.save_config(); }
        if placeholder_text != self.placeholder {
            self.placeholder = placeholder_text;
            self.save_config();
        }
        if show_index != self.show_index || show_disk != self.show_disk || show_mem != self.show_mem {
            self.show_index = show_index;
            self.show_disk = show_disk;
            self.show_mem = show_mem;
            self.save_config();
        }
        if show_dock != self.show_dock {
            self.show_dock = show_dock;
            self.save_config();
        }
        if close {
            self.recording_shortcut = false;
            self.settings_orig = None;
            ui.close_window();
        }
    }

    fn do_open(&mut self, idx: usize, reveal: bool) {
        if let Some(h) = self.results.get(idx) {
            open_path(&h.path, reveal);
            self.hide_after_open = true;
        }
    }

    fn clear_state(&mut self) {
        self.query.clear();
        self.searched.clear();
        self.terms.clear();
        self.results.clear();
        self.total = 0;
        self.selected = 0;
        self.last_ms = None;
        self.scroll_to = None;
    }

    fn run_menu_action(&mut self) {
        if let Some((idx, act)) = self.menu_action.take() {
            let Some(h) = self.results.get(idx).cloned() else { return };
            match act {
                1 => self.do_open(idx, false),
                2 => self.do_open(idx, true),
                3 => copy_text(&h.path),
                _ => {}
            }
        }
    }

    fn toggle_visibility(&mut self, app: &mut AppControl<'_>) {
        if app.is_window_visible(Window::MAIN) {
            app.hide_window(Window::MAIN);
        } else {
            app.show_window(Window::MAIN);
            app.focus_window(Window::MAIN);
            self.focus_input = true;
        }
    }
}

fn restart_app() {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(_) => return,
    };
    // If we live in a .app bundle (Contents/MacOS/flashsearch-ui), reopen the bundle so
    // LaunchServices restores the LSUIElement app identity.
    let bundle = exe
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .filter(|p| p.extension().map(|e| e == "app").unwrap_or(false))
        .map(|p| p.to_path_buf());
    let script = match bundle {
        Some(b) => format!("sleep 0.7; /usr/bin/open \"{}\"", b.display()),
        None => format!("sleep 0.7; \"{}\" &", exe.display()),
    };
    let _ = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn tray_icon() -> cpui::Bitmap {
    // 128x128 supersampled template (black + alpha only): the menu bar scales
    // it down to 16-18pt with area averaging, keeping the vector edges crisp.
    cpui::Bitmap::from_png(include_bytes!("tray-128.png"))
        .unwrap_or_else(|_| cpui::Bitmap::from_rgba(1, 1, vec![0, 0, 0, 0]).expect("bitmap"))
}

impl App for FlashUi {
    fn update(&mut self, app: &mut AppControl<'_>) {
        self.shortcuts.wake_with(app.waker());
        if self.dock_applied != Some(self.show_dock) {
            self.dock_applied = Some(self.show_dock);
            dock::set_dock_visible(self.show_dock);
        }
        if app.reopened() {
            app.show_window(Window::MAIN);
            app.focus_window(Window::MAIN);
            self.focus_input = true;
        }
        if let Some(inst) = self.instance.as_ref() {
            inst.wake_with(app.waker());
            for act in inst.activations() {
                app.show_window(Window::MAIN);
                app.focus_window_with_token(Window::MAIN, act.activation_token());
                self.focus_input = true;
            }
        }
        if !self.tray_tried {
            self.tray_tried = true;
            match Tray::new("com.flashsearch.app", &tray_icon()) {
                Ok(tray) => {
                    tray.wake_with(app.waker());
                    tray.set_tooltip("Flash Search");
                    tray.set_menu(
                        &TrayMenu::new()
                            .item(TrayItem::new("open", "打开搜索"))
                            .item(TrayItem::new("settings", "设置…"))
                            .item(TrayItem::new("rebuild", "重建索引"))
                            .separator()
                            .item(TrayItem::new("restart", "重启应用"))
                            .item(TrayItem::new("quit", "退出应用")),
                    );
                    self.tray = Some(tray);
                }
                Err(e) => eprintln!("[flashsearch-ui] tray unavailable: {e}"),
            }
        }
        let evs: Vec<ScEvent> = self.shortcuts.events().collect();
        for ev in evs {
            if let ScEvent::Pressed(_) = ev {
                self.toggle_visibility(app);
            }
        }
        let mut tray_events = Vec::new();
        if let Some(t) = self.tray.as_ref() {
            tray_events.extend(t.events());
        }
        for ev in tray_events {
            match ev {
                TrayEvent::Clicked => {
                    app.show_window(Window::MAIN);
                    app.focus_window(Window::MAIN);
                    self.focus_input = true;
                }
                TrayEvent::Menu(id) if id == "open" => {
                    app.show_window(Window::MAIN);
                    app.focus_window(Window::MAIN);
                    self.focus_input = true;
                }
                TrayEvent::Menu(id) if id == "settings" => {
                    let sw = Window::named("settings");
                    if app.windows().contains(&sw) {
                        app.show_window(sw);
                        app.focus_window(sw);
                    } else {
                        app.open_window(sw, settings_options());
                    }
                }
                TrayEvent::Menu(id) if id == "rebuild" => {
                    if let Some(ep) = read_endpoint() {
                        let _ = http_get(&ep, "/rebuild");
                    }
                }
                TrayEvent::Menu(id) if id == "restart" => {
                    restart_app();
                    self.instance = None;
                    app.quit();
                }
                TrayEvent::Menu(id) if id == "quit" => {
                    self.instance = None;
                    app.quit();
                }
                _ => {}
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.window() == Window::named("settings") {
            self.settings_ui(ui);
            return;
        }
        if self.auto_settings {
            self.auto_settings = false;
            ui.open_window(Window::named("settings"), settings_options());
        }
        if let (Some(req_rx), Some(resp_tx)) = (self.req_rx.take(), self.resp_tx.take()) {
            let w = ui.waker();
            let _ = std::thread::Builder::new().name("fs-search".into()).spawn(move || {
                while let Ok(mut latest) = req_rx.recv() {
                    while let Ok(n) = req_rx.try_recv() {
                        latest = n;
                    }
                    let res = (|| -> Result<(Vec<Hit>, u64, f64), String> {
                        let ep = read_endpoint().ok_or_else(|| "无法读取 endpoint.json".to_string())?;
                        let path = format!("/search?limit={}&q={}", latest.limit, pct_encode(&latest.query));
                        let body = http_get(&ep, &path)?;
                        parse_hits(&body).ok_or_else(|| "bad search response".to_string())
                    })();
                    let _ = resp_tx.send(SearchResp { seq: latest.seq, res });
                    w.wake();
                }
            });
        }
        self.poll_search();
        // The focused text input would otherwise consume Up/Down/Enter; take
        // them first for list navigation and item activation.
        let mut pending_enter = false;
        let mut pending_reveal = false;
        if !self.results.is_empty() {
            if let Some(sc) = Shortcut::parse("cmd-enter") {
                if ui.shortcut_pressed(sc) {
                    pending_enter = true;
                    pending_reveal = true;
                }
            }
            if ui.take_key(Key::Down) && self.selected + 1 < self.results.len() {
                self.selected += 1;
                self.scroll_to = Some(self.selected);
            }
            if ui.take_key(Key::Up) && self.selected > 0 {
                self.selected -= 1;
                self.scroll_to = Some(self.selected);
            }
            if ui.take_key(Key::Enter) {
                pending_enter = true;
            }
        }
        let p = Palette::for_ui(ui);
        if !self.positioned {
            self.positioned = true;
            if let Some(m) = ui.window_monitor() {
                let wa = m.work_area;
                let x = wa.x + (wa.w - (WIN_W + 2.0 * SHADOW_M)) / 2.0;
                let y = wa.y + (wa.h * 0.14).max(56.0) - SHADOW_M;
                ui.set_window_position(x, y);
            }
        }
        if !self.woke {
            self.woke = true;
            self.shortcuts.wake_with(ui.waker());
            // Nudge the event loop once so App::update runs and sets up the tray.
            ui.waker().wake();
        }
        if self.dock_applied != Some(self.show_dock) {
            self.dock_applied = Some(self.show_dock);
            dock::set_dock_visible(self.show_dock);
        }
        let focused = ui.window_focused();
        if focused {
            self.blur_since = None;
            self.had_focus = true;
        } else if self.had_focus {
            match self.blur_since {
                None => {
                    self.blur_since = Some(Instant::now());
                    let w = ui.waker();
                    let _ = std::thread::Builder::new().name("fs-blur-wake".into()).spawn(move || {
                        std::thread::sleep(Duration::from_millis(180));
                        w.wake();
                    });
                }
                Some(t) if t.elapsed() >= Duration::from_millis(180) => {
                    self.blur_since = None;
                    self.clear_state();
                    self.hide_after_open = false;
                    ui.hide_window();
                    self.had_focus = false;
                }
                _ => {}
            }
        }
        if self.last_poll.elapsed() >= Duration::from_millis(1000) {
            self.poll_stats();
        }
        // Empty query -> compact window; non-empty -> results area expands.
        let expanded = !self.query.trim().is_empty();
        let want_h = if !expanded {
            H_COMPACT
        } else if self.results.is_empty() {
            H_EMPTY
        } else {
            H_EXPANDED
        };
        if (want_h - self.win_h).abs() > 0.5 {
            ui.set_window_size(WIN_W + 2.0 * SHADOW_M, want_h + 2.0 * SHADOW_M);
            self.win_h = want_h;
        }

        let shadow_col = Color::hex(0x000000).alpha(if p.app_dark { 0.55 } else { 0.22 });
        ui.column().w_fill().h_fill().p(SHADOW_M).children(|ui| {
        ui.column()
            .w_fill()
            .h_fill()
            .bg(p.panel)
            .rounded(16.0)
            .border(1.0, p.border)
            .shadow(24.0, 8.0, shadow_col)
            .children(|ui| {
                // ---------- search row ----------
                ui.row()
                    .w_fill()
                    .h(60.0)
                    .px(14.0)
                    .gap(10.0)
                    .items_center()
                    .children(|ui| {
                        if let Some(logo) = self.logo.as_ref() {
                            ui.image(logo).w(30.0).h(30.0);
                        } else {
                            let _ = ui.icon(IconName::Search).text_color(p.accent).size(24.0);
                        }
                        let input = ui
                            .text_input(&mut self.query)
                            .placeholder(self.placeholder.clone())
                            .w_fill()
                            .h(44.0)
                            .unframed()
                            .autofocus()
                            .response();
                        if input.changed() {
                            self.start_search();
                        }
                        if input.submitted() && !self.results.is_empty() {
                            self.do_open(self.selected, false);
                        }
                        if input.secondary_clicked() {
                            // keep default text menu
                        }
                        // key badge on the right
                        ui.row()
                            .h(28.0)
                            .px(8.0)
                            .items_center()
                            .rounded(7.0)
                            .bg(p.kbd)
                            .children(|ui| {
                                ui.text(if self.shortcut_label.is_empty() {
                                    "⌃⌥ Space".to_string()
                                } else {
                                    self.shortcut_label.clone()
                                })
                                .text_size(10.0)
                                .text_color(p.muted)
                                .mono();
                            });
                        let (_, gear) = ui
                            .row()
                            .w(28.0)
                            .h(28.0)
                            .items_center()
                            .justify_center()
                            .rounded(7.0)
                            .bg(p.kbd)
                            .hover(|s| s.bg(p.row_hover))
                            .children_with_response(|ui| {
                                ui.icon(IconName::Settings)
                                    .size(15.0)
                                    .text_color(p.muted);
                            });
                        if gear.clicked() {
                            ui.set_cursor(CursorIcon::Pointer);
                            ui.open_window(Window::named("settings"), settings_options());
                        }
                    });

                // ---------- results ----------
                if expanded {
                    ui.column().w_fill().h(0.5).bg(p.border);
                    if self.results.is_empty() {
                        ui.column()
                            .w_fill()
                            .h(EMPTY_H)
                            .items_center()
                            .justify_center()
                            .gap(6.0)
                            .children(|ui| {
                                ui.text("没有找到匹配项").text_color(p.text).text_size(15.0);
                                ui.text("换个关键词，或去掉筛选条件试试")
                                    .text_color(p.muted)
                                    .text_size(12.0);
                            });
                    } else {
                        let selected = self.selected.min(self.results.len() - 1);
                        let results = &self.results;
                        let terms: &[String] = &self.terms;
                        let mut clicked: Option<usize> = None;
                        let mut hovered: Option<usize> = None;
                        let mut menu_action: Option<(usize, u8)> = None;
                        let mut list_resp_opt = None;
                        ui.column().w_fill().h(LIST_H + 2.0 * LIST_PAD).pt(LIST_PAD).pb(LIST_PAD).children(|ui| {
                        let list_resp = ui
                            .list(results.len())
                            .row_height(ROW_H)
                            .h(LIST_H)
                            .fill()
                            .scroll_smooth()
                            .show(|ui, i| {
                                let it = &results[i];
                                let is_sel = i == selected;
                                let bg = if is_sel { p.row_sel } else { p.panel };
                                let (_, row) = ui
                                    .row()
                                    .w_fill()
                                    .mx(LIST_PAD)
                                    .h(ROW_H)
                                    .px(10.0)
                                    .gap(10.0)
                                    .items_center()
                                    .rounded(10.0)
                                    .bg(bg)
                                    .border(1.0, if is_sel { p.row_sel_border } else { p.panel })
                                    .hover(|s| s.bg(if is_sel { p.row_sel } else { p.row_hover }))
                                    .children_with_response(|ui| {
                                        let (icon, fg) = match it.kind.as_str() {
                                            "dir" => (IconName::Folder, p.dir_fg),
                                            "link" => (IconName::Link, p.link_fg),
                                            _ => (file_icon(&it.name), p.file_fg),
                                        };
                                        ui.row()
                                            .w(32.0)
                                            .h(32.0)
                                            .items_center()
                                            .justify_center()
                                            .rounded(8.0)
                                            .bg(p.kbd)
                                            .children(|ui| {
                                                ui.icon(icon).text_color(fg);
                                            });
                                        ui.column()
                                            .w_fill()
                                            .gap(1.0)
                                            .children(|ui| {
                                                let ranges = match_ranges(&it.name, terms);
                                                if ranges.is_empty() {
                                                    ui.text(&it.name)
                                                        .text_color(p.text)
                                                        .text_size(14.0)
                                                        .font_semibold()
                                                        .truncate();
                                                } else {
                                                    let name = it.name.as_str();
                                                    ui.rich_text::<()>(|t| {
                                                        let mut pos = 0usize;
                                                        for (a, b) in ranges {
                                                            if a > pos {
                                                                t.text(&name[pos..a]).font_bold().text_color(p.text);
                                                            }
                                                            t.text(&name[a..b]).font_bold().text_color(p.accent).bg(p.accent_soft);
                                                            pos = b;
                                                        }
                                                        if pos < name.len() {
                                                            t.text(&name[pos..]).font_bold().text_color(p.text);
                                                        }
                                                    });
                                                }
                                                let dir = it
                                                    .path
                                                    .rsplit_once('/')
                                                    .map(|(d, _)| d)
                                                    .unwrap_or("");
                                                ui.text(dir)
                                                    .text_color(p.muted)
                                                    .text_size(11.0)
                                                    .truncate();
                                            });
                                        ui.column()
                                            .items_center()
                                            .gap(1.0)
                                            .children(|ui| {
                                                let mut meta = if it.kind == "file" {
                                                    fmt_size(it.size)
                                                } else if it.kind == "dir" {
                                                    "文件夹".to_string()
                                                } else {
                                                    "替身".to_string()
                                                };
                                                if is_cloud_path(&it.path) {
                                                    meta = format!("☁ {meta}");
                                                }
                                                ui.text(meta)
                                                    .text_color(p.muted)
                                                    .text_size(11.0)
                                                    .mono()
                                                    .truncate();
                                            });
                                    });
                                if row.hovered() {
                                    hovered = Some(i);
                                    ui.set_cursor(CursorIcon::Pointer);
                                }
                                if row.clicked() {
                                    clicked = Some(i);
                                }
                                if let Some(act) = ui.context_menu(&row).children(|ui| {
                                    let mut a = 0u8;
                                    if ui.menu_item("打开").icon(IconName::ExternalLink).clicked() {
                                        a = 1;
                                    }
                                    if ui.menu_item("在 Finder 中显示").icon(IconName::FolderOpen).clicked() {
                                        a = 2;
                                    }
                                    if ui.menu_item("复制路径").icon(IconName::Copy).clicked() {
                                        a = 3;
                                    }
                                    if a != 0 {
                                        Some(a)
                                    } else {
                                        None
                                    }
                                }) {
                                    if let Some(a) = act {
                                        menu_action = Some((i, a));
                                    }
                                }
                            });
                        list_resp_opt = Some(list_resp);
                        });
                        let list_resp = list_resp_opt.unwrap();
                        if let Some(sel) = self.scroll_to.take() {
                            ui.scroll_to_row(&list_resp, sel);
                        }
                        if let Some(h) = hovered {
                            if h != self.selected {
                                self.selected = h;
                            }
                        }
                        if let Some(c) = clicked {
                            self.selected = c;
                            self.do_open(c, false);
                        }
                        if let Some((i, a)) = menu_action {
                            self.selected = i;
                            self.menu_action = Some((i, a));
                        }
                    }
                }

                // ---------- status bar ----------
                ui.column().w_fill().h(0.5).bg(p.border);
                let st = &self.stats;
                ui.row()
                    .w_fill()
                    .h(34.0)
                    .px(12.0)
                    .gap(10.0)
                    .items_center()
                    .children(|ui| {
                        let dot = if !st.daemon_ok {
                            Color::hex(0xff453a)
                        } else if st.rebuilding {
                            Color::hex(0xffb020)
                        } else {
                            Color::hex(0x34c759)
                        };
                        ui.text("●").text_color(dot).text_size(10.0);
                        if !st.daemon_ok {
                            if self.spawn_found {
                                ui.text("索引服务未连接 · 正在自动启动…")
                                    .text_color(p.muted)
                                    .text_size(11.0)
                                    .truncate();
                            } else {
                                ui.text("索引服务未连接 · 请手动运行 flashsearch serve --quiet")
                                    .text_color(p.danger)
                                    .text_size(11.0)
                                    .truncate();
                            }
                        } else {
                            if expanded && self.total > 0 {
                                ui.row()
                                    .px(6.0)
                                    .py(1.0)
                                    .rounded(5.0)
                                    .bg(p.accent_soft)
                                    .children(|ui| {
                                        ui.text(format_args!("匹配 {} 条", fmt_int(self.total)))
                                            .text_color(p.accent)
                                            .text_size(11.0)
                                            .font_semibold()
                                            .truncate();
                                    });
                            }
                            let stat = |ui: &mut Ui<'_>, k: &str, v: String| {
                                ui.row().gap(4.0).items_center().children(|ui| {
                                    ui.text(k).text_color(p.faint).text_size(11.0);
                                    ui.text(v).text_color(p.text).text_size(11.0).mono();
                                });
                            };
                            if self.show_index {
                                stat(ui, "索引", format!("{} 条", fmt_int(st.entries)));
                            }
                            if self.show_disk {
                                stat(ui, "磁盘", format!("{:.1} MB", st.disk_mb));
                            }
                            if self.show_mem {
                                stat(ui, "内存", format!("{:.1} MB", st.mem_mb));
                            }
                            if let Some(ms) = self.last_ms {
                                ui.row().gap(4.0).items_center().children(|ui| {
                                    ui.text("耗时").text_color(p.faint).text_size(11.0);
                                    ui.text(format_args!("{:.2} ms", ms))
                                        .text_color(p.accent)
                                        .text_size(11.0)
                                        .mono();
                                    if self.lat.len() >= 2 {
                                        let chars: Vec<char> = "▁▂▃▄▅▆▇█".chars().collect();
                                        let tail: Vec<f64> = self.lat.iter().rev().take(12).rev().copied().collect();
                                        let mx = tail.iter().cloned().fold(0.25_f64, f64::max);
                                        let sp: String = tail.iter().map(|v| chars[(((v / mx) * 7.0).round() as usize).min(7)]).collect();
                                        ui.text(sp).text_color(p.accent).text_size(10.0);
                                    }
                                });
                            }
                            if st.rebuilding {
                                ui.text("后台重建中…")
                                    .text_color(p.accent)
                                    .text_size(11.0);
                            }
                        }
                        ui.spacer();
                        ui.row().gap(4.0).items_center().children(|ui| {
                            ui.kbd("↑");
                            ui.kbd("↓");
                            ui.text("选择").text_color(p.faint).text_size(10.5);
                            ui.kbd("↵");
                            ui.text("打开").text_color(p.faint).text_size(10.5);
                            ui.kbd("esc");
                            ui.text("收起").text_color(p.faint).text_size(10.5);
                        });
                    });
            });
        });

        if self.focus_input {
            self.focus_input = false;
        }
        // ---------- keyboard ----------
        if ui.key_pressed(Key::Escape) {
            self.clear_state();
            self.hide_after_open = false;
            ui.hide_window();
            self.had_focus = false;
        }
        if self.hide_after_open {
            self.hide_after_open = false;
            self.clear_state();
            ui.hide_window();
            self.had_focus = false;
        }
        if pending_enter && !self.results.is_empty() {
            self.do_open(self.selected, pending_reveal);
        }
        self.run_menu_action();
    }
}

fn key_name(k: Key) -> Option<&'static str> {
    Some(match k {
        Key::Space => "space", Key::Escape => "escape", Key::Enter => "enter", Key::Tab => "tab",
        Key::Backspace => "backspace", Key::Delete => "delete", Key::Insert => "insert",
        Key::Left => "left", Key::Right => "right", Key::Up => "up", Key::Down => "down",
        Key::Home => "home", Key::End => "end", Key::PageUp => "pageup", Key::PageDown => "pagedown",
        Key::F1 => "f1", Key::F2 => "f2", Key::F3 => "f3", Key::F4 => "f4", Key::F5 => "f5", Key::F6 => "f6",
        Key::F7 => "f7", Key::F8 => "f8", Key::F9 => "f9", Key::F10 => "f10", Key::F11 => "f11", Key::F12 => "f12",
        _ => return None,
    })
}

fn encode_shortcut(sc: &Shortcut) -> Option<String> {
    let key = match sc.key {
        KeyCode::Char(c) => {
            let c = c.to_ascii_lowercase();
            if c == '-' || !(c.is_ascii_alphanumeric() || "-=[]\\;',./`".contains(c)) {
                return None;
            }
            c.to_string()
        }
        KeyCode::Named(k) => key_name(k)?.to_string(),
    };
    let mut parts: Vec<String> = Vec::new();
    if sc.mods.cmd { parts.push("cmd".into()); }
    if sc.mods.ctrl { parts.push("ctrl".into()); }
    if sc.mods.alt { parts.push("alt".into()); }
    if sc.mods.shift { parts.push("shift".into()); }
    if parts.is_empty() && !key.starts_with('f') {
        return None;
    }
    parts.push(key);
    Some(parts.join("-"))
}

fn shortcut_label(text: &str) -> String {
    match text {
        "ctrl-alt-space" => "⌃⌥ Space".into(),
        "alt-shift-space" => "⌥⇧ Space".into(),
        "cmd-shift-space" => "⌘⇧ Space".into(),
        "alt-space" => "⌥ Space".into(),
        other => Shortcut::parse(other).map(|s| s.to_string()).unwrap_or_else(|| other.into()),
    }
}

fn main() -> Result<(), cpui::Error> {
    let instance = match SingleInstance::acquire("com.flashsearch.app") {
        Ok(Acquired::Held(i)) => Some(i),
        Ok(Acquired::Forwarded) => return Ok(()),
        Err(e) => {
            eprintln!("[flashsearch-ui] single instance unavailable: {e}");
            None
        }
    };
    let shortcuts = GlobalShortcuts::new("com.flashsearch.app")
        .expect("global shortcuts (must be created on the main thread)");
    // Configurable via <data dir>/ui-config.json: {"shortcut": "...", "limit": 200}
    let cfg_path = data_dir().join("ui-config.json");
    let cfg = std::fs::read_to_string(&cfg_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let preferred = cfg.as_ref().and_then(|v| v.get("shortcut").and_then(|x| x.as_str()).map(|s| s.to_string()));
    let limit = cfg
        .as_ref()
        .and_then(|v| v.get("limit").and_then(|x| x.as_u64()))
        .map(|n| (n as usize).clamp(50, 1000))
        .unwrap_or(DEFAULT_LIMIT);
    let show_index = cfg.as_ref().and_then(|v| v.get("show_index").and_then(|x| x.as_bool())).unwrap_or(true);
    let show_disk = cfg.as_ref().and_then(|v| v.get("show_disk").and_then(|x| x.as_bool())).unwrap_or(true);
    let show_mem = cfg.as_ref().and_then(|v| v.get("show_mem").and_then(|x| x.as_bool())).unwrap_or(true);
    let show_dock = cfg.as_ref().and_then(|v| v.get("show_dock").and_then(|x| x.as_bool())).unwrap_or(true);
    let placeholder = cfg
        .as_ref()
        .and_then(|v| v.get("placeholder").and_then(|x| x.as_str()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| DEFAULT_PLACEHOLDER.to_string());
    let mut candidates: Vec<String> = Vec::new();
    if let Some(p) = preferred {
        candidates.push(p);
    }
    for c in ["ctrl-alt-space", "alt-shift-space", "cmd-shift-space"] {
        if !candidates.iter().any(|x| x == c) {
            candidates.push(c.into());
        }
    }
    let mut registered: Option<String> = None;
    for cand in &candidates {
        if let Some(sc) = Shortcut::parse(cand) {
            match shortcuts.register(sc, "呼出 Flash Search") {
                Ok(()) => {
                    registered = Some(cand.clone());
                    break;
                }
                Err(e) => eprintln!("[flashsearch-ui] shortcut {cand} unavailable: {e}"),
            }
        }
    }
    let label = registered.as_deref().map(shortcut_label).unwrap_or_default();
    let mut dark_theme = cpui::Theme::dark();
    dark_theme.muted_foreground = Color::hex(0x636b78);
    dark_theme.font_size = 16.0;
    dark_theme.font_size_sm = 12.5;
    dark_theme.control_height_sm = 30.0;
    let mut light_theme = cpui::Theme::light();
    light_theme.muted_foreground = Color::hex(0x9aa1ad);
    light_theme.font_size = 16.0;
    light_theme.font_size_sm = 12.5;
    light_theme.control_height_sm = 30.0;
    let options = Options::new("Flash Search")
        .themes(light_theme, dark_theme)
        .app_id("com.flashsearch.app")
        .size(WIN_W + 2.0 * SHADOW_M, H_COMPACT + 2.0 * SHADOW_M)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .skip_taskbar(true)
        .focused(true)
        .visible(true);
    let mut app = FlashUi::new(shortcuts);
    app.shortcut_key = registered.unwrap_or_else(|| "ctrl-alt-space".into());
    app.shortcut_label = if label.is_empty() { shortcut_label(&app.shortcut_key) } else { label };
    app.limit = limit;
    app.show_index = show_index;
    app.show_disk = show_disk;
    app.show_mem = show_mem;
    app.show_dock = show_dock;
    app.placeholder = placeholder;
    app.instance = instance;
    if let Ok(q) = std::env::var("FS_DEMO_QUERY") {
        if !q.is_empty() {
            app.query = q;
            app.start_search();
        }
    }
    app.auto_settings = std::env::var("FS_OPEN_SETTINGS").is_ok();
    if let Ok(sec) = std::env::var("FS_SETTINGS_SECTION") {
        if let Ok(n) = sec.parse::<usize>() {
            app.settings_section = n.min(4);
        }
    }
    cpui::run(options, app)
}
