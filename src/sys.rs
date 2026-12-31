//! Self-contained binding to macOS `getattrlistbulk(2)`.
//!
//! Layout of a bulk record (verified against `man 2 getattrlistbulk` and
//! `man 2 getattrlist`, and pinned down by the `verify` sub-command):
//!
//! ```text
//! u32 length            // total bytes of this record, 8-byte aligned
//! attribute_set_t ret   // 20 bytes: which attrs actually follow
//! u32 error             // only if ATTR_CMN_ERROR was requested
//! attrreference_t name  // only if ATTR_CMN_NAME

//! u32 objtype           // ATTR_CMN_OBJTYPE
//! timespec modtime      // ATTR_CMN_MODTIME
//! u64 fileid            // ATTR_CMN_FILEID
//! u32 entrycount        // ATTR_DIR_ENTRYCOUNT   (dirattr)
//! i64 datalength        // ATTR_FILE_DATALENGTH  (fileattr)
//! ```
//!
//! All attributes are 4-byte aligned, 64-bit ones included. Variable length
//! payloads (the file name) live inside the same record and are addressed by
//! `attrreference.attr_dataoffset`, which is relative to the attrreference
//! field itself.

use std::io;
use std::os::fd::RawFd;

use libc::{c_int, c_void, size_t};

const ATTR_BIT_MAP_COUNT: u16 = 5;

const ATTR_CMN_NAME: u32 = 0x0000_0001;
const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
const ATTR_CMN_FILEID: u32 = 0x0200_0000;
const ATTR_CMN_ERROR: u32 = 0x2000_0000;
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
const ATTR_DIR_ENTRYCOUNT: u32 = 0x0000_0002;
const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;

/// Fill in requested-but-unsupported attributes with defaults so the record
/// layout is fixed regardless of object type.
const FSOPT_PACK_INVAL_ATTRS: u64 = 0x0000_0008;

/// 256 KiB: ~2k records (with names) per syscall.
const BUF_BYTES: usize = 256 * 1024;

#[repr(C)]
#[derive(Clone, Copy)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

const ATTRS: AttrList = AttrList {
    bitmapcount: ATTR_BIT_MAP_COUNT,
    reserved: 0,
    commonattr: ATTR_CMN_RETURNED_ATTRS
        | ATTR_CMN_NAME
        | ATTR_CMN_OBJTYPE
        | ATTR_CMN_MODTIME
        | ATTR_CMN_FILEID
        | ATTR_CMN_ERROR,
    volattr: 0,
    dirattr: ATTR_DIR_ENTRYCOUNT,
    fileattr: ATTR_FILE_DATALENGTH,
    forkattr: 0,
};

extern "C" {
    fn getattrlistbulk(
        dirfd: c_int,
        attrs: *const AttrList,
        attr_buf: *mut c_void,
        attr_buf_size: size_t,
        options: u64,
    ) -> c_int;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Symlink,
    Other,
}

impl Kind {
    #[inline]
    fn from_objtype(t: u32) -> Kind {
        // sys/vnode.h: VREG 1, VDIR 2, VBLK 3, VCHR 4, VLNK 5, VSOCK 6, VFIFO 7
        match t {
            2 => Kind::Dir,
            1 => Kind::File,
            5 => Kind::Symlink,
            _ => Kind::Other,
        }
    }
}

/// One directory entry as handed to the visitor. `name` is a borrowed slice
/// into the reader's buffer, valid for the duration of the callback only.
pub struct BulkEntry<'a> {
    pub name: &'a [u8],
    pub kind: Kind,
    pub size: u64,
    pub mtime: i64,
    pub fileid: u64,
    /// For directories: does it contain at least one entry? Lets the crawler
    /// skip the `open(2)` for leaf directories.
    pub has_children: bool,
}

/// Reusable read buffer. One per crawl thread.
pub struct BulkReader {
    buf: Vec<u64>,
}

impl Default for BulkReader {
    fn default() -> Self {
        Self::new()
    }
}

impl BulkReader {
    pub fn new() -> Self {
        let words = BUF_BYTES.div_ceil(8);
        BulkReader {
            buf: vec![0u64; words],
        }
    }

    /// Enumerate `dirfd` to exhaustion, invoking `visit` for every usable
    /// entry. Returns the number of raw entries the kernel produced.
    pub fn read_dir<F: FnMut(&BulkEntry<'_>)>(&mut self, dirfd: RawFd, mut visit: F) -> io::Result<u64> {
        let mut total = 0u64;
        loop {
            let n = unsafe {
                getattrlistbulk(
                    dirfd,
                    &ATTRS,
                    self.buf.as_mut_ptr() as *mut c_void,
                    BUF_BYTES as size_t,
                    FSOPT_PACK_INVAL_ATTRS,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Ok(total);
            }
            total += n as u64;
            let bytes =
                unsafe { std::slice::from_raw_parts(self.buf.as_ptr() as *const u8, BUF_BYTES) };
            let mut off = 0usize;
            for _ in 0..n {
                let len = read_u32(bytes, off) as usize;
                // Defensive: a malformed length would loop forever or panic.
                if len < 28 || off + len > BUF_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "getattrlistbulk returned a malformed record",
                    ));
                }
                let rec = &bytes[off..off + len];
                if let Some(entry) = parse_record(rec) {
                    visit(&entry);
                }
                off += len;
            }
        }
    }
}

fn parse_record<'a>(rec: &'a [u8]) -> Option<BulkEntry<'a>> {
    let ret_common = read_u32(rec, 4);
    let ret_dir = read_u32(rec, 12);
    let ret_file = read_u32(rec, 16);

    let mut p = 24usize; // 4 (len) + 20 (attribute_set_t)

    let mut error = 0u32;
    if ret_common & ATTR_CMN_ERROR != 0 {
        error = read_u32(rec, p);
        p += 4;
    }

    let mut name: &[u8] = &[];
    if ret_common & ATTR_CMN_NAME != 0 {
        let data_off = read_i32(rec, p);
        let data_len = read_u32(rec, p + 4) as usize;
        let field_at = p;
        p += 8;
        let start = field_at as i64 + data_off as i64;
        if start >= 0 {
            let start = start as usize;
            let end = start.saturating_add(data_len).min(rec.len());
            if start < end {
                let mut s = &rec[start..end];
                if s.last() == Some(&0) {
                    s = &s[..s.len() - 1];
                }
                name = s;
            }
        }
    }

    let mut kind = Kind::Other;
    if ret_common & ATTR_CMN_OBJTYPE != 0 {
        kind = Kind::from_objtype(read_u32(rec, p));
        p += 4;
    }

    let mut mtime = 0i64;
    if ret_common & ATTR_CMN_MODTIME != 0 {
        mtime = read_i64(rec, p);
        p += 16; // struct timespec { tv_sec, tv_nsec }
    }

    let mut fileid = 0u64;
    if ret_common & ATTR_CMN_FILEID != 0 {
        fileid = read_u64(rec, p);
        p += 8;
    }

    let mut has_children = true;
    if ret_dir & ATTR_DIR_ENTRYCOUNT != 0 {
        has_children = read_u32(rec, p) > 0;
        p += 4;
    }

    let mut size = 0u64;
    if ret_file & ATTR_FILE_DATALENGTH != 0 {
        size = read_i64(rec, p).max(0) as u64;
        p += 8;
    }
    let _ = p;

    if error != 0 || name.is_empty() {
        return None;
    }

    Some(BulkEntry {
        name,
        kind,
        size: if kind == Kind::File { size } else { 0 },
        mtime,
        fileid,
        has_children,
    })
}

#[inline]
fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn read_i32(b: &[u8], off: usize) -> i32 {
    read_u32(b, off) as i32
}

#[inline]
fn read_u64(b: &[u8], off: usize) -> u64 {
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

#[inline]
fn read_i64(b: &[u8], off: usize) -> i64 {
    read_u64(b, off) as i64
}
