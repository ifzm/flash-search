//! Byte n-gram index: posting lists + "frequent gram" answer tables.
//!
//! Layout (all little-endian, sections serialized by `index.rs`):
//!
//! ```text
//! gram_data     varint-delta posting lists for every byte-bigram and trigram
//! gram_off      [u32; 65537]  bigram key (b0<<8|b1) -> range in gram_data
//! tri_keys      [u32; n]      sorted 24-bit trigram keys (b0<<16|b1<<8|b2)
//! tri_off       [u32; n + 1]  trigram -> range in gram_data
//! accel         [u8; n_slots * SLOT_SIZE]
//!               slot = u64 total_entries + 3 * K ranked name ids
//!               (tier 0 = prefix, 1 = word start, 2 = substring; u32::MAX pad)
//! byte_slot     [u32; 256]    byte -> slot index + 1 (0 = none)
//! bi_slot       [u32; 65536]  bigram -> slot index + 1
//! tri_slot_keys [u32; n]      sorted trigram keys that have a slot
//! tri_slot      [u32; n]      parallel slot indices
//! quad_slot_keys[u32; n]      sorted 4-byte keys that have a slot
//! quad_slot     [u32; n]      parallel slot indices
//! ext_keys      NUL-free concatenated lowercase extensions, sorted
//! ext_key_off   [u32; n_ext + 1]
//! ext_off       [u32; n_ext + 1] ranges in ext_data
//! ext_data      varint-delta posting lists of names by extension
//! ```
//!
//! Why: a query term of 1..=4 bytes that is a *frequent* gram is answered from
//! its accel slot in O(limit) — ranked ids plus a precomputed entry total.
//! Anything longer (or rare) goes through the posting lists: pick the rarest
//! gram, decode its list, intersect with the others, verify the survivors.
//!
//! The tier of a gram inside a name is decided by its **first occurrence**
//! (prefix at offset 0, word start after a non-word byte, else substring) —
//! exactly what `score_name` recomputes for a term. Accel lists are sorted by
//! (name length asc, name id desc), the same order the packed rank key yields.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};

/// FxHash: multiply-rotate mixing, no SipHash overhead. The n-gram builder
/// does tens of millions of small integer-keyed lookups, where SipHash alone
/// would dominate the build time.
#[derive(Default)]
struct FxHasher(u64);
impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.add(b as u64);
        }
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.add(v as u64);
    }
    #[inline]
    fn write_usize(&mut self, v: usize) {
        self.add(v as u64);
    }
    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.add(v);
    }
}
impl FxHasher {
    #[inline]
    fn add(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}
type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

pub const ACCEL_K: usize = 200;
/// u64 total + u64 overlap + 3 tiers * K ids, all u32.
/// `overlap` (pinyin slots only): base entries whose name matches the gram
/// both literally and through pinyin; used to keep union totals exact.
pub const SLOT_SIZE: usize = 16 + 3 * ACCEL_K * 4;

/// How much better a candidate is for the per-tier top-K heaps.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RankMode {
    /// Names: shorter first, then higher id (matches packed rank key order).
    ByNameLen,
    /// Pinyin: initials have no length bonus; higher id wins.
    ByIdDesc,
}

const NB_ACCEL: usize = 2048;
const NT_ACCEL: usize = 4096;
const NQ_ACCEL: usize = 2048;
/// A 4-gram can only be frequent when both of its trigrams are; this keeps the
/// 4-gram counting map small.
const QUAD_MIN_TRI_COUNT: u32 = 512;

#[inline]
pub fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

#[inline]
fn put_varint(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

#[inline]
fn get_varint(buf: &[u8], p: &mut usize) -> u32 {
    let mut v = 0u32;
    let mut shift = 0;
    loop {
        let b = buf[*p];
        *p += 1;
        v |= ((b & 0x7f) as u32) << shift;
        if b & 0x80 == 0 {
            return v;
        }
        shift += 7;
    }
}

/// Decode a delta-varint posting list into `out` (absolute name ids, ascending).
pub fn decode_postings(buf: &[u8], out: &mut Vec<u32>) {
    let mut p = 0usize;
    let mut prev = 0u32;
    while p < buf.len() {
        let d = get_varint(buf, &mut p);
        prev += d;
        out.push(prev);
    }
}

// ---------------------------------------------------------------------------
// Build
// ---------------------------------------------------------------------------

/// Distinct n-grams of a lowercased name with the tier of their first
/// occurrence, sorted by key. `out` is reused across calls.
fn grams_of(bytes: &[u8], n: usize, tmp: &mut Vec<u64>, out: &mut Vec<(u32, u8)>) {
    out.clear();
    if bytes.len() < n {
        return;
    }
    // Pack (key << 32 | pos) so a plain sort gives (key asc, pos asc); the
    // first entry per key is the first occurrence.
    tmp.clear();
    for pos in 0..=(bytes.len() - n) {
        let mut key = 0u32;
        for k in 0..n {
            key = (key << 8) | bytes[pos + k] as u32;
        }
        tmp.push(((key as u64) << 32) | pos as u64);
    }
    tmp.sort_unstable();
    let mut last_key = u32::MAX;
    for packed in tmp.iter().copied() {
        let key = (packed >> 32) as u32;
        if key == last_key {
            continue;
        }
        last_key = key;
        let pos = (packed & 0xFFFF_FFFF) as usize;
        let tier = if pos == 0 {
            0u8
        } else if !is_word_byte(bytes[pos - 1]) {
            1u8
        } else {
            2u8
        };
        out.push((key, tier));
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct HeapCand {
    len: u32,
    id: u32,
}
impl Ord for HeapCand {
    /// Max-heap ordered so the *worst* candidate sits on top: longest name,
    /// and for equal length the smaller id (ids are ranked descending).
    fn cmp(&self, other: &Self) -> Ordering {
        self.len
            .cmp(&other.len)
            .then_with(|| other.id.cmp(&self.id))
    }
}
impl PartialOrd for HeapCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[inline]
fn is_better(a: HeapCand, b: HeapCand) -> bool {
    a.len < b.len || (a.len == b.len && a.id > b.id)
}

struct SlotAcc {
    total: u64,
    overlap: u64,
    heaps: [BinaryHeap<HeapCand>; 3],
}

#[inline]
fn accel_push(slot: &mut SlotAcc, tier: u8, id: u32, key: u32, total_add: u64) {
    slot.total += total_add;
    let hp = &mut slot.heaps[(tier as usize).min(2)];
    let c = HeapCand { len: key, id };
    if hp.len() < ACCEL_K {
        hp.push(c);
    } else if let Some(&worst) = hp.peek() {
        if is_better(c, worst) {
            hp.pop();
            hp.push(c);
        }
    }
}

/// Plain substring test for short needles (no NULs involved).
#[inline]
pub fn contains_sub(hay: &[u8], needle: &[u8]) -> bool {
    let n = needle.len();
    if n > hay.len() {
        return false;
    }
    if n == 1 {
        return memchr::memchr(needle[0], hay).is_some();
    }
    memchr::memmem::find(hay, needle).is_some()
}

/// Extension bytes of a lowercased name: everything after the last dot, ASCII
/// printable, length 1..=16.
#[inline]
fn ext_of(bytes: &[u8]) -> Option<&[u8]> {
    let dot = bytes.iter().rposition(|&b| b == b'.')?;
    let ext = &bytes[dot + 1..];
    if ext.is_empty() || ext.len() > 16 || ext.iter().any(|&b| b <= 0x20 || b >= 0x7f) {
        return None;
    }
    Some(ext)
}

/// Owned build artifact for the n-gram sections.
pub struct GramData {
    pub gram_off: Vec<u32>,
    pub gram_data: Vec<u8>,
    pub tri_keys: Vec<u32>,
    pub tri_off: Vec<u32>,
    pub quad_keys: Vec<u32>,
    pub quad_off: Vec<u32>,
    pub accel: Vec<u8>,
    pub n_accel_slots: u32,
    pub byte_slot: Vec<u32>,
    pub bi_slot: Vec<u32>,
    pub tri_slot_keys: Vec<u32>,
    pub tri_slot: Vec<u32>,
    pub quad_slot_keys: Vec<u32>,
    pub quad_slot: Vec<u32>,
    pub ext_keys: Vec<u8>,
    pub ext_key_off: Vec<u32>,
    pub ext_off: Vec<u32>,
    pub ext_data: Vec<u8>,
}

/// Build the n-gram sections from a NUL-separated lowercased blob (names or
/// pinyin initials) plus the CSR entry counts. For pinyin (`ByIdDesc`, with
/// `overlap_src` = the literal name arena) the slot `overlap` counters are
/// filled in as well.
pub fn build(
    arena: &[u8],
    arena_off: &[u32],
    rank: &[u32],
    mode: RankMode,
    overlap_src: Option<(&[u8], &[u32])>,
) -> GramData {
    let timing = std::env::var_os("ME_TIMING").is_some();
    let t0 = std::time::Instant::now();
    let mut tl = t0;
    macro_rules! stage {
        ($n:expr) => {
            if timing {
                let now = std::time::Instant::now();
                eprintln!("[ngram] {:>10}: {:>6.2}s", $n, now.duration_since(tl).as_secs_f64());
                tl = now;
            }
        };
    }
    let n_names = arena_off.len() - 1;
    let name = |i: usize| -> &[u8] {
        let a = arena_off[i] as usize;
        let b = arena_off[i + 1] as usize;
        &arena[a..b - 1]
    };
    let name_len = |i: usize| -> u32 { arena_off[i + 1] - arena_off[i] - 1 };
    let base_count = |i: usize| -> u64 { (rank[i + 1] - rank[i]) as u64 };

    // ---- pass 1: counts ---------------------------------------------------
    let mut byte_count = [0u32; 256];
    let mut bi_count = vec![0u32; 65536];
    let mut tri_count: FxMap<u32, u32> = FxMap::default();
    let mut quad_count: FxMap<u32, u32> = FxMap::default();

    let mut tmp: Vec<u64> = Vec::with_capacity(512);
    let mut g: Vec<(u32, u8)> = Vec::with_capacity(64);
    for i in 0..n_names {
        let bytes = name(i);
        grams_of(bytes, 1, &mut tmp, &mut g);
        for &(k, _) in &g {
            byte_count[(k & 0xFF) as usize] += 1;
        }
        grams_of(bytes, 2, &mut tmp, &mut g);
        for &(k, _) in &g {
            bi_count[(k & 0xFFFF) as usize] += 1;
        }
        grams_of(bytes, 3, &mut tmp, &mut g);
        for &(k, _) in &g {
            *tri_count.entry(k).or_insert(0) += 1;
        }
    }
    stage!("pass1");
    // 4-gram counts need the complete trigram counts, so a second sweep.
    for i in 0..n_names {
        grams_of(name(i), 4, &mut tmp, &mut g);
        for &(k, _) in &g {
            let hi = (k >> 8) & 0xFF_FFFF;
            let lo = k & 0xFF_FFFF;
            let ok = tri_count.get(&hi).copied().unwrap_or(0) >= QUAD_MIN_TRI_COUNT
                && tri_count.get(&lo).copied().unwrap_or(0) >= QUAD_MIN_TRI_COUNT;
            if ok {
                *quad_count.entry(k).or_insert(0) += 1;
            }
        }
    }

    stage!("pass1-quad");
    // ---- choose accel keys ------------------------------------------------
    let byte_keys: Vec<u32> = (0..256u32).filter(|&b| byte_count[b as usize] > 0).collect();

    fn by_freq<S: std::hash::BuildHasher>(m: &HashMap<u32, u32, S>, take: usize) -> Vec<u32> {
        let mut v: Vec<(u32, u32)> = m.iter().map(|(&k, &c)| (c, k)).collect();
        v.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        v.into_iter().take(take).map(|(_, k)| k).collect()
    }
    let bi_accel: Vec<u32> = {
        let mut v: Vec<(u32, u32)> = bi_count
            .iter()
            .enumerate()
            .filter(|(_, &c)| c > 0)
            .map(|(k, &c)| (c, k as u32))
            .collect();
        v.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        v.into_iter().take(NB_ACCEL).map(|(_, k)| k).collect()
    };
    let tri_accel = by_freq(&tri_count, NT_ACCEL);
    let quad_accel = by_freq(&quad_count, NQ_ACCEL);

    // ---- slot numbering ---------------------------------------------------
    let mut byte_slot = vec![0u32; 256];
    let mut bi_slot = vec![0u32; 65536];
    let mut tri_slot_map: FxMap<u32, u32> = FxMap::default();
    let mut quad_slot_map: FxMap<u32, u32> = FxMap::default();
    let mut n_slots = 0u32;
    for &b in &byte_keys {
        byte_slot[b as usize] = n_slots + 1; // slot index + 1 (0 = none)
        n_slots += 1;
    }
    for &k in &bi_accel {
        bi_slot[k as usize] = n_slots + 1;
        n_slots += 1;
    }
    for &k in &tri_accel {
        tri_slot_map.insert(k, n_slots);
        n_slots += 1;
    }
    for &k in &quad_accel {
        quad_slot_map.insert(k, n_slots);
        n_slots += 1;
    }

    stage!("choose");
    // ---- pass 2: postings + accel lists -----------------------------------
    let mut bi_buf: Vec<Vec<u8>> = vec![Vec::new(); 65536];
    let mut tri_buf: FxMap<u32, Vec<u8>> = FxMap::default();
    for &k in tri_count.keys() {
        tri_buf.insert(k, Vec::new());
    }
    let mut slots: Vec<SlotAcc> = (0..n_slots as usize)
        .map(|_| SlotAcc {
            total: 0,
            overlap: 0,
            heaps: [BinaryHeap::new(), BinaryHeap::new(), BinaryHeap::new()],
        })
        .collect();

    let mut bi_prev = vec![0u32; 65536];
    let mut bi_started = vec![false; 65536];
    let mut tri_prev: FxMap<u32, u32> = FxMap::default();
    // Frequent 4-grams also keep full postings: they make the intersection for
    // longer terms near-exact (one 4-gram list instead of two trigram lists).
    let mut ext_lists: HashMap<Vec<u8>, Vec<u32>, BuildHasherDefault<FxHasher>> = HashMap::default();
    let mut quad_buf: FxMap<u32, Vec<u8>> = FxMap::default();
    let mut quad_prev: FxMap<u32, u32> = FxMap::default();
    for &k in quad_slot_map.keys() {
        quad_buf.insert(k, Vec::new());
    }

    for i in 0..n_names {
        let bytes = name(i);
        let id = i as u32;
        let len = name_len(i);
        let bc = base_count(i);

        let key_len = match mode {
            RankMode::ByNameLen => len,
            RankMode::ByIdDesc => 0,
        };
        // Literal name bytes for the overlap counters (pinyin build only).
        let literal_name: &[u8] = match overlap_src {
            Some((oa, oo)) => &oa[oo[i] as usize..oo[i + 1] as usize - 1],
            None => &[],
        };

        grams_of(bytes, 1, &mut tmp, &mut g);
        for &(k, tier) in &g {
            let s = byte_slot[(k & 0xFF) as usize];
            if s != 0 {
                let slot = &mut slots[(s - 1) as usize];
                accel_push(slot, tier, id, key_len, bc);
                if overlap_src.is_some() && contains_sub(literal_name, &[(k & 0xFF) as u8]) {
                    slot.overlap += bc;
                }
            }
        }
        grams_of(bytes, 2, &mut tmp, &mut g);
        for &(k, tier) in &g {
            let kk = (k & 0xFFFF) as usize;
            let s = bi_slot[kk];
            if s != 0 {
                let slot = &mut slots[(s - 1) as usize];
                accel_push(slot, tier, id, key_len, bc);
                if overlap_src.is_some() && contains_sub(literal_name, &[(kk >> 8) as u8, kk as u8]) {
                    slot.overlap += bc;
                }
            }
            let prev = if bi_started[kk] { bi_prev[kk] } else { 0 };
            put_varint(&mut bi_buf[kk], id - prev);
            bi_started[kk] = true;
            bi_prev[kk] = id;
        }
        grams_of(bytes, 3, &mut tmp, &mut g);
        for &(k, tier) in &g {
            if let Some(&s) = tri_slot_map.get(&k) {
                let slot = &mut slots[s as usize];
                accel_push(slot, tier, id, key_len, bc);
                if overlap_src.is_some()
                    && contains_sub(
                        literal_name,
                        &[(k >> 16) as u8, (k >> 8) as u8, k as u8],
                    )
                {
                    slot.overlap += bc;
                }
            }
            if let Some(buf) = tri_buf.get_mut(&k) {
                let prev = tri_prev.get(&k).copied().unwrap_or(0);
                put_varint(buf, id - prev);
                tri_prev.insert(k, id);
            }
        }
        grams_of(bytes, 4, &mut tmp, &mut g);
        for &(k, tier) in &g {
            if let Some(&s) = quad_slot_map.get(&k) {
                let slot = &mut slots[s as usize];
                accel_push(slot, tier, id, key_len, bc);
                if overlap_src.is_some()
                    && contains_sub(
                        literal_name,
                        &[(k >> 24) as u8, (k >> 16) as u8, (k >> 8) as u8, k as u8],
                    )
                {
                    slot.overlap += bc;
                }
                if let Some(buf) = quad_buf.get_mut(&k) {
                    let prev = quad_prev.get(&k).copied().unwrap_or(0);
                    put_varint(buf, id - prev);
                    quad_prev.insert(k, id);
                }
            }
        }
        if let Some(ext) = ext_of(bytes) {
            ext_lists.entry(ext.to_vec()).or_default().push(id);
        }
    }

    stage!("pass2");
    // ---- finalize accel slots --------------------------------------------
    let mut accel: Vec<u8> = Vec::with_capacity(n_slots as usize * SLOT_SIZE);
    for s in &mut slots {
        accel.extend_from_slice(&s.total.to_le_bytes());
        accel.extend_from_slice(&s.overlap.to_le_bytes());
        for tier in 0..3 {
            let mut cands: Vec<HeapCand> = std::mem::take(&mut s.heaps[tier]).into_vec();
            cands.sort_unstable_by(|a, b| a.len.cmp(&b.len).then_with(|| b.id.cmp(&a.id)));
            for j in 0..ACCEL_K {
                let v = if j < cands.len() { cands[j].id } else { u32::MAX };
                accel.extend_from_slice(&v.to_le_bytes());
            }
        }
    }

    stage!("accel-fin");
    // ---- finalize postings ------------------------------------------------
    let mut gram_off: Vec<u32> = Vec::with_capacity(65537);
    let mut gram_data: Vec<u8> = Vec::new();
    gram_off.push(0);
    for buf in &bi_buf {
        gram_data.extend_from_slice(buf);
        gram_off.push(gram_data.len() as u32);
    }
    drop(bi_buf);

    let mut tri_keys: Vec<u32> = tri_buf.keys().copied().collect();
    tri_keys.sort_unstable();
    let mut tri_off: Vec<u32> = Vec::with_capacity(tri_keys.len() + 1);
    tri_off.push(gram_data.len() as u32);
    for k in &tri_keys {
        if let Some(buf) = tri_buf.remove(k) {
            gram_data.extend_from_slice(&buf);
        }
        tri_off.push(gram_data.len() as u32);
    }
    drop(tri_buf);
    drop(tri_count);
    drop(quad_count);

    let mut quad_keys: Vec<u32> = quad_buf.keys().copied().collect();
    quad_keys.sort_unstable();
    let mut quad_off: Vec<u32> = Vec::with_capacity(quad_keys.len() + 1);
    quad_off.push(gram_data.len() as u32);
    for k in &quad_keys {
        if let Some(buf) = quad_buf.remove(k) {
            gram_data.extend_from_slice(&buf);
        }
        quad_off.push(gram_data.len() as u32);
    }
    drop(quad_buf);
    drop(quad_prev);

    let mut tri_slot_keys: Vec<u32> = tri_slot_map.keys().copied().collect();
    tri_slot_keys.sort_unstable();
    let tri_slot: Vec<u32> = tri_slot_keys.iter().map(|k| tri_slot_map[k]).collect();
    let mut quad_slot_keys: Vec<u32> = quad_slot_map.keys().copied().collect();
    quad_slot_keys.sort_unstable();
    let quad_slot: Vec<u32> = quad_slot_keys.iter().map(|k| quad_slot_map[k]).collect();

    // ---- extension postings ----------------------------------------------
    let mut ext_keys_vec: Vec<Vec<u8>> = ext_lists.keys().cloned().collect();
    ext_keys_vec.sort();
    let mut ext_keys: Vec<u8> = Vec::new();
    let mut ext_key_off: Vec<u32> = Vec::with_capacity(ext_keys_vec.len() + 1);
    let mut ext_off: Vec<u32> = Vec::with_capacity(ext_keys_vec.len() + 1);
    let mut ext_data: Vec<u8> = Vec::new();
    for k in &ext_keys_vec {
        ext_key_off.push(ext_keys.len() as u32);
        ext_keys.extend_from_slice(k);
        ext_off.push(ext_data.len() as u32);
        let mut prev = 0u32;
        for &id in &ext_lists[k] {
            put_varint(&mut ext_data, id - prev);
            prev = id;
        }
    }
    ext_key_off.push(ext_keys.len() as u32);
    ext_off.push(ext_data.len() as u32);

    stage!("postings-fin");
    if timing {
        eprintln!("[ngram] total {:.2}s", t0.elapsed().as_secs_f64());
    }
    GramData {
        gram_off,
        gram_data,
        tri_keys,
        tri_off,
        quad_keys,
        quad_off,
        accel,
        n_accel_slots: n_slots,
        byte_slot,
        bi_slot,
        tri_slot_keys,
        tri_slot,
        quad_slot_keys,
        quad_slot,
        ext_keys,
        ext_key_off,
        ext_off,
        ext_data,
    }
}

// ---------------------------------------------------------------------------
// Read-only view
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct GramView<'a> {
    pub gram_off: &'a [u32],
    pub gram_data: &'a [u8],
    pub tri_keys: &'a [u32],
    pub tri_off: &'a [u32],
    pub quad_keys: &'a [u32],
    pub quad_off: &'a [u32],
    pub accel: &'a [u8],
    pub n_accel_slots: usize,
    pub byte_slot: &'a [u32],
    pub bi_slot: &'a [u32],
    pub tri_slot_keys: &'a [u32],
    pub tri_slot: &'a [u32],
    pub quad_slot_keys: &'a [u32],
    pub quad_slot: &'a [u32],
    pub ext_keys: &'a [u8],
    pub ext_key_off: &'a [u32],
    pub ext_off: &'a [u32],
    pub ext_data: &'a [u8],
}

impl<'a> GramView<'a> {
    #[inline]
    fn slot_bytes(&self, slot: usize) -> &'a [u8] {
        let o = slot * SLOT_SIZE;
        &self.accel[o..o + SLOT_SIZE]
    }

    #[inline]
    pub fn slot_total(&self, slot: usize) -> u64 {
        let b = self.slot_bytes(slot);
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    }

    /// Base entries matched by the gram both literally and via pinyin.
    #[inline]
    pub fn slot_overlap(&self, slot: usize) -> u64 {
        let b = self.slot_bytes(slot);
        u64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]])
    }

    /// Ranked ids for `tier` of `slot`, up to `ACCEL_K`, without padding.
    #[inline]
    pub fn slot_tier_ids(&self, slot: usize, tier: usize, out: &mut Vec<u32>) {
        let b = self.slot_bytes(slot);
        let o = 16 + tier * ACCEL_K * 4;
        for j in 0..ACCEL_K {
            let p = o + j * 4;
            let v = u32::from_le_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]);
            if v == u32::MAX {
                break;
            }
            out.push(v);
        }
    }

    /// Accel slot for a lowercased term of 1..=4 bytes, if it is a frequent
    /// gram. For 1-byte terms, `None` also means "this byte never occurs".
    pub fn slot_for_term(&self, term: &[u8]) -> Option<usize> {
        match term.len() {
            1 => {
                let s = self.byte_slot[term[0] as usize];
                if s == 0 {
                    None
                } else {
                    Some((s - 1) as usize)
                }
            }
            2 => {
                let k = ((term[0] as usize) << 8) | term[1] as usize;
                let s = self.bi_slot[k];
                if s == 0 {
                    None
                } else {
                    Some((s - 1) as usize)
                }
            }
            3 => {
                let k = ((term[0] as u32) << 16) | ((term[1] as u32) << 8) | term[2] as u32;
                self.tri_slot_keys
                    .binary_search(&k)
                    .ok()
                    .map(|i| self.tri_slot[i] as usize)
            }
            4 => {
                let k = u32::from_be_bytes([term[0], term[1], term[2], term[3]]);
                self.quad_slot_keys
                    .binary_search(&k)
                    .ok()
                    .map(|i| self.quad_slot[i] as usize)
            }
            _ => None,
        }
    }

    pub fn bi_postings(&self, key: u16, out: &mut Vec<u32>) {
        out.clear();
        if self.gram_off.len() <= 65536 {
            return;
        }
        let a = self.gram_off[key as usize] as usize;
        let b = self.gram_off[key as usize + 1] as usize;
        decode_postings(&self.gram_data[a..b], out);
    }

    pub fn tri_postings(&self, key: u32, out: &mut Vec<u32>) -> bool {
        out.clear();
        let i = match self.tri_keys.binary_search(&key) {
            Ok(i) => i,
            Err(_) => return false,
        };
        let a = self.tri_off[i] as usize;
        let b = self.tri_off[i + 1] as usize;
        decode_postings(&self.gram_data[a..b], out);
        true
    }

    /// Full postings for a frequent 4-gram (big-endian packed bytes).
    pub fn quad_postings(&self, key: u32, out: &mut Vec<u32>) -> bool {
        out.clear();
        let i = match self.quad_keys.binary_search(&key) {
            Ok(i) => i,
            Err(_) => return false,
        };
        let a = self.quad_off[i] as usize;
        let b = self.quad_off[i + 1] as usize;
        decode_postings(&self.gram_data[a..b], out);
        true
    }

    pub fn ext_postings(&self, ext: &[u8], out: &mut Vec<u32>) -> bool {
        out.clear();
        let n = self.ext_key_off.len().saturating_sub(1);
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let k = self.ext_key(mid);
            match k.cmp(ext) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => {
                    let a = self.ext_off[mid] as usize;
                    let b = self.ext_off[mid + 1] as usize;
                    decode_postings(&self.ext_data[a..b], out);
                    return true;
                }
            }
        }
        false
    }

    #[inline]
    fn ext_key(&self, i: usize) -> &'a [u8] {
        let a = self.ext_key_off[i] as usize;
        let b = self.ext_key_off[i + 1] as usize;
        &self.ext_keys[a..b]
    }
}
