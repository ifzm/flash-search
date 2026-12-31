//! Query parsing and execution.
//!
//! The scan runs over the concatenated name arena with `memchr`, so a query
//! touches memory sequentially. Every distinct name is scored once, then
//! expanded to the entries that carry it.

use std::time::Instant;

use crate::index::{IndexView, KIND_DIR, KIND_FILE, KIND_LINK};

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
pub fn search(index: &IndexView<'_>, q: &Query, limit: usize) -> SearchResult {
    let t0 = Instant::now();
    let mut res = SearchResult::default();

    // Pick the most selective positive term as the arena anchor.
    let anchor = q
        .terms
        .iter()
        .filter(|t| !t.negate && !t.prefix && !t.suffix)
        .max_by_key(|t| t.text.len());

    let mut candidates: Vec<(u32, u32)> = Vec::new();
    match anchor {
        Some(a) => {
            let mut ids: Vec<u32> = Vec::new();
            index.scan_arena(&a.text, &mut ids);
            res.names_scanned = ids.len() as u64;
            for id in ids {
                let name = index.name_bytes(id);
                if let Some(score) = score_name(name, q) {
                    candidates.push((score, id));
                }
            }
        }
        None => {
            for id in 0..index.n_names() as u32 {
                let name = index.name_bytes(id);
                if let Some(score) = score_name(name, q) {
                    candidates.push((score, id));
                }
            }
            res.names_scanned = index.n_names() as u64;
        }
    }

    res.names_matched = candidates.len() as u64;

    // exp(-score) ordering: score desc, then shorter name first.
    let cmp = |a: &(u32, u32), b: &(u32, u32)| {
        b.0.cmp(&a.0)
            .then_with(|| index.name_bytes(a.1).len().cmp(&index.name_bytes(b.1).len()))
            .then_with(|| index.name_bytes(a.1).cmp(index.name_bytes(b.1)))
    };

    const TOP: usize = 4096;
    if candidates.len() > TOP {
        candidates.select_nth_unstable_by(TOP - 1, cmp);
        candidates.truncate(TOP);
    }
    candidates.sort_unstable_by(cmp);

    let mut in_prefix_bytes: Option<Vec<u8>> = None;
    for (score, id) in &candidates {
        let name = index.name_bytes(*id);
        if !q.exts.is_empty() && !ext_matches(name, &q.exts) {
            continue;
        }
        for &eid in index.entries_for_name(*id) {
            let e = &index.entries[eid as usize];
            if let Some(k) = q.kind {
                if e.kind != k {
                    continue;
                }
            }
            if let Some(ip) = &q.in_path {
                let path = index.path_of(eid);
                let p = in_prefix_bytes.get_or_insert_with(|| {
                    let mut v = ip.as_bytes().to_vec();
                    v.push(b'/');
                    v
                });
                if !(path.as_bytes() == ip.as_bytes() || path.as_bytes().starts_with(p)) {
                    continue;
                }
            }
            res.total += 1;
            if res.hits.len() < limit {
                res.hits.push(Hit {
                    path: index.path_of(eid),
                    name: index.name_str(*id).to_string(),
                    kind: e.kind,
                    size: e.size,
                    mtime: e.mtime,
                    score: *score,
                });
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
