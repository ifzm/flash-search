mod crawl;
mod index;
mod overlay;
mod query;
mod server;
mod sys;
mod watch;

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use crawl::CrawlOpts;
use index::{BuiltIndex, LiveIndex, KIND_DIR, KIND_FILE, KIND_LINK, KIND_OTHER};
use overlay::Overlay;
use query::Query;

fn home() -> Option<String> {
    std::env::var("HOME").ok()
}

/// Everything-style search scope: the boot volume (`/`), every mounted volume
/// under `/Volumes`, and File Provider domains (OneDrive, Google Drive, ...).
pub fn default_roots() -> Vec<String> {
    let mut roots = vec!["/".to_string()];
    if let Ok(rd) = std::fs::read_dir("/Volumes") {
        let mut extra: Vec<String> = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || !e.path().is_dir() {
                continue;
            }
            let p = format!("/Volumes/{}", name);
            // The boot volume shows up as a symlink to `/`; indexing it again
            // would duplicate the whole disk.
            let is_link = std::fs::symlink_metadata(&p)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(true);
            if !is_link {
                extra.push(p);
            }
        }
        extra.sort();
        roots.extend(extra);
    }
    if let Some(h) = home() {
        let cs = format!("{}/Library/CloudStorage", h);
        if let Ok(rd) = std::fs::read_dir(&cs) {
            let mut extra: Vec<String> = rd
                .flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.') && e.path().is_dir())
                .map(|e| e.path().to_string_lossy().into_owned())
                .collect();
            extra.sort();
            roots.extend(extra);
        }
    }
    roots
}

pub fn default_roots_for(extra: &[String]) -> Vec<String> {
    let mut r = default_roots();
    for e in extra {
        if !r.contains(e) {
            r.push(e.clone());
        }
    }
    r
}

/// Full Disk Access is what separates a fast, complete crawl from one that
/// stalls on TCC-protected containers. Probe paths that fail fast with EPERM
/// when access is missing.
pub fn has_fda() -> bool {
    let h = match home() {
        Some(h) => h,
        None => return false,
    };
    for rel in [
        "Library/Mail",
        "Library/Safari",
        "Library/Messages",
        "Library/Calendars",
    ] {
        let p = format!("{}/{}", h, rel);
        let mut c = p.into_bytes();
        c.push(0);
        let fd = unsafe {
            libc::open(
                c.as_ptr() as *const libc::c_char,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            unsafe { libc::close(fd) };
            return true;
        }
    }
    false
}

pub fn default_opts(roots: &[String]) -> CrawlOpts {
    let mut opts = CrawlOpts::default();
    if let Some(h) = home() {
        for p in [
            format!("{}/Library/Caches", h),
            format!("{}/.Trash", h),
            format!("{}/Library/CloudStorage", h),
            // Never index our own data dir: writing the journal there would
            // make the watcher see its own writes (feedback loop).
            server::data_dir().to_string_lossy().into_owned(),
        ] {
            opts.skip_prefixes.push(p.into_bytes());
        }
        if !has_fda() {
            // Without Full Disk Access these block for seconds per directory
            // (TCC waiting on a prompt nobody can answer) instead of failing.
            opts.skip_prefixes
                .push(format!("{}/Library/Containers", h).into_bytes());
            opts.skip_prefixes
                .push(format!("{}/Library/Group Containers", h).into_bytes());
        }
    }
    // Never crawl a configured root a second time from the `/` walk.
    for r in roots {
        if r != "/" {
            opts.skip_prefixes.push(r.clone().into_bytes());
        }
    }
    opts
}

pub fn default_opts_for(roots: &[String]) -> CrawlOpts {
    default_opts(roots)
}

fn rss_bytes() -> u64 {
    unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        ru.ru_maxrss as u64
    }
}

fn main() {
    crawl::raise_fd_limit();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("");
    match cmd {
        "serve" | "daemon" => cmd_serve(&args[1..]),
        "index" => cmd_index(&args[1..]),
        "search" => cmd_search(&args[1..]),
        "bench" => cmd_bench(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        "attrs" => cmd_attrs(&args[1..]),
        "roots" => {
            for r in default_roots() {
                println!("{}", r);
            }
        }
        "" | "-h" | "--help" | "help" => {
            println!(
                "me <command> [options]\n\
                 \n\
                 commands:\n\
                 \x20 serve [--port N] [--rebuild] [--root P]...   run the local API (builds index if missing)\n\
                 \x20 index [--root P]...                         build and persist the index, then exit\n\
                 \x20 search [--limit N] <query>                  one-shot search (dev)\n\
                 \x20 bench [root]                               crawl throughput only\n\
                 \x20 verify <dir>                               crawler vs std::fs on a tree\n\
                 \x20 attrs <dir>                                dump raw getattrlistbulk results\n\
                 \x20 roots                                      print the search scope"
            );
        }
        other => {
            eprintln!("unknown command: {}", other);
            std::process::exit(2);
        }
    }
}

fn parse_common(args: &[String]) -> (Vec<String>, Vec<String>) {
    // Returns (roots from --root, remaining positionals).
    let mut roots = Vec::new();
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--root" {
            i += 1;
            if let Some(r) = args.get(i) {
                roots.push(r.clone());
            }
        } else {
            rest.push(args[i].clone());
        }
        i += 1;
    }
    (roots, rest)
}

fn cmd_index(args: &[String]) {
    let (extra_roots, _) = parse_common(args);
    let roots = default_roots_for(&extra_roots);
    let opts = default_opts(&roots);
    // Remember where the event history stands *before* crawling, so the
    // watcher can resume from here without missing changes made during the
    // crawl.
    let since = unsafe { watch::FSEventsGetCurrentEventId() };
    let t0 = Instant::now();
    let built = BuiltIndex::build(&roots, &opts);
    let build = t0.elapsed();
    let meta = built.meta;
    let path = server::index_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let t1 = Instant::now();
    match built.save(&path) {
        Ok(()) => {
            println!(
                "indexed {} entries ({} dirs, {} files, {} links) / {} unique names",
                meta.total(),
                meta.dirs,
                meta.files,
                meta.links,
                built.arena_off.len() - 1
            );
            println!(
                "crawl {:.2}s  save {:.2}s  file {:.1} MB  rss {:.0} MB  unreadable {}  fda {}",
                build.as_secs_f64(),
                t1.elapsed().as_secs_f64(),
                std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) as f64 / 1e6,
                rss_bytes() as f64 / 1e6,
                meta.unreadable,
                has_fda()
            );
            println!("saved {}", path.display());
            if let Some(parent) = path.parent() {
                let _ = std::fs::write(parent.join("journal.bin"), b"");
                let _ = std::fs::write(parent.join("state.txt"), format!("{} 0\n", since));
            }
        }
        Err(e) => {
            eprintln!("save failed: {}", e);
            std::process::exit(1);
        }
    }
}

fn cmd_serve(args: &[String]) {
    let mut port = 0u16;
    let mut rebuild = false;
    let mut quiet = false;
    let mut extra_roots = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                i += 1;
                port = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(0);
            }
            "--rebuild" => rebuild = true,
            "--quiet" => quiet = true,
            "--root" => {
                i += 1;
                if let Some(r) = args.get(i) {
                    extra_roots.push(r.clone());
                }
            }
            _ => {}
        }
        i += 1;
    }
    if let Err(e) = server::run(port, rebuild, &extra_roots, quiet) {
        eprintln!("serve failed: {}", e);
        std::process::exit(1);
    }
}

fn cmd_bench(args: &[String]) {
    let roots = if args.is_empty() {
        default_roots()
    } else {
        args.to_vec()
    };
    let opts = default_opts(&roots);
    let t0 = Instant::now();
    let res = crawl::crawl(&roots, &opts);
    let dt = t0.elapsed();
    let st = &res.stats;
    println!("roots        {:?}", roots);
    println!(
        "entries      {} ({} dirs, {} files, {} links, {} other)",
        res.entries.len(),
        st.dirs,
        st.files,
        st.links,
        st.other
    );
    println!("unique names {}", res.names.len());
    println!("errors       {} unreadable dirs ({} path opens)", st.unreadable_dirs, st.path_opens);
    println!("threads      {}", st.threads);
    println!("full disk    {}", has_fda());
    println!("time         {:.2} s", dt.as_secs_f64());
    println!(
        "throughput   {:.0} entries/s",
        res.entries.len() as f64 / dt.as_secs_f64()
    );
    println!("peak rss     {:.1} MB", rss_bytes() as f64 / 1e6);
}

fn kind_of(m: &std::fs::Metadata) -> u8 {
    let ft = m.file_type();
    if ft.is_dir() {
        KIND_DIR
    } else if ft.is_file() {
        KIND_FILE
    } else if ft.is_symlink() {
        KIND_LINK
    } else {
        KIND_OTHER
    }
}

fn walk_std(dir: &Path, out: &mut Vec<(String, u8, u64, i64)>) {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for e in rd.flatten() {
        let p = e.path();
        let m = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let kind = kind_of(&m);
        let size = if kind == KIND_FILE { m.len() } else { 0 };
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        out.push((p.to_string_lossy().into_owned(), kind, size, mtime));
        if kind == KIND_DIR {
            walk_std(&p, out);
        }
    }
}

fn cmd_verify(args: &[String]) {
    let dir = match args.first() {
        Some(d) => d.trim_end_matches('/').to_string(),
        None => {
            eprintln!("usage: me verify <dir>");
            std::process::exit(2);
        }
    };
    let root = if dir.is_empty() { "/".to_string() } else { dir };
    let roots = vec![root.clone()];
    let opts = CrawlOpts {
        skip_prefixes: Vec::new(),
        skip_names: HashSet::new(),
        max_depth: 0,
    };
    let idx = BuiltIndex::build(&roots, &opts);
    let view = idx.view();
    let mut expect: Vec<(String, u8, u64, i64)> = Vec::new();
    walk_std(Path::new(&root), &mut expect);
    let mut got: Vec<(String, u8, u64, i64)> = (0..view.entries.len())
        .map(|i| {
            let e = view.entries[i];
            (view.path_of(i as u32), e.kind, e.size, e.mtime as i64)
        })
        .collect();
    expect.sort();
    got.sort();
    let expect_set: HashSet<_> = expect.iter().collect();
    let got_set: HashSet<_> = got.iter().collect();
    let missing: Vec<_> = expect.iter().filter(|x| !got_set.contains(x)).collect();
    let surplus: Vec<_> = got.iter().filter(|x| !expect_set.contains(x)).collect();
    println!("root      {}", root);
    println!("std       {} entries", expect.len());
    println!("crawler   {} entries", got.len());
    println!("missing   {}", missing.len());
    for m in missing.iter().take(8) {
        println!("   - {:?}", m);
    }
    println!("surplus   {}", surplus.len());
    for m in surplus.iter().take(8) {
        println!("   + {:?}", m);
    }
    if missing.is_empty() && surplus.is_empty() {
        println!("OK: crawler matches std::fs on names, kind, size and mtime");
    } else {
        std::process::exit(1);
    }
}

fn cmd_search(args: &[String]) {
    let mut limit = 20usize;
    let mut roots: Vec<String> = Vec::new();
    let mut qparts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--limit" => {
                i += 1;
                limit = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(20);
            }
            "--root" => {
                i += 1;
                if let Some(r) = args.get(i) {
                    roots.push(r.clone());
                }
            }
            other => qparts.push(other.to_string()),
        }
        i += 1;
    }
    if roots.is_empty() {
        roots = default_roots();
    }
    let opts = default_opts(&roots);
    let t0 = Instant::now();
    let idx = BuiltIndex::build(&roots, &opts);
    let build = t0.elapsed();
    let view = idx.view();
    let meta = view.meta;
    println!(
        "index   {} entries | {} unique names | {} dirs {} files {} links | {:.2}s build | rss {:.1} MB | unreadable {}",
        meta.total(),
        view.n_names(),
        meta.dirs,
        meta.files,
        meta.links,
        build.as_secs_f64(),
        rss_bytes() as f64 / 1e6,
        meta.unreadable
    );

    let ov = Overlay::new(view.entries.len() as u32, view.n_names() as u32);
    let live = LiveIndex { base: view, ov: &ov };
    let q = Query::parse(&qparts.join(" "), home().as_deref());
    let res = query::search(&live, &q, limit);
    println!(
        "query   {:?} -> {} hits / {} matching ({} names matched) in {:.3} ms",
        q.raw,
        res.hits.len(),
        res.total,
        res.names_matched,
        res.took_ns as f64 / 1e6
    );
    for (n, h) in res.hits.iter().enumerate() {
        let kind = match h.kind {
            KIND_DIR => "d",
            KIND_FILE => "f",
            KIND_LINK => "l",
            _ => "?",
        };
        println!("  {:>2}. [{}] {:<9} {}", n + 1, kind, h.size, h.path);
    }
}

fn cmd_attrs(args: &[String]) {
    let dir = args.first().map(|s| s.as_str()).unwrap_or("/");
    let mut c = dir.as_bytes().to_vec();
    c.push(0);
    let fd = unsafe {
        libc::open(
            c.as_ptr() as *const libc::c_char,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        eprintln!("open failed");
        return;
    }
    let mut r = sys::BulkReader::new();
    let mut n = 0;
    let _ = r.read_dir(fd, |e| {
        if e.kind == sys::Kind::Dir {
            println!(
                "{:<45} has_children={} fileid={}",
                String::from_utf8_lossy(e.name),
                e.has_children,
                e.fileid
            );
        }
        n += 1;
    });
    println!("total {}", n);
    unsafe { libc::close(fd) };
}
