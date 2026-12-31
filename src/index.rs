//! Index storage.
//!
//! The index is a single flat file made of parallel arrays:
//!
//! ```text
//! arena        all unique names, ASCII-lowercased, NUL-terminated  (SIMD scan)
//! arena_off    [u32; n_names + 1]   start offset of each name in `arena`
//! entries      [Entry; n_entries]   fixed 24-byte records
//! rank         [u32; n_names + 1]   CSR offsets: entries of name n at
//! ids          [u32; n_entries]     ids[rank[n]..rank[n + 1]]
//! names_blob   all unique names, original case, NUL-terminated  (display)
//! names_off    [u32; n_names + 1]
//! roots        NUL-separated absolute paths, one per indexed root
//! ```
//!
//! In memory the same layout is expressed as [`IndexView`] (slices); on disk it
//! is written verbatim and mapped read-only, so a restart costs one `mmap`
//! instead of a crawl.

use std::ffi::c_void;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::Arc;

use crate::crawl::{CrawlOpts, CrawlResult, NO_PARENT};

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
#[derive(Clone)]
pub struct IndexView<'a> {
    pub arena: &'a [u8],
    pub arena_off: &'a [u32],
    pub entries: &'a [Entry],
    pub rank: &'a [u32],
    pub ids: &'a [u32],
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

    /// Original-case name for display.
    #[inline]
    pub fn name_str(&self, id: u32) -> &'a str {
        let a = self.names_off[id as usize] as usize;
        let b = self.names_off[id as usize + 1] as usize;
        // Names were lossily converted to UTF-8 at crawl time.
        unsafe { std::str::from_utf8_unchecked(&self.names_blob[a..b - 1]) }
    }

    #[inline]
    pub fn entries_for_name(&self, id: u32) -> &'a [u32] {
        let a = self.rank[id as usize] as usize;
        let b = self.rank[id as usize + 1] as usize;
        &self.ids[a..b]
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

    /// Unique name ids in `arena` whose lowercased bytes contain `needle`,
    /// found with a SIMD substring search over the flat buffer.
    pub fn scan_arena(&self, needle: &[u8], out: &mut Vec<u32>) {
        out.clear();
        if needle.is_empty() || needle.len() > self.arena.len() {
            return;
        }
        let finder = memchr::memmem::Finder::new(needle);
        for o in finder.find_iter(self.arena) {
            let id = self.arena_off.partition_point(|&x| x as usize <= o) - 1;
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
        let mut names_blob = Vec::with_capacity(names.len() * 20);
        let mut names_off = Vec::with_capacity(names.len() + 1);
        for n in &names {
            arena_off.push(arena.len() as u32);
            arena.extend(n.as_bytes().iter().map(|b| b.to_ascii_lowercase()));
            arena.push(0);

            names_off.push(names_blob.len() as u32);
            names_blob.extend_from_slice(n.as_bytes());
            names_blob.push(0);
        }
        arena_off.push(arena.len() as u32);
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

const MAGIC: &[u8; 8] = b"MEIDX1\0\0";
const HEADER_LEN: usize = 176;
const VERSION: u32 = 1;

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
    /// Serialize to `path` atomically (temp file + rename).
    pub fn save(&self, path: &std::path::Path) -> io::Result<()> {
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
        let off_names_blob = align8(off_ids + self.ids.len() * 4);
        let off_names_off = align8(off_names_blob + self.names_blob.len());
        let total = off_names_off + self.names_off.len() * 4;
        let _ = roots_len;

        let mut buf = vec![0u8; total];
        buf[0..8].copy_from_slice(MAGIC);
        put_u64(&mut buf, 8, self.entries.len() as u64);
        put_u64(&mut buf, 16, (self.arena_off.len() - 1) as u64);
        put_u64(&mut buf, 24, self.arena.len() as u64);
        put_u64(&mut buf, 32, self.names_blob.len() as u64);
        put_u64(&mut buf, 40, self.meta.built_at);
        put_u64(&mut buf, 48, self.meta.crawl_nanos);
        put_u64(&mut buf, 56, self.meta.dirs);
        put_u64(&mut buf, 64, self.meta.files);
        put_u64(&mut buf, 72, self.meta.links);
        put_u64(&mut buf, 80, self.meta.other);
        put_u64(&mut buf, 88, self.meta.unreadable);
        put_u32(&mut buf, 96, roots_count);
        put_u32(&mut buf, 100, roots_len);
        put_u32(&mut buf, 104, self.meta.threads);
        put_u32(&mut buf, 108, VERSION);
        put_u64(&mut buf, 112, off_arena as u64);
        put_u64(&mut buf, 120, off_arena_off as u64);
        put_u64(&mut buf, 128, off_entries as u64);
        put_u64(&mut buf, 136, off_rank as u64);
        put_u64(&mut buf, 144, off_ids as u64);
        put_u64(&mut buf, 152, off_names_blob as u64);
        put_u64(&mut buf, 160, off_names_off as u64);
        put_u64(&mut buf, 168, HEADER_LEN as u64);

        buf[HEADER_LEN..HEADER_LEN + roots_blob.len()].copy_from_slice(&roots_blob);
        buf[off_arena..off_arena + self.arena.len()].copy_from_slice(&self.arena);
        let dst = &mut buf[off_arena_off..off_arena_off + self.arena_off.len() * 4];
        for (i, v) in self.arena_off.iter().enumerate() {
            dst[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let dst = &mut buf[off_entries..off_entries + self.entries.len() * 24];
        for (i, e) in self.entries.iter().enumerate() {
            let o = i * 24;
            put_u32(dst, o, e.name);
            put_u32(dst, o + 4, e.parent);
            put_u32(dst, o + 8, e.mtime);
            dst[o + 12..o + 14].copy_from_slice(&e.root.to_le_bytes());
            dst[o + 14] = e.kind;
            dst[o + 15] = e.flags;
            put_u64(dst, o + 16, e.size);
        }
        let dst = &mut buf[off_rank..off_rank + self.rank.len() * 4];
        for (i, v) in self.rank.iter().enumerate() {
            dst[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        let dst = &mut buf[off_ids..off_ids + self.ids.len() * 4];
        for (i, v) in self.ids.iter().enumerate() {
            dst[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        buf[off_names_blob..off_names_blob + self.names_blob.len()].copy_from_slice(&self.names_blob);
        let dst = &mut buf[off_names_off..off_names_off + self.names_off.len() * 4];
        for (i, v) in self.names_off.iter().enumerate() {
            dst[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }

        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &buf)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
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
        IndexView {
            arena: &b[self.off_arena..self.off_arena + self.arena_len],
            arena_off: as_u32_slice(&b[self.off_arena_off..self.off_arena_off + (self.n_names + 1) * 4]),
            entries: as_entry_slice(
                &b[self.off_entries..self.off_entries + self.n_entries * std::mem::size_of::<Entry>()],
            ),
            rank: as_u32_slice(&b[self.off_rank..self.off_rank + (self.n_names + 1) * 4]),
            ids: as_u32_slice(&b[self.off_ids..self.off_ids + self.n_entries * 4]),
            names_blob: &b[self.off_names_blob..self.off_names_blob + self.names_len],
            names_off: as_u32_slice(
                &b[self.off_names_off..self.off_names_off + (self.n_names + 1) * 4],
            ),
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

/// Keep `Arc` in scope for callers that still hold interned names.
#[allow(dead_code)]
fn _arc_unused(_: Arc<str>) {}
