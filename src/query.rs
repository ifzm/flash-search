//! Query parsing and execution.
//!
//! The scan runs over the concatenated name arena with `memchr`, so a query
//! touches memory sequentially. Every distinct name is scored once, then
//! expanded to the entries that carry it.

use std::time::Instant;

use crate::index::{LiveIndex, KIND_DIR, KIND_FILE, KIND_LINK, NO_PARENT};
use crate::ngram::{GramView, ACCEL_K};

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


/// If `ip` matches an indexed root path, its root index.
fn resolve_root_index(base: &crate::index::IndexView<'_>, ip: &str) -> Option<usize> {
    let want = ip.trim_end_matches('/');
    let want: &str = if want.is_empty() { "/" } else { want };
    for (ri, r) in base.roots.iter().enumerate() {
        let rr = if r == "/" { "/" } else { r.trim_end_matches('/') };
        if rr.eq_ignore_ascii_case(want) {
            return Some(ri);
        }
    }
    None
}

/// Scope of an `in:` query: a directory's DFS subtree range, or a root.
#[derive(Clone, Copy)]
struct InScope {
    /// DFS range `[lo, hi)` for directory scopes.
    lo: u32,
    hi: u32,
    /// For root scopes: match entries by their `root` field instead.
    root: Option<u16>,
}

impl InScope {
    #[inline]
    fn contains(&self, base: &crate::index::IndexView<'_>, eid: u32) -> bool {
        match self.root {
            Some(r) => base.entries[eid as usize].root == r,
            None => {
                let o = base.ord[eid as usize];
                o >= self.lo && o < self.hi
            }
        }
    }
}

/// Scope membership for an overlay entry: walk its parent chain (which may
/// include other overlay entries) until it reaches a base entry.
fn overlay_in_scope(index: &LiveIndex<'_>, scope: &InScope, mut eid: u32) -> bool {
    let base = index.base;
    let bn = index.ov.base_n_entries;
    loop {
        if eid < bn {
            return scope.contains(&base, eid);
        }
        let oe = match index.ov.entries.get((eid - bn) as usize) {
            Some(e) => *e,
            None => return true,
        };
        if oe.parent == NO_PARENT {
            return true; // conservatively treat orphan overlay entries as in scope
        }
        eid = oe.parent;
    }
}

fn in_scope_of(
    base: &crate::index::IndexView<'_>,
    dir: Option<u32>,
    ip: &str,
) -> Option<InScope> {
    if base.ord.len() != base.entries.len() || base.sub_count.len() != base.entries.len() {
        return None;
    }
    match dir {
        Some(d) => {
            let lo = base.ord[d as usize];
            Some(InScope {
                lo,
                hi: lo.checked_add(base.sub_count[d as usize])?,
                root: None,
            })
        }
        None => Some(InScope {
            lo: 0,
            hi: 0,
            root: Some(resolve_root_index(base, ip)? as u16),
        }),
    }
}

/// Collect live overlay entries inside `scope` (bounded; `None` when the
/// overlay is too large and the caller should fall back to the walk).
fn overlay_scope_pairs(
    index: &LiveIndex<'_>,
    scope: &InScope,
    ext: Option<&[Vec<u8>]>,
    kind: Option<u8>,
) -> Option<Vec<(u64, u32)>> {
    let base = index.base;
    let bn = index.ov.base_n_entries;
    let mut out: Vec<(u64, u32)> = Vec::new();
    for (li, _) in index.ov.entries.iter().enumerate() {
        let eid = bn + li as u32;
        let e = match index.entry(eid) {
            Some(e) => e,
            None => continue,
        };
        if !overlay_in_scope(index, scope, eid) {
            continue;
        }
        let name = index.name_bytes(e.name);
        if let Some(exts) = ext {
            if !ext_matches(name, exts) {
                continue;
            }
        }
        if let Some(k) = kind {
            if e.kind != k {
                continue;
            }
        }
        if out.len() >= 4096 {
            return None;
        }
        let score = 64u32.saturating_sub(name.len() as u32);
        out.push((pack_key(score, name.len(), e.name), eid));
    }
    Some(out)
}

#[inline]
fn pair_better(a: &(u64, u32), b: &(u64, u32)) -> bool {
    a.0 > b.0 || (a.0 == b.0 && a.1 < b.1)
}

/// Merge base (already best-first) and overlay candidate pairs, emit `limit`
/// hits.
fn emit_in_hits(
    index: &LiveIndex<'_>,
    base_hits: &[(u64, u32)],
    mut ov_hits: Vec<(u64, u32)>,
    limit: usize,
    res: &mut SearchResult,
) {
    ov_hits.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut i = 0usize;
    let mut j = 0usize;
    while res.hits.len() < limit && (i < base_hits.len() || j < ov_hits.len()) {
        let take_base = match (base_hits.get(i), ov_hits.get(j)) {
            (Some(b), Some(o)) => !pair_better(o, b),
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        let (k, eid) = if take_base {
            i += 1;
            base_hits[i - 1]
        } else {
            j += 1;
            ov_hits[j - 1]
        };
        let e = match index.entry(eid) {
            Some(e) => e,
            None => continue,
        };
        let id = key_id(k);
        res.hits.push(Hit {
            path: index.path_of(eid),
            name: index.name_str(id).to_string(),
            kind: e.kind,
            size: e.size,
            mtime: e.mtime,
            score: key_score(k),
        });
    }
}

/// Term-less `in:` browse (no kind/ext filter): O(1) exact total from the
/// precomputed subtree sizes, hits from the length-sorted name table scanning
/// until the page is filled (bounded; overlay entries are merged in).
fn fast_in_browse(
    index: &LiveIndex<'_>,
    dir: Option<u32>,
    ip: &str,
    limit: usize,
    t0: Instant,
    kind: Option<u8>,
) -> Option<SearchResult> {
    let base = index.base;
    let scope = in_scope_of(&base, dir, ip)?;
    // Small (or sparse) subtrees are cheaper to enumerate directly: scanning
    // the global length order would mostly skip names outside the scope.
    let scope_size: u64 = match dir {
        Some(d) => base.sub_count[d as usize] as u64,
        None => base
            .base_children(NO_PARENT)
            .iter()
            .filter(|&&e| Some(base.entries[e as usize].root) == scope.root)
            .map(|&e| base.sub_count[e as usize] as u64)
            .sum(),
    };
    if scope_size <= 20_000 {
        return None;
    }
    let ov_pairs = overlay_scope_pairs(index, &scope, None, kind)?;

    let mut total: i64 = match (dir, kind) {
        (Some(d), None) => base.sub_count[d as usize] as i64,
        (Some(d), Some(k)) => {
            let doc = base.dir_ord[d as usize];
            if doc == u32::MAX {
                0
            } else {
                base.subk[doc as usize * 4 + (k as usize).min(3)] as i64
            }
        }
        (None, kind) => {
            let r = scope.root?;
            let mut s = 0i64;
            for &eid in base.base_children(NO_PARENT) {
                let e = &base.entries[eid as usize];
                if e.root != r {
                    continue;
                }
                match kind {
                    None => s += base.sub_count[eid as usize] as i64,
                    Some(k) => {
                        if e.kind == KIND_DIR {
                            let doc = base.dir_ord[eid as usize];
                            s += base.subk[doc as usize * 4 + (k as usize).min(3)] as i64;
                        } else if e.kind == k {
                            s += 1;
                        }
                    }
                }
            }
            s
        }
    };
    if index.ov.deleted_base.iter().any(|&w| w != 0) {
        for eid in index.ov.iter_deleted_base() {
            if !scope.contains(&base, eid) {
                continue;
            }
            if let Some(k) = kind {
                if base.entries[eid as usize].kind != k {
                    continue;
                }
            }
            total -= 1;
        }
    }
    total += ov_pairs.len() as i64;

    let mut res = SearchResult::default();
    let max_names = if kind.is_some() { 200_000 } else { 60_000 };
    const MAX_ENTRIES: usize = 2_000_000;
    let mut names_checked = 0usize;
    let mut entries_checked = 0usize;
    let mut base_hits: Vec<(u64, u32)> = Vec::with_capacity(limit);
    'outer: for &nid in base.len_sorted {
        if base_hits.len() >= limit {
            break;
        }
        if names_checked >= max_names || entries_checked >= MAX_ENTRIES {
            return None;
        }
        names_checked += 1;
        let name = base.name_bytes(nid);
        let score = 64u32.saturating_sub(name.len() as u32);
        let key = pack_key(score, name.len(), nid);
        match kind {
            None => {
                for &eid in base.entries_for_name(nid) {
                    entries_checked += 1;
                    if entries_checked >= MAX_ENTRIES {
                        return None;
                    }
                    if index.ov.is_deleted(eid) || !scope.contains(&base, eid) {
                        continue;
                    }
                    base_hits.push((key, eid));
                    if base_hits.len() >= limit {
                        break 'outer;
                    }
                }
            }
            Some(k) => {
                for &eid in base.kind_entries(nid, k) {
                    entries_checked += 1;
                    if entries_checked >= MAX_ENTRIES {
                        return None;
                    }
                    if index.ov.is_deleted(eid) || !scope.contains(&base, eid) {
                        continue;
                    }
                    base_hits.push((key, eid));
                    if base_hits.len() >= limit {
                        break 'outer;
                    }
                }
            }
        }
    }
    emit_in_hits(index, &base_hits, ov_pairs, limit, &mut res);
    res.total = total.max(0) as u64;
    res.names_matched = res.total;
    res.names_scanned = names_checked as u64;
    res.took_ns = t0.elapsed().as_nanos();
    Some(res)
}

/// Term-less `in:` + `ext:`: candidates come from the extension postings,
/// ordered by the same rank key; only entries inside the scope are counted /
/// emitted (overlay entries matching the extension are merged in).
fn fast_in_ext(
    index: &LiveIndex<'_>,
    dir: Option<u32>,
    ip: &str,
    q: &Query,
    limit: usize,
    t0: Instant,
    kind: Option<u8>,
) -> Option<SearchResult> {
    let base = index.base;
    let scope = in_scope_of(&base, dir, ip)?;
    let ov_pairs = overlay_scope_pairs(index, &scope, Some(&q.exts), kind)?;
    let mut ids: Vec<u32> = Vec::new();
    let mut tmp: Vec<u32> = Vec::new();
    for e in &q.exts {
        if base.gram.ext_postings(e, &mut tmp) {
            ids.extend_from_slice(&tmp);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    const MAX_ENTRIES: usize = 2_000_000;
    let mut total: i64 = 0;
    let mut entries_checked = 0usize;
    let mut pairs: Vec<(u64, u32)> = Vec::new();
    for &nid in &ids {
        let name = base.name_bytes(nid);
        let score = 64u32.saturating_sub(name.len() as u32);
        let key = pack_key(score, name.len(), nid);
        let eids: &[u32] = match kind {
            Some(k) => base.kind_entries(nid, k),
            None => base.entries_for_name(nid),
        };
        for &eid in eids {
            entries_checked += 1;
            if entries_checked >= MAX_ENTRIES {
                return None;
            }
            if index.ov.is_deleted(eid) || !scope.contains(&base, eid) {
                continue;
            }
            total += 1;
            pairs.push((key, eid));
        }
    }
    total += ov_pairs.len() as i64;
    pairs.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut res = SearchResult::default();
    for &(k, eid) in pairs.iter().take(limit) {
        let e = match index.entry(eid) {
            Some(e) => e,
            None => continue,
        };
        let id = key_id(k);
        res.hits.push(Hit {
            path: index.path_of(eid),
            name: index.name_str(id).to_string(),
            kind: e.kind,
            size: e.size,
            mtime: e.mtime,
            score: key_score(k),
        });
    }
    if res.hits.len() < limit && !ov_pairs.is_empty() {
        // overlay entries can outrank the tail of the base page
        let mut base_hits: Vec<(u64, u32)> = pairs.clone();
        base_hits.truncate(limit);
        let mut merged = SearchResult::default();
        emit_in_hits(index, &base_hits, ov_pairs, limit, &mut merged);
        res.hits = merged.hits;
    }
    res.total = total.max(0) as u64;
    res.names_matched = res.total;
    res.took_ns = t0.elapsed().as_nanos();
    Some(res)
}

pub fn legacy_search(index: &LiveIndex<'_>, q: &Query, limit: usize) -> SearchResult {
    let t0 = Instant::now();
    let mut res = SearchResult::default();

    // ---- fast path: `in:` browse (no free-text terms) ----------------------
    if q.terms.is_empty() {
        if let Some(ip) = q.in_path.as_deref() {
            let dir_opt = resolve_in_dir(index, ip);
            let roots: Vec<u32> = match dir_opt {
                Some(dir) => vec![dir],
                None => resolve_root_children(index, ip),
            };
            if !roots.is_empty() {
                // ME_NO_IN_FAST forces the reference streaming walk (used by
                // the differential test of the in: fast paths).
                let allow_fast = !std::env::var_os("ME_NO_IN_FAST").is_some();
                if allow_fast {
                    if q.exts.is_empty() {
                        if let Some(r) = fast_in_browse(index, dir_opt, ip, limit, t0, q.kind) {
                            return r;
                        }
                    } else if let Some(r) =
                        fast_in_ext(index, dir_opt, ip, q, limit, t0, q.kind)
                    {
                        return r;
                    }
                }
                // Streaming top-K over the subtree: `total` counts every live
                // qualifying entry (requires walking them all), while only the
                // best `limit` rank keys are kept in a bounded heap.
                #[derive(Clone, Copy, Eq, PartialEq)]
                struct Cand {
                    key: u64,
                    eid: u32,
                }
                // Natural order: a candidate is "greater" when it ranks better
                // (higher key, and for equal keys the smaller eid).
                impl Ord for Cand {
                    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
                        self.key
                            .cmp(&o.key)
                            .then_with(|| o.eid.cmp(&self.eid))
                    }
                }
                impl PartialOrd for Cand {
                    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
                        Some(self.cmp(o))
                    }
                }
                // Min-heap over the ranking: `Reverse` puts the worst survivor
                // on top so a better candidate replaces it.
                let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<Cand>> =
                    std::collections::BinaryHeap::with_capacity(limit + 1);
                let mut total: u64 = 0;
                let mut visited: u64 = 0;
                let mut stack: Vec<u32> = Vec::with_capacity(64);
                for r in &roots {
                    stack.push(*r);
                }
                while let Some(eid) = stack.pop() {
                    let e = match index.entry(eid) {
                        Some(e) => e,
                        None => continue,
                    };
                    visited += 1;
                    if e.kind == KIND_DIR {
                        for &c in index.base.base_children(eid) {
                            stack.push(c);
                        }
                        if let Some(v) = index.ov.children_added.get(&eid) {
                            for &c in v {
                                stack.push(c);
                            }
                        }
                    }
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
                    total += 1;
                    let key = pack_key(score, name.len(), e.name);
                    let cand = Cand { key, eid };
                    if heap.len() < limit {
                        heap.push(std::cmp::Reverse(cand));
                    } else if let Some(&std::cmp::Reverse(worst)) = heap.peek() {
                        if cand > worst {
                            heap.pop();
                            heap.push(std::cmp::Reverse(cand));
                        }
                    }
                }
                res.names_scanned = visited;
                res.total = total;
                res.names_matched = total;
                let mut v: Vec<Cand> = heap.into_vec().into_iter().map(|r| r.0).collect();
                v.sort_unstable_by(|a, b| b.key.cmp(&a.key).then_with(|| a.eid.cmp(&b.eid)));
                for c in v {
                    let e = match index.entry(c.eid) {
                        Some(e) => e,
                        None => continue,
                    };
                    let id = (c.key & 0xFF_FFFF) as u32;
                    res.hits.push(Hit {
                        path: index.path_of(c.eid),
                        name: index.name_str(id).to_string(),
                        kind: e.kind,
                        size: e.size,
                        mtime: e.mtime,
                        score: (c.key >> 40) as u32,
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
        .filter(|t| !t.negate)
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
                if a.text.len() >= 2 {
                    // n-gram candidates (all names containing the anchor) +
                    // overlay names; same set the full arena scan would yield.
                    let afinder = memchr::memmem::Finder::new(&a.text);
                    let mut ids = posting_candidates(&index.base.gram, &a.text, &mut |id| {
                        afinder.find(index.base.name_bytes(id)).is_some()
                    });
                    ids.extend(overlay_literal_ids(index, &a.text));
                    res.names_scanned = ids.len() as u64;
                    for id in ids {
                        push(id);
                    }
                } else {
                    let mut ids: Vec<u32> = Vec::new();
                    index.scan_arena(&a.text, &mut ids);
                    res.names_scanned = ids.len() as u64;
                    for id in ids {
                        push(id);
                    }
                }
            }
            None => {
                if q.terms.is_empty() && !q.exts.is_empty() {
                    // pure extension filter: walk the extension postings instead
                    // of every name in the index.
                    let mut ids: Vec<u32> = Vec::new();
                    let mut tmp: Vec<u32> = Vec::new();
                    for e in &q.exts {
                        if index.base.gram.ext_postings(e, &mut tmp) {
                            ids.extend_from_slice(&tmp);
                        }
                    }
                    ids.sort_unstable();
                    ids.dedup();
                    let bn = index.ov.base_n_names;
                    let total = index.ov.names.len();
                    for local in 0..total {
                        let gid = bn + local as u32;
                        if ext_matches(index.name_bytes(gid), &q.exts) {
                            ids.push(gid);
                        }
                    }
                    res.names_scanned = ids.len() as u64;
                    for id in ids {
                        push(id);
                    }
                } else {
                    let total = index.n_names() as u32;
                    for id in 0..total {
                        push(id);
                    }
                    res.names_scanned = total as u64;
                }
            }
        }
    }
    res.names_matched = cands.len() as u64;

    let has_entry_filters = q.kind.is_some() || q.in_path.is_some();
    if !has_entry_filters {
        // Exact live total over matched names: base CSR count plus the
        // overlay's per-name delta (additions minus tombstones).
        let mut total: i64 = 0;
        for &k in &cands {
            let id = (k & 0xFF_FFFF) as u32;
            total += index.live_count(id);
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

// ---------------------------------------------------------------------------
// v4 engine: n-gram postings + frequent-gram answer slots
// ---------------------------------------------------------------------------

#[inline]
fn key_id(k: u64) -> u32 {
    (k & 0xFF_FFFF) as u32
}

#[inline]
fn key_score(k: u64) -> u32 {
    (k >> 40) as u32
}

#[inline]
fn score_at(name: &[u8], pos: usize, tlen: usize) -> u32 {
    let base = if pos == 0 {
        if name.len() == tlen {
            1200
        } else {
            1000
        }
    } else if !is_word_byte(name[pos - 1]) {
        700
    } else {
        400
    };
    base + 64u32.saturating_sub(name.len() as u32)
}

fn intersect_sorted(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (small, big) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut out = Vec::with_capacity(small.len());
    let mut j = 0usize;
    for &v in small {
        while j < big.len() && big[j] < v {
            j += 1;
        }
        if j >= big.len() {
            break;
        }
        if big[j] == v {
            out.push(v);
        }
    }
    out
}

/// All base name ids whose blob (name or pinyin string, depending on `gram`)
/// contains `t`, ascending. `t.len() >= 2`; empty when a gram is missing.
/// For 4+ byte terms, stored 4-gram postings are preferred (sharper lists);
/// otherwise both trigrams of the window are used, which keeps the candidate
/// set a superset of the true matches.
fn posting_candidates_raw(gram: &GramView, t: &[u8]) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    let tl = t.len();
    if tl == 2 {
        let key = ((t[0] as u16) << 8) | t[1] as u16;
        gram.bi_postings(key, &mut out);
    } else if tl == 3 {
        let k = ((t[0] as u32) << 16) | ((t[1] as u32) << 8) | t[2] as u32;
        if !gram.tri_postings(k, &mut out) {
            return out;
        }
    } else if tl >= 4 {
        let mut qkeys: Vec<u32> = Vec::new();
        let mut tkeys: Vec<u32> = Vec::new();
        for w in t.windows(4) {
            let k4 = u32::from_be_bytes([w[0], w[1], w[2], w[3]]);
            if gram.quad_keys.binary_search(&k4).is_ok() {
                qkeys.push(k4);
            } else {
                tkeys.push(((w[0] as u32) << 16) | ((w[1] as u32) << 8) | w[2] as u32);
                tkeys.push(((w[1] as u32) << 16) | ((w[2] as u32) << 8) | w[3] as u32);
            }
        }
        qkeys.sort_unstable();
        qkeys.dedup();
        tkeys.sort_unstable();
        tkeys.dedup();
        let mut lists: Vec<Vec<u32>> = Vec::with_capacity(qkeys.len() + tkeys.len());
        for k in &tkeys {
            let mut l = Vec::new();
            if !gram.tri_postings(*k, &mut l) {
                return out; // a trigram never occurs => no match
            }
            lists.push(l);
        }
        for k in &qkeys {
            let mut l = Vec::new();
            if gram.quad_postings(*k, &mut l) {
                lists.push(l);
            }
        }
        if lists.is_empty() {
            return out;
        }
        lists.sort_unstable_by_key(|l| l.len());
        let mut cur = lists.remove(0);
        for other in &lists {
            if cur.is_empty() {
                break;
            }
            cur = intersect_sorted(&cur, other);
        }
        out = cur;
    } else {
        return out;
    }
    out
}

#[inline]
fn posting_candidates(gram: &GramView, t: &[u8], verify: &mut dyn FnMut(u32) -> bool) -> Vec<u32> {
    let mut out = posting_candidates_raw(gram, t);
    out.retain(|&id| verify(id));
    out
}

/// Lowercased-name ids of overlay names containing `t` (ascending).
fn overlay_literal_ids(index: &LiveIndex<'_>, t: &[u8]) -> Vec<u32> {
    let ov = index.ov;
    let mut out = Vec::new();
    if ov.arena.is_empty() || t.is_empty() {
        return out;
    }
    let finder = memchr::memmem::Finder::new(t);
    let bn = ov.base_n_names;
    let mut last = u32::MAX;
    for o in finder.find_iter(&ov.arena) {
        let local = ov.arena_off.partition_point(|&x| x as usize <= o) - 1;
        let gid = bn + local as u32;
        if gid != last {
            last = gid;
            out.push(gid);
        }
    }
    out
}

/// Overlay names whose pinyin initials contain `t` (ascending).
fn overlay_py_ids(index: &LiveIndex<'_>, t: &[u8], out: &mut Vec<u32>) {
    let ov = index.ov;
    if ov.py_arena.is_empty() {
        return;
    }
    let finder = memchr::memmem::Finder::new(t);
    let bn = ov.base_n_names;
    let mut last = u32::MAX;
    for o in finder.find_iter(&ov.py_arena) {
        let local = ov.py_off.partition_point(|&x| x as usize <= o) - 1;
        let gid = bn + local as u32;
        if gid != last {
            last = gid;
            out.push(gid);
        }
    }
}

/// Sum of live-count deltas for names changed by the overlay that the query
/// matches: literally, or through pinyin initials for ASCII-letter terms.
/// Combined with the base totals (literal + pinyin - overlap), this yields the
/// exact number of live entries the query matches.
fn delta_adjust(index: &LiveIndex<'_>, t: &[u8], alpha: bool) -> i64 {
    let ov = index.ov;
    if ov.delta.is_empty() {
        return 0;
    }
    let finder = memchr::memmem::Finder::new(t);
    let mut adj = 0i64;
    for (&nid, &d) in &ov.delta {
        if d == 0 {
            continue;
        }
        let mut hit = finder.find(index.name_bytes(nid)).is_some();
        if !hit && alpha {
            let py = index.py_bytes(nid);
            hit = !py.is_empty() && finder.find(py).is_some();
        }
        if hit {
            adj += d;
        }
    }
    adj
}


/// Delta adjustment for `^prefix` queries (names starting with `term`).
fn delta_adjust_prefix(index: &LiveIndex<'_>, term: &[u8]) -> i64 {
    let ov = index.ov;
    if ov.delta.is_empty() {
        return 0;
    }
    let mut adj = 0i64;
    for (&nid, &d) in &ov.delta {
        if d == 0 {
            continue;
        }
        if index.name_bytes(nid).starts_with(term) {
            adj += d;
        }
    }
    adj
}

/// `^prefix` single-term query: names starting with the prefix form a
/// contiguous range in `lc_sorted`, so ranking only touches that range.
fn search_prefix_term(index: &LiveIndex<'_>, term: &[u8], limit: usize) -> SearchResult {
    let t0 = Instant::now();
    let mut res = SearchResult::default();
    let base = index.base;
    let tl = term.len();
    let (lo, hi) = base.lc_range(term);
    let mut total: i64 = (base.lc_count[hi] - base.lc_count[lo]) as i64;

    let mut keys: Vec<u64> = Vec::with_capacity(hi - lo + 8);
    // Legacy score for a prefix-flagged term: 900 + length bonus.
    let score_of = |len: usize| 900u32 + 64u32.saturating_sub(len as u32);
    for i in lo..hi {
        let id = base.lc_sorted[i];
        let len = (base.arena_off[id as usize + 1] - base.arena_off[id as usize] - 1) as usize;
        keys.push(pack_key(score_of(len), len, id));
    }
    // overlay names starting with the prefix
    let bn = index.ov.base_n_names;
    for local in 0..index.ov.names.len() as u32 {
        let name = index.ov.name_bytes(local);
        if name.starts_with(term) {
            let gid = bn + local;
            keys.push(pack_key(score_of(name.len()), name.len(), gid));
        }
    }
    total += delta_adjust_prefix(index, term);
    res.total = total.max(0) as u64;
    res.names_matched = keys.len() as u64;

    if keys.len() > 4096 {
        let k = keys.len() - 4096;
        keys.select_nth_unstable(k);
        keys.drain(..k);
    }
    keys.sort_unstable();
    for &k in keys.iter().rev() {
        if res.hits.len() >= limit {
            break;
        }
        let id = key_id(k);
        let score = key_score(k);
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
    res.took_ns = t0.elapsed().as_nanos();
    res
}

fn search_fast_single(index: &LiveIndex<'_>, q: &Query, limit: usize) -> Option<SearchResult> {
    if q.terms.len() != 1 {
        return None;
    }
    let t = &q.terms[0];
    if t.negate || t.text.is_empty() || !q.exts.is_empty() || q.in_path.is_some() {
        return None;
    }
    if t.prefix && !t.suffix {
        if q.kind.is_some() {
            return None;
        }
        return Some(search_prefix_term(index, &t.text, limit));
    }
    if t.prefix || t.suffix {
        return None;
    }
    if let Some(kind) = q.kind {
        // Kind filter. Fastest: accel slot per-kind totals + ranked tier lists
        // (works for 1..=4 byte frequent grams). Single-byte terms have no
        // unigram postings, so if the slot cannot answer they fall back to the
        // legacy engine; longer terms use the complete posting path.
        // Pinyin participates only in unfiltered single-term queries, matching
        // the legacy engine.
        let tl = t.text.len();
        if tl <= 12 {
            if let Some(slot) = index.base.gram.slot_for_term(&t.text) {
                if let Some(r) = try_kind_accel(index, &t.text, kind, limit, slot) {
                    return Some(r);
                }
            }
        }
        if tl < 2 {
            return None;
        }
        return Some(search_single_term(index, &t.text, limit, Some(kind)));
    }
    Some(search_single_term(index, &t.text, limit, None))
}



/// Delta adjustment for kind-filtered totals: sums overlay per-(name, kind)
/// changes over names literally matching the term.
fn delta_kind_adjust(index: &LiveIndex<'_>, term: &[u8], kind: u8) -> i64 {
    let ov = index.ov;
    if ov.delta_kind.is_empty() {
        return 0;
    }
    let finder = memchr::memmem::Finder::new(term);
    let mut adj = 0i64;
    for (&key, &d) in &ov.delta_kind {
        if d == 0 || (key & 0xff) as u8 != kind {
            continue;
        }
        let nid = (key >> 8) as u32;
        if finder.find(index.name_bytes(nid)).is_some() {
            adj += d;
        }
    }
    adj
}

/// Kind-filtered single term answered from an accel slot: per-kind totals plus
/// the three ranked tier lists. Returns `None` when the (truncated) tier lists
/// cannot fill `limit` hits, so the caller falls back to the complete posting
/// path for exact hits.
fn try_kind_accel(
    index: &LiveIndex<'_>,
    term: &[u8],
    kind: u8,
    limit: usize,
    slot: usize,
) -> Option<SearchResult> {
    let t0 = Instant::now();
    let base = index.base;
    let gram = &base.gram;
    let tl = term.len();
    let mut res = SearchResult::default();
    let total = gram.slot_kind_total(slot, kind) as i64 + delta_kind_adjust(index, term, kind);
    let finder = memchr::memmem::Finder::new(term);

    let emit_name = |res: &mut SearchResult, id: u32, score: u32| {
        for &eid in base.kind_entries(id, kind) {
            if res.hits.len() >= limit {
                return;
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
        if let Some(v) = index.ov.extra_entries.get(&id) {
            for &eid in v {
                if res.hits.len() >= limit {
                    return;
                }
                if let Some(e) = index.entry(eid) {
                    if e.kind == kind {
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
        }
    };

    // Overlay names are not in the base tier lists. Bucket them by their own
    // tier so they can be merged into the same per-tier rank order.
    let mut ov_by_tier: [Vec<u64>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for id in overlay_literal_ids(index, term) {
        let name = index.name_bytes(id);
        if let Some(pos) = finder.find(name) {
            let score = score_at(name, pos, tl);
            let tier = if pos == 0 {
                0
            } else if !is_word_byte(name[pos - 1]) {
                1
            } else {
                2
            };
            ov_by_tier[tier].push(pack_key(score, name.len(), id));
        }
    }

    // Per tier: base tier list (top ACCEL_K) plus overlay names of that tier,
    // merged in rank order. A truncated tier that cannot fill the page means
    // hidden base names could still outrank later tiers -> fall back.
    let single_byte = tl == 1;
    let mut ids: Vec<u32> = Vec::new();
    let mut matched_names: u64 = 0;
    for tier in 0..3 {
        ids.clear();
        if single_byte {
            if !gram.bytek_tier_ids(term[0], kind, tier, &mut ids) {
                return None;
            }
        } else {
            gram.slot_tier_ids(slot, tier, &mut ids);
        }
        let truncated = ids.len() == ACCEL_K;

        let mut cands: Vec<u64> = Vec::with_capacity(ids.len() + ov_by_tier[tier].len());
        for &id in &ids {
            let len =
                (base.arena_off[id as usize + 1] - base.arena_off[id as usize] - 1) as usize;
            let base_score = match tier {
                0 => {
                    if len == tl {
                        1200
                    } else {
                        1000
                    }
                }
                1 => 700,
                _ => 400,
            };
            cands.push(pack_key(
                base_score + 64u32.saturating_sub(len as u32),
                len,
                id,
            ));
        }
        cands.extend_from_slice(&ov_by_tier[tier]);
        cands.sort_unstable_by(|a, b| b.cmp(a));
        matched_names += cands.len() as u64;
        for &k in &cands {
            if res.hits.len() >= limit {
                break;
            }
            emit_name(&mut res, key_id(k), key_score(k));
        }
        if res.hits.len() >= limit {
            break;
        }
        if truncated {
            return None; // could be hidden base names in this tier
        }
    }
    if res.hits.len() < limit {
        return None;
    }
    res.total = total.max(0) as u64;
    res.names_matched = matched_names;
    res.took_ns = t0.elapsed().as_nanos();
    Some(res)
}

/// Single positive free-text term, no filters. Literal matches come from the
/// accel slot (1..=4 byte frequent grams) or from posting intersection;
/// pinyin initials come from the second gram index. Ranked by the same packed
/// key the legacy engine produces, so results are identical.
fn search_single_term(
    index: &LiveIndex<'_>,
    term: &[u8],
    limit: usize,
    kind_only: Option<u8>,
) -> SearchResult {
    let t0 = Instant::now();
    let mut res = SearchResult::default();
    let tl = term.len();
    let base = index.base;
    let gram = &base.gram;
    let alpha = kind_only.is_none() && term.iter().all(|b| b.is_ascii_lowercase());
    let finder = memchr::memmem::Finder::new(term);

    let mut keys: Vec<u64> = Vec::with_capacity(512);
    let mut lit_total: i64 = 0;
    let mut lit_all: Option<Vec<u32>> = None;

    // ---- literal matches in the base index -------------------------------
    let slot0 = if tl <= 12 { gram.slot_for_term(term) } else { None };
    // Kind-filtered queries reaching this point use the posting path, which
    // must be complete for exact per-kind totals (no accel shortcut here).
    let lit_slot = if kind_only.is_none() { slot0 } else { None };
    if let Some(slot) = lit_slot {
        lit_total = gram.slot_total(slot) as i64;
        // Accel lists are already grouped by the tier of the first occurrence
        // and sorted by rank, so the score is arithmetic — no substring search
        // per candidate.
        let mut ids = Vec::new();
        for tier in 0..3 {
            ids.clear();
            gram.slot_tier_ids(slot, tier, &mut ids);
            for &id in &ids {
                let len =
                    (base.arena_off[id as usize + 1] - base.arena_off[id as usize] - 1) as usize;
                let base_score = match tier {
                    0 => {
                        if len == tl {
                            1200
                        } else {
                            1000
                        }
                    }
                    1 => 700,
                    _ => 400,
                };
                keys.push(pack_key(
                    base_score + 64u32.saturating_sub(len as u32),
                    len,
                    id,
                ));
            }
        }
    } else if tl >= 2 {
        let raw = posting_candidates_raw(gram, term);
        let mut verified: Vec<u32> = Vec::with_capacity(raw.len());
        for id in raw {
            let name = base.name_bytes(id);
            if let Some(pos) = finder.find(name) {
                keys.push(pack_key(score_at(name, pos, tl), name.len(), id));
                lit_total += base.base_count(id) as i64;
                verified.push(id);
            }
        }
        lit_all = Some(verified);
    }
    // overlay names (not in the base gram index)
    for id in overlay_literal_ids(index, term) {
        let name = index.name_bytes(id);
        let pos = finder.find(name).unwrap_or(0);
        keys.push(pack_key(score_at(name, pos, tl), name.len(), id));
    }

    // ---- pinyin initials (pure ASCII lowercase terms only) ---------------
    let mut py_total: i64 = 0;
    let mut py_all: Option<Vec<u32>> = None;
    let mut py_slot: Option<usize> = None;
    if alpha {
        let pg = &base.py_gram;
        py_slot = if tl <= 4 { pg.slot_for_term(term) } else { None };
        let mut py_ids: Vec<u32> = Vec::new();
        if let Some(slot) = py_slot {
            py_total = pg.slot_total(slot) as i64;
            let mut ids = Vec::new();
            for tier in 0..3 {
                ids.clear();
                pg.slot_tier_ids(slot, tier, &mut ids);
                for &id in &ids {
                    // literal wins when a name matches both ways
                    let name = base.name_bytes(id);
                    if finder.find(name).is_some() {
                        let pos = finder.find(name).unwrap_or(0);
                        keys.push(pack_key(score_at(name, pos, tl), name.len(), id));
                    } else {
                        let score = if tier == 0 { 600 } else { 300 };
                        keys.push(pack_key(score, 0, id));
                    }
                }
            }
        } else if tl >= 2 {
            let raw = posting_candidates_raw(pg, term);
            let mut verified: Vec<u32> = Vec::with_capacity(raw.len());
            for id in raw {
                let py = base.py_bytes(id);
                let pos = match finder.find(py) {
                    Some(p) => p,
                    None => continue,
                };
                verified.push(id);
                py_total += base.base_count(id) as i64;
                let name = base.name_bytes(id);
                if let Some(npos) = finder.find(name) {
                    keys.push(pack_key(score_at(name, npos, tl), name.len(), id));
                } else {
                    let score = if pos == 0 { 600 } else { 300 };
                    keys.push(pack_key(score, 0, id));
                }
            }
            py_all = Some(verified);
        }
        py_ids.clear();
        overlay_py_ids(index, term, &mut py_ids);
        for id in py_ids {
            let name = index.name_bytes(id);
            if finder.find(name).is_some() {
                let pos = finder.find(name).unwrap_or(0);
                keys.push(pack_key(score_at(name, pos, tl), name.len(), id));
            } else {
                let py = index.py_bytes(id);
                let pos = finder.find(py).unwrap_or(0);
                let score = if pos == 0 { 600 } else { 300 };
                keys.push(pack_key(score, 0, id));
            }
        }
    }

    // ---- exact total ------------------------------------------------------
    // literal ∪ pinyin over base entries, with pinyin/literal overlap removed
    // (both accel slots carry the precomputed overlap; otherwise the complete
    // posting candidate list lets us subtract it exactly).
    let mut overlap: i64 = 0;
    if lit_slot.is_some() && py_slot.is_some() {
        overlap = base.py_gram.slot_overlap(py_slot.unwrap()) as i64;
    } else if let Some(lit_all) = &lit_all {
        if alpha && py_total > 0 {
            for &id in lit_all {
                let py = base.py_bytes(id);
                if !py.is_empty() && finder.find(py).is_some() {
                    overlap += base.base_count(id) as i64;
                }
            }
        }
    } else if let Some(py_all) = &py_all {
        for &id in py_all {
            if finder.find(base.name_bytes(id)).is_some() {
                overlap += base.base_count(id) as i64;
            }
        }
    }
    // dedupe by name id (keep the strongest key)
    keys.sort_unstable_by_key(|&k| key_id(k));
    let mut uniq: Vec<u64> = Vec::with_capacity(keys.len());
    for k in keys {
        if let Some(last) = uniq.last_mut() {
            if key_id(*last) == key_id(k) {
                if k > *last {
                    *last = k;
                }
                continue;
            }
        }
        uniq.push(k);
    }
    res.names_matched = uniq.len() as u64;

    if let Some(kind) = kind_only {
        // Complete name set (posting path): per-kind CSR count + overlay delta.
        let mut tot: i64 = 0;
        for &k in &uniq {
            tot += index.live_kind_count(key_id(k), kind);
        }
        res.total = tot.max(0) as u64;
    } else {
        let adj = delta_adjust(index, term, alpha);
        res.total = (lit_total + py_total - overlap + adj).max(0) as u64;
    }

    // ---- emit hits in rank order ------------------------------------------
    uniq.sort_unstable();
    for &k in uniq.iter().rev() {
        if res.hits.len() >= limit {
            break;
        }
        let id = key_id(k);
        let score = key_score(k);
        match kind_only {
            Some(kind) => {
                // base entries of this kind only, then overlay additions
                for &eid in index.base.kind_entries(id, kind) {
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
                if res.hits.len() < limit {
                    if let Some(v) = index.ov.extra_entries.get(&id) {
                        for &eid in v {
                            if res.hits.len() >= limit {
                                break;
                            }
                            if let Some(e) = index.entry(eid) {
                                if e.kind == kind {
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
                    }
                }
            }
            None => {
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
        }
    }
    res.took_ns = t0.elapsed().as_nanos();
    res
}

/// Unified entry point: fast single-term engine, legacy engine for the rest.
pub fn search(index: &LiveIndex<'_>, q: &Query, limit: usize) -> SearchResult {
    if let Some(res) = search_fast_single(index, q, limit) {
        return res;
    }
    legacy_search(index, q, limit)
}
