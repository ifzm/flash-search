<div align="center">

<img src="assets/icon-256.png" width="128" alt="Flash Search app icon">

# Flash Search

**Instant, private, whole-disk file search for macOS — written in Rust.**
*Everything-style name search without Spotlight, built for speed, low memory and low disk wear.*

[![Platform](https://img.shields.io/badge/platform-macOS%2013%2B-black?logo=apple&logoColor=white)](#installation)
[![Language](https://img.shields.io/badge/language-Rust-orange?logo=rust&logoColor=white)](https://www.rust-lang.org)
[![License](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![Status](https://img.shields.io/badge/status-early%20preview-yellow)](#roadmap)

[English](README.en.md) · [简体中文](README.md)

</div>

![Flash Search](assets/screenshots/launcher.png)

<div align="center"><sub><a href="assets/screenshots/settings.png">Settings</a> · Default launcher · 2.9M entries indexed · ~0.1 ms search · ~6–15 MB daemon footprint</sub></div>

---

## Features

- **Blazing-fast name search** — 1–12 byte n-gram inverted index with per-kind accelerator slots. Typical server-side latency is **~0.1 ms**, including filters.
- **Native, tiny UI** — built with [CPUI](https://cpui.io): CPU-rendered, no GPU context, 4 MB executable. Floating launcher with a virtual result list, per-type icons, match highlighting, context menu and full keyboard navigation.
- **Real-time index updates** — FSEvents → directory diff → in-memory overlay + append-only journal. New or changed files are searchable in ~0.1 s. Journal segments rotate at 32 MB without re-crawling; the overlay is periodically compacted in memory (~4.4 s, no filesystem rescan).
- **Low resource usage** — idle daemon physical footprint is ~4–15 MB; the ~368 MB index is mmap'd read-only and its clean file pages never count against memory pressure. Disk writes happen only when the filesystem actually changes.
- **Zero background polling** — the daemon sleeps on FSEvents; the UI only polls `/stats` while visible.
- **Expressive query syntax** — `in:` scope, `type:` kind filter, `ext:` extensions, `^prefix`, `suffix$`, `!negation`, `"quoted phrases"`.
- **Complete launcher UX** — global hotkey (default `⌃⌥Space`, fully customisable), menu-bar item, optional Dock icon, settings window (shortcut, result limit, placeholder text, status-bar items, Dock toggle), optional uTools plugin.
- **Self-healing** — a non-blocking watcher worker coalesces event bursts; missed FSEvents are reconciled with a debounced background rescan while queries keep serving at ~0.1 ms.

## Performance

Measured on an Apple M1 Max, 2.9M entries / ~940K unique names, macOS 15:

| Metric | Value |
|---|---:|
| Index size | ~368 MB (`FSIDX13` mmap format) |
| Query latency (40 query classes) | **p50 0.12 ms · p95 0.30 ms** |
| End-to-end over keep-alive HTTP (incl. JSON) | p50 ~0.3 ms |
| First search after launch (daemon ready) | ~8 ms process start; first query < 1 ms |
| Incremental visibility (create / rename / delete) | 80–150 ms |
| Full index build (cold crawl + n-gram) | ~16.5 s (background only; peak RSS ~800 MB) |
| In-memory compaction (no crawl) | ~4.4 s |
| Daemon physical footprint | 4–15 MB (typical) |
| UI idle footprint | ~30 MB (CPUI) |

## Screenshots

| Default launcher | Settings |
|---|---|
| ![Default launcher](assets/screenshots/launcher.png) | ![Settings](assets/screenshots/settings.png) |

## Installation

### macOS (build locally)

Requires macOS 13 or later.

```sh
git clone https://github.com/ifzm/flash-search.git
cd flash-search

# Build dist/Flash Search.app (daemon + UI + icon)
sh scripts/build-app.sh

# Optional: install to ~/Applications and register LaunchAgents (com.flashsearch.*)
sh scripts/install.sh

open "~/Applications/Flash Search.app"   # or: open "dist/Flash Search.app"
```

On first launch the UI starts the bundled daemon automatically if it is not running.

> **Full Disk Access (recommended):** grant it to `Flash Search.app/Contents/MacOS/flashsearch` under *System Settings → Privacy & Security → Full Disk Access* so `~/Library` and other protected folders can be indexed.

### From source

```sh
# Requirements: latest stable Rust toolchain, Xcode command line tools (macOS)
cargo build --release                 # daemon: target/release/flashsearch
(cd ui && cargo build --release)     # UI:     ui/target/release/flashsearch-ui

./target/release/flashsearch index   # build the index once (or let the daemon do it)
./target/release/flashsearch serve   # run the daemon
```

## Usage

### Keys

| Key | Action |
|---|---|
| `⌃⌥Space` (default, configurable) | Show / hide the launcher |
| Type | Search as you type |
| `↑` / `↓` | Move selection |
| `↵` | Open file or folder |
| `⌘↵` | Reveal in Finder |
| `Esc` | Hide and clear |

You can also open the launcher from the menu-bar icon or the Dock icon. Click any result to open it, right-click for **Open / Reveal in Finder / Copy path**. Opening a result hides and clears the launcher; losing focus hides it after a short grace period.

### Query syntax

| Example | Meaning |
|---|---|
| `readme` | Names containing `readme` (multiple words are AND-ed) |
| `"foo bar"` | Exact phrase |
| `in:~/Downloads` · `in:/usr/share` | Restrict to a directory subtree |
| `type:dir` · `type:file` · `type:link` | Filter by entry kind |
| `ext:pdf,md` | Filter by extension(s) |
| `^config` | Name starts with `config` |
| `readme$` | Name ends with `readme` |
| `!draft` | Exclude matches containing `draft` |
| `in:~/Downloads type:file ext:pdf` | Combine filters |

Ranking: exact > prefix > word-start > substring, then shorter names first.

### Settings

Open settings from the gear button in the search bar or from the menu-bar menu:

- **Shortcut** — presets `⌃⌥Space` / `⌥⇧Space` / `⌘⇧Space`, or record any custom `⌘ / ⌃ / ⌥ + key` combination (or `F1–F12`).
- **Search** — result limit (`100 / 200 / 500`) and custom placeholder text.
- **Status bar** — toggle index count, disk usage and memory usage (live values shown alongside).
- **Access** — optional Dock icon (a handy fallback when the menu bar is crowded).

Settings are stored in `~/Library/Application Support/Flash Search/ui-config.json`:

```json
{
  "shortcut": "ctrl-alt-space",
  "limit": 200,
  "placeholder": "Search file names… try in:Downloads · type:dir · ext:pdf · ^config",
  "show_index": true,
  "show_disk": true,
  "show_mem": true,
  "show_dock": true
}
```

## Architecture

```text
┌──────────────────────────────┐        loopback HTTP (keep-alive)        ┌───────────────────────────────┐
│ flashsearch-ui (CPUI)        │  GET /search?q=&limit=   ───────────────▶ │ flashsearch (daemon, Rust)    │
│  launcher · tray · settings  │ ◀───────────────────────  JSON hits      │  parallel crawler             │
│  virtual list · hotkey       │  GET /stats · /health                     │  FSIDX13 index (mmap)         │
│  context menu · opens files  │                                           │  n-gram + accelerator slots   │
└──────────────────────────────┘                                           │  FSEvents → overlay + journal │
                                                                          │  compaction without rescan    │
                                                                          └───────────────────────────────┘
```

- **`flashsearch`** — parallel crawler using `getattrlistbulk(2)` with fd-passing between workers; packed single-file mmap index (names, entries, CSRs, prefix tables, n-gram postings and accelerator slots); in-memory overlay + append-only journal for changes; background rebuild/compaction.
- **`flashsearch-ui`** — one CPUI binary containing the search panel, menu-bar item, global shortcut and settings window. It talks to the daemon over authenticated loopback HTTP; searches run on a worker thread so the UI never blocks.
- **Storage** (`~/Library/Application Support/Flash Search/`): `index.bin` (read-only mmap), `journal.bin` + `journal.N.bin` (incremental segments), `state.txt`, `endpoint.json` (random port + token, mode 0600), `ui-config.json`.

### CLI

```text
flashsearch serve [--port N] [--rebuild] [--root P]...   Run the daemon
flashsearch index [--root P]...                          Rebuild the index and reset journal/state
flashsearch search <query> [--limit N]                   One-shot CLI search
flashsearch diffquery --n N                              Differential test: new engine vs reference
flashsearch qstat <term>...                              Inspect postings and steady-state timing
flashsearch verify | bench | attrs | roots               Diagnostics tools
```

### HTTP API

Bound to `127.0.0.1` on a random port; `{port, token}` is written to `endpoint.json`. Requests require `Authorization: Bearer <token>`.

```text
GET /search?q=readme&limit=20   → {"took_ms":0.12,"total":21074,"names":396,"hits":[{"name","path","kind","size","mtime"}]}
GET /health                     → entries, overlay_entries, journal_bytes, rebuilding, rescan_needed, ...
GET /stats                      → rss_mb, footprint_mb, rss_peak_mb, uptime_s, queries, p50_ms, p95_ms
GET /rebuild | /pause | /resume
```

## Roadmap

- [ ] **Windows support** — `ReadDirectoryChangesW` / USN journal watcher, `FindFirstFileExW` crawler, `ShellExecute` / clipboard integration, `%LOCALAPPDATA%` storage, CI matrix for macOS + Windows.
- [ ] Scoped subtree rescan for dropped watcher events and optional ignore lists for build directories.
- [ ] Quick Look preview, drag-out, multi-select.
- [ ] Incremental on-disk segments (LSM-style) instead of rebuild-on-compaction.
- [ ] Packaging: signed/notarized macOS builds and a Windows installer.

## Contributing

Issues and pull requests are welcome. Before submitting changes, please run `flashsearch diffquery` and `cargo build --release`. For larger changes, open an issue first to discuss the design.

## License

[MIT](LICENSE) © 2026 Jim

## Acknowledgements

Built with [CPUI](https://cpui.io) (CPU-rendered UI), [`pinyin`](https://crates.io/crates/pinyin), [`memchr`](https://crates.io/crates/memchr) and [`libc`](https://crates.io/crates/libc). Logo and brand assets live in [`assets/`](assets).
