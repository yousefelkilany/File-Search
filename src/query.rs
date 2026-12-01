use std::path::Path;

use chrono::{DateTime, Local, TimeZone};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeFilter {
    File,
    Dir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeOp {
    Gt,
    Ge,
    Lt,
    Le,
    Eq,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeFilter {
    pub op: SizeOp,
    pub bytes: u64,
}

impl SizeFilter {
    #[inline]
    pub fn matches(&self, size: u64) -> bool {
        match self.op {
            SizeOp::Gt => size > self.bytes,
            SizeOp::Ge => size >= self.bytes,
            SizeOp::Lt => size < self.bytes,
            SizeOp::Le => size <= self.bytes,
            SizeOp::Eq => size == self.bytes,
        }
    }
}

pub struct PreparedTerm {
    lower_ascii: Vec<u8>,
    lower_utf8: Option<String>,
    pub has_slash: bool,
}

impl PreparedTerm {
    pub fn new(raw: &str) -> Self {
        let has_slash = raw.contains('/');
        if raw.is_ascii() {
            let lower_ascii = raw.bytes().map(|b| b.to_ascii_lowercase()).collect();
            Self {
                lower_ascii,
                lower_utf8: None,
                has_slash,
            }
        } else {
            Self {
                lower_ascii: Vec::new(),
                lower_utf8: Some(raw.to_lowercase()),
                has_slash,
            }
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.lower_ascii.is_empty() && self.lower_utf8.as_ref().map_or(true, String::is_empty)
    }
}

pub fn prepare_terms(terms: &[&str]) -> Vec<PreparedTerm> {
    terms.iter().map(|t| PreparedTerm::new(t)).collect()
}

#[inline]
pub fn contains_prepared(haystack: &str, term: &PreparedTerm) -> bool {
    if let Some(ref lower_q) = term.lower_utf8 {
        if haystack.is_ascii() {
            return false;
        }
        return haystack.to_lowercase().contains(lower_q);
    }

    let h = haystack.as_bytes();
    let n = &term.lower_ascii;
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    if n.len() == 1 {
        return if first.is_ascii_lowercase() {
            let upper = first - 32;
            h.iter().any(|&b| b == first || b == upper)
        } else {
            h.contains(&first)
        };
    }

    let last = h.len() - n.len();
    if first.is_ascii_lowercase() {
        let upper = first - 32;
        for i in 0..=last {
            let b = h[i];
            if (b == first || b == upper) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
        }
        false
    } else {
        for i in 0..=last {
            if h[i] == first && h[i..i + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
        }
        false
    }
}

#[inline]
pub fn eq_prepared_exact(haystack: &str, term: &PreparedTerm) -> bool {
    if let Some(ref lower_q) = term.lower_utf8 {
        return !haystack.is_ascii() && haystack.to_lowercase() == *lower_q;
    }
    haystack.as_bytes().eq_ignore_ascii_case(&term.lower_ascii)
}

#[inline]
pub fn starts_with_prepared(name: &str, term: &PreparedTerm) -> bool {
    if let Some(ref lower_q) = term.lower_utf8 {
        return !name.is_ascii() && name.to_lowercase().starts_with(lower_q);
    }
    let n = &term.lower_ascii;
    name.len() >= n.len() && name.as_bytes()[..n.len()].eq_ignore_ascii_case(n)
}

#[inline]
fn is_delimiter_byte(b: u8, delims: &str) -> bool {
    delims.as_bytes().contains(&b)
}

#[inline]
pub fn starts_with_boundary_prepared(
    name: &str,
    term: &PreparedTerm,
    delims: &str,
) -> Option<bool> {
    if !starts_with_prepared(name, term) {
        return None;
    }
    if let Some(ref lower_q) = term.lower_utf8 {
        let lower_name = name.to_lowercase();
        let rest = &lower_name[lower_q.len()..];
        let at_boundary = rest.chars().next().map_or(true, |c| delims.contains(c));
        return Some(at_boundary);
    }
    let nlen = term.lower_ascii.len();
    let at_boundary = if nlen >= name.len() {
        true
    } else if delims.is_ascii() {
        is_delimiter_byte(name.as_bytes()[nlen], delims)
    } else {
        name[nlen..]
            .chars()
            .next()
            .map_or(true, |c| delims.contains(c))
    };
    Some(at_boundary)
}

#[inline]
pub fn contains_at_word_boundary(haystack: &str, term: &PreparedTerm, delims: &str) -> bool {
    if term.is_empty() {
        return false;
    }
    if let Some(ref lower_q) = term.lower_utf8 {
        if haystack.is_ascii() {
            return false;
        }
        let lower_h = haystack.to_lowercase();
        let mut offset = 0usize;
        while let Some(pos) = lower_h[offset..].find(lower_q) {
            let abs = offset + pos;
            if abs == 0
                || lower_h[..abs]
                    .chars()
                    .next_back()
                    .map_or(false, |c| delims.contains(c))
            {
                return true;
            }
            offset = abs + 1;
            while offset < lower_h.len() && !lower_h.is_char_boundary(offset) {
                offset += 1;
            }
        }
        return false;
    }

    let h = haystack.as_bytes();
    let n = &term.lower_ascii;
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    let last = h.len() - n.len();
    let ascii_delims = delims.is_ascii();

    for i in 0..=last {
        let matched = if first.is_ascii_lowercase() {
            let upper = first - 32;
            (h[i] == first || h[i] == upper) && h[i..i + n.len()].eq_ignore_ascii_case(n)
        } else {
            h[i] == first && h[i..i + n.len()].eq_ignore_ascii_case(n)
        };
        if matched {
            if i == 0 {
                return true;
            }
            if ascii_delims {
                if is_delimiter_byte(h[i - 1], delims) {
                    return true;
                }
            } else if haystack.is_char_boundary(i)
                && haystack[..i]
                    .chars()
                    .next_back()
                    .map_or(false, |c| delims.contains(c))
            {
                return true;
            }
        }
    }
    false
}

#[inline]
pub fn entry_matches_prepared(
    dir: &str,
    name: &str,
    terms: &[PreparedTerm],
    scratch: &mut String,
) -> bool {
    if terms.iter().all(|t| !t.has_slash) {
        return terms
            .iter()
            .all(|t| contains_prepared(name, t) || contains_prepared(dir, t));
    }

    scratch.clear();
    scratch.reserve(dir.len() + 1 + name.len());
    scratch.push_str(dir);
    scratch.push('/');
    scratch.push_str(name);
    terms.iter().all(|t| contains_prepared(scratch, t))
}

#[inline]
fn has_ascii_prefix_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn parse_size_filter(raw: &str) -> Option<SizeFilter> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    let (op, rest) = if let Some(r) = s.strip_prefix(">=") {
        (SizeOp::Ge, r.trim())
    } else if let Some(r) = s.strip_prefix("<=") {
        (SizeOp::Le, r.trim())
    } else if let Some(r) = s.strip_prefix('>') {
        (SizeOp::Gt, r.trim())
    } else if let Some(r) = s.strip_prefix('<') {
        (SizeOp::Lt, r.trim())
    } else if let Some(r) = s.strip_prefix('=') {
        (SizeOp::Eq, r.trim())
    } else {
        (SizeOp::Ge, s)
    };

    if rest.is_empty() {
        return None;
    }

    let split_idx = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let num_str = &rest[..split_idx];
    let unit_str = rest[split_idx..].trim();

    if num_str.is_empty() || num_str == "." {
        return None;
    }
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }

    let mult: u64 = match unit_str.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        _ => return None,
    };

    let bytes = (val * mult as f64).round().clamp(0.0, u64::MAX as f64) as u64;
    Some(SizeFilter { op, bytes })
}

fn parse_mtime_min(raw: &str, now_unix: u64) -> Option<u32> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    if s.eq_ignore_ascii_case("today") {
        let dt = DateTime::from_timestamp(now_unix as i64, 0)
            .unwrap_or(DateTime::UNIX_EPOCH)
            .with_timezone(&Local);
        let midnight_naive = dt.date_naive().and_hms_opt(0, 0, 0)?;
        let midnight = Local
            .from_local_datetime(&midnight_naive)
            .earliest()
            .unwrap_or(dt);
        return Some(midnight.timestamp().clamp(0, u32::MAX as i64) as u32);
    }

    let split_idx = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let num_str = &s[..split_idx];
    let unit_str = &s[split_idx..];

    // Ignore incomplete numeric input like "mtime:7" before the unit is typed
    if num_str.is_empty() || unit_str.is_empty() {
        return None;
    }

    let count: u64 = num_str.parse().ok()?;
    let unit_secs: u64 = match unit_str.to_ascii_lowercase().as_str() {
        "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hr" | "hrs" => 3600,
        "d" | "day" | "days" => 86_400,
        "w" | "wk" | "wks" => 7 * 86_400,
        "y" | "yr" | "yrs" => 365 * 86_400,
        _ => return None,
    };

    let delta = count.saturating_mul(unit_secs);
    Some(now_unix.saturating_sub(delta).min(u32::MAX as u64) as u32)
}

#[derive(Default)]
pub struct ParsedQuery {
    pub text_terms: Vec<PreparedTerm>,
    pub in_dirs: Vec<PreparedTerm>,
    pub neg_terms: Vec<PreparedTerm>,
    pub exts: Vec<String>,
    pub type_filter: Option<TypeFilter>,
    pub size_filters: Vec<SizeFilter>,
    pub mtime_min: Option<u32>,
    pub wants_hidden: bool,
    pub invalid_filter: bool,
}

impl ParsedQuery {
    pub fn parse(terms: &[&str], now_unix: u64) -> Self {
        let mut q = Self::default();

        for &raw in terms {
            let tok = raw.trim();
            if tok.is_empty() {
                continue;
            }

            if let Some(rest) = tok.strip_prefix('-') {
                // Ignore bare '-' while user is mid-typing negation
                if !rest.is_empty() {
                    q.neg_terms.push(PreparedTerm::new(rest));
                }
                continue;
            }

            if has_ascii_prefix_ci(tok, "ext:") {
                let val = tok[4..].trim();
                if val.is_empty() {
                    continue;
                }
                for part in val.split(',') {
                    let ext = part.trim().trim_start_matches('.');
                    if !ext.is_empty() {
                        q.exts.push(ext.to_ascii_lowercase());
                    }
                }
                continue;
            }

            if has_ascii_prefix_ci(tok, "type:") {
                let val = tok[5..].trim();
                if val.is_empty() {
                    continue;
                }
                match val.to_ascii_lowercase().as_str() {
                    "d" | "dir" | "dirs" | "folder" | "folders" => {
                        if q.type_filter == Some(TypeFilter::File) {
                            q.invalid_filter = true;
                        }
                        q.type_filter = Some(TypeFilter::Dir);
                    }
                    "f" | "file" | "files" => {
                        if q.type_filter == Some(TypeFilter::Dir) {
                            q.invalid_filter = true;
                        }
                        q.type_filter = Some(TypeFilter::File);
                    }
                    _ => {
                        q.invalid_filter = true;
                    }
                }
                continue;
            }

            if has_ascii_prefix_ci(tok, "size:") {
                if let Some(sf) = parse_size_filter(&tok[5..]) {
                    q.size_filters.push(sf);
                }
                continue;
            }

            if has_ascii_prefix_ci(tok, "in:") {
                let val = tok[3..].trim();
                if val.is_empty() {
                    continue;
                }
                if val.starts_with('.') || val.contains("/.") {
                    q.wants_hidden = true;
                }
                q.in_dirs.push(PreparedTerm::new(val));
                continue;
            }

            if has_ascii_prefix_ci(tok, "mtime:") {
                if let Some(ts) = parse_mtime_min(&tok[6..], now_unix) {
                    q.mtime_min = Some(q.mtime_min.map_or(ts, |prev| prev.max(ts)));
                }
                continue;
            }

            if tok.starts_with('.') || tok.contains("/.") {
                q.wants_hidden = true;
            }
            q.text_terms.push(PreparedTerm::new(tok));
        }

        q
    }

    #[inline]
    pub fn has_positive_constraint(&self) -> bool {
        !self.invalid_filter
            && (!self.text_terms.is_empty()
                || !self.in_dirs.is_empty()
                || !self.exts.is_empty()
                || self.type_filter.is_some()
                || !self.size_filters.is_empty()
                || self.mtime_min.is_some())
    }

    #[inline]
    pub fn passes_cheap_filters(&self, size: u64, mtime: u32, is_dir: bool, name: &str) -> bool {
        if let Some(tf) = self.type_filter {
            match tf {
                TypeFilter::Dir if !is_dir => return false,
                TypeFilter::File if is_dir => return false,
                _ => {}
            }
        }
        if let Some(min_ts) = self.mtime_min {
            if mtime < min_ts {
                return false;
            }
        }
        if !self.size_filters.is_empty() {
            for sf in &self.size_filters {
                if !sf.matches(size) {
                    return false;
                }
            }
        }
        if !self.exts.is_empty() {
            if is_dir {
                return false;
            }
            let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else {
                return false;
            };
            if !self.exts.iter().any(|want| ext.eq_ignore_ascii_case(want)) {
                return false;
            }
        }
        true
    }

    #[inline]
    pub fn matches_negations(&self, dir: &str, name: &str, scratch: &mut String) -> bool {
        if self.neg_terms.is_empty() {
            return false;
        }
        for neg in &self.neg_terms {
            if neg.has_slash {
                scratch.clear();
                scratch.reserve(dir.len() + 1 + name.len());
                scratch.push_str(dir);
                scratch.push('/');
                scratch.push_str(name);
                if contains_prepared(scratch, neg) {
                    return true;
                }
            } else if contains_prepared(name, neg) || contains_prepared(dir, neg) {
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn matches_full(
        &self,
        dir: &str,
        name: &str,
        size: u64,
        mtime: u32,
        is_dir: bool,
        scratch: &mut String,
    ) -> bool {
        if !self.passes_cheap_filters(size, mtime, is_dir, name) {
            return false;
        }
        if !self.in_dirs.is_empty() && !self.in_dirs.iter().all(|t| contains_prepared(dir, t)) {
            return false;
        }
        if !self.text_terms.is_empty()
            && !entry_matches_prepared(dir, name, &self.text_terms, scratch)
        {
            return false;
        }
        !self.matches_negations(dir, name, scratch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_operators_and_ignore_incomplete_tokens() {
        let now = 1_700_000_000u64;
        let q = ParsedQuery::parse(
            &[
                "report",
                "-",
                "-draft",
                "ext:",
                "ext:pdf,md",
                "size:>",
                "size:>10M",
                "in:",
                "in:Docs",
                "type:",
                "type:file",
                "mtime:7",
                "mtime:7d",
            ],
            now,
        );

        assert!(!q.invalid_filter);
        assert!(q.has_positive_constraint());
        assert_eq!(q.text_terms.len(), 1);
        assert_eq!(q.neg_terms.len(), 1);
        assert_eq!(q.exts, vec!["pdf", "md"]);
        assert_eq!(q.type_filter, Some(TypeFilter::File));
        assert_eq!(
            q.size_filters,
            vec![SizeFilter {
                op: SizeOp::Gt,
                bytes: 10 * 1024 * 1024
            }]
        );
        assert_eq!(q.in_dirs.len(), 1);
        assert_eq!(q.mtime_min, Some((now - 7 * 86_400) as u32));
    }

    #[test]
    fn dotfiles_are_not_hijacked_as_ext_filters() {
        let q = ParsedQuery::parse(&[".bashrc"], 1_700_000_000);
        assert!(q.exts.is_empty());
        assert_eq!(q.text_terms.len(), 1);
        assert!(q.wants_hidden);

        let mut scratch = String::new();
        assert!(q.matches_full(
            "/home/u",
            ".bashrc",
            100,
            1_700_000_000,
            false,
            &mut scratch
        ));
    }

    #[test]
    fn negation_only_has_no_positive_constraint() {
        let q = ParsedQuery::parse(&["-log", "-"], 1_700_000_000);
        assert!(!q.has_positive_constraint());
    }
}
