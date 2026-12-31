//! Query parsing and execution.
//!
//! The scan runs over the concatenated name arena with `memchr`, so a query
//! touches memory sequentially. Every distinct name is scored once, then
//! expanded to the entries that carry it.

use std::time::Instant;

use crate::index::{LiveIndex, KIND_DIR, KIND_FILE, KIND_LINK};

#[derive(Clone, Debug)]
pub struct Term {
    /// ASCII-lowercased needle.
    pub text: Vec<u8>,
    pub negate: bool,
    pub prefix: bool,
    pub suffix: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Query {
    pub raw: String,
    pub terms: Vec<Term>,
    pub exts: Vec<Vec<u8>>,
    pub in_path: Option<String>,
    pub kind: Option<u8>,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub path: String,
    pub name: String,
    pub kind: u8,
    pub size: u64,
    pub mtime: u32,
    pub score: u32,
}

#[derive(Debug, Default)]
pub struct SearchResult {
    pub hits: Vec<Hit>,
    /// Matching entries across the whole index, not just the returned page.
    pub total: u64,
    pub names_scanned: u64,
    pub names_matched: u64,
    pub took_ns: u128,
}

impl Query {
    pub fn parse(input: &str, home: Option<&str>) -> Query {
        let mut q = Query {
            raw: input.to_string(),
            ..Default::default()
        };
        for token in tokenize(input) {
            if let Some(v) = token.strip_prefix("ext:") {
                for e in v.split(',') {
                    let e = e.trim_start_matches('.').to_ascii_lowercase();
                    if !e.is_empty() {
                        q.exts.push(e.into_bytes());
                    }
                }
                continue;
            }
            if let Some(v) = token.strip_prefix("in:") {
                let mut p = v.to_string();
                if let Some(h) = home {
                    if p == "~" {
                        p = h.to_string();
                    } else if let Some(rest) = p.strip_prefix("~/") {
                        p = format!("{}/{}", h, rest);
                    }
                }
                q.in_path = Some(p.trim_end_matches('/').to_string());
                continue;
            }
            if let Some(v) = token.strip_prefix("type:") {
                q.kind = match v {
                    "file" => Some(KIND_FILE),
                    "dir" | "folder" => Some(KIND_DIR),
                    "link" => Some(KIND_LINK),
                    "other" => Some(crate::index::KIND_OTHER),
                    _ => None,
                };
                continue;
            }
            if token.is_empty() {
                continue;
            }
            let (negate, body) = match token.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, token.as_str()),
            };
            if body.is_empty() {
                continue;
            }
            let (prefix, body) = match body.strip_prefix('^') {
                Some(rest) => (true, rest),
                None => (false, body),
            };
            let (suffix, body) = match body.strip_suffix('$') {
                Some(rest) if !rest.is_empty() => (true, rest),
                _ => (false, body),
            };
            let text: Vec<u8> = body.as_bytes().iter().map(|b| b.to_ascii_lowercase()).collect();
            if !text.is_empty() {
                q.terms.push(Term {
                    text,
                    negate,
                    prefix: prefix && !negate,
                    suffix: suffix && !negate,
                });
            }
        }
        q
    }
}

fn tokenize(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                if !in_quotes {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[inline]
fn lo(b: u8) -> u8 {
    b.to_ascii_lowercase()
}

#[inline]
fn eq_ic(hay: &[u8], needle_lower: &[u8]) -> bool {
    if hay.len() != needle_lower.len() {
        return false;
    }
    for i in 0..hay.len() {
        if lo(hay[i]) != needle_lower[i] {
            return false;
        }
    }
    true
}

/// First case-insensitive occurrence of `needle` in `hay`, if any.
fn find_ic(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > hay.len() {
        return None;
    }
    let n0 = needle[0];
    let mut i = 0usize;
    while i + needle.len() <= hay.len() {
        let sub = &hay[i..];
        let pos = if n0.is_ascii_alphabetic() {
            memchr::memchr2(n0, n0.to_ascii_uppercase(), sub)?
        } else {
            memchr::memchr(n0, sub)?
        };
        i += pos;
        if i + needle.len() > hay.len() {
            return None;
        }
        if eq_ic(&hay[i..i + needle.len()], needle) {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

/// Score one distinct name against the terms. `None` = filtered out.
fn score_name(name: &[u8], q: &Query) -> Option<u32> {
    let mut score = 0u32;
    for t in &q.terms {
        if t.negate {
            if find_ic(name, &t.text).is_some() {
                return None;
            }
            continue;
        }
        if t.prefix {
            if name.len() < t.text.len() || !eq_ic(&name[..t.text.len()], &t.text) {
                return None;
            }
            score += 900;
            continue;
        }
        if t.suffix {
            if name.len() < t.text.len() || !eq_ic(&name[name.len() - t.text.len()..], &t.text) {
                return None;
            }
            score += 850;
            continue;
        }
        let pos = find_ic(name, &t.text)?;
        if pos == 0 {
            score += if name.len() == t.text.len() { 1200 } else { 1000 };
        } else if !is_word_byte(name[pos - 1]) {
            score += 700;
        } else {
            score += 400;
        }
    }
    // Prefer shorter names when scores tie.
    score = score.saturating_add((64u32).saturating_sub(name.len() as u32));
    Some(score)
}

/// Every name id whose bytes contain `needle` (case-insensitive), scanned over
/// the contiguous arena.
#[inline]
fn pack_key(score: u32, len: usize, id: u32) -> u64 {
    let inv_len = 255u32.saturating_sub(len.min(255) as u32);
    ((score.min(0xFFFF) as u64) << 40) | ((inv_len as u64) << 32) | (id as u64 & 0xFF_FFFF)
}

/// `in:` prefix filter that walks the ancestor chain instead of building the
/// full path string for every candidate.
struct InFilter {
    comps: Vec<Vec<u8>>,
    root_comps: Vec<Vec<Vec<u8>>>,
}

impl InFilter {
    fn new(path: &str, roots: &[String]) -> InFilter {
        let comps = path
            .split('/')
            .filter(|c| !c.is_empty())
            .map(|c| c.as_bytes().to_ascii_lowercase())
            .collect();
        let root_comps = roots
            .iter()
            .map(|r| {
                r.split('/')
                    .filter(|c| !c.is_empty())
                    .map(|c| c.as_bytes().to_ascii_lowercase())
                    .collect()
            })
            .collect();
        InFilter { comps, root_comps }
    }

    fn matches(&self, index: &LiveIndex<'_>, eid: u32, root: usize) -> bool {
        let mut chain: Vec<&str> = Vec::with_capacity(32);
        let mut cur = eid;
        loop {
            let e = index.raw_entry(cur);
            chain.push(index.name_str(e.name));
            if e.parent == crate::index::NO_PARENT {
                break;
            }
            cur = e.parent;
        }
        let rc = &self.root_comps[root];
        if rc.len() + chain.len() < self.comps.len() {
            return false;
        }
        for (i, want) in self.comps.iter().enumerate() {
            let got: &[u8] = if i < rc.len() {
                &rc[i]
            } else {
                chain[chain.len() - 1 - (i - rc.len())].as_bytes()
            };
            if got.len() != want.len() || !got.eq_ignore_ascii_case(want) {
                return false;
            }
        }
        true
    }
}

fn name_matches(index: &LiveIndex<'_>, q: &Query, nid: u32) -> bool {
    let name = index.name_bytes(nid);
    score_name(name, q).is_some() && (q.exts.is_empty() || ext_matches(name, &q.exts))
}

/// Resolve an `in:` path to the entry id of that directory, if indexed.
/// Matching is case-insensitive and walks children level by level, so it also
/// handles user-typed paths whose case differs from what is on disk.
fn resolve_in_dir(index: &LiveIndex<'_>, path: &str) -> Option<u32> {
    let comps: Vec<&[u8]> = path
        .split('/')
        .filter(|c| !c.is_empty())
        .map(|c| c.as_bytes())
        .collect();
    let mut best: Option<(usize, usize)> = None; // (root idx, component count)
    for (ri, r) in index.base.roots.iter().enumerate() {
        let rc: Vec<&str> = r.split('/').filter(|c| !c.is_empty()).collect();
        if rc.len() > comps.len() {
            continue;
        }
        let ok = rc
            .iter()
            .enumerate()
            .all(|(i, c)| comps[i].eq_ignore_ascii_case(c.as_bytes()));
        if ok && best.map_or(true, |(_, n)| rc.len() > n) {
            best = Some((ri, rc.len()));
        }
    }
    let (ri, used) = best?;
    let root = ri as u16;
    let mut parent = crate::index::NO_PARENT;
    for comp in &comps[used..] {
        let mut found: Option<u32> = None;
        for (nid, eid) in index.live_children(parent, root) {
            if index.name_bytes(nid).eq_ignore_ascii_case(comp) {
                found = Some(eid);
                break;
            }
        }
        let eid = found?;
        let e = index.entry(eid)?;
        if e.kind != KIND_DIR {
            return None;
        }
        parent = eid;
    }
    if parent == crate::index::NO_PARENT {
        return None;
    }
    Some(parent)
}

/// If `path` names an indexed root, return the entry ids of that root's
/// children (so `in:/` or `in:/Volumes/disk` can enumerate the whole root).
fn resolve_root_children(index: &LiveIndex<'_>, path: &str) -> Vec<u32> {
    let want = path.trim_end_matches('/');
    let want: &str = if want.is_empty() { "/" } else { want };
    for (ri, r) in index.base.roots.iter().enumerate() {
        let rr = if r == "/" { "/" } else { r.trim_end_matches('/') };
        if rr.eq_ignore_ascii_case(want) {
            return index
                .live_children(crate::index::NO_PARENT, ri as u16)
                .into_iter()
                .map(|(_, eid)| eid)
                .collect();
        }
    }
    Vec::new()
}

fn collect_subtree(index: &LiveIndex<'_>, dir: u32, out: &mut Vec<u32>) {
    let mut stack = vec![dir];
    while let Some(cur) = stack.pop() {
        out.push(cur);
        let e = match index.entry(cur) {
            Some(e) => e,
            None => continue,
        };
        if e.kind != KIND_DIR {
            continue;
        }
        for (_, cid) in index.live_children(cur, e.root) {
            stack.push(cid);
        }
    }
}

/// Scan the pinyin-initials column. The initial-string layout matches the name
/// arena (NUL-terminated entries), so a match can never cross two names.
fn scan_py(arena: &[u8], starts: &[u32], id_base: u32, needle: &[u8], out: &mut Vec<u64>) {
    let n = starts.len();
    if n == 0 || arena.is_empty() || needle.is_empty() || needle.len() > arena.len() {
        return;
    }
    let finder = memchr::memmem::Finder::new(needle);
    let mut id = 0usize;
    let mut last = u32::MAX;
    for o in finder.find_iter(arena) {
        while id < n {
            let end = if id + 1 < n {
                starts[id + 1] as usize
            } else {
                arena.len()
            };
            if end > o {
                break;
            }
            id += 1;
        }
        if id >= n {
            break;
        }
        let gid = id_base + id as u32;
        if gid == last {
            continue;
        }
        last = gid;
        let pos = o - starts[id] as usize;
        let base = if pos == 0 { 600 } else { 300 };
        out.push(pack_key(base, 0, gid));
    }
}

/// Scan one flat lowercased arena for a single free-text term, computing the
/// rank key inline from the match position instead of re-scanning each name.
/// Scores match `score_name` exactly.
///
/// `offs` holds name start offsets; the base arena appends a sentinel (so
/// `n_names = offs.len() - 1`), the overlay arena does not (`n_names =
/// offs.len()`), and for the last name the end is the arena length.
fn scan_one_term(
    arena: &[u8],
    offs: &[u32],
    n_names: usize,
    id_base: u32,
    needle: &[u8],
    out: &mut Vec<u64>,
) {
    if n_names == 0 || needle.is_empty() || arena.is_empty() || needle.len() > arena.len() {
        return;
    }
    #[inline]
    fn end_of(arena_len: usize, offs: &[u32], i: usize) -> usize {
        if i + 1 < offs.len() {
            offs[i + 1] as usize
        } else {
            arena_len
        }
    }
    let finder = memchr::memmem::Finder::new(needle);
    let mut id = 0usize;
    let mut last = u32::MAX;
    for o in finder.find_iter(arena) {
        while id < n_names && end_of(arena.len(), offs, id) <= o {
            id += 1;
        }
        if id >= n_names {
            break;
        }
        let gid = id_base + id as u32;
        if gid == last {
            continue;
        }
        last = gid;
        let start = offs[id] as usize;
        let end = end_of(arena.len(), offs, id) - 1; // drop the NUL terminator
        let len = end - start;
        let pos = o - start;
        let base = if pos == 0 {
            if len == needle.len() {
                1200
            } else {
                1000
            }
        } else if !is_word_byte(arena[o - 1]) {
            700
        } else {
            400
        };
        let score = base + 64u32.saturating_sub(len as u32);
        out.push(pack_key(score, len, gid));
    }
}

pub fn search(index: &LiveIndex<'_>, q: &Query, limit: usize) -> SearchResult {
    let t0 = Instant::now();
    let mut res = SearchResult::default();

    // ---- fast path: `in:` browse (no free-text terms) ----------------------
    if q.terms.is_empty() {
        if let Some(ip) = q.in_path.as_deref() {
            let roots: Vec<u32> = match resolve_in_dir(index, ip) {
                Some(dir) => vec![dir],
                None => resolve_root_children(index, ip),
            };
            if !roots.is_empty() {
                let mut eids: Vec<u32> = Vec::new();
                for r in roots {
                    collect_subtree(index, r, &mut eids);
                }
                res.names_scanned = eids.len() as u64;
                let mut keys: Vec<(u64, u32)> = Vec::with_capacity(eids.len());
                for eid in eids {
                    let e = match index.entry(eid) {
                        Some(e) => e,
                        None => continue,
                    };
                    if let Some(k) = q.kind {
                        if e.kind != k {
                            continue;
                        }
                    }
                    let name = index.name_bytes(e.name);
                    if !q.exts.is_empty() && !ext_matches(name, &q.exts) {
                        continue;
                    }
                    let score = score_name(name, q).unwrap_or(0);
                    keys.push((pack_key(score, name.len(), e.name), eid));
                }
                keys.sort_unstable_by(|a, b| b.0.cmp(&a.0));
                res.total = keys.len() as u64;
                res.names_matched = keys.len() as u64;
                for (k, eid) in keys.iter().take(limit) {
                    let e = index.entry(*eid).unwrap();
                    let id = (*k & 0xFF_FFFF) as u32;
                    res.hits.push(Hit {
                        path: index.path_of(*eid),
                        name: index.name_str(id).to_string(),
                        kind: e.kind,
                        size: e.size,
                        mtime: e.mtime,
                        score: (*k >> 40) as u32,
                    });
                }
                res.took_ns = t0.elapsed().as_nanos();
                return res;
            }
        }
    }

    // Pick the most selective positive term as the arena anchor.
    let anchor = q
        .terms
        .iter()
        .filter(|t| !t.negate && !t.prefix && !t.suffix)
        .max_by_key(|t| t.text.len());

    let mut cands: Vec<u64> = Vec::new();
    let single_term = q.terms.len() == 1
        && !q.terms[0].negate
        && !q.terms[0].prefix
        && !q.terms[0].suffix
        && q.exts.is_empty()
        && q.kind.is_none()
        && q.in_path.is_none();
    if single_term {
        // Inline scoring straight from arena offsets: skips the per-candidate
        // gather + re-scan that the general path needs.
        let t = &q.terms[0].text;
        let base_n = index.base.arena_off.len() - 1;
        scan_one_term(&index.base.arena, &index.base.arena_off, base_n, 0, t, &mut cands);
        if !index.ov.arena.is_empty() {
            let ov_n = index.ov.arena_off.len();
            scan_one_term(
                &index.ov.arena,
                &index.ov.arena_off,
                ov_n,
                index.ov.base_n_names,
                t,
                &mut cands,
            );
        }
        res.names_scanned = cands.len() as u64;
        // Pinyin initials as a secondary source for pure-letter queries: "sjbg"
        // finds 设计报告. Lower rank than any literal match of the same class.
        if !t.is_empty() && t.iter().all(|b| b.is_ascii_lowercase()) {
            let lit_len = cands.len();
            let mut py: Vec<u64> = Vec::new();
            let bn = index.ov.base_n_names as usize;
            scan_py(&index.base.py_arena, &index.base.py_off[..bn], 0, t, &mut py);
            if !index.ov.py_arena.is_empty() {
                scan_py(&index.ov.py_arena, &index.ov.py_off, index.ov.base_n_names, t, &mut py);
            }
            if !py.is_empty() {
                // Literal candidates and pinyin candidates are both in
                // ascending name-id order: merge, dropping ids already present.
                let mut p = 0usize;
                for k in py {
                    let g = (k & 0xFF_FFFF) as u32;
                    while p < lit_len && ((cands[p] & 0xFF_FFFF) as u32) < g {
                        p += 1;
                    }
                    if p < lit_len && ((cands[p] & 0xFF_FFFF) as u32) == g {
                        continue;
                    }
                    cands.push(k);
                }
            }
        }
    } else {
        let mut push = |id: u32| {
            let name = index.name_bytes(id);
            if !q.exts.is_empty() && !ext_matches(name, &q.exts) {
                return;
            }
            if let Some(score) = score_name(name, q) {
                cands.push(pack_key(score, name.len(), id));
            }
        };
        match anchor {
            Some(a) => {
                let mut ids: Vec<u32> = Vec::new();
                index.scan_arena(&a.text, &mut ids);
                res.names_scanned = ids.len() as u64;
                for id in ids {
                    push(id);
                }
            }
            None => {
                let total = index.n_names() as u32;
                for id in 0..total {
                    push(id);
                }
                res.names_scanned = total as u64;
            }
        }
    }
    res.names_matched = cands.len() as u64;

    let has_entry_filters = q.kind.is_some() || q.in_path.is_some();
    if !has_entry_filters {
        // Exact total without visiting every entry: CSR counts per matched
        // name, minus tombstones whose name still matches the query.
        let mut total: i64 = 0;
        for &k in &cands {
            let id = (k & 0xFF_FFFF) as u32;
            if id < index.ov.base_n_names {
                total += index.base.base_count(id) as i64;
            }
            if !index.ov.extra_entries.is_empty() {
                if let Some(v) = index.ov.extra_entries.get(&id) {
                    total += v.len() as i64;
                }
            }
        }
        if index.ov.deleted_base.iter().any(|&w| w != 0) {
            for eid in index.ov.iter_deleted_base() {
                let nid = index.base.entries[eid as usize].name;
                if name_matches(index, q, nid) {
                    total -= 1;
                }
            }
        }
        if index.ov.deleted_added.iter().any(|&w| w != 0) {
            for eid in index.ov.iter_deleted_added() {
                let nid = index.ov.entries[(eid - index.ov.base_n_entries) as usize].name;
                if name_matches(index, q, nid) {
                    total -= 1;
                }
            }
        }
        res.total = total.max(0) as u64;

        // Only the best TOP candidates matter; select in O(n).
        const TOP: usize = 4096;
        if cands.len() > TOP {
            let k = cands.len() - TOP;
            cands.select_nth_unstable(k);
            cands.drain(..k);
        }
        cands.sort_unstable();
        for &k in cands.iter().rev() {
            if res.hits.len() >= limit {
                break;
            }
            let id = (k & 0xFF_FFFF) as u32;
            let score = (k >> 40) as u32;
            for &eid in index.entries_for_name(id).iter() {
                if res.hits.len() >= limit {
                    break;
                }
                if let Some(e) = index.entry(eid) {
                    res.hits.push(Hit {
                        path: index.path_of(eid),
                        name: index.name_str(id).to_string(),
                        kind: e.kind,
                        size: e.size,
                        mtime: e.mtime,
                        score,
                    });
                }
            }
        }
    } else {
        // Per-entry filters: rank order, count and collect in one pass.
        cands.sort_unstable();
        let in_filter = q.in_path.as_ref().map(|p| InFilter::new(p, index.base.roots));
        for &k in cands.iter().rev() {
            let id = (k & 0xFF_FFFF) as u32;
            let score = (k >> 40) as u32;
            let mut hit_name: Option<String> = None;
            for &eid in index.entries_for_name(id).iter() {
                let e = match index.entry(eid) {
                    Some(e) => e,
                    None => continue,
                };
                if let Some(want) = q.kind {
                    if e.kind != want {
                        continue;
                    }
                }
                if let Some(f) = &in_filter {
                    if !f.matches(index, eid, e.root as usize) {
                        continue;
                    }
                }
                res.total += 1;
                if res.hits.len() < limit {
                    let name = hit_name
                        .get_or_insert_with(|| index.name_str(id).to_string())
                        .clone();
                    res.hits.push(Hit {
                        path: index.path_of(eid),
                        name,
                        kind: e.kind,
                        size: e.size,
                        mtime: e.mtime,
                        score,
                    });
                }
            }
        }
    }
    res.took_ns = t0.elapsed().as_nanos();
    res
}

fn ext_matches(name: &[u8], exts: &[Vec<u8>]) -> bool {
    let dot = match name.iter().rposition(|&b| b == b'.') {
        Some(d) => d,
        None => return false,
    };
    let ext = &name[dot + 1..];
    exts.iter().any(|e| eq_ic(ext, e))
}
