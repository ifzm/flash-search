//! In-memory overlay of index changes (additions, deletions, mtime/size
//! updates) plus the append-only journal that makes them survive a restart.
//!
//! The base index is immutable (a mapped file). Everything the watcher learns
//! afterwards lands here. Names added at runtime live in the overlay's own
//! arena; overlay entries get ids starting at `base_n_entries`; deletions are
//! tombstones in bitsets.

use std::collections::HashMap;
use std::sync::Arc;

use crate::index::{Entry, IndexView};

/// Initial letters of the CJK characters in `name`, in order, ASCII lowercase
/// (e.g. "设计报告" -> "sjbg"). Non-CJK characters contribute nothing.
pub fn pinyin_initials(name: &str) -> Vec<u8> {
    use pinyin::ToPinyin;
    let mut out = Vec::new();
    for ch in name.chars() {
        if !ch.is_ascii() {
            if let Some(p) = ch.to_pinyin() {
                out.extend_from_slice(p.first_letter().as_bytes());
            }
        }
    }
    out
}

/// Number of overlay names is capped far below 4G by `u32`; the delta is what
/// matters.
#[derive(Default)]
pub struct Overlay {
    pub base_n_entries: u32,
    pub base_n_names: u32,
    /// Overlay-local name table (original case).
    pub names: Vec<Arc<str>>,
    pub name_map: HashMap<Arc<str>, u32>,
    /// Lowercased overlay names, NUL-terminated, for SIMD scanning.
    pub arena: Vec<u8>,
    pub arena_off: Vec<u32>,
    /// Pinyin initials of overlay names, same layout as `arena`.
    pub py_arena: Vec<u8>,
    pub py_off: Vec<u32>,
    /// Overlay entries; global id = base_n_entries + index.
    pub entries: Vec<Entry>,
    /// Global name id -> overlay entry ids carrying that name.
    pub extra_entries: HashMap<u32, Vec<u32>>,
    /// Tombsones over base entries / overlay entries.
    pub deleted_base: Vec<u64>,
    pub deleted_added: Vec<u64>,
    /// Updated mtime/size for base entries.
    pub updated: HashMap<u32, (u32, u64)>,
    /// parent id -> overlay entry ids created under it (any parent kind).
    pub children_added: HashMap<u32, Vec<u32>>,
    /// Live-entry count change per name id relative to the base index
    /// (overlay additions minus tombstones). Query totals use it to stay exact.
    pub delta: HashMap<u32, i64>,
    /// Same delta keyed by (name id << 8 | kind) for kind-filtered totals.
    pub delta_kind: HashMap<u64, i64>,
}

impl Overlay {
    pub fn new(base_n_entries: u32, base_n_names: u32) -> Overlay {
        Overlay {
            base_n_entries,
            base_n_names,
            names: Vec::new(),
            name_map: HashMap::new(),
            arena: Vec::new(),
            arena_off: Vec::new(),
            py_arena: Vec::new(),
            py_off: Vec::new(),
            entries: Vec::new(),
            extra_entries: HashMap::new(),
            deleted_base: vec![0u64; (base_n_entries as usize).div_ceil(64)],
            deleted_added: Vec::new(),
            updated: HashMap::new(),
            children_added: HashMap::new(),
            delta: HashMap::new(),
            delta_kind: HashMap::new(),
        }
    }

    pub fn lookup_local(&self, bytes: &[u8]) -> Option<u32> {
        let s = std::str::from_utf8(bytes).ok()?;
        self.name_map.get(s).copied()
    }

    /// Pinyin initials of an overlay name.
    #[inline]
    pub fn py_bytes(&self, local: u32) -> &[u8] {
        let a = self.py_off[local as usize] as usize;
        let b = if (local as usize + 1) < self.py_off.len() {
            self.py_off[local as usize + 1] as usize
        } else {
            self.py_arena.len()
        };
        &self.py_arena[a..b - 1]
    }

    #[inline]
    pub fn name_bytes(&self, local: u32) -> &[u8] {
        let a = self.arena_off[local as usize] as usize;
        let b = if (local as usize + 1) < self.arena_off.len() {
            self.arena_off[local as usize + 1] as usize
        } else {
            self.arena.len()
        };
        &self.arena[a..b - 1]
    }

    /// Intern a name that is not in the base index. Returns the global name id.
    fn intern_new(&mut self, bytes: &[u8]) -> u32 {
        let owned: Arc<str> = match std::str::from_utf8(bytes) {
            Ok(s) => Arc::from(s),
            Err(_) => Arc::from(String::from_utf8_lossy(bytes).into_owned()),
        };
        if let Some(&l) = self.name_map.get(&owned) {
            return self.base_n_names + l;
        }
        let local = self.names.len() as u32;
        self.arena_off.push(self.arena.len() as u32);
        self.arena
            .extend(owned.as_bytes().iter().map(|b| b.to_ascii_lowercase()));
        self.arena.push(0);
        self.py_off.push(self.py_arena.len() as u32);
        self.py_arena.extend_from_slice(&pinyin_initials(&owned));
        self.py_arena.push(0);
        self.names.push(owned.clone());
        self.name_map.insert(owned, local);
        self.base_n_names + local
    }

    /// Resolve bytes to a global name id, interning into the overlay if the
    /// base table does not have it.
    pub fn resolve_name(&mut self, base: &IndexView, bytes: &[u8]) -> u32 {
        if let Some(id) = base.lookup_name(bytes) {
            return id;
        }
        self.intern_new(bytes)
    }

    #[inline]
    fn is_base(&self, eid: u32) -> bool {
        eid < self.base_n_entries
    }

    #[inline]
    pub fn is_deleted(&self, eid: u32) -> bool {
        if self.is_base(eid) {
            let i = eid as usize;
            self.deleted_base[i >> 6] & (1u64 << (i & 63)) != 0
        } else {
            let i = (eid - self.base_n_entries) as usize;
            if i >= self.entries.len() {
                return true; // unknown overlay id: treat as absent
            }
            let w = i >> 6;
            w < self.deleted_added.len() && self.deleted_added[w] & (1u64 << (i & 63)) != 0
        }
    }

    pub fn delete(&mut self, base: &IndexView, eid: u32) -> bool {
        if self.is_deleted(eid) {
            return false;
        }
        let re = raw_entry(base, self, eid);
        let nid = re.name;
        *self.delta.entry(nid).or_insert(0) -= 1;
        *self
            .delta_kind
            .entry((nid as u64) << 8 | re.kind as u64)
            .or_insert(0) -= 1;
        if self.is_base(eid) {
            let i = eid as usize;
            self.deleted_base[i >> 6] |= 1u64 << (i & 63);
        } else {
            let i = (eid - self.base_n_entries) as usize;
            if i >> 6 >= self.deleted_added.len() {
                self.deleted_added.resize((i >> 6) + 1, 0);
            }
            self.deleted_added[i >> 6] |= 1u64 << (i & 63);
        }
        true
    }

    pub fn revive(&mut self, base: &IndexView, eid: u32) {
        if !self.is_deleted(eid) {
            return;
        }
        let re = raw_entry(base, self, eid);
        let nid = re.name;
        *self.delta.entry(nid).or_insert(0) += 1;
        *self
            .delta_kind
            .entry((nid as u64) << 8 | re.kind as u64)
            .or_insert(0) += 1;
        if self.is_base(eid) {
            let i = eid as usize;
            self.deleted_base[i >> 6] &= !(1u64 << (i & 63));
        } else {
            let i = (eid - self.base_n_entries) as usize;
            if i >> 6 < self.deleted_added.len() {
                self.deleted_added[i >> 6] &= !(1u64 << (i & 63));
            }
        }
    }

    pub fn add_entry(
        &mut self,
        parent: u32,
        root: u16,
        name_id: u32,
        kind: u8,
        size: u64,
        mtime: u32,
    ) -> u32 {
        let eid = self.base_n_entries + self.entries.len() as u32;
        self.entries.push(Entry {
            name: name_id,
            parent,
            mtime,
            root,
            kind,
            flags: 0,
            size,
        });
        self.extra_entries.entry(name_id).or_default().push(eid);
        self.children_added.entry(parent).or_default().push(eid);
        *self.delta.entry(name_id).or_insert(0) += 1;
        *self
            .delta_kind
            .entry((name_id as u64) << 8 | kind as u64)
            .or_insert(0) += 1;
        eid
    }

    /// Base entry ids that are currently tombstoned.
    pub fn iter_deleted_base(&self) -> impl Iterator<Item = u32> + '_ {
        self.deleted_base.iter().enumerate().flat_map(|(wi, &w)| {
            let mut bits = w;
            let base = (wi as u32) * 64;
            std::iter::from_fn(move || {
                if bits == 0 {
                    None
                } else {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    Some(base + tz)
                }
            })
        })
    }

    /// Overlay entry ids (global) that are currently tombstoned.
    pub fn iter_deleted_added(&self) -> impl Iterator<Item = u32> + '_ {
        self.deleted_added.iter().enumerate().flat_map(|(wi, &w)| {
            let mut bits = w;
            let base = self.base_n_entries + (wi as u32) * 64;
            std::iter::from_fn(move || {
                if bits == 0 {
                    None
                } else {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    Some(base + tz)
                }
            })
        })
    }

    /// True when the stored mtime/size differs (an update is needed).
    pub fn differs(&self, base: &IndexView, eid: u32, mtime: u32, size: u64) -> bool {
        let cur = raw_entry(base, self, eid);
        cur.mtime != mtime || cur.size != size
    }

    pub fn update(&mut self, eid: u32, mtime: u32, size: u64) {
        if self.is_base(eid) {
            self.updated.insert(eid, (mtime, size));
        } else {
            let i = (eid - self.base_n_entries) as usize;
            self.entries[i].mtime = mtime;
            self.entries[i].size = size;
        }
    }
}

/// Entry with overlay updates applied, regardless of tombstone state.
pub fn raw_entry(base: &IndexView, ov: &Overlay, eid: u32) -> Entry {
    if eid < ov.base_n_entries {
        let mut e = base.entries[eid as usize];
        if let Some(&(m, s)) = ov.updated.get(&eid) {
            e.mtime = m;
            e.size = s;
        }
        e
    } else {
        let i = (eid - ov.base_n_entries) as usize;
        ov.entries.get(i).copied().unwrap_or_default()
    }
}

/// Entry unless it is deleted.
pub fn live_entry(base: &IndexView, ov: &Overlay, eid: u32) -> Option<Entry> {
    if ov.is_deleted(eid) {
        return None;
    }
    Some(raw_entry(base, ov, eid))
}

// ---------------------------------------------------------------------------
// Journal
// ---------------------------------------------------------------------------
//
// Records (little endian):
//   1 ADD     : u8 tag | u32 parent | u16 root | u8 kind | u32 mtime | u64 size | u16 len | name bytes
//   2 UPDATE  : u8 tag | u32 eid | u32 mtime | u64 size
//   3 DELETE  : u8 tag | u32 eid
//   4 REVIVE  : u8 tag | u32 eid

pub const J_ADD: u8 = 1;
pub const J_UPDATE: u8 = 2;
pub const J_DELETE: u8 = 3;
pub const J_REVIVE: u8 = 4;

pub fn enc_add(parent: u32, root: u16, kind: u8, mtime: u32, size: u64, name: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(1 + 4 + 2 + 1 + 4 + 8 + 2 + name.len());
    v.push(J_ADD);
    v.extend_from_slice(&parent.to_le_bytes());
    v.extend_from_slice(&root.to_le_bytes());
    v.push(kind);
    v.extend_from_slice(&mtime.to_le_bytes());
    v.extend_from_slice(&size.to_le_bytes());
    v.extend_from_slice(&(name.len() as u16).to_le_bytes());
    v.extend_from_slice(name);
    v
}

pub fn enc_update(eid: u32, mtime: u32, size: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(17);
    v.push(J_UPDATE);
    v.extend_from_slice(&eid.to_le_bytes());
    v.extend_from_slice(&mtime.to_le_bytes());
    v.extend_from_slice(&size.to_le_bytes());
    v
}

pub fn enc_delete(eid: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(5);
    v.push(J_DELETE);
    v.extend_from_slice(&eid.to_le_bytes());
    v
}

pub fn enc_revive(eid: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(5);
    v.push(J_REVIVE);
    v.extend_from_slice(&eid.to_le_bytes());
    v
}

fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn rd_u64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes([
        b[o],
        b[o + 1],
        b[o + 2],
        b[o + 3],
        b[o + 4],
        b[o + 5],
        b[o + 6],
        b[o + 7],
    ])
}

/// Replay journal bytes into `ov`. Returns the number of bytes consumed up to
/// the first incomplete/garbled record.
pub fn replay(bytes: &[u8], base: &IndexView, ov: &mut Overlay) -> usize {
    let mut p = 0usize;
    let n = bytes.len();
    // Cumulative overlay additions across segments: `ov.entries` only grows
    // (deletes don't remove entries), so its length is the starting id offset
    // when replaying an archived segment after earlier ones.
    let mut added: u32 = ov.entries.len() as u32;
    let base_n = ov.base_n_entries;
    let limit_eid = move |added: u32| base_n + added;
    while p < n {
        let tag = bytes[p];
        let need = match tag {
            J_ADD => {
                if p + 1 + 4 + 2 + 1 + 4 + 8 + 2 > n {
                    break;
                }
                let len = u16::from_le_bytes([bytes[p + 20], bytes[p + 21]]) as usize;
                22 + len
            }
            J_UPDATE => 17,
            J_DELETE | J_REVIVE => 5,
            _ => break,
        };
        if p + need > n {
            break;
        }
        match tag {
            J_ADD => {
                let parent = rd_u32(bytes, p + 1);
                let root = u16::from_le_bytes([bytes[p + 5], bytes[p + 6]]);
                let kind = bytes[p + 7];
                let mtime = rd_u32(bytes, p + 8);
                let size = rd_u64(bytes, p + 12);
                let len = u16::from_le_bytes([bytes[p + 20], bytes[p + 21]]) as usize;
                let name = &bytes[p + 22..p + 22 + len];
                let nid = ov.resolve_name(base, name);
                ov.add_entry(parent, root, nid, kind, size, mtime);
                added += 1;
            }
            J_UPDATE => {
                let eid = rd_u32(bytes, p + 1);
                let mtime = rd_u32(bytes, p + 5);
                let size = rd_u64(bytes, p + 9);
                if eid >= limit_eid(added) {
                    break; // journal no longer matches this base index
                }
                ov.update(eid, mtime, size);
            }
            J_DELETE => {
                let eid = rd_u32(bytes, p + 1);
                if eid >= limit_eid(added) {
                    break;
                }
                ov.delete(base, eid);
            }
            J_REVIVE => {
                let eid = rd_u32(bytes, p + 1);
                if eid >= limit_eid(added) {
                    break;
                }
                ov.revive(base, eid);
            }
            _ => break,
        }
        p += need;
    }
    p
}
