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
    #[inline]
    fn write_u128(&mut self, v: u128) {
        self.add(v as u64);
        self.add((v >> 64) as u64);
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
/// Slot layout: u64 total + u64 overlap + [u64; 4] per-kind totals + 3 tiers
/// of K ranked name ids (u32). `overlap` (pinyin slots only): base entries
/// whose name matches the gram both literally and through pinyin, keeping
/// union totals exact. Per-kind totals let `type:` filters read their count
/// from the slot instead of enumerating postings.
pub const SLOT_SIZE: usize = 16 + 32 + 3 * ACCEL_K * 4;
/// Byte offset of the first tier inside a slot.
const SLOT_TIERS_OFF: usize = 48;
/// Single-byte kind-restricted answer tables: [256 bytes][4 kinds][3 tiers][K ids].
pub const BYTEK_SIZE: usize = 256 * 4 * 3 * ACCEL_K * 4;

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
/// Long-term accelerator slots cover terms of length 5..=12 bytes.
pub const LONG_LENS: usize = 8;
/// Capacity of the long-term accelerator slot per length.
const LONG_CAPS: [usize; LONG_LENS] = [1024, 1024, 384, 384, 384, 384, 384, 384];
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

/// Packed accel candidate key: `(len << 24) | (0xFF_FFFF - id)`.
/// Ascending key == better candidate (shorter name first, then higher id),
/// which matches the packed rank key order. `BinaryHeap<u32>` is a max-heap,
/// so its top is the *worst* survivor — exactly what the bounded top-K needs,
/// and no custom comparator is involved.
#[inline]
fn accel_key(len: u32, id: u32) -> u32 {
    (len.min(255) << 24) | (0x00FF_FFFF - (id & 0x00FF_FFFF))
}

#[inline]
fn accel_id(key: u32) -> u32 {
    0x00FF_FFFF - (key & 0x00FF_FFFF)
}

struct SlotAcc {
    total: u64,
    overlap: u64,
    kind_total: [u64; 4],
    heaps: [BinaryHeap<u32>; 3],
}

#[inline]
fn accel_push(
    slot: &mut SlotAcc,
    tier: u8,
    id: u32,
    len: u32,
    total_add: u64,
    kind_add: Option<&[u32; 4]>,
) {
    slot.total += total_add;
    if let Some(ka) = kind_add {
        for k in 0..4 {
            slot.kind_total[k] += ka[k] as u64;
        }
    }
    let hp = &mut slot.heaps[(tier as usize).min(2)];
    let key = accel_key(len, id);
    if hp.len() < ACCEL_K {
        hp.push(key);
    } else if let Some(&worst) = hp.peek() {
        if key < worst {
            hp.pop();
            hp.push(key);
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
    /// Frequent 5..=12-byte grams: per-length sorted big-endian keys and slots.
    pub long_keys: Vec<Vec<u128>>,
    pub long_slots: Vec<Vec<u32>>,
    pub accel: Vec<u8>,
    /// Per-kind accel lists for single-byte grams (empty for the pinyin index).
    pub bytek: Vec<u8>,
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

struct LocalPass2 {
    bi_buf: Vec<Vec<u8>>,
    bi_first: Vec<u32>,
    bi_last: Vec<u32>,
    tri_buf: FxMap<u32, Vec<u8>>,
    tri_fl: FxMap<u32, (u32, u32)>,
    quad_buf: FxMap<u32, Vec<u8>>,
    quad_fl: FxMap<u32, (u32, u32)>,
    slots: Vec<SlotAcc>,
    /// [byte][kind * 3 + tier] heaps for single-byte kind queries.
    bytek: Vec<[BinaryHeap<u32>; 12]>,
    ext_map: FxMap<Vec<u8>, u32>,
    ext_lists: Vec<Vec<u32>>,
}

#[inline]
fn varint_len(mut v: u32) -> usize {
    let mut n = 1usize;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

#[inline]
fn name_of<'a>(arena: &'a [u8], off: &[u32], i: usize) -> &'a [u8] {
    &arena[off[i] as usize..off[i + 1] as usize - 1]
}

/// Build the n-gram sections from a NUL-separated lowercased blob (names or
/// pinyin initials) plus the CSR entry counts. For pinyin (`ByIdDesc`, with
/// `overlap_src` = the literal name arena) the slot `overlap` counters are
/// filled in as well.
///
/// Both counting and the posting/accel fill run in parallel over contiguous
/// name chunks; per-chunk posting lists are delta-encoded from 0 and stitched
/// together by rewriting just their first varint.
pub fn build(
    arena: &[u8],
    arena_off: &[u32],
    rank: &[u32],
    mode: RankMode,
    overlap_src: Option<(&[u8], &[u32])>,
    kind_counts: Option<&[u32]>,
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
    let threads = if n_names >= 50_000 {
        std::env::var("ME_NGRAM_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n >= 1)
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
            })
            .clamp(1, 8)
    } else {
        1
    };
    let chunk_sz = (n_names + threads - 1) / threads;

    // ---- pass 1 (parallel): byte / bigram / trigram counts ----------------
    let p1: Vec<(Vec<u32>, Vec<u32>, FxMap<u32, u32>)> = std::thread::scope(|sc| {
        let mut hs = Vec::with_capacity(threads);
        for t in 0..threads {
            let lo = t * chunk_sz;
            let hi = (lo + chunk_sz).min(n_names);
            hs.push(sc.spawn(move || {
                let mut byte_count = vec![0u32; 256];
                let mut bi_count = vec![0u32; 65536];
                let mut tri_count: FxMap<u32, u32> = FxMap::default();
                let mut tmp: Vec<u64> = Vec::with_capacity(512);
                let mut g: Vec<(u32, u8)> = Vec::with_capacity(64);
                for i in lo..hi {
                    let bytes = name_of(arena, arena_off, i);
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
                (byte_count, bi_count, tri_count)
            }));
        }
        hs.into_iter().map(|h| h.join().expect("ngram pass1")).collect()
    });
    let mut byte_count = [0u32; 256];
    let mut bi_count = vec![0u32; 65536];
    let mut tri_count: FxMap<u32, u32> = FxMap::default();
    for (bc, bic, tc) in p1 {
        for i in 0..256 {
            byte_count[i] += bc[i];
        }
        for i in 0..65536 {
            bi_count[i] += bic[i];
        }
        for (k, v) in tc {
            *tri_count.entry(k).or_insert(0) += v;
        }
    }
    stage!("pass1");

    // 4-gram counts need the complete trigram counts, so a second sweep.
    let p1b: Vec<FxMap<u32, u32>> = std::thread::scope(|sc| {
        let mut hs = Vec::with_capacity(threads);
        let tri = &tri_count;
        for t in 0..threads {
            let lo = t * chunk_sz;
            let hi = (lo + chunk_sz).min(n_names);
            hs.push(sc.spawn(move || {
                let mut quad_count: FxMap<u32, u32> = FxMap::default();
                let mut tmp: Vec<u64> = Vec::with_capacity(512);
                let mut g: Vec<(u32, u8)> = Vec::with_capacity(64);
                for i in lo..hi {
                    grams_of(name_of(arena, arena_off, i), 4, &mut tmp, &mut g);
                    for &(k, _) in &g {
                        let hi3 = (k >> 8) & 0xFF_FFFF;
                        let lo3 = k & 0xFF_FFFF;
                        if tri.get(&hi3).copied().unwrap_or(0) >= QUAD_MIN_TRI_COUNT
                            && tri.get(&lo3).copied().unwrap_or(0) >= QUAD_MIN_TRI_COUNT
                        {
                            *quad_count.entry(k).or_insert(0) += 1;
                        }
                    }
                }
                quad_count
            }));
        }
        hs.into_iter().map(|h| h.join().expect("ngram pass1b")).collect()
    });
    let mut quad_count: FxMap<u32, u32> = FxMap::default();
    for m in p1b {
        for (k, v) in m {
            *quad_count.entry(k).or_insert(0) += v;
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
        byte_slot[b as usize] = n_slots + 1;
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
    // ---- pass 1c (parallel): gated 5..12-byte gram counts -----------------
    // A long gram can only be among the most frequent ones if every 4-gram
    // window inside it is itself a hot 4-gram (an accel quad). That keeps the
    // candidate space tiny (no memory blow-up).
    let p1c: Vec<Vec<FxMap<u128, u32>>> = std::thread::scope(|sc| {
        let mut hs = Vec::with_capacity(threads);
        let qc = &quad_slot_map;
        for t in 0..threads {
            let lo = t * chunk_sz;
            let hi = (lo + chunk_sz).min(n_names);
            hs.push(sc.spawn(move || {
                let mut out: Vec<FxMap<u128, u32>> = (0..LONG_LENS).map(|_| FxMap::default()).collect();
                let mut tk: Vec<u128> = Vec::with_capacity(64);
                // run[pos] = number of consecutive hot 4-grams starting at pos.
                // One pass per name gives every window's gate in O(1).
                let mut run: Vec<u16> = Vec::with_capacity(128);
                for i in lo..hi {
                    let bytes = name_of(arena, arena_off, i);
                    let l = bytes.len();
                    if l < 5 {
                        continue;
                    }
                    let nq = l - 3;
                    run.clear();
                    run.resize(nq + 1, 0);
                    for pos in (0..nq).rev() {
                        let q = u32::from_be_bytes([
                            bytes[pos],
                            bytes[pos + 1],
                            bytes[pos + 2],
                            bytes[pos + 3],
                        ]);
                        run[pos] = if qc.contains_key(&q) { run[pos + 1] + 1 } else { 0 };
                    }
                    for li in 0..LONG_LENS {
                        let n = 5 + li;
                        if l < n {
                            break;
                        }
                        let need = (n - 3) as u16;
                        tk.clear();
                        for pos in 0..=(l - n) {
                            if run[pos] < need {
                                continue;
                            }
                            let mut k: u128 = 0;
                            for j in 0..n {
                                k = (k << 8) | bytes[pos + j] as u128;
                            }
                            tk.push(k);
                        }
                        if tk.len() > 1 {
                            tk.sort_unstable();
                            tk.dedup();
                        }
                        for &key in &tk {
                            *out[li].entry(key).or_insert(0) += 1;
                        }
                    }
                }
                out
            }));
        }
        hs.into_iter().map(|h| h.join().expect("ngram pass1c")).collect()
    });
    let mut long_count: Vec<FxMap<u128, u32>> = (0..LONG_LENS).map(|_| FxMap::default()).collect();
    for maps in p1c {
        for (li, m) in maps.into_iter().enumerate() {
            for (k, v) in m {
                *long_count[li].entry(k).or_insert(0) += v;
            }
        }
    }
    if std::env::var_os("ME_TIMING").is_some() {
        let tot: usize = long_count.iter().map(|m| m.len()).sum();
        eprintln!("[ngram] long_count keys={} per-len={:?} t={:.2}s", tot, long_count.iter().map(|m| m.len()).collect::<Vec<_>>(), t0.elapsed().as_secs_f64());
    }
    let mut long_slot_maps: Vec<FxMap<u128, u32>> =
        (0..LONG_LENS).map(|_| FxMap::default()).collect();
    for li in 0..LONG_LENS {
        let mut v: Vec<(u32, u128)> = long_count[li]
            .iter()
            .map(|(&k, &c)| (c, k))
            .collect();
        v.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        v.truncate(LONG_CAPS[li]);
        for &(_, k) in &v {
            long_slot_maps[li].insert(k, n_slots);
            n_slots += 1;
        }
    }
    drop(long_count);

    let n_slots_us = n_slots as usize;

    // ---- pass 2 (parallel): postings + accel heaps ------------------------
    let locals: Vec<LocalPass2> = std::thread::scope(|sc| {
        let mut hs = Vec::with_capacity(threads);
        let byte_slot_r = &byte_slot;
        let bi_slot_r = &bi_slot;
        let tri_slot_r = &tri_slot_map;
        let quad_slot_r = &quad_slot_map;
        let long_r = &long_slot_maps;
        let ov = overlap_src;
        for t in 0..threads {
            let lo = t * chunk_sz;
            let hi = (lo + chunk_sz).min(n_names);
            hs.push(sc.spawn(move || {
                let mut l = LocalPass2 {
                    bi_buf: vec![Vec::new(); 65536],
                    bi_first: vec![u32::MAX; 65536],
                    bi_last: vec![0u32; 65536],
                    tri_buf: FxMap::default(),
                    tri_fl: FxMap::default(),
                    quad_buf: FxMap::default(),
                    quad_fl: FxMap::default(),
                    slots: (0..n_slots_us)
                        .map(|_| SlotAcc {
                            total: 0,
                            overlap: 0,
                            kind_total: [0; 4],
                            heaps: [BinaryHeap::new(), BinaryHeap::new(), BinaryHeap::new()],
                        })
                        .collect(),
                    bytek: (0..256)
                        .map(|_| std::array::from_fn(|_| BinaryHeap::new()))
                        .collect(),
                    ext_map: FxMap::default(),
                    ext_lists: Vec::new(),
                };
                let mut tmp: Vec<u64> = Vec::with_capacity(512);
                let mut g: Vec<(u32, u8)> = Vec::with_capacity(64);
                let mut seen_long: Vec<u32> = Vec::with_capacity(64);
                for i in lo..hi {
                    let bytes = name_of(arena, arena_off, i);
                    let id = i as u32;
                    let len = arena_off[i + 1] - arena_off[i] - 1;
                    let bc = (rank[i + 1] - rank[i]) as u64;
                    let kind_add: Option<[u32; 4]> = kind_counts.map(|kc| {
                        let o = i * 4;
                        [kc[o], kc[o + 1], kc[o + 2], kc[o + 3]]
                    });
                    let key_len = match mode {
                        RankMode::ByNameLen => len,
                        RankMode::ByIdDesc => 0,
                    };
                    let literal_name: &[u8] = match ov {
                        Some((oa, oo)) => &oa[oo[i] as usize..oo[i + 1] as usize - 1],
                        None => &[],
                    };

                    grams_of(bytes, 1, &mut tmp, &mut g);
                    for &(k, tier) in &g {
                        let b = (k & 0xFF) as usize;
                        let s = byte_slot_r[b];
                        if s != 0 {
                            let slot = &mut l.slots[(s - 1) as usize];
                            accel_push(slot, tier, id, key_len, bc, kind_add.as_ref());
                            if ov.is_some() && contains_sub(literal_name, &[b as u8]) {
                                slot.overlap += bc;
                            }
                            if let Some(ka) = &kind_add {
                                let key = accel_key(key_len, id);
                                for kd in 0..4usize {
                                    if ka[kd] > 0 {
                                        let hp = &mut l.bytek[b][kd * 3 + (tier as usize).min(2)];
                                        if hp.len() < ACCEL_K {
                                            hp.push(key);
                                        } else if let Some(&worst) = hp.peek() {
                                            if key < worst {
                                                hp.pop();
                                                hp.push(key);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    grams_of(bytes, 2, &mut tmp, &mut g);
                    for &(k, tier) in &g {
                        let kk = (k & 0xFFFF) as usize;
                        let s = bi_slot_r[kk];
                        if s != 0 {
                            let slot = &mut l.slots[(s - 1) as usize];
                            accel_push(slot, tier, id, key_len, bc, kind_add.as_ref());
                            if ov.is_some()
                                && contains_sub(literal_name, &[(kk >> 8) as u8, kk as u8])
                            {
                                slot.overlap += bc;
                            }
                        }
                        let prev = if l.bi_first[kk] == u32::MAX { 0 } else { l.bi_last[kk] };
                        put_varint(&mut l.bi_buf[kk], id - prev);
                        if l.bi_first[kk] == u32::MAX {
                            l.bi_first[kk] = id;
                        }
                        l.bi_last[kk] = id;
                    }
                    grams_of(bytes, 3, &mut tmp, &mut g);
                    for &(k, tier) in &g {
                        if let Some(&s) = tri_slot_r.get(&k) {
                            let slot = &mut l.slots[s as usize];
                            accel_push(slot, tier, id, key_len, bc, kind_add.as_ref());
                            if ov.is_some()
                                && contains_sub(
                                    literal_name,
                                    &[(k >> 16) as u8, (k >> 8) as u8, k as u8],
                                )
                            {
                                slot.overlap += bc;
                            }
                        }
                        let prev = l.tri_fl.get(&k).map(|&(_, last)| last).unwrap_or(0);
                        put_varint(l.tri_buf.entry(k).or_default(), id - prev);
                        match l.tri_fl.get_mut(&k) {
                            Some(e) => e.1 = id,
                            None => {
                                l.tri_fl.insert(k, (id, id));
                            }
                        }
                    }
                    grams_of(bytes, 4, &mut tmp, &mut g);
                    for &(k, tier) in &g {
                        if let Some(&s) = quad_slot_r.get(&k) {
                            let slot = &mut l.slots[s as usize];
                            accel_push(slot, tier, id, key_len, bc, kind_add.as_ref());
                            if ov.is_some()
                                && contains_sub(
                                    literal_name,
                                    &[(k >> 24) as u8, (k >> 16) as u8, (k >> 8) as u8, k as u8],
                                )
                            {
                                slot.overlap += bc;
                            }
                            let prev = l.quad_fl.get(&k).map(|&(_, last)| last).unwrap_or(0);
                            put_varint(l.quad_buf.entry(k).or_default(), id - prev);
                            match l.quad_fl.get_mut(&k) {
                                Some(e) => e.1 = id,
                                None => {
                                    l.quad_fl.insert(k, (id, id));
                                }
                            }
                        }
                    }
                    // Frequent 5..=12-byte grams: first occurrence decides the
                    // tier; the first 4-gram gate rejects almost all windows.
                    if bytes.len() >= 5 {
                        seen_long.clear();
                        let n_lim = bytes.len().min(4 + LONG_LENS);
                        for n in 5..=n_lim {
                            let li = n - 5;
                            let map = &long_r[li];
                            if map.is_empty() {
                                continue;
                            }
                            for pos in 0..=(bytes.len() - n) {
                                let q0 = u32::from_be_bytes([
                                    bytes[pos],
                                    bytes[pos + 1],
                                    bytes[pos + 2],
                                    bytes[pos + 3],
                                ]);
                                if !quad_slot_r.contains_key(&q0) {
                                    continue;
                                }
                                let mut k: u128 = 0;
                                for j in 0..n {
                                    k = (k << 8) | bytes[pos + j] as u128;
                                }
                                if let Some(&s) = map.get(&k) {
                                    if seen_long.contains(&s) {
                                        continue;
                                    }
                                    seen_long.push(s);
                                    let tier = if pos == 0 {
                                        0u8
                                    } else if !is_word_byte(bytes[pos - 1]) {
                                        1u8
                                    } else {
                                        2u8
                                    };
                                    accel_push(&mut l.slots[s as usize], tier, id, key_len, bc, kind_add.as_ref());
                                }
                            }
                        }
                    }
                    if let Some(ext) = ext_of(bytes) {
                        match l.ext_map.get(ext) {
                            Some(&li) => l.ext_lists[li as usize].push(id),
                            None => {
                                let li = l.ext_lists.len() as u32;
                                l.ext_lists.push(vec![id]);
                                l.ext_map.insert(ext.to_vec(), li);
                            }
                        }
                    }
                }
                l
            }));
        }
        hs.into_iter().map(|h| h.join().expect("ngram pass2")).collect()
    });
    crate::index::release_free_pages();
    stage!("pass2");

    // ---- merge accel slots ------------------------------------------------
    let mut locals = locals;
    let mut slots_totals: Vec<u64> = vec![0; n_slots_us];
    let mut slots_overlap: Vec<u64> = vec![0; n_slots_us];
    let mut slots_kind: Vec<[u64; 4]> = vec![[0; 4]; n_slots_us];
    for l in &locals {
        for s in 0..n_slots_us {
            slots_totals[s] += l.slots[s].total;
            slots_overlap[s] += l.slots[s].overlap;
            for k in 0..4 {
                slots_kind[s][k] += l.slots[s].kind_total[k];
            }
        }
    }
    let mut accel: Vec<u8> = Vec::with_capacity(n_slots_us * SLOT_SIZE);
    for s in 0..n_slots_us {
        accel.extend_from_slice(&slots_totals[s].to_le_bytes());
        accel.extend_from_slice(&slots_overlap[s].to_le_bytes());
        for k in 0..4 {
            accel.extend_from_slice(&slots_kind[s][k].to_le_bytes());
        }
        for tier in 0..3 {
            let mut hp: BinaryHeap<u32> = BinaryHeap::with_capacity(ACCEL_K + 8);
            for l in locals.iter_mut() {
                // take the per-thread heap out so its memory is released right
                // away while the global slot is being built
                let shard = std::mem::take(&mut l.slots[s].heaps[tier]);
                for &key in shard.iter() {
                    if hp.len() < ACCEL_K {
                        hp.push(key);
                    } else if let Some(&worst) = hp.peek() {
                        if key < worst {
                            hp.pop();
                            hp.push(key);
                        }
                    }
                }
            }
            let cands = hp.into_sorted_vec();
            for j in 0..ACCEL_K {
                let v = if j < cands.len() {
                    accel_id(cands[j])
                } else {
                    u32::MAX
                };
                accel.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    crate::index::release_free_pages();
    stage!("accel-fin");

    // ---- merge per-kind single-byte tables -------------------------------
    let mut bytek: Vec<u8> = Vec::new();
    let has_bytek = kind_counts.is_some();
    if has_bytek {
        bytek = vec![0u8; BYTEK_SIZE];
        for b in 0..256usize {
            for kd in 0..4usize {
                for tier in 0..3usize {
                    let mut hp: BinaryHeap<u32> = BinaryHeap::with_capacity(ACCEL_K + 8);
                    for l in locals.iter_mut() {
                        let shard = std::mem::take(&mut l.bytek[b][kd * 3 + tier]);
                        for &key in shard.iter() {
                            if hp.len() < ACCEL_K {
                                hp.push(key);
                            } else if let Some(&worst) = hp.peek() {
                                if key < worst {
                                    hp.pop();
                                    hp.push(key);
                                }
                            }
                        }
                    }
                    let cands = hp.into_sorted_vec();
                    let base = ((b * 4 + kd) * 3 + tier) * ACCEL_K * 4;
                    for j in 0..ACCEL_K {
                        let v = if j < cands.len() {
                            accel_id(cands[j])
                        } else {
                            u32::MAX
                        };
                        bytek[base + j * 4..base + j * 4 + 4].copy_from_slice(&v.to_le_bytes());
                    }
                }
            }
        }
    }
    stage!("bytek-fin");

    // ---- merge postings (first varint rewritten per chunk) ----------------
    let mut gram_off: Vec<u32> = Vec::with_capacity(65537);
    let mut gram_data: Vec<u8> = Vec::new();
    gram_off.push(0);
    for kk in 0..65536 {
        let mut prev = 0u32;
        for l in locals.iter_mut() {
            let first = l.bi_first[kk];
            if first == u32::MAX {
                continue;
            }
            let chunk = &l.bi_buf[kk];
            let skip = varint_len(first);
            put_varint(&mut gram_data, first - prev);
            gram_data.extend_from_slice(&chunk[skip..]);
            prev = l.bi_last[kk];
            l.bi_buf[kk] = Vec::new();
        }
        gram_off.push(gram_data.len() as u32);
    }

    let mut tri_keys: Vec<u32> = Vec::new();
    for l in locals.iter() {
        tri_keys.extend(l.tri_buf.keys().copied());
    }
    tri_keys.sort_unstable();
    tri_keys.dedup();
    let mut tri_off: Vec<u32> = Vec::with_capacity(tri_keys.len() + 1);
    tri_off.push(gram_data.len() as u32);
    for k in &tri_keys {
        let mut prev = 0u32;
        for l in locals.iter_mut() {
            if let Some(chunk) = l.tri_buf.remove(k) {
                let (first, last) = l.tri_fl.remove(k).unwrap_or((0, 0));
                let skip = varint_len(first);
                put_varint(&mut gram_data, first - prev);
                gram_data.extend_from_slice(&chunk[skip..]);
                prev = last;
            }
        }
        tri_off.push(gram_data.len() as u32);
    }
    for l in locals.iter_mut() {
        l.tri_buf = FxMap::default();
    }

    let mut quad_keys: Vec<u32> = Vec::new();
    for l in locals.iter() {
        quad_keys.extend(l.quad_buf.keys().copied());
    }
    quad_keys.sort_unstable();
    quad_keys.dedup();
    let mut quad_off: Vec<u32> = Vec::with_capacity(quad_keys.len() + 1);
    quad_off.push(gram_data.len() as u32);
    for k in &quad_keys {
        let mut prev = 0u32;
        for l in locals.iter_mut() {
            if let Some(chunk) = l.quad_buf.remove(k) {
                let (first, last) = l.quad_fl.remove(k).unwrap_or((0, 0));
                let skip = varint_len(first);
                put_varint(&mut gram_data, first - prev);
                gram_data.extend_from_slice(&chunk[skip..]);
                prev = last;
            }
        }
        quad_off.push(gram_data.len() as u32);
    }
    for l in locals.iter_mut() {
        l.quad_buf = FxMap::default();
    }
    crate::index::release_free_pages();
    stage!("postings-fin");

    // ---- merge extensions -------------------------------------------------
    let mut ext_map: FxMap<Vec<u8>, u32> = FxMap::default();
    let mut ext_lists: Vec<Vec<u32>> = Vec::new();
    for l in locals.iter_mut() {
        let em = std::mem::take(&mut l.ext_map);
        let mut el = std::mem::take(&mut l.ext_lists);
        for (ext, li) in em {
            match ext_map.get(&ext) {
                Some(&gi) => ext_lists[gi as usize].extend_from_slice(&el[li as usize]),
                None => {
                    let gi = ext_lists.len() as u32;
                    ext_lists.push(std::mem::take(&mut el[li as usize]));
                    ext_map.insert(ext, gi);
                }
            }
        }
    }
    drop(locals);

    let mut ext_pairs: Vec<(Vec<u8>, u32)> = ext_map.into_iter().collect();
    ext_pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut ext_keys: Vec<u8> = Vec::new();
    let mut ext_key_off: Vec<u32> = Vec::with_capacity(ext_pairs.len() + 1);
    let mut ext_off: Vec<u32> = Vec::with_capacity(ext_pairs.len() + 1);
    let mut ext_data: Vec<u8> = Vec::new();
    for (k, li) in &ext_pairs {
        ext_key_off.push(ext_keys.len() as u32);
        ext_keys.extend_from_slice(k);
        ext_off.push(ext_data.len() as u32);
        let mut prev = 0u32;
        for &id in &ext_lists[*li as usize] {
            put_varint(&mut ext_data, id - prev);
            prev = id;
        }
    }
    ext_key_off.push(ext_keys.len() as u32);
    ext_off.push(ext_data.len() as u32);

    let mut tri_slot_keys: Vec<u32> = tri_slot_map.keys().copied().collect();
    tri_slot_keys.sort_unstable();
    let tri_slot: Vec<u32> = tri_slot_keys.iter().map(|k| tri_slot_map[k]).collect();
    let mut quad_slot_keys: Vec<u32> = quad_slot_map.keys().copied().collect();
    quad_slot_keys.sort_unstable();
    let quad_slot: Vec<u32> = quad_slot_keys.iter().map(|k| quad_slot_map[k]).collect();

    let mut long_keys: Vec<Vec<u128>> = Vec::with_capacity(LONG_LENS);
    let mut long_slots: Vec<Vec<u32>> = Vec::with_capacity(LONG_LENS);
    for li in 0..LONG_LENS {
        let mut keys: Vec<u128> = long_slot_maps[li].keys().copied().collect();
        keys.sort_unstable();
        let slots: Vec<u32> = keys.iter().map(|k| long_slot_maps[li][k]).collect();
        long_keys.push(keys);
        long_slots.push(slots);
    }
    let long_slot_count: usize = long_slots.iter().map(|v| v.len()).sum();

    if timing {
        eprintln!(
            "[ngram] total {:.2}s (threads={}) long_slots={}",
            t0.elapsed().as_secs_f64(),
            threads,
            long_slot_count
        );
    }
    GramData {
        gram_off,
        gram_data,
        tri_keys,
        tri_off,
        quad_keys,
        quad_off,
        long_keys,
        long_slots,
        accel,
        bytek,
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
    pub long_keys: [&'a [u128]; LONG_LENS],
    pub long_slots: [&'a [u32]; LONG_LENS],
    pub accel: &'a [u8],
    /// [byte][kind][tier] ranked ids; empty for the pinyin index.
    pub bytek: &'a [u8],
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

    /// Base entries of `kind` matched by the gram.
    #[inline]
    pub fn slot_kind_total(&self, slot: usize, kind: u8) -> u64 {
        let b = self.slot_bytes(slot);
        let o = 16 + (kind as usize).min(3) * 8;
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

    /// Ranked ids for `tier` of `slot`, up to `ACCEL_K`, without padding.
    #[inline]
    pub fn slot_tier_ids(&self, slot: usize, tier: usize, out: &mut Vec<u32>) {
        let b = self.slot_bytes(slot);
        let o = SLOT_TIERS_OFF + tier * ACCEL_K * 4;
        for j in 0..ACCEL_K {
            let p = o + j * 4;
            let v = u32::from_le_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]);
            if v == u32::MAX {
                break;
            }
            out.push(v);
        }
    }

    /// Kind-restricted ranked ids for a single-byte term (`None` when the
    /// index has no per-kind tables, e.g. the pinyin gram index).
    pub fn bytek_tier_ids(&self, byte: u8, kind: u8, tier: usize, out: &mut Vec<u32>) -> bool {
        if self.bytek.len() < BYTEK_SIZE {
            return false;
        }
        let base = ((byte as usize * 4 + (kind as usize & 3)) * 3 + tier.min(2)) * ACCEL_K * 4;
        for j in 0..ACCEL_K {
            let p = base + j * 4;
            let v = u32::from_le_bytes([
                self.bytek[p],
                self.bytek[p + 1],
                self.bytek[p + 2],
                self.bytek[p + 3],
            ]);
            if v == u32::MAX {
                break;
            }
            out.push(v);
        }
        true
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
            5..=12 => {
                let li = term.len() - 5;
                let mut k: u128 = 0;
                for &b in term {
                    k = (k << 8) | b as u128;
                }
                self.long_keys[li]
                    .binary_search(&k)
                    .ok()
                    .map(|i| self.long_slots[li][i] as usize)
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
