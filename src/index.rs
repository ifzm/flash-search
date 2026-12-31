//! Index storage.
//!
//! The index is a single flat file made of parallel arrays:
//!
//! ```text
//! arena         all unique names, ASCII-lowercased, NUL-terminated  (SIMD scan)
//! arena_off     [u32; n_names + 1]   start offset of each name in `arena`
//! entries       [Entry; n_entries]   fixed 24-byte records
//! rank          [u32; n_names + 1]   CSR offsets: entries of name n at
//! ids           [u32; n_entries]     ids[rank[n]..rank[n + 1]]
//! child_rank    [u32; n_entries + 2] CSR offsets by parent id; the group for
//! child_ids     [u32; n_entries]     root children (parent == NO_PARENT) sits
//!                                    at slot n_entries
//! sorted_names  [u32; n_names]       name ids sorted by bytes (binary search)
//! names_blob    all unique names, original case, NUL-terminated  (display)
//! names_off     [u32; n_names + 1]
//! roots         NUL-separated absolute paths, one per indexed root
//! ```
//!
//! In memory the same layout is expressed as [`IndexView`] (slices); on disk it
//! is written verbatim and mapped read-only, so a restart costs one `mmap`
//! instead of a crawl. [`LiveIndex`] layers an in-memory [`Overlay`] on top so
//! the watcher can apply changes without touching the mapped pages.

use std::ffi::c_void;
use std::io;
use std::os::fd::AsRawFd;

pub use crate::crawl::NO_PARENT;
use crate::crawl::{CrawlOpts, CrawlResult};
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
    /// Pinyin initials (ASCII lowercase), NUL-terminated, one entry per name.
    pub py_arena: &'a [u8],
    pub py_off: &'a [u32],
    pub names_blob: &'a [u8],
    pub names_off: &'a [u32],
    pub roots: &'a [String],
    pub meta: &'a IndexMeta,
}

impl<'a> IndexView<'a> {
    #[inline]
    pub fn n_names(&self) -> usize {
        self.arena_off.len() - 1
    }

    /// Lowercased name bytes (what the query engine scans).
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

    /// Original-case name for display.
    #[inline]
    pub fn name_str(&self, id: u32) -> &'a str {
        let a = self.names_off[id as usize] as usize;
        let b = self.names_off[id as usize + 1] as usize;
        // Names were lossily converted to UTF-8 at crawl time.
        unsafe { std::str::from_utf8_unchecked(&self.names_blob[a..b - 1]) }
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

    /// Live base entries whose parent is `pid`. For `pid == NO_PARENT` the
    /// result mixes roots, so the caller must filter on `root`.
    #[inline]
    pub fn base_children(&self, pid: u32) -> &'a [u32] {
        let n = self.entries.len();
        let g = if pid == NO_PARENT { n } else { pid as usize };
        if g + 1 >= self.child_rank.len() {
            return &[];
        }
        let a = self.child_rank[g] as usize;
        let b = self.child_rank[g + 1] as usize;
        &self.child_ids[a..b]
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
    /// search over the flat buffer.
    pub fn scan_arena(&self, needle: &[u8], out: &mut Vec<u32>) {
        out.clear();
        if needle.is_empty() || needle.len() > self.arena.len() {
            return;
        }
        let offs = self.arena_off;
        let n_names = offs.len() - 1;
        let finder = memchr::memmem::Finder::new(needle);
        // Matches arrive in ascending offset order; advance the name index
        // linearly instead of binary-searching per match.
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
    pub py_arena: Vec<u8>,
    pub py_off: Vec<u32>,
    pub names_blob: Vec<u8>,
    pub names_off: Vec<u32>,
    pub roots: Vec<String>,
    pub meta: IndexMeta,
}

impl BuiltIndex {
    pub fn build(roots: &[String], opts: &CrawlOpts) -> BuiltIndex {
        let res = crate::crawl::crawl(roots, opts);
        Self::from_crawl(roots.to_vec(), res)
    }

    pub fn from_crawl(roots: Vec<String>, res: CrawlResult) -> BuiltIndex {
        let CrawlResult {
            entries,
            names,
            stats,
        } = res;

        let mut arena = Vec::with_capacity(names.len() * 20);
        let mut arena_off = Vec::with_capacity(names.len() + 1);
        let mut py_arena: Vec<u8> = Vec::new();
        let mut py_off: Vec<u32> = Vec::with_capacity(names.len() + 1);
        let mut names_blob = Vec::with_capacity(names.len() * 20);
        let mut names_off = Vec::with_capacity(names.len() + 1);
        for n in &names {
            arena_off.push(arena.len() as u32);
            // Lowercased copy: the query engine scans this one flat buffer
            // case-insensitively with SIMD; display names keep their case.
            arena.extend(n.as_bytes().iter().map(|b| b.to_ascii_lowercase()));
            arena.push(0);

            py_off.push(py_arena.len() as u32);
            py_arena.extend_from_slice(&crate::overlay::pinyin_initials(n));
            py_arena.push(0);

            names_off.push(names_blob.len() as u32);
            names_blob.extend_from_slice(n.as_bytes());
            names_blob.push(0);
        }
        arena_off.push(arena.len() as u32);
        py_off.push(py_arena.len() as u32);
        names_off.push(names_blob.len() as u32);
        drop(names);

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

        // Name ids sorted by original bytes, for exact lookups.
        let mut sorted_names: Vec<u32> = (0..n_names as u32).collect();
        {
            let blob = &names_blob;
            let offs = &names_off;
            let name = |id: u32| -> &[u8] {
                let a = offs[id as usize] as usize;
                let b = offs[id as usize + 1] as usize;
                &blob[a..b - 1]
            };
            sorted_names.sort_unstable_by(|&a, &b| name(a).cmp(name(b)));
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
            py_arena,
            py_off,
            names_blob,
            names_off,
            roots,
            meta,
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
            py_arena: &self.py_arena,
            py_off: &self.py_off,
            names_blob: &self.names_blob,
            names_off: &self.names_off,
            roots: &self.roots,
            meta: &self.meta,
        }
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// File format
// ---------------------------------------------------------------------------

const MAGIC: &[u8; 8] = b"MEIDX3\0\0";
const HEADER_LEN: usize = 224;
const VERSION: u32 = 3;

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

impl BuiltIndex {
    /// Serialize to `path` atomically (temp file + rename). Sections are
    /// streamed straight to the file so no second copy of the index has to be
    /// materialised in memory (that copy used to cost ~200MB at peak).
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
        let roots_count = self.roots.len() as u32;
        let roots_len = roots_blob.len() as u32;

        let off_arena = align8(HEADER_LEN + roots_blob.len());
        let off_arena_off = align8(off_arena + self.arena.len());
        let off_entries = align8(off_arena_off + self.arena_off.len() * 4);
        let off_rank = align8(off_entries + self.entries.len() * std::mem::size_of::<Entry>());
        let off_ids = align8(off_rank + self.rank.len() * 4);
        let off_child_rank = align8(off_ids + self.ids.len() * 4);
        let off_child_ids = align8(off_child_rank + self.child_rank.len() * 4);
        let off_sorted_names = align8(off_child_ids + self.child_ids.len() * 4);
        let off_py_arena = align8(off_sorted_names + self.sorted_names.len() * 4);
        let off_py_off = align8(off_py_arena + self.py_arena.len());
        let off_names_blob = align8(off_py_off + self.py_off.len() * 4);
        let off_names_off = align8(off_names_blob + self.names_blob.len());

        let mut header = vec![0u8; HEADER_LEN];
        header[0..8].copy_from_slice(MAGIC);
        put_u64(&mut header, 8, self.entries.len() as u64);
        put_u64(&mut header, 16, (self.arena_off.len() - 1) as u64);
        put_u64(&mut header, 24, self.arena.len() as u64);
        put_u64(&mut header, 32, self.names_blob.len() as u64);
        put_u64(&mut header, 40, self.meta.built_at);
        put_u64(&mut header, 48, self.meta.crawl_nanos);
        put_u64(&mut header, 56, self.meta.dirs);
        put_u64(&mut header, 64, self.meta.files);
        put_u64(&mut header, 72, self.meta.links);
        put_u64(&mut header, 80, self.meta.other);
        put_u64(&mut header, 88, self.meta.unreadable);
        put_u32(&mut header, 96, roots_count);
        put_u32(&mut header, 100, roots_len);
        put_u32(&mut header, 104, self.meta.threads);
        put_u32(&mut header, 108, VERSION);
        put_u64(&mut header, 112, off_arena as u64);
        put_u64(&mut header, 120, off_arena_off as u64);
        put_u64(&mut header, 128, off_entries as u64);
        put_u64(&mut header, 136, off_rank as u64);
        put_u64(&mut header, 144, off_ids as u64);
        put_u64(&mut header, 152, off_names_blob as u64);
        put_u64(&mut header, 160, off_names_off as u64);
        put_u64(&mut header, 168, HEADER_LEN as u64);
        put_u64(&mut header, 176, off_child_rank as u64);
        put_u64(&mut header, 184, off_child_ids as u64);
        put_u64(&mut header, 192, off_sorted_names as u64);
        put_u64(&mut header, 200, off_py_arena as u64);
        put_u64(&mut header, 208, off_py_off as u64);
        put_u64(&mut header, 216, self.py_arena.len() as u64);

        let tmp = path.with_extension("tmp");
        let file = std::fs::File::create(&tmp)?;
        let mut w = BufWriter::with_capacity(1 << 20, file);
        let mut pos: usize = 0;

        w.write_all(&header)?;
        pos += HEADER_LEN;
        w.write_all(&roots_blob)?;
        pos += roots_blob.len();

        put_padded(&mut w, &mut pos, off_arena, &self.arena)?;
        put_padded(&mut w, &mut pos, off_arena_off, u32_bytes(&self.arena_off))?;
        // Entry is #[repr(C)] with no padding: name/parent/mtime, root/kind/flags, size.
        let ebytes = unsafe {
            std::slice::from_raw_parts(
                self.entries.as_ptr() as *const u8,
                self.entries.len() * std::mem::size_of::<Entry>(),
            )
        };
        put_padded(&mut w, &mut pos, off_entries, ebytes)?;
        put_padded(&mut w, &mut pos, off_rank, u32_bytes(&self.rank))?;
        put_padded(&mut w, &mut pos, off_ids, u32_bytes(&self.ids))?;
        put_padded(&mut w, &mut pos, off_child_rank, u32_bytes(&self.child_rank))?;
        put_padded(&mut w, &mut pos, off_child_ids, u32_bytes(&self.child_ids))?;
        put_padded(&mut w, &mut pos, off_sorted_names, u32_bytes(&self.sorted_names))?;
        put_padded(&mut w, &mut pos, off_py_arena, &self.py_arena)?;
        put_padded(&mut w, &mut pos, off_py_off, u32_bytes(&self.py_off))?;
        put_padded(&mut w, &mut pos, off_names_blob, &self.names_blob)?;
        put_padded(&mut w, &mut pos, off_names_off, u32_bytes(&self.names_off))?;

        let file = w.into_inner().map_err(|e| e.into_error())?;
        file.sync_data().ok();
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Write `bytes` at absolute file offset `target`, zero-padding the gap
/// (always < 8 bytes because sections are 8-byte aligned).
fn put_padded(w: &mut impl io::Write, pos: &mut usize, target: usize, bytes: &[u8]) -> io::Result<()> {
    if target > *pos {
        let pad = target - *pos;
        debug_assert!(pad <= 8);
        w.write_all(&[0u8; 8][..pad])?;
        *pos = target;
    }
    w.write_all(bytes)?;
    *pos += bytes.len();
    Ok(())
}

#[inline]
fn u32_bytes(v: &[u32]) -> &[u8] {
    // Little-endian host: the in-memory representation is the file format.
    debug_assert!(cfg!(target_endian = "little"));
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 4) }
}


/// Read-only memory map of a persisted index.
pub struct MappedIndex {
    base: *mut c_void,
    len: usize,
    meta: IndexMeta,
    roots: Vec<String>,
    off_arena: usize,
    off_arena_off: usize,
    off_entries: usize,
    off_rank: usize,
    off_ids: usize,
    off_child_rank: usize,
    off_child_ids: usize,
    off_sorted_names: usize,
    off_py_arena: usize,
    off_py_off: usize,
    py_arena_len: usize,
    off_names_blob: usize,
    off_names_off: usize,
    n_entries: usize,
    n_names: usize,
    arena_len: usize,
    names_len: usize,
}

// The mapping is immutable for the lifetime of the struct.
unsafe impl Send for MappedIndex {}
unsafe impl Sync for MappedIndex {}

impl MappedIndex {
    pub fn open(path: &std::path::Path) -> io::Result<MappedIndex> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len() as usize;
        if len < HEADER_LEN {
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
        let bytes = unsafe { std::slice::from_raw_parts(base as *const u8, len) };
        if &bytes[0..8] != MAGIC {
            unsafe { libc::munmap(base, len) };
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
        }
        if get_u32(bytes, 108) != VERSION {
            unsafe { libc::munmap(base, len) };
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad version"));
        }
        let roots_count = get_u32(bytes, 96) as usize;
        let roots_off = get_u64(bytes, 168) as usize;
        let roots_len = get_u32(bytes, 100) as usize;
        let roots = bytes[roots_off..roots_off + roots_len]
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .take(roots_count)
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();

        Ok(MappedIndex {
            base,
            len,
            meta: IndexMeta {
                built_at: get_u64(bytes, 40),
                crawl_nanos: get_u64(bytes, 48),
                dirs: get_u64(bytes, 56),
                files: get_u64(bytes, 64),
                links: get_u64(bytes, 72),
                other: get_u64(bytes, 80),
                unreadable: get_u64(bytes, 88),
                threads: get_u32(bytes, 104),
            },
            roots,
            off_arena: get_u64(bytes, 112) as usize,
            off_arena_off: get_u64(bytes, 120) as usize,
            off_entries: get_u64(bytes, 128) as usize,
            off_rank: get_u64(bytes, 136) as usize,
            off_ids: get_u64(bytes, 144) as usize,
            off_names_blob: get_u64(bytes, 152) as usize,
            off_names_off: get_u64(bytes, 160) as usize,
            off_child_rank: get_u64(bytes, 176) as usize,
            off_child_ids: get_u64(bytes, 184) as usize,
            off_sorted_names: get_u64(bytes, 192) as usize,
            off_py_arena: get_u64(bytes, 200) as usize,
            off_py_off: get_u64(bytes, 208) as usize,
            py_arena_len: get_u64(bytes, 216) as usize,
            n_entries: get_u64(bytes, 8) as usize,
            n_names: get_u64(bytes, 16) as usize,
            arena_len: get_u64(bytes, 24) as usize,
            names_len: get_u64(bytes, 32) as usize,
        })
    }

    pub fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.base as *const u8, self.len) }
    }

    pub fn view(&self) -> IndexView<'_> {
        let b = self.bytes();
        let n = self.n_names;
        let e = self.n_entries;
        IndexView {
            arena: &b[self.off_arena..self.off_arena + self.arena_len],
            arena_off: as_u32_slice(&b[self.off_arena_off..self.off_arena_off + (n + 1) * 4]),
            entries: as_entry_slice(
                &b[self.off_entries..self.off_entries + e * std::mem::size_of::<Entry>()],
            ),
            rank: as_u32_slice(&b[self.off_rank..self.off_rank + (n + 1) * 4]),
            ids: as_u32_slice(&b[self.off_ids..self.off_ids + e * 4]),
            child_rank: as_u32_slice(&b[self.off_child_rank..self.off_child_rank + (e + 2) * 4]),
            child_ids: as_u32_slice(&b[self.off_child_ids..self.off_child_ids + e * 4]),
            sorted_names: as_u32_slice(&b[self.off_sorted_names..self.off_sorted_names + n * 4]),
            py_arena: &b[self.off_py_arena..self.off_py_arena + self.py_arena_len],
            py_off: as_u32_slice(&b[self.off_py_off..self.off_py_off + (n + 1) * 4]),
            names_blob: &b[self.off_names_blob..self.off_names_blob + self.names_len],
            names_off: as_u32_slice(&b[self.off_names_off..self.off_names_off + (n + 1) * 4]),
            roots: &self.roots,
            meta: &self.meta,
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

fn as_u32_slice(b: &[u8]) -> &[u32] {
    assert!(b.len() % 4 == 0);
    // The on-disk layout is little-endian and 8-byte aligned, so a borrowed
    // slice is valid on every platform this ships for.
    unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u32, b.len() / 4) }
}

fn as_entry_slice(b: &[u8]) -> &[Entry] {
    assert!(b.len() % std::mem::size_of::<Entry>() == 0);
    unsafe {
        std::slice::from_raw_parts(
            b.as_ptr() as *const Entry,
            b.len() / std::mem::size_of::<Entry>(),
        )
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

    /// Base arena + overlay arena scanned in one go.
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
