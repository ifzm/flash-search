mod crawl;
mod index;
mod ngram;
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
        "diffquery" => cmd_diffquery(&args[1..]),
        "qstat" => cmd_qstat(&args[1..]),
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
                 \x20 diffquery [--n N]                        differential test: new vs legacy query engine\n\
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

/// Thin loopback HTTP GET; returns the response body on 200.
fn http_get(port: u16, path: &str, token: &str) -> Option<String> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(120)));
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        path, token
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let (_, body) = text.split_once("\r\n\r\n")?;
    Some(body.to_string())
}

fn running_daemon() -> Option<(u16, String)> {
    let s = std::fs::read_to_string(server::endpoint_path()).ok()?;
    let port = s
        .split("\"port\":")
        .nth(1)?
        .split([',', '}'])
        .next()?
        .trim()
        .parse()
        .ok()?;
    let token = s.split("\"token\":\"").nth(1)?.split('"').next()?.to_string();
    Some((port, token))
}

fn cmd_index(args: &[String]) {
    let (extra_roots, _) = parse_common(args);
    let dir = server::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    // Never rebuild underneath a live daemon: that would rewrite the journal
    // and state files it is appending to. Ask the daemon to rebuild itself
    // (background, atomic swap) instead.
    let lock = server::acquire_single_instance(&dir);
    if lock.is_none() {
        if let Some((port, token)) = running_daemon() {
            println!("daemon is running; asking it to rebuild in the background ...");
            match http_get(port, "/rebuild", &token) {
                Some(_) => {
                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        let h = http_get(port, "/health", &token).unwrap_or_default();
                        if !h.contains("\"rebuilding\":true") {
                            println!("rebuild finished: {}", h);
                            return;
                        }
                    }
                }
                None => {
                    eprintln!("daemon endpoint present but unreachable; stop it first");
                    std::process::exit(1);
                }
            }
        }
        eprintln!("another rebuild appears to be running; try again later");
        std::process::exit(1);
    }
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
                server::remove_journal_archives(parent);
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

fn cmd_diffquery(args: &[String]) {
    let mut n: usize = 250;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--n" {
            i += 1;
            n = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(250);
        }
        i += 1;
    }
    let path = server::index_path();
    let mapped = match index::MappedIndex::open(&path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("open {} failed: {} (run `me index` first)", path.display(), e);
            std::process::exit(2);
        }
    };
    let base = mapped.view();

    // ---- query corpus ----------------------------------------------------
    let fixed = [
        "a", "r", "re", "rea", "read", "readme", "config", "package.json", "jt", "sjbg", "zzzz",
        "截图", "审计", "照片 2024", "!test readme", "^re", "readme$", "ext:pdf", "ext:rs,md",
        "in:~/Downloads", "in:~/Downloads ext:pdf", "in:~/Downloads readme", "type:dir readme",
        "type:file readme", "e", "t", "7", "-", ".", "_", "README", "ReadMe", "Cargo", "src",
        "rs", "md", "a b", "报告", "设计", "\"foo bar\"", "  ", "nonexistentzzz",
        "^a", "^re", "^README", "^截", "^z", "^config", "^package", "readme$", "rs$", "报告$",
        "type:dir config", "type:file config", "type:dir a", "type:link jt", "type:dir sjbg",
        "type:dir package.json", "type:dir 截图", "type:dir 报告", "type:file png", "type:dir readme.txt",
        "in:/opt/homebrew/Cellar", "in:/opt/homebrew/Cellar ext:json", "in:/usr/share type:dir",
        "in:/usr/share readme", "in:/private/var/log", "in:/Users/ifzm/.cargo/registry type:dir",
        "type:file a", "type:file diffonly", "type:dir 审计", "type:dir sj", "type:file 截图",
        "type:link lib", "type:dir e", "type:dir r",
    ];
    let mut queries: Vec<String> = fixed.iter().map(|s| s.to_string()).collect();
    let mut seed: u64 = 0x1234_5678_9abc_def0;
    let mut next = || -> usize {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as usize
    };
    let n_names = base.n_names();
    while queries.len() < fixed.len() + n * 2 {
        let id = (next() % n_names) as u32;
        let s = base.name_str(id);
        let chars: Vec<char> = s.chars().collect();
        if chars.is_empty() {
            continue;
        }
        let a = next() % chars.len();
        let l = (chars.len() - a).min(1 + next() % 6);
        let sub: String = chars[a..a + l].iter().collect();
        queries.push(sub.clone());
        let r = next() % 8;
        match r {
            0 => queries.push(sub.to_uppercase()),
            1 if a == 0 => queries.push(format!("^{}", chars[..l.min(3)].iter().collect::<String>())),
            2 => queries.push(format!("!{}", sub)),
            3 => queries.push(format!("type:dir {}", sub)),
            4 => queries.push(format!("ext:{}", sub)),
            5 => queries.push(format!("{} {}", sub, chars[0])),
            _ => {}
        }
    }

    let mut ov = overlay::Overlay::new(base.entries.len() as u32, base.n_names() as u32);
    let mut checks = 0usize;
    let mut failures = 0usize;
    let mut run_all = |queries: &[String],
                       live: &index::LiveIndex<'_>,
                       checks: &mut usize,
                       failures: &mut usize| {
        let home = home();
        for qs in queries {
            let q = query::Query::parse(qs, home.as_deref());
            for limit in [20usize, 200] {
                let a = query::legacy_search(live, &q, limit);
                let b = query::search(live, &q, limit);
                *checks += 1;
                let mut bad: Option<String> = None;
                if a.total != b.total {
                    bad = Some(format!("total legacy={} new={}", a.total, b.total));
                } else if a.hits.len() != b.hits.len() {
                    bad = Some(format!("hit count legacy={} new={}", a.hits.len(), b.hits.len()));
                } else {
                    for (x, y) in a.hits.iter().zip(b.hits.iter()) {
                        if x.path != y.path
                            || x.name != y.name
                            || x.kind != y.kind
                            || x.size != y.size
                            || x.mtime != y.mtime
                            || x.score != y.score
                        {
                            bad = Some(format!(
                                "hit legacy=({},{},{},{}) new=({},{},{},{})",
                                x.path, x.score, x.size, x.mtime, y.path, y.score, y.size, y.mtime
                            ));
                            break;
                        }
                    }
                }
                if let Some(msg) = bad {
                    *failures += 1;
                    if *failures <= 15 {
                        println!("MISMATCH q={:?} limit={} : {}", qs, limit, msg);
                    }
                }
            }
        }
    };

    // ---- phase 1: pristine base ------------------------------------------
    {
        let live = index::LiveIndex { base, ov: &ov };
        run_all(&queries, &live, &mut checks, &mut failures);
    }
    println!("phase1: {} checks, {} mismatches", checks, failures);

    // ---- phase 2: mutate overlay (deletes / revive / adds) ---------------
    let mut mutated_queries: Vec<String> = Vec::new();
    let mut to_delete: Vec<(String, String)> = Vec::new(); // (name, path)
    for term in ["readme", "config", "jt", "截图"] {
        mutated_queries.push(term.to_string());
        let q = query::Query::parse(term, home().as_deref());
        {
            let live = index::LiveIndex { base, ov: &ov };
            let r = query::legacy_search(&live, &q, 8);
            for h in &r.hits {
                if to_delete.iter().filter(|(n, _)| n == &h.name).count() < 3 {
                    to_delete.push((h.name.clone(), h.path.clone()));
                }
            }
        }
    }
    for (name, path) in &to_delete {
        if let Some(nid) = base.lookup_name(name.as_bytes()) {
            for &eid in base.entries_for_name(nid) {
                if base.path_of(eid) == *path && !ov.is_deleted(eid) {
                    ov.delete(&base, eid);
                    break;
                }
            }
        }
    }
    // revive the first deleted entry again (simulating an undo)
    let revive_eid: Option<u32> = ov.iter_deleted_base().next();
    if let Some(eid) = revive_eid {
        ov.revive(&base, eid);
    }
    // add overlay entries (new names + extra entry for an existing name)
    {
        let parent = 0u32; // arbitrary existing entry id (root child); only used for path walks
        let mut add = |ov: &mut overlay::Overlay, name: &str| -> u32 {
            let nid = ov.resolve_name(&base, name.as_bytes());
            ov.add_entry(parent, 0, nid, index::KIND_FILE, 123, 1_700_000_000)
        };
        let ids = [
            add(&mut ov, "审计报告-diff-test.md"),
            add(&mut ov, "审计报告-新报告.pdf"),
            add(&mut ov, "diffonly-alpha-file.txt"),
            add(&mut ov, "DiffOnly-Case.TXT"),
            add(&mut ov, "readme"),
            add(&mut ov, "截图-diff.png"),
            add(&mut ov, "jt"),
            add(&mut ov, "package.json"),
        ];
        // delete one of the overlay additions and revive another
        ov.delete(&base, ids[1]);
        ov.revive(&base, ids[0]);
        mutated_queries.extend(
            [
                "审计报告", "审计", "sj", "sjbg", "diffonly", "DiffOnly", "readme", "截图",
                "jt", "package.json", "ext:pdf", "file", "txt", "md", "新报告", "a", "e", "s",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
    }
    {
        let live = index::LiveIndex { base, ov: &ov };
        run_all(&mutated_queries, &live, &mut checks, &mut failures);
    }
    println!(
        "phase2 (mutated overlay): {} total checks, {} mismatches, overlay entries={} delta names={}",
        checks,
        failures,
        ov.entries.len(),
        ov.delta.len()
    );
    if failures > 0 {
        std::process::exit(1);
    }
    println!("OK: new engine matches legacy on every query");
}

fn cmd_qstat(args: &[String]) {
    let path = server::index_path();
    let mapped = match index::MappedIndex::open(&path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("open failed: {}", e);
            std::process::exit(2);
        }
    };
    let base = mapped.view();
    let ov = overlay::Overlay::new(base.entries.len() as u32, base.n_names() as u32);
    let live = index::LiveIndex { base, ov: &ov };
    for term in args {
        let t: Vec<u8> = term.bytes().map(|b| b.to_ascii_lowercase()).collect();
        println!("term {:?} len {} alpha={}", term, t.len(), t.iter().all(|b| b.is_ascii_lowercase()));
        let g = &base.gram;
        let slot = if t.len() <= 12 { g.slot_for_term(&t) } else { None };
        println!("  lit_slot={:?} byte_slot={} bi_slot={}", slot, g.byte_slot[t[0] as usize], if t.len() >= 2 { g.bi_slot[((t[0] as usize) << 8) | t[1] as usize] } else { 0 });
        if t.len() >= 3 {
            for w in t.windows(3) {
                let k = ((w[0] as u32) << 16) | ((w[1] as u32) << 8) | w[2] as u32;
                match g.tri_keys.binary_search(&k) {
                    Ok(i) => println!("  tri {:?}: {} postings", String::from_utf8_lossy(w), g.tri_off[i + 1] - g.tri_off[i]),
                    Err(_) => println!("  tri {:?}: missing", String::from_utf8_lossy(w)),
                }
            }
        }
        if t.len() >= 4 {
            for w in t.windows(4) {
                let k = u32::from_be_bytes([w[0], w[1], w[2], w[3]]);
                match g.quad_keys.binary_search(&k) {
                    Ok(i) => println!("  quad {:?}: {} postings", String::from_utf8_lossy(w), g.quad_off[i + 1] - g.quad_off[i]),
                    Err(_) => println!("  quad {:?}: no postings", String::from_utf8_lossy(w)),
                }
            }
        }
        if let Some(p) = term.strip_prefix('^') {
            let pb: Vec<u8> = p.bytes().map(|b| b.to_ascii_lowercase()).collect();
            let (lo, hi) = base.lc_range(&pb);
            println!(
                "  lc_range=({},{}) lc_count[{lo}]={} lc_count[{hi}]={} lc_sorted_len={} lc_count_len={}",
                lo, hi, base.lc_count[lo], base.lc_count[hi], base.lc_sorted.len(), base.lc_count.len()
            );
            for i in lo..(hi.min(lo + 5)) {
                println!("    [{i}] {:?}", String::from_utf8_lossy(base.name_bytes(base.lc_sorted[i])));
            }
        }
        let q = query::Query::parse(term, home().as_deref());
        let t0 = Instant::now();
        let r = query::search(&live, &q, 20);
        let el = t0.elapsed();
        let rl = query::legacy_search(&live, &q, 20);
        println!("  -> new hits={} total={} names={} took={:.3}ms | legacy total={} names={}", r.hits.len(), r.total, r.names_matched, el.as_secs_f64() * 1e3, rl.total, rl.names_matched);
        // steady-state: median of 200 runs, new engine vs legacy engine
        let mut tn: Vec<u128> = Vec::with_capacity(200);
        let mut tl2: Vec<u128> = Vec::with_capacity(200);
        for _ in 0..200 {
            let a = Instant::now();
            let _ = query::search(&live, &q, 20);
            tn.push(a.elapsed().as_nanos());
            let b = Instant::now();
            let _ = query::legacy_search(&live, &q, 20);
            tl2.push(b.elapsed().as_nanos());
        }
        tn.sort_unstable();
        tl2.sort_unstable();
        println!(
            "     steady: new={:.1}us legacy={:.1}us",
            tn[100] as f64 / 1e3,
            tl2[100] as f64 / 1e3
        );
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
