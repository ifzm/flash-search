//! Index storage (format `FSIDX13`): a single flat file organized as a table of
//! byte sections, memory-mapped read-only.
//!
//! ```text
//! header          128 bytes: magic, version, meta, counts
//! section table   [n_sections] * 24 bytes: (id u32, flags u32, offset u64, len u64)
//! sections        each 8-byte aligned:
//!   ARENA / ARENA_OFF         all unique names, ASCII-lowercased, NUL-terminated
//!   PY_ARENA / PY_OFF         pinyin initials (lowercase), NUL-terminated
//!   NAMES_BLOB / NAMES_OFF    original-case names, NUL-terminated
//!   ENTRIES                   [Entry; n_entries], 24 bytes each
//!   RANK / IDS                CSR: entries grouped by name id
//!   CHILD_RANK / CHILD_IDS    CSR: entries grouped by parent id (root children
//!                             live in the extra slot n_entries)
//!   SORTED_NAMES              name ids sorted by original bytes (exact lookup)
//!   ROOTS                     NUL-separated indexed root paths
//!   GRAM_* / PY_GRAM_*        byte n-gram postings + frequent-gram answer slots
//!                             (see `ngram.rs`), one set for names and one for
//!                             pinyin initials
//! ```
//!
//! Adding a section is a matter of appending a writer in `save` and a reader
//! in `MappedIndex::view`; nothing else depends on file offsets.
//!
//! [`LiveIndex`] layers an in-memory [`Overlay`] on top so the watcher can
//! apply changes without touching the mapped pages.

use std::ffi::c_void;
use std::io;
use std::os::fd::AsRawFd;

pub use crate::crawl::NO_PARENT;
use crate::crawl::{CrawlOpts, CrawlResult};
pub use crate::ngram::is_word_byte;
use crate::ngram::{GramData, GramView, SLOT_SIZE};
use crate::overlay::Overlay;

pub const KIND_DIR: u8 = 0;
pub const KIND_FILE: u8 = 1;
pub const KIND_LINK: u8 = 2;
pub const KIND_OTHER: u8 = 3;

#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct Entry {
    pub name: u32,
    pub parent: u32,
    pub mtime: u32,
    pub root: u16,
    pub kind: u8,
    pub flags: u8,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct IndexMeta {
    pub built_at: u64,
    pub crawl_nanos: u64,
    pub dirs: u64,
    pub files: u64,
    pub links: u64,
    pub other: u64,
    pub unreadable: u64,
    pub threads: u32,
}

impl IndexMeta {
    pub fn total(&self) -> u64 {
        self.dirs + self.files + self.links + self.other
    }
}

// ---------------------------------------------------------------------------
// Section ids
// ---------------------------------------------------------------------------

const S_ARENA: u32 = 1;
const S_ARENA_OFF: u32 = 2;
const S_ENTRIES: u32 = 3;
const S_RANK: u32 = 4;
const S_IDS: u32 = 5;
const S_CHILD_RANK: u32 = 6;
const S_CHILD_IDS: u32 = 7;
const S_SORTED_NAMES: u32 = 8;
const S_PY_ARENA: u32 = 9;
const S_PY_OFF: u32 = 10;
const S_NAMES_BLOB: u32 = 11;
const S_NAMES_OFF: u32 = 12;
const S_ROOTS: u32 = 13;
const S_LC_SORTED: u32 = 14;
const S_LC_COUNT: u32 = 15;
const S_K_RANK: u32 = 16;
const S_K_IDS: u32 = 17;
const S_SUB: u32 = 18;
const S_ORD: u32 = 19;
const S_LEN_SORTED: u32 = 20;
const S_DIR_ORD: u32 = 21;
const S_SUBK: u32 = 22;

// Gram section ids: group base + offset inside the group.
const G_GRAM_OFF: u32 = 0;
const G_GRAM_DATA: u32 = 1;
const G_TRI_KEYS: u32 = 2;
const G_TRI_OFF: u32 = 3;
const G_ACCEL: u32 = 4;
const G_BYTE_SLOT: u32 = 5;
const G_BI_SLOT: u32 = 6;
const G_TRI_SLOT_KEYS: u32 = 7;
const G_TRI_SLOT: u32 = 8;
const G_QUAD_SLOT_KEYS: u32 = 9;
const G_QUAD_SLOT: u32 = 10;
const G_EXT_KEYS: u32 = 11;
const G_EXT_KEY_OFF: u32 = 12;
const G_EXT_OFF: u32 = 13;
const G_EXT_DATA: u32 = 14;
const G_QUAD_KEYS: u32 = 15;
const G_QUAD_OFF: u32 = 16;
const G_BYTEK: u32 = 17;
const G_LONG_SEC_BASE: u32 = 18; // 2 sections per long length: keys(u128), slots(u32)
const G_COUNT: u32 = G_LONG_SEC_BASE + 2 * crate::ngram::LONG_LENS as u32;
const GRAM_BASE: u32 = 128; // name n-grams group: 128..
const PY_GRAM_BASE: u32 = 256; // pinyin n-grams group: 256..

const MAGIC: &[u8; 8] = b"FSIDX13\0";
const VERSION: u32 = 13;
const TABLE_HEADER: usize = 128;
const SECTION_REC: usize = 24;

fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}
fn get_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn get_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}
fn align8(x: usize) -> usize {
    (x + 7) & !7
}

/// Borrowed view over an index, either freshly built or mapped from disk.
#[derive(Clone, Copy)]
pub struct IndexView<'a> {
    pub arena: &'a [u8],
    pub arena_off: &'a [u32],
    pub entries: &'a [Entry],
    pub rank: &'a [u32],
    pub ids: &'a [u32],
    pub child_rank: &'a [u32],
    pub child_ids: &'a [u32],
    pub sorted_names: &'a [u32],
    /// Name ids sorted by lowercased bytes (prefix ranges).
    pub lc_sorted: &'a [u32],
    /// Prefix sums of base entry counts along `lc_sorted`.
    pub lc_count: &'a [u64],
    /// Per-kind CSR: `k_rank[kind * (n_names + 1) ..]` offsets into `k_ids`,
    /// which lists entries grouped by (kind, name id) in ascending entry id.
    pub k_rank: &'a [u32],
    pub k_ids: &'a [u32],
    /// Base subtree size per entry (the entry itself included), DFS layout.
    pub sub_count: &'a [u32],
    /// DFS pre-order index of every entry: a directory's subtree is the
    /// contiguous range `[ord[d], ord[d] + sub_count[d])`.
    pub ord: &'a [u32],
    /// Name ids sorted by (length asc, id desc) — the rank order for
    /// term-less queries.
    pub len_sorted: &'a [u32],
    /// Entry id -> directory ordinal (u32::MAX for non-directories).
    pub dir_ord: &'a [u32],
    /// Per directory ordinal, subtree entry counts of each kind (4 per dir).
    pub subk: &'a [u32],
    pub py_arena: &'a [u8],
    pub py_off: &'a [u32],
    pub names_blob: &'a [u8],
    pub names_off: &'a [u32],
    pub roots: &'a [String],
    pub meta: &'a IndexMeta,
    /// Byte n-gram index over the lowercased names.
    pub gram: GramView<'a>,
    /// Byte n-gram index over the pinyin initials.
    pub py_gram: GramView<'a>,
}

impl<'a> IndexView<'a> {
    #[inline]
    pub fn n_names(&self) -> usize {
        self.arena_off.len() - 1
    }

    /// Lowercased name bytes (the canonical form for matching).
    #[inline]
    pub fn name_bytes(&self, id: u32) -> &'a [u8] {
        let a = self.arena_off[id as usize] as usize;
        let b = self.arena_off[id as usize + 1] as usize;
        &self.arena[a..b - 1]
    }

    /// Pinyin initials for name `id` (empty when the name has no CJK chars).
    #[inline]
    pub fn py_bytes(&self, id: u32) -> &'a [u8] {
        let a = self.py_off[id as usize] as usize;
        let b = self.py_off[id as usize + 1] as usize;
        &self.py_arena[a..b - 1]
    }

    /// Original-case name bytes. 72% of unique names are already lowercase, so
    /// `names_off` is `u32::MAX` for them (share the lowercase arena slice);
    /// mixed-case originals live in `names_blob` with `(offset << 8) | len`.
    #[inline]
    pub fn name_orig(&self, id: u32) -> &'a [u8] {
        let v = self.names_off[id as usize];
        if v == u32::MAX {
            self.name_bytes(id)
        } else {
            let off = (v >> 8) as usize;
            let len = (v & 0xFF) as usize;
            &self.names_blob[off..off + len]
        }
    }

    /// Original-case name for display.
    #[inline]
    pub fn name_str(&self, id: u32) -> &'a str {
        // Names were lossily converted to UTF-8 at crawl time.
        unsafe { std::str::from_utf8_unchecked(self.name_orig(id)) }
    }

    /// Number of base entries carrying name `id` (from the CSR offsets).
    #[inline]
    pub fn base_count(&self, id: u32) -> u32 {
        self.rank[id as usize + 1] - self.rank[id as usize]
    }

    #[inline]
    pub fn entries_for_name(&self, id: u32) -> &'a [u32] {
        let a = self.rank[id as usize] as usize;
        let b = self.rank[id as usize + 1] as usize;
        &self.ids[a..b]
    }

    /// Base entries whose parent is `pid`. For `pid == NO_PARENT` the result
    /// mixes roots, so the caller must filter on `root`.
    #[inline]
    pub fn base_children(&self, pid: u32) -> &'a [u32] {
        let n = self.entries.len();
        let g = if pid == NO_PARENT {
            n
        } else if (pid as usize) < n {
            pid as usize
        } else {
            // Overlay entry ids start at `n` and have no base CSR slot
            // (`n` itself is reserved for the NO_PARENT group).
            return &[];
        };
        if g + 1 >= self.child_rank.len() {
            return &[];
        }
        let a = self.child_rank[g] as usize;
        let b = self.child_rank[g + 1] as usize;
        &self.child_ids[a..b]
    }

    /// Range `[lo, hi)` in `lc_sorted` of names starting with `prefix`
    /// (lowercased bytes).
    pub fn lc_range(&self, prefix: &[u8]) -> (usize, usize) {
        let n = self.lc_sorted.len();
        let name_at = |i: usize| -> &[u8] { self.name_bytes(self.lc_sorted[i]) };
        #[inline]
        // Ordered by (name < prefix) < (name starts with prefix) <
        // (name > prefix block), which is monotonic over the sorted table.
        fn cmp_start(name: &[u8], prefix: &[u8]) -> std::cmp::Ordering {
            if name.len() >= prefix.len() && &name[..prefix.len()] == prefix {
                std::cmp::Ordering::Equal
            } else {
                name.cmp(prefix)
            }
        }
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if cmp_start(name_at(mid), prefix) == std::cmp::Ordering::Less {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let start = lo;
        hi = n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if cmp_start(name_at(mid), prefix) == std::cmp::Ordering::Greater {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        (start, lo)
    }

    /// Base entries carrying name `name_id` with the given kind (ascending
    /// entry id).
    #[inline]
    pub fn kind_entries(&self, name_id: u32, kind: u8) -> &'a [u32] {
        let stride = self.k_rank.len() / 4;
        let base = (kind as usize).min(3) * stride;
        let a = self.k_rank[base + name_id as usize] as usize;
        let b = self.k_rank[base + name_id as usize + 1] as usize;
        &self.k_ids[a..b]
    }

    /// Exact (case-sensitive) name lookup via the sorted name table.
    pub fn lookup_name(&self, bytes: &[u8]) -> Option<u32> {
        let mut lo = 0usize;
        let mut hi = self.sorted_names.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            let id = self.sorted_names[mid];
            let cur = self.name_str(id).as_bytes();
            match cur.cmp(bytes) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(id),
            }
        }
        None
    }

    /// Rebuild the absolute path of entry `idx`.
    pub fn path_of(&self, idx: u32) -> String {
        let mut parts: Vec<&str> = Vec::with_capacity(8);
        let mut e = self.entries[idx as usize];
        let root = self.roots[e.root as usize].as_str();
        loop {
            parts.push(self.name_str(e.name));
            if e.parent == NO_PARENT {
                break;
            }
            e = self.entries[e.parent as usize];
        }
        let mut out = String::with_capacity(64);
        if root != "/" {
            out.push_str(root);
        }
        for p in parts.iter().rev() {
            out.push('/');
            out.push_str(p);
        }
        out
    }

    /// Names in `arena` containing `needle`, found with a SIMD substring
    /// search over the flat buffer. Used as the fallback candidate source.
    pub fn scan_arena(&self, needle: &[u8], out: &mut Vec<u32>) {
        out.clear();
        if needle.is_empty() || needle.len() > self.arena.len() {
            return;
        }
        let offs = self.arena_off;
        let n_names = offs.len() - 1;
        let finder = memchr::memmem::Finder::new(needle);
        let mut id = 0usize;
        for o in finder.find_iter(self.arena) {
            while id < n_names && (offs[id + 1] as usize) <= o {
                id += 1;
            }
            let id = id as u32;
            if out.last() != Some(&id) {
                out.push(id);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Owned (freshly built) index
// ---------------------------------------------------------------------------

pub struct BuiltIndex {
    pub arena: Vec<u8>,
    pub arena_off: Vec<u32>,
    pub entries: Vec<Entry>,
    pub rank: Vec<u32>,
    pub ids: Vec<u32>,
    pub child_rank: Vec<u32>,
    pub child_ids: Vec<u32>,
    pub sorted_names: Vec<u32>,
    pub lc_sorted: Vec<u32>,
    pub lc_count: Vec<u64>,
    pub k_rank: Vec<u32>,
    pub k_ids: Vec<u32>,
    pub sub_count: Vec<u32>,
    pub ord: Vec<u32>,
    pub len_sorted: Vec<u32>,
    pub dir_ord: Vec<u32>,
    pub subk: Vec<u32>,
    pub py_arena: Vec<u8>,
    pub py_off: Vec<u32>,
    pub names_blob: Vec<u8>,
    pub names_off: Vec<u32>,
    pub roots: Vec<String>,
    pub meta: IndexMeta,
    pub gram: GramData,
    pub py_gram: GramData,
}

impl BuiltIndex {
    pub fn build(roots: &[String], opts: &CrawlOpts) -> BuiltIndex {
        let res = crate::crawl::crawl(roots, opts);
        Self::from_crawl(roots.to_vec(), res)
    }

    /// Rebuild the base index from the live in-memory view (`base + overlay`)
    /// without touching the filesystem. Used for journal-rotation compaction:
    /// skips the ~12.5s crawl / disk read scan, only does the layout + n-gram
    /// build and writes a fresh index. Filesystem truth is still restored by
    /// the full crawl path on dropped events or manual rebuild.
    pub fn from_live(index: &LiveIndex<'_>, roots: Vec<String>) -> BuiltIndex {
        let base = index.base;
        let ov = index.ov;
        let base_n = ov.base_n_entries as usize;
        let total = base_n + ov.entries.len();
        let mut old_to_new = vec![u32::MAX; total];
        let mut raw: Vec<(u32, Entry)> = Vec::with_capacity(total);
        let mut name_map = vec![u32::MAX; index.n_names()];
        let mut names: Vec<std::sync::Arc<str>> = Vec::with_capacity(index.n_names());
        let mut stats = crate::crawl::CrawlStats {
            dirs: 0,
            files: 0,
            links: 0,
            other: 0,
            unreadable_dirs: base.meta.unreadable,
            path_opens: 0,
            nanos: 0,
            threads: 1,
        };
        for old in 0..total as u32 {
            let e = match index.entry(old) {
                Some(e) => e,
                None => continue,
            };
            let nid = e.name;
            let new_nid = if name_map[nid as usize] == u32::MAX {
                let id = names.len() as u32;
                names.push(std::sync::Arc::from(index.name_str(nid)));
                name_map[nid as usize] = id;
                id
            } else {
                name_map[nid as usize]
            };
            old_to_new[old as usize] = raw.len() as u32;
            let mut e2 = e;
            e2.name = new_nid;
            raw.push((old, e2));
            match e.kind {
                KIND_DIR => stats.dirs += 1,
                KIND_FILE => stats.files += 1,
                KIND_LINK => stats.links += 1,
                _ => stats.other += 1,
            }
        }
        let mut entries: Vec<Entry> = Vec::with_capacity(raw.len());
        for (old, mut e) in raw {
            if e.parent != NO_PARENT {
                let p = old_to_new[e.parent as usize];
                e.parent = if p == u32::MAX { NO_PARENT } else { p };
            }
            let _ = old;
            entries.push(e);
        }
        Self::from_crawl(
            roots,
            CrawlResult {
                entries,
                names,
                stats,
            },
        )
    }

    pub fn from_crawl(roots: Vec<String>, res: CrawlResult) -> BuiltIndex {
        let timing = std::env::var_os("FS_TIMING").is_some();
        let t_start = std::time::Instant::now();
        let mut t_last = t_start;
        // crawl() has just returned; its worker buffers are gone by now.
        release_free_pages();
        macro_rules! stage {
            ($name:expr) => {
                if timing {
                    let now = std::time::Instant::now();
                    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
                    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru); }
                    eprintln!("[timing] {:>12}: {:>7.2}s  maxrss={}MB", $name, now.duration_since(t_last).as_secs_f64(), ru.ru_maxrss / (1024 * 1024));
                    t_last = now;
                }
            };
        }
        let CrawlResult {
            entries,
            names,
            stats,
        } = res;

        let mut arena = Vec::with_capacity(names.len() * 24);
        let mut arena_off = Vec::with_capacity(names.len() + 1);
        let mut py_arena: Vec<u8> = Vec::new();
        let mut py_off: Vec<u32> = Vec::with_capacity(names.len() + 1);
        // Mixed-case originals only: pure-lowercase names (the majority) are
        // byte-identical to their lowercase arena entry and store a sentinel.
        let mut names_blob: Vec<u8> = Vec::with_capacity(names.len() * 8);
        let mut names_off: Vec<u32> = Vec::with_capacity(names.len());
        for n in &names {
            arena_off.push(arena.len() as u32);
            // Lowercased copy: the match engine works on this flat buffer.
            arena.extend(n.as_bytes().iter().map(|b| b.to_ascii_lowercase()));
            arena.push(0);

            py_off.push(py_arena.len() as u32);
            py_arena.extend_from_slice(&crate::overlay::pinyin_initials(n));
            py_arena.push(0);

            if n.as_bytes().iter().any(|b| b.is_ascii_uppercase()) {
                let off = names_blob.len();
                let len = n.len();
                assert!(off <= 0xFF_FFFF && len <= 255, "name blob overflow: off={} len={}", off, len);
                names_blob.extend_from_slice(n.as_bytes());
                names_off.push(((off as u32) << 8) | len as u32);
            } else {
                names_off.push(u32::MAX);
            }
        }
        arena_off.push(arena.len() as u32);
        py_off.push(py_arena.len() as u32);
        // Name ids sorted by original bytes, for exact lookups (done while the
        // original strings are still available).
        let mut sorted_names: Vec<u32> = (0..names.len() as u32).collect();
        sorted_names.sort_unstable_by(|&a, &b| {
            names[a as usize].as_bytes().cmp(names[b as usize].as_bytes())
        });
        drop(names);
        stage!("arenas");

        // CSR index: entry ids grouped by name id.
        let n_names = arena_off.len() - 1;
        let mut rank = vec![0u32; n_names + 1];
        for e in &entries {
            rank[e.name as usize + 1] += 1;
        }
        for i in 0..n_names {
            rank[i + 1] += rank[i];
        }
        let mut cursor = rank.clone();
        let mut ids = vec![0u32; entries.len()];
        for (i, e) in entries.iter().enumerate() {
            let slot = &mut cursor[e.name as usize];
            ids[*slot as usize] = i as u32;
            *slot += 1;
        }

        stage!("rank+ids");
        // CSR index by parent (root children land in slot n_entries).
        let n = entries.len();
        let mut child_rank = vec![0u32; n + 2];
        for e in &entries {
            let g = if e.parent == NO_PARENT { n } else { e.parent as usize };
            child_rank[g + 1] += 1;
        }
        for i in 0..=n {
            child_rank[i + 1] += child_rank[i];
        }
        let mut cursor = child_rank.clone();
        let mut child_ids = vec![0u32; n];
        for (i, e) in entries.iter().enumerate() {
            let g = if e.parent == NO_PARENT { n } else { e.parent as usize };
            let slot = &mut cursor[g];
            child_ids[*slot as usize] = i as u32;
            *slot += 1;
        }

        stage!("child csr");
        // Per-kind CSR (entries grouped by kind then name id).
        let stride = n_names + 1;
        let mut k_rank = vec![0u32; 4 * stride];
        for e in &entries {
            let k = (e.kind as usize).min(3);
            k_rank[k * stride + e.name as usize + 1] += 1;
        }
        {
            let mut offset = 0u32;
            for k in 0..4usize {
                let base = k * stride;
                for i in 1..=n_names {
                    k_rank[base + i] += k_rank[base + i - 1];
                }
                let cnt = k_rank[base + n_names];
                for i in 0..=n_names {
                    k_rank[base + i] += offset;
                }
                offset += cnt;
            }
        }
        let mut k_ids = vec![0u32; entries.len()];
        {
            let mut cursor = k_rank.clone();
            for (i, e) in entries.iter().enumerate() {
                let k = (e.kind as usize).min(3);
                let slot = &mut cursor[k * stride + e.name as usize];
                k_ids[*slot as usize] = i as u32;
                *slot += 1;
            }
        }

        // DFS pre-order over entries + subtree sizes. Parent entry ids are
        // always smaller than their children's (blocks are allocated when a
        // directory is listed), so one iterative DFS computes both.
        let mut ord = vec![0u32; entries.len()];
        let mut sub_count = vec![1u32; entries.len()];
        let mut seq: u32 = 0;
        {
            let mut stack: Vec<(u32, bool)> = Vec::with_capacity(4096);
            if n > 0 {
                let (ta, tb) = (child_rank[n] as usize, child_rank[n + 1] as usize);
                for &eid in child_ids[ta..tb].iter().rev() {
                    stack.push((eid, false));
                }
            }
            while let Some((eid, exit)) = stack.pop() {
                if !exit {
                    ord[eid as usize] = seq;
                    seq += 1;
                    stack.push((eid, true));
                    let a = child_rank[eid as usize] as usize;
                    let b = child_rank[eid as usize + 1] as usize;
                    for &c in child_ids[a..b].iter().rev() {
                        stack.push((c, false));
                    }
                } else {
                    let p = entries[eid as usize].parent;
                    if p != NO_PARENT {
                        sub_count[p as usize] += sub_count[eid as usize];
                    }
                }
            }
        }
        // Directory ordinals + per-kind subtree counts. Worker-parallel crawl
        // does not guarantee parent eid < child eid, so aggregate along the
        // DFS pre-order (`ord`), where every subtree is a contiguous range and
        // children always follow their parent.
        let mut dir_ord = vec![u32::MAX; entries.len()];
        let mut n_dirs = 0u32;
        for (i, e) in entries.iter().enumerate() {
            if e.kind == KIND_DIR {
                dir_ord[i] = n_dirs;
                n_dirs += 1;
            }
        }
        let mut subk = vec![0u32; n_dirs as usize * 4];
        {
            let n = entries.len();
            let mut by_seq = vec![0u32; n];
            for eid in 0..n {
                by_seq[ord[eid] as usize] = eid as u32;
            }
            let mut acc = vec![0u32; n];
            for k in 0..4usize {
                for eid in 0..n {
                    acc[ord[eid] as usize] = (entries[eid].kind as usize == k) as u32;
                }
                for seq in (0..n).rev() {
                    let eid = by_seq[seq];
                    let e = &entries[eid as usize];
                    if e.kind == KIND_DIR {
                        subk[dir_ord[eid as usize] as usize * 4 + k] = acc[seq];
                    }
                    if e.parent != NO_PARENT {
                        acc[ord[e.parent as usize] as usize] += acc[seq];
                    }
                }
            }
        }

        // Name ids sorted by (length asc, id desc): rank order when no term
        // is present (score = 64 - len).
        let mut len_sorted: Vec<u32> = (0..n_names as u32).collect();
        {
            let ao = &arena_off;
            len_sorted.sort_unstable_by(|&a, &b| {
                let la = ao[a as usize + 1] - ao[a as usize];
                let lb = ao[b as usize + 1] - ao[b as usize];
                la.cmp(&lb).then_with(|| b.cmp(&a))
            });
        }

        stage!("sorted names");
        // Name ids sorted by lowercased bytes + prefix sums of entry counts:
        // answers `^prefix` queries from a contiguous range.
        let mut lc_sorted: Vec<u32> = (0..n_names as u32).collect();
        {
            let ar = &arena;
            let ao = &arena_off;
            let lowname = |id: u32| -> &[u8] {
                let a = ao[id as usize] as usize;
                let b = ao[id as usize + 1] as usize;
                &ar[a..b - 1]
            };
            lc_sorted.sort_unstable_by(|&a, &b| lowname(a).cmp(lowname(b)));
        }
        let mut lc_count: Vec<u64> = Vec::with_capacity(n_names + 1);
        {
            let mut acc = 0u64;
            lc_count.push(0);
            for &id in &lc_sorted {
                acc += (rank[id as usize + 1] - rank[id as usize]) as u64;
                lc_count.push(acc);
            }
        }

        stage!("lc table");
        // Per-name kind counts (feeds the accel slots' per-kind totals).
        let mut kind_counts: Vec<u32> = vec![0; n_names * 4];
        for e in &entries {
            let k = (e.kind as usize).min(3);
            kind_counts[e.name as usize * 4 + k] += 1;
        }
        // N-gram indexes: names and pinyin initials share the builder.
        let gram = crate::ngram::build(
            &arena,
            &arena_off,
            &rank,
            crate::ngram::RankMode::ByNameLen,
            None,
            Some(&kind_counts),
        );
        drop(kind_counts);
        release_free_pages();
        stage!("name gram");
        let py_gram = crate::ngram::build(
            &py_arena,
            &py_off,
            &rank,
            crate::ngram::RankMode::ByIdDesc,
            Some((&arena, &arena_off)),
            None,
        );
        release_free_pages();
        stage!("py gram");
        if timing {
            eprintln!("[timing] from_crawl total: {:.2}s", t_start.elapsed().as_secs_f64());
        }

        let meta = IndexMeta {
            built_at: unix_now(),
            crawl_nanos: stats.nanos as u64,
            dirs: stats.dirs,
            files: stats.files,
            links: stats.links,
            other: stats.other,
            unreadable: stats.unreadable_dirs,
            threads: stats.threads,
        };

        BuiltIndex {
            arena,
            arena_off,
            entries,
            rank,
            ids,
            child_rank,
            child_ids,
            sorted_names,
            lc_sorted,
            lc_count,
            k_rank,
            k_ids,
            sub_count,
            ord,
            len_sorted,
            dir_ord,
            subk,
            py_arena,
            py_off,
            names_blob,
            names_off,
            roots,
            meta,
            gram,
            py_gram,
        }
    }

    pub fn view(&self) -> IndexView<'_> {
        IndexView {
            arena: &self.arena,
            arena_off: &self.arena_off,
            entries: &self.entries,
            rank: &self.rank,
            ids: &self.ids,
            child_rank: &self.child_rank,
            child_ids: &self.child_ids,
            sorted_names: &self.sorted_names,
            lc_sorted: &self.lc_sorted,
            lc_count: &self.lc_count,
            k_rank: &self.k_rank,
            k_ids: &self.k_ids,
            sub_count: &self.sub_count,
            ord: &self.ord,
            len_sorted: &self.len_sorted,
            dir_ord: &self.dir_ord,
            subk: &self.subk,
            py_arena: &self.py_arena,
            py_off: &self.py_off,
            names_blob: &self.names_blob,
            names_off: &self.names_off,
            roots: &self.roots,
            meta: &self.meta,
            gram: owned_gram_view(&self.gram),
            py_gram: owned_gram_view(&self.py_gram),
        }
    }
}

fn owned_gram_view(g: &GramData) -> GramView<'_> {
    GramView {
        gram_off: &g.gram_off,
        gram_data: &g.gram_data,
        tri_keys: &g.tri_keys,
        tri_off: &g.tri_off,
        quad_keys: &g.quad_keys,
        quad_off: &g.quad_off,
        long_keys: std::array::from_fn(|li| g.long_keys[li].as_slice()),
        long_slots: std::array::from_fn(|li| g.long_slots[li].as_slice()),
        accel: &g.accel,
        bytek: &g.bytek,
        n_accel_slots: g.n_accel_slots as usize,
        byte_slot: &g.byte_slot,
        bi_slot: &g.bi_slot,
        tri_slot_keys: &g.tri_slot_keys,
        tri_slot: &g.tri_slot,
        quad_slot_keys: &g.quad_slot_keys,
        quad_slot: &g.quad_slot,
        ext_keys: &g.ext_keys,
        ext_key_off: &g.ext_key_off,
        ext_off: &g.ext_off,
        ext_data: &g.ext_data,
    }
}

/// Ask the system allocator to hand free pages back to the OS so RSS peaks
/// from successive build stages do not stack on each other.
pub fn release_free_pages() {
    extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    unsafe {
        let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Serialization
// ---------------------------------------------------------------------------

struct SectionPlan {
    id: u32,
    off: usize,
    len: usize,
}

impl BuiltIndex {
    /// Serialize to `path` atomically (temp file + rename), streaming each
    /// section straight to disk: no second copy of the index in memory.
    pub fn save(&self, path: &std::path::Path) -> io::Result<()> {
        use std::io::{BufWriter, Write};
        #[cfg(not(target_endian = "little"))]
        compile_error!("index format assumes a little-endian host");
        const _: [(); 24] = [(); std::mem::size_of::<Entry>()];

        let roots_blob: Vec<u8> = {
            let mut v = Vec::new();
            for r in &self.roots {
                v.extend_from_slice(r.as_bytes());
                v.push(0);
            }
            v
        };

        // ---- plan sections in memory-neutral slices ------------------------
        const TOTAL_SECTIONS: usize = 22 + 2 * G_COUNT as usize;
        let mut plan: Vec<SectionPlan> = Vec::with_capacity(TOTAL_SECTIONS);
        let mut cur = align8(TABLE_HEADER + TOTAL_SECTIONS * SECTION_REC);
        let mut add = |id: u32, len: usize| -> usize {
            cur = align8(cur);
            let off = cur;
            plan.push(SectionPlan { id, off, len });
            cur = off + len;
            off
        };

        let off_arena = add(S_ARENA, self.arena.len());
        let off_arena_off = add(S_ARENA_OFF, self.arena_off.len() * 4);
        let off_entries = add(S_ENTRIES, self.entries.len() * 24);
        let off_rank = add(S_RANK, self.rank.len() * 4);
        let off_ids = add(S_IDS, self.ids.len() * 4);
        let off_child_rank = add(S_CHILD_RANK, self.child_rank.len() * 4);
        let off_child_ids = add(S_CHILD_IDS, self.child_ids.len() * 4);
        let off_sorted = add(S_SORTED_NAMES, self.sorted_names.len() * 4);
        let off_py_arena = add(S_PY_ARENA, self.py_arena.len());
        let off_py_off = add(S_PY_OFF, self.py_off.len() * 4);
        let off_names_blob = add(S_NAMES_BLOB, self.names_blob.len());
        let off_names_off = add(S_NAMES_OFF, self.names_off.len() * 4);
        let off_roots = add(S_ROOTS, roots_blob.len());
        let off_lc_sorted = add(S_LC_SORTED, self.lc_sorted.len() * 4);
        let off_lc_count = add(S_LC_COUNT, self.lc_count.len() * 8);
        let off_k_rank = add(S_K_RANK, self.k_rank.len() * 4);
        let off_k_ids = add(S_K_IDS, self.k_ids.len() * 4);
        let off_sub = add(S_SUB, self.sub_count.len() * 4);
        let off_ord = add(S_ORD, self.ord.len() * 4);
        let off_len_sorted = add(S_LEN_SORTED, self.len_sorted.len() * 4);
        let off_dir_ord = add(S_DIR_ORD, self.dir_ord.len() * 4);
        let off_subk = add(S_SUBK, self.subk.len() * 4);
        let _ = off_arena;
        let _ = (off_arena_off, off_entries, off_rank, off_ids);
        let _ = (off_child_rank, off_child_ids, off_sorted, off_py_arena);
        let _ = (off_py_off, off_names_blob, off_names_off, off_roots);

        let mut add_gram = |base: u32, g: &GramData| {
            add(base + G_GRAM_OFF, g.gram_off.len() * 4);
            add(base + G_GRAM_DATA, g.gram_data.len());
            add(base + G_TRI_KEYS, g.tri_keys.len() * 4);
            add(base + G_TRI_OFF, g.tri_off.len() * 4);
            add(base + G_ACCEL, g.accel.len());
            add(base + G_BYTE_SLOT, 256 * 4);
            add(base + G_BI_SLOT, 65536 * 4);
            add(base + G_TRI_SLOT_KEYS, g.tri_slot_keys.len() * 4);
            add(base + G_TRI_SLOT, g.tri_slot.len() * 4);
            add(base + G_QUAD_SLOT_KEYS, g.quad_slot_keys.len() * 4);
            add(base + G_QUAD_SLOT, g.quad_slot.len() * 4);
            add(base + G_EXT_KEYS, g.ext_keys.len());
            add(base + G_EXT_KEY_OFF, g.ext_key_off.len() * 4);
            add(base + G_EXT_OFF, g.ext_off.len() * 4);
            add(base + G_EXT_DATA, g.ext_data.len());
            add(base + G_QUAD_KEYS, g.quad_keys.len() * 4);
            add(base + G_QUAD_OFF, g.quad_off.len() * 4);
            add(base + G_BYTEK, g.bytek.len());
            for li in 0..crate::ngram::LONG_LENS {
                add(base + G_LONG_SEC_BASE + (li * 2) as u32, g.long_keys[li].len() * 16);
                add(base + G_LONG_SEC_BASE + (li * 2 + 1) as u32, g.long_slots[li].len() * 4);
            }
        };
        add_gram(GRAM_BASE, &self.gram);
        add_gram(PY_GRAM_BASE, &self.py_gram);
        assert_eq!(plan.len(), TOTAL_SECTIONS);

        // ---- header + table -------------------------------------------------
        let n_sections = plan.len() as u32;
        let mut header = vec![0u8; TABLE_HEADER];
        header[0..8].copy_from_slice(MAGIC);
        put_u32(&mut header, 8, VERSION);
        put_u32(&mut header, 12, n_sections);
        put_u64(&mut header, 16, self.meta.built_at);
        put_u64(&mut header, 24, self.meta.crawl_nanos);
        put_u64(&mut header, 32, self.meta.dirs);
        put_u64(&mut header, 40, self.meta.files);
        put_u64(&mut header, 48, self.meta.links);
        put_u64(&mut header, 56, self.meta.other);
        put_u64(&mut header, 64, self.meta.unreadable);
        put_u64(&mut header, 72, self.entries.len() as u64);
        put_u64(&mut header, 80, (self.arena_off.len() - 1) as u64);
        put_u64(&mut header, 88, roots_blob.len() as u64);
        put_u32(&mut header, 96, self.roots.len() as u32);
        put_u32(&mut header, 100, self.meta.threads);
        let mut table = vec![0u8; plan.len() * SECTION_REC];
        for (i, s) in plan.iter().enumerate() {
            let o = i * SECTION_REC;
            put_u32(&mut table, o, s.id);
            put_u32(&mut table, o + 4, 0);
            put_u64(&mut table, o + 8, s.off as u64);
            put_u64(&mut table, o + 16, s.len as u64);
        }

        // ---- stream sections ------------------------------------------------
        let tmp = path.with_extension("tmp");
        let file = std::fs::File::create(&tmp)?;
        let mut w = BufWriter::with_capacity(1 << 20, file);
        let mut pos: usize = 0;
        w.write_all(&header)?;
        w.write_all(&table)?;
        pos += TABLE_HEADER + table.len();

        let mut emit = |w: &mut BufWriter<std::fs::File>,
                        pos: &mut usize,
                        target: usize,
                        bytes: &[u8]|
         -> io::Result<()> {
            if target > *pos {
                let pad = target - *pos;
                debug_assert!(pad <= 8);
                w.write_all(&[0u8; 8][..pad])?;
                *pos = target;
            }
            w.write_all(bytes)?;
            *pos += bytes.len();
            Ok(())
        };

        emit(&mut w, &mut pos, off_arena, &self.arena)?;
        emit(&mut w, &mut pos, off_arena_off, u32_bytes(&self.arena_off))?;
        let ebytes = unsafe {
            std::slice::from_raw_parts(
                self.entries.as_ptr() as *const u8,
                self.entries.len() * std::mem::size_of::<Entry>(),
            )
        };
        emit(&mut w, &mut pos, off_entries, ebytes)?;
        emit(&mut w, &mut pos, off_rank, u32_bytes(&self.rank))?;
        emit(&mut w, &mut pos, off_ids, u32_bytes(&self.ids))?;
        emit(&mut w, &mut pos, off_child_rank, u32_bytes(&self.child_rank))?;
        emit(&mut w, &mut pos, off_child_ids, u32_bytes(&self.child_ids))?;
        emit(&mut w, &mut pos, off_sorted, u32_bytes(&self.sorted_names))?;
        emit(&mut w, &mut pos, off_py_arena, &self.py_arena)?;
        emit(&mut w, &mut pos, off_py_off, u32_bytes(&self.py_off))?;
        emit(&mut w, &mut pos, off_names_blob, &self.names_blob)?;
        emit(&mut w, &mut pos, off_names_off, u32_bytes(&self.names_off))?;
        emit(&mut w, &mut pos, off_roots, &roots_blob)?;
        emit(&mut w, &mut pos, off_lc_sorted, u32_bytes(&self.lc_sorted))?;
        let lc_bytes = unsafe {
            std::slice::from_raw_parts(
                self.lc_count.as_ptr() as *const u8,
                self.lc_count.len() * 8,
            )
        };
        emit(&mut w, &mut pos, off_lc_count, lc_bytes)?;
        emit(&mut w, &mut pos, off_k_rank, u32_bytes(&self.k_rank))?;
        emit(&mut w, &mut pos, off_k_ids, u32_bytes(&self.k_ids))?;
        emit(&mut w, &mut pos, off_sub, u32_bytes(&self.sub_count))?;
        emit(&mut w, &mut pos, off_ord, u32_bytes(&self.ord))?;
        emit(&mut w, &mut pos, off_len_sorted, u32_bytes(&self.len_sorted))?;
        emit(&mut w, &mut pos, off_dir_ord, u32_bytes(&self.dir_ord))?;
        emit(&mut w, &mut pos, off_subk, u32_bytes(&self.subk))?;

        let mut emit_gram = |w: &mut BufWriter<std::fs::File>,
                             pos: &mut usize,
                             base: u32,
                             g: &GramData|
         -> io::Result<()> {
            let at = |id: u32| -> usize {
                plan.iter()
                    .find(|s| s.id == base + id)
                    .map(|s| s.off)
                    .unwrap_or(0)
            };
            emit(w, pos, at(G_GRAM_OFF), u32_bytes(&g.gram_off))?;
            emit(w, pos, at(G_GRAM_DATA), &g.gram_data)?;
            emit(w, pos, at(G_TRI_KEYS), u32_bytes(&g.tri_keys))?;
            emit(w, pos, at(G_TRI_OFF), u32_bytes(&g.tri_off))?;
            emit(w, pos, at(G_ACCEL), &g.accel)?;
            emit(w, pos, at(G_BYTE_SLOT), u32_bytes(&g.byte_slot))?;
            emit(w, pos, at(G_BI_SLOT), u32_bytes(&g.bi_slot))?;
            emit(w, pos, at(G_TRI_SLOT_KEYS), u32_bytes(&g.tri_slot_keys))?;
            emit(w, pos, at(G_TRI_SLOT), u32_bytes(&g.tri_slot))?;
            emit(w, pos, at(G_QUAD_SLOT_KEYS), u32_bytes(&g.quad_slot_keys))?;
            emit(w, pos, at(G_QUAD_SLOT), u32_bytes(&g.quad_slot))?;
            emit(w, pos, at(G_EXT_KEYS), &g.ext_keys)?;
            emit(w, pos, at(G_EXT_KEY_OFF), u32_bytes(&g.ext_key_off))?;
            emit(w, pos, at(G_EXT_OFF), u32_bytes(&g.ext_off))?;
            emit(w, pos, at(G_EXT_DATA), &g.ext_data)?;
            emit(w, pos, at(G_QUAD_KEYS), u32_bytes(&g.quad_keys))?;
            emit(w, pos, at(G_QUAD_OFF), u32_bytes(&g.quad_off))?;
            emit(w, pos, at(G_BYTEK), &g.bytek)?;
            for li in 0..crate::ngram::LONG_LENS {
                emit(w, pos, at(G_LONG_SEC_BASE + (li * 2) as u32), u128_bytes(&g.long_keys[li]))?;
                emit(w, pos, at(G_LONG_SEC_BASE + (li * 2 + 1) as u32), u32_bytes(&g.long_slots[li]))?;
            }
            Ok(())
        };
        emit_gram(&mut w, &mut pos, GRAM_BASE, &self.gram)?;
        emit_gram(&mut w, &mut pos, PY_GRAM_BASE, &self.py_gram)?;

        let file = w.into_inner().map_err(|e| e.into_error())?;
        file.sync_data().ok();
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[inline]
fn u64_bytes(v: &[u64]) -> &[u8] {
    debug_assert!(cfg!(target_endian = "little"));
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 8) }
}

#[inline]
fn u128_bytes(v: &[u128]) -> &[u8] {
    debug_assert!(cfg!(target_endian = "little"));
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 16) }
}

#[inline]
fn u32_bytes(v: &[u32]) -> &[u8] {
    debug_assert!(cfg!(target_endian = "little"));
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 4) }
}

// ---------------------------------------------------------------------------
// Mapped index
// ---------------------------------------------------------------------------

pub struct MappedIndex {
    base: *mut c_void,
    len: usize,
    meta: IndexMeta,
    roots: Vec<String>,
    sections: Vec<(u32, usize, usize)>,
    n_entries: usize,
    n_names: usize,
}

// The mapping is immutable for the lifetime of the struct.
unsafe impl Send for MappedIndex {}
unsafe impl Sync for MappedIndex {}

impl MappedIndex {
    pub fn open(path: &std::path::Path) -> io::Result<MappedIndex> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len() as usize;
        if len < TABLE_HEADER {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "index too small"));
        }
        let fd = file.as_raw_fd();
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // Access is random (postings/slot lookups), not sequential: turn off
        // kernel readahead so a query doesn't pull unused 128KB+ windows.
        unsafe {
            libc::madvise(base, len, libc::MADV_RANDOM);
        }
        let bytes = unsafe { std::slice::from_raw_parts(base as *const u8, len) };
        let fail = |base: *mut c_void, msg: &str| -> io::Error {
            unsafe { libc::munmap(base, len) };
            io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
        };
        if &bytes[0..8] != MAGIC {
            return Err(fail(base, "bad magic"));
        }
        if get_u32(bytes, 8) != VERSION {
            return Err(fail(base, "bad version"));
        }
        let n_sections = get_u32(bytes, 12) as usize;
        let table_end = TABLE_HEADER + n_sections * SECTION_REC;
        if table_end > len {
            return Err(fail(base, "table truncated"));
        }
        let mut sections = Vec::with_capacity(n_sections);
        for i in 0..n_sections {
            let o = TABLE_HEADER + i * SECTION_REC;
            let id = get_u32(bytes, o);
            let off = get_u64(bytes, o + 8) as usize;
            let slen = get_u64(bytes, o + 16) as usize;
            if off.checked_add(slen).map_or(true, |e| e > len) {
                return Err(fail(base, "section out of range"));
            }
            sections.push((id, off, slen));
        }
        sections.sort_unstable_by_key(|s| s.0);
        if sections.iter().filter(|s| s.0 == S_ARENA).count() != 1 {
            return Err(fail(base, "missing sections"));
        }

        let meta = IndexMeta {
            built_at: get_u64(bytes, 16),
            crawl_nanos: get_u64(bytes, 24),
            dirs: get_u64(bytes, 32),
            files: get_u64(bytes, 40),
            links: get_u64(bytes, 48),
            other: get_u64(bytes, 56),
            unreadable: get_u64(bytes, 64),
            threads: get_u32(bytes, 100),
        };
        let n_entries = get_u64(bytes, 72) as usize;
        let n_names = get_u64(bytes, 80) as usize;
        let roots_len = get_u64(bytes, 88) as usize;
        let roots_count = get_u32(bytes, 96) as usize;
        let (roff, rlen) = sections
            .iter()
            .find(|s| s.0 == S_ROOTS)
            .map(|s| (s.1, s.2))
            .unwrap_or((0, 0));
        let _ = roots_len;
        let roots: Vec<String> = if rlen == 0 {
            Vec::new()
        } else {
            bytes[roff..roff + rlen]
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .take(roots_count)
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect()
        };

        Ok(MappedIndex {
            base,
            len,
            meta,
            roots,
            sections,
            n_entries,
            n_names,
        })
    }

    pub fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.base as *const u8, self.len) }
    }

    #[inline]
    fn sec(&self, id: u32) -> (usize, usize) {
        match self.sections.binary_search_by_key(&id, |s| s.0) {
            Ok(i) => (self.sections[i].1, self.sections[i].2),
            Err(_) => (0, 0),
        }
    }

    #[inline]
    fn sl(&self, id: u32) -> &[u8] {
        let (o, l) = self.sec(id);
        &self.bytes()[o..o + l]
    }

    #[inline]
    fn u32s(&self, id: u32) -> &[u32] {
        let b = self.sl(id);
        assert!(b.len() % 4 == 0);
        unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u32, b.len() / 4) }
    }

    #[inline]
    fn u64s(&self, id: u32) -> &[u64] {
        let b = self.sl(id);
        assert!(b.len() % 8 == 0);
        unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u64, b.len() / 8) }
    }

    #[inline]
    fn u128s(&self, id: u32) -> &[u128] {
        let b = self.sl(id);
        assert!(b.len() % 16 == 0);
        unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u128, b.len() / 16) }
    }

    fn gram_view(&self, base: u32) -> GramView<'_> {
        let accel = self.sl(base + G_ACCEL);
        let n_slots = if SLOT_SIZE == 0 { 0 } else { accel.len() / SLOT_SIZE };
        GramView {
            gram_off: self.u32s(base + G_GRAM_OFF),
            gram_data: self.sl(base + G_GRAM_DATA),
            tri_keys: self.u32s(base + G_TRI_KEYS),
            tri_off: self.u32s(base + G_TRI_OFF),
            quad_keys: self.u32s(base + G_QUAD_KEYS),
            quad_off: self.u32s(base + G_QUAD_OFF),
            long_keys: std::array::from_fn(|li| self.u128s(base + G_LONG_SEC_BASE + (li * 2) as u32)),
            long_slots: std::array::from_fn(|li| {
                self.u32s(base + G_LONG_SEC_BASE + (li * 2 + 1) as u32)
            }),
            accel,
            bytek: self.sl(base + G_BYTEK),
            n_accel_slots: n_slots,
            byte_slot: self.u32s(base + G_BYTE_SLOT),
            bi_slot: self.u32s(base + G_BI_SLOT),
            tri_slot_keys: self.u32s(base + G_TRI_SLOT_KEYS),
            tri_slot: self.u32s(base + G_TRI_SLOT),
            quad_slot_keys: self.u32s(base + G_QUAD_SLOT_KEYS),
            quad_slot: self.u32s(base + G_QUAD_SLOT),
            ext_keys: self.sl(base + G_EXT_KEYS),
            ext_key_off: self.u32s(base + G_EXT_KEY_OFF),
            ext_off: self.u32s(base + G_EXT_OFF),
            ext_data: self.sl(base + G_EXT_DATA),
        }
    }

    pub fn view(&self) -> IndexView<'_> {
        let entries = {
            let b = self.sl(S_ENTRIES);
            assert!(b.len() % std::mem::size_of::<Entry>() == 0);
            unsafe {
                std::slice::from_raw_parts(
                    b.as_ptr() as *const Entry,
                    b.len() / std::mem::size_of::<Entry>(),
                )
            }
        };
        debug_assert_eq!(entries.len(), self.n_entries);
        IndexView {
            arena: self.sl(S_ARENA),
            arena_off: self.u32s(S_ARENA_OFF),
            entries,
            rank: self.u32s(S_RANK),
            ids: self.u32s(S_IDS),
            child_rank: self.u32s(S_CHILD_RANK),
            child_ids: self.u32s(S_CHILD_IDS),
            sorted_names: self.u32s(S_SORTED_NAMES),
            lc_sorted: self.u32s(S_LC_SORTED),
            lc_count: {
                let b = self.sl(S_LC_COUNT);
                assert!(b.len() % 8 == 0);
                unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u64, b.len() / 8) }
            },
            k_rank: self.u32s(S_K_RANK),
            k_ids: self.u32s(S_K_IDS),
            sub_count: self.u32s(S_SUB),
            ord: self.u32s(S_ORD),
            len_sorted: self.u32s(S_LEN_SORTED),
            dir_ord: self.u32s(S_DIR_ORD),
            subk: self.u32s(S_SUBK),
            py_arena: self.sl(S_PY_ARENA),
            py_off: self.u32s(S_PY_OFF),
            names_blob: self.sl(S_NAMES_BLOB),
            names_off: self.u32s(S_NAMES_OFF),
            roots: &self.roots,
            meta: &self.meta,
            gram: self.gram_view(GRAM_BASE),
            py_gram: self.gram_view(PY_GRAM_BASE),
        }
    }
}

impl Drop for MappedIndex {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.base, self.len);
        }
    }
}

// ---------------------------------------------------------------------------
// Live view: base index + overlay
// ---------------------------------------------------------------------------

/// Entry ids of one name, from the base CSR and the overlay additions.
pub struct EntryIds<'a> {
    pub a: &'a [u32],
    pub b: &'a [u32],
}

impl<'a> EntryIds<'a> {
    pub fn iter(&self) -> impl Iterator<Item = &'a u32> + '_ {
        self.a.iter().chain(self.b.iter())
    }
    pub fn is_empty(&self) -> bool {
        self.a.is_empty() && self.b.is_empty()
    }
}

/// Base index plus live overlay. This is what the query engine and the
/// watcher's diff code both work against.
#[derive(Clone, Copy)]
pub struct LiveIndex<'a> {
    pub base: IndexView<'a>,
    pub ov: &'a Overlay,
}

impl<'a> LiveIndex<'a> {
    #[inline]
    pub fn n_names(&self) -> usize {
        self.base.n_names() + self.ov.names.len()
    }

    #[inline]
    pub fn name_bytes(&self, id: u32) -> &'a [u8] {
        let bn = self.ov.base_n_names;
        if id < bn {
            self.base.name_bytes(id)
        } else {
            self.ov.name_bytes(id - bn)
        }
    }

    #[inline]
    pub fn name_str(&self, id: u32) -> &'a str {
        let bn = self.ov.base_n_names;
        if id < bn {
            self.base.name_str(id)
        } else {
            self.ov.names[(id - bn) as usize].as_ref()
        }
    }

    /// Pinyin initials of a name (empty for overlay names without CJK).
    #[inline]
    pub fn py_bytes(&self, id: u32) -> &'a [u8] {
        let bn = self.ov.base_n_names;
        if id < bn {
            self.base.py_bytes(id)
        } else {
            let local = (id - bn) as usize;
            if local < self.ov.py_off.len() {
                self.ov.py_bytes(local as u32)
            } else {
                &[]
            }
        }
    }

    #[inline]
    pub fn entries_for_name(&self, id: u32) -> EntryIds<'a> {
        let a = if id < self.ov.base_n_names {
            self.base.entries_for_name(id)
        } else {
            &[]
        };
        let b = match self.ov.extra_entries.get(&id) {
            Some(v) => v.as_slice(),
            None => &[],
        };
        EntryIds { a, b }
    }

    /// Entry by id, `None` when deleted. Overlay updates to mtime/size are
    /// applied.
    pub fn entry(&self, eid: u32) -> Option<Entry> {
        crate::overlay::live_entry(&self.base, self.ov, eid)
    }

    /// Entry by id regardless of tombstones (used to walk parent chains).
    pub fn raw_entry(&self, eid: u32) -> Entry {
        crate::overlay::raw_entry(&self.base, self.ov, eid)
    }

    /// Live entry count of (name id, kind): base per-kind CSR + overlay delta.
    #[inline]
    pub fn live_kind_count(&self, name_id: u32, kind: u8) -> i64 {
        let base = if name_id < self.ov.base_n_names {
            self.base.kind_entries(name_id, kind).len() as i64
        } else {
            0
        };
        base + self
            .ov
            .delta_kind
            .get(&((name_id as u64) << 8 | kind as u64))
            .copied()
            .unwrap_or(0)
    }

    /// Live entry count of a name id: base CSR count + overlay delta.
    #[inline]
    pub fn live_count(&self, name_id: u32) -> i64 {
        let base = if name_id < self.ov.base_n_names {
            self.base.base_count(name_id) as i64
        } else {
            0
        };
        base + self.ov.delta.get(&name_id).copied().unwrap_or(0)
    }

    pub fn path_of(&self, eid: u32) -> String {
        let mut parts: Vec<&str> = Vec::with_capacity(8);
        let mut e = self.raw_entry(eid);
        let root = self.base.roots[e.root as usize].as_str();
        loop {
            parts.push(self.name_str(e.name));
            if e.parent == NO_PARENT {
                break;
            }
            e = self.raw_entry(e.parent);
        }
        let mut out = String::with_capacity(64);
        if root != "/" {
            out.push_str(root);
        }
        for p in parts.iter().rev() {
            out.push('/');
            out.push_str(p);
        }
        out
    }

    /// Base arena + overlay arena scanned in one go (legacy fallback path).
    pub fn scan_arena(&self, needle: &[u8], out: &mut Vec<u32>) {
        self.base.scan_arena(needle, out);
        let bn = self.ov.base_n_names;
        let arena = &self.ov.arena;
        if arena.is_empty() || needle.is_empty() || needle.len() > arena.len() {
            return;
        }
        let finder = memchr::memmem::Finder::new(needle);
        for o in finder.find_iter(arena) {
            let local = self.ov.arena_off.partition_point(|&x| x as usize <= o) - 1;
            let id = bn + local as u32;
            if out.last() != Some(&id) {
                out.push(id);
            }
        }
    }

    /// Live children of `pid` (base CSR + overlay additions), filtered to
    /// `root` and to non-deleted entries. Returns `(name_id, entry_id)`.
    pub fn live_children(&self, pid: u32, root: u16) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        for &eid in self.base.base_children(pid) {
            if let Some(e) = self.entry(eid) {
                if e.root == root && e.parent == pid {
                    out.push((e.name, eid));
                }
            }
        }
        if let Some(v) = self.ov.children_added.get(&pid) {
            for &eid in v {
                if let Some(e) = self.entry(eid) {
                    if e.root == root {
                        out.push((e.name, eid));
                    }
                }
            }
        }
        out
    }

    /// Exact name lookup across base and overlay; returns the global name id.
    pub fn lookup_name(&self, bytes: &[u8]) -> Option<u32> {
        if let Some(id) = self.base.lookup_name(bytes) {
            return Some(id);
        }
        let b: &[u8] = bytes;
        self.ov.lookup_local(b).map(|l| self.ov.base_n_names + l)
    }
}
