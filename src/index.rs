use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use rayon::prelude::*;

use crate::config::IndexConfig;
use crate::format::{pack_size, unpack_size};
use crate::watcher::LiveDelta;

const MAX_UNIQUE_DIRS: usize = 0x007F_FFFF; // 23 bits (8,388,607)

pub const NAME_CHUNK_BITS: u32 = 22; // 4 MiB per chunk
pub const NAME_CHUNK_SIZE: usize = 1 << NAME_CHUNK_BITS;
pub const NAME_CHUNK_MASK: u32 = (NAME_CHUNK_SIZE as u32) - 1;
const ENTRY_CHUNK_CAP: usize = 65_536; // 1 MiB per chunk

#[derive(Clone, Copy)]
pub struct FileEntry {
    pub size_packed: u32,
    pub mtime: u32,
    pub name_offset: u32, // bits 22..32: chunk_idx | bits 0..22: offset in chunk
    // bits 0..23: dir_idx | bit 23: is_dir | bits 24..32: name_len (0..=255)
    pub meta_bits: u32,
}

impl FileEntry {
    #[inline]
    pub fn new_packed(
        size_packed: u32,
        mtime: u32,
        dir_idx: u32,
        name_offset: u32,
        name_len: u8,
        is_dir: bool,
    ) -> Self {
        let meta_bits =
            (dir_idx & 0x007F_FFFF) | ((is_dir as u32) << 23) | ((name_len as u32) << 24);
        Self {
            size_packed,
            mtime,
            name_offset,
            meta_bits,
        }
    }

    #[inline]
    pub fn dir_idx(&self) -> usize {
        (self.meta_bits & 0x007F_FFFF) as usize
    }

    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.meta_bits & 0x0080_0000) != 0
    }

    #[inline]
    pub fn name_len(&self) -> usize {
        ((self.meta_bits >> 24) & 0xFF) as usize
    }

    #[inline]
    pub fn size(&self) -> u64 {
        unpack_size(self.size_packed)
    }
}

#[derive(Default)]
pub struct FileIndex {
    pub entries: Vec<FileEntry>,
    pub name_chunks: Vec<String>,
    pub dirs_buf: String,
    pub dir_offsets: Vec<u32>, // length = num_dirs + 1
    pub last_indexed_ts: u64,
    pub last_scan_ms: u64,
}

impl FileIndex {
    #[inline]
    pub fn get_name(&self, entry: &FileEntry) -> &str {
        let chunk_idx = (entry.name_offset >> NAME_CHUNK_BITS) as usize;
        let start = (entry.name_offset & NAME_CHUNK_MASK) as usize;
        let end = start + entry.name_len();
        &self.name_chunks[chunk_idx][start..end]
    }

    #[inline]
    pub fn get_dir(&self, entry: &FileEntry) -> &str {
        let idx = entry.dir_idx();
        let start = self.dir_offsets[idx] as usize;
        let end = self.dir_offsets[idx + 1] as usize;
        &self.dirs_buf[start..end]
    }

    #[inline]
    pub fn get_full_path(&self, entry: &FileEntry) -> String {
        let dir = self.get_dir(entry);
        let name = self.get_name(entry);
        let mut s = String::with_capacity(dir.len() + 1 + name.len());
        s.push_str(dir);
        s.push('/');
        s.push_str(name);
        s
    }

    #[inline]
    pub fn unique_dirs_count(&self) -> usize {
        self.dir_offsets.len().saturating_sub(1)
    }
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub path: String,
    pub size: u64,
    pub mtime: u64,
    pub is_dir: bool,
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
pub fn starts_with_prepared(name: &str, term: &PreparedTerm) -> bool {
    if let Some(ref lower_q) = term.lower_utf8 {
        return !name.is_ascii() && name.to_lowercase().starts_with(lower_q);
    }
    let n = &term.lower_ascii;
    name.len() >= n.len() && name.as_bytes()[..n.len()].eq_ignore_ascii_case(n)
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
fn dir_matches_term_cached(
    dir_idx: usize,
    dir: &str,
    term_idx: usize,
    term: &PreparedTerm,
    dir_mask: &[AtomicU32],
) -> bool {
    if term_idx >= 16 || dir_idx >= dir_mask.len() {
        return contains_prepared(dir, term);
    }
    let known_bit = 1u32 << (term_idx * 2);
    let match_bit = 1u32 << (term_idx * 2 + 1);
    let cur = dir_mask[dir_idx].load(Ordering::Relaxed);
    if (cur & known_bit) != 0 {
        return (cur & match_bit) != 0;
    }
    let matched = contains_prepared(dir, term);
    let bits = known_bit | if matched { match_bit } else { 0 };
    dir_mask[dir_idx].fetch_or(bits, Ordering::Relaxed);
    matched
}

pub fn search_top_matches(
    index: &FileIndex,
    delta: &LiveDelta,
    terms: &[&str],
    home: &str,
    home_slash: &str,
    limit: usize,
) -> Vec<SearchHit> {
    if terms.is_empty() || limit == 0 {
        return Vec::new();
    }

    let prepared = prepare_terms(terms);
    let first_term = &prepared[0];
    let has_any_slash = prepared.iter().any(|t| t.has_slash);
    let has_delta = !delta.is_empty();

    // 1. Collect matching entries from LiveDelta into the 4 priority buckets
    let mut d_buckets: [Vec<(u32, &str, u64, bool)>; 4] = Default::default();
    if has_delta {
        let mut scratch = String::new();
        for (path, entry) in &delta.added {
            let Some(slash_idx) = path.rfind('/') else {
                continue;
            };
            let dir = &path[..slash_idx];
            let name = &path[slash_idx + 1..];

            if prepared.iter().all(|t| contains_prepared(name, t)) {
                if starts_with_prepared(name, first_term) {
                    d_buckets[0].push((entry.mtime, path.as_str(), entry.size, entry.is_dir));
                } else if !home.is_empty() && (dir == home || dir.starts_with(home_slash)) {
                    d_buckets[1].push((entry.mtime, path.as_str(), entry.size, entry.is_dir));
                } else {
                    d_buckets[2].push((entry.mtime, path.as_str(), entry.size, entry.is_dir));
                }
            } else if entry_matches_prepared(dir, name, &prepared, &mut scratch) {
                d_buckets[3].push((entry.mtime, path.as_str(), entry.size, entry.is_dir));
            }
        }
        for b in &mut d_buckets {
            b.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            b.truncate(limit);
        }
    }

    // 2. Collect matching indices from base FileIndex in parallel
    #[derive(Default)]
    struct Buckets {
        b0: Vec<usize>,
        b1: Vec<usize>,
        b2: Vec<usize>,
        b3: Vec<usize>,
        scratch: String,
    }

    let dir_mask: Vec<AtomicU32> = if has_any_slash {
        Vec::new()
    } else {
        (0..index.unique_dirs_count())
            .map(|_| AtomicU32::new(0))
            .collect()
    };

    let buckets = index
        .entries
        .par_iter()
        .enumerate()
        .fold(Buckets::default, |mut acc, (idx, entry)| {
            if acc.b0.len() >= limit
                && acc.b1.len() >= limit
                && acc.b2.len() >= limit
                && acc.b3.len() >= limit
            {
                return acc;
            }

            let name = index.get_name(entry);
            let dir = index.get_dir(entry);
            let dir_idx = entry.dir_idx();

            let mut matched_bucket: Option<usize> = None;
            let mut name_mask: u32 = 0;
            let mut all_in_name = true;
            for (ti, t) in prepared.iter().enumerate() {
                if contains_prepared(name, t) {
                    if ti < 32 {
                        name_mask |= 1u32 << ti;
                    }
                } else {
                    all_in_name = false;
                    if !has_any_slash && acc.b3.len() >= limit {
                        break;
                    }
                }
            }

            if all_in_name {
                if starts_with_prepared(name, first_term) {
                    if acc.b0.len() < limit {
                        matched_bucket = Some(0);
                    }
                } else if !home.is_empty() && (dir == home || dir.starts_with(home_slash)) {
                    if acc.b1.len() < limit {
                        matched_bucket = Some(1);
                    }
                } else if acc.b2.len() < limit {
                    matched_bucket = Some(2);
                }
            } else if acc.b3.len() < limit {
                let matched_b3 = if has_any_slash {
                    acc.scratch.clear();
                    acc.scratch.reserve(dir.len() + 1 + name.len());
                    acc.scratch.push_str(dir);
                    acc.scratch.push('/');
                    acc.scratch.push_str(name);
                    prepared.iter().enumerate().all(|(ti, t)| {
                        (ti < 32 && (name_mask & (1u32 << ti)) != 0)
                            || contains_prepared(&acc.scratch, t)
                    })
                } else {
                    prepared.iter().enumerate().all(|(ti, t)| {
                        (ti < 32 && (name_mask & (1u32 << ti)) != 0)
                            || dir_matches_term_cached(dir_idx, dir, ti, t, &dir_mask)
                    })
                };
                if matched_b3 {
                    matched_bucket = Some(3);
                }
            }

            if let Some(b) = matched_bucket {
                if has_delta {
                    acc.scratch.clear();
                    acc.scratch.reserve(dir.len() + 1 + name.len());
                    acc.scratch.push_str(dir);
                    acc.scratch.push('/');
                    acc.scratch.push_str(name);
                    if delta.is_shadowed_or_removed(&acc.scratch) {
                        return acc;
                    }
                }
                match b {
                    0 => acc.b0.push(idx),
                    1 => acc.b1.push(idx),
                    2 => acc.b2.push(idx),
                    _ => acc.b3.push(idx),
                }
            }
            acc
        })
        .reduce(Buckets::default, |mut a, b| {
            for (dst, src) in [
                (&mut a.b0, b.b0),
                (&mut a.b1, b.b1),
                (&mut a.b2, b.b2),
                (&mut a.b3, b.b3),
            ] {
                if dst.len() < limit {
                    let take = (limit - dst.len()).min(src.len());
                    dst.extend_from_slice(&src[..take]);
                }
            }
            a
        });

    let base_buckets = [buckets.b0, buckets.b1, buckets.b2, buckets.b3];
    let mut results = Vec::with_capacity(limit);

    // 3. Merge LiveDelta and FileIndex by mtime descending within each priority bucket
    for b in 0..4 {
        if results.len() >= limit {
            break;
        }
        let remaining = limit - results.len();
        let mut merged = Vec::with_capacity(d_buckets[b].len() + base_buckets[b].len());

        for &(mtime, path, size, is_dir) in &d_buckets[b] {
            merged.push(SearchHit {
                path: path.to_string(),
                size,
                mtime: mtime as u64,
                is_dir,
            });
        }
        for &idx in &base_buckets[b] {
            let e = &index.entries[idx];
            merged.push(SearchHit {
                path: index.get_full_path(e),
                size: e.size(),
                mtime: e.mtime as u64,
                is_dir: e.is_dir(),
            });
        }

        merged.sort_unstable_by(|a, b| b.mtime.cmp(&a.mtime));
        merged.truncate(remaining);
        results.extend(merged);
    }

    results
}

struct FlatDirTable {
    slots: Vec<u32>, // stores dir_id + 1 (0 = empty)
    mask: usize,
}

impl FlatDirTable {
    fn new(initial_pow2: usize) -> Self {
        let cap = initial_pow2.next_power_of_two().max(1024);
        Self {
            slots: vec![0; cap],
            mask: cap - 1,
        }
    }

    fn find(&self, dir: &str, dirs_buf: &str, dir_offsets: &[u32]) -> Option<u32> {
        let mut pos = Self::hash_bytes(dir.as_bytes()) & self.mask;
        loop {
            let slot = self.slots[pos];
            if slot == 0 {
                return None;
            }
            let id = (slot - 1) as usize;
            let existing = &dirs_buf[dir_offsets[id] as usize..dir_offsets[id + 1] as usize];
            if existing == dir {
                return Some(id as u32);
            }
            pos = (pos + 1) & self.mask;
        }
    }

    #[inline]
    fn hash_bytes(bytes: &[u8]) -> usize {
        let mut h: u64 = 0xcbf29ce484222325;
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        (h ^ (h >> 32)) as usize
    }

    fn grow(&mut self, dirs_buf: &str, dir_offsets: &[u32]) {
        let new_cap = self.slots.len() * 2;
        let new_mask = new_cap - 1;
        let mut new_slots = vec![0u32; new_cap];

        for &val in &self.slots {
            if val != 0 {
                let id = (val - 1) as usize;
                let s = &dirs_buf[dir_offsets[id] as usize..dir_offsets[id + 1] as usize];
                let mut pos = Self::hash_bytes(s.as_bytes()) & new_mask;
                while new_slots[pos] != 0 {
                    pos = (pos + 1) & new_mask;
                }
                new_slots[pos] = val;
            }
        }
        self.slots = new_slots;
        self.mask = new_mask;
    }

    fn get_or_insert(
        &mut self,
        dir: &str,
        dirs_buf: &mut String,
        dir_offsets: &mut Vec<u32>,
    ) -> u32 {
        let num_dirs = dir_offsets.len().saturating_sub(1);
        if (num_dirs + 1) * 10 >= self.slots.len() * 6 {
            self.grow(dirs_buf, dir_offsets);
        }

        let mut pos = Self::hash_bytes(dir.as_bytes()) & self.mask;
        loop {
            let slot = self.slots[pos];
            if slot == 0 {
                if num_dirs >= MAX_UNIQUE_DIRS {
                    return u32::MAX;
                }
                let id = num_dirs as u32;
                dirs_buf.push_str(dir);
                dir_offsets.push(dirs_buf.len() as u32);
                self.slots[pos] = id + 1;
                return id;
            }
            let id = (slot - 1) as usize;
            let existing = &dirs_buf[dir_offsets[id] as usize..dir_offsets[id + 1] as usize];
            if existing == dir {
                return id as u32;
            }
            pos = (pos + 1) & self.mask;
        }
    }
}

struct IndexAccumulator {
    entry_chunks: Vec<Vec<FileEntry>>,
    name_chunks: Vec<String>,
    dirs_buf: String,
    dir_offsets: Vec<u32>,
    dir_table: FlatDirTable,
    local_to_global: Vec<u32>,
}

impl IndexAccumulator {
    fn new() -> Self {
        let mut dir_offsets = Vec::with_capacity(262_144);
        dir_offsets.push(0);
        Self {
            entry_chunks: Vec::new(),
            name_chunks: Vec::new(),
            dirs_buf: String::with_capacity(16 * 1024 * 1024),
            dir_offsets,
            dir_table: FlatDirTable::new(524_288),
            local_to_global: Vec::new(),
        }
    }

    fn ingest(&mut self, items: &[WorkerItem], names: &str, local_dirs: &[String]) {
        self.local_to_global.clear();
        self.local_to_global.reserve(local_dirs.len());
        for d in local_dirs {
            let gid = self
                .dir_table
                .get_or_insert(d, &mut self.dirs_buf, &mut self.dir_offsets);
            self.local_to_global.push(gid);
        }

        let mut name_pos = 0usize;
        for item in items {
            let nlen = item.name_len as usize;
            let name_slice = &names[name_pos..name_pos + nlen];
            name_pos += nlen;

            let gid = self.local_to_global[item.local_dir_idx as usize];
            if gid == u32::MAX {
                continue;
            }

            if self
                .name_chunks
                .last()
                .map_or(true, |c| c.len() + nlen > NAME_CHUNK_SIZE)
            {
                self.name_chunks
                    .push(String::with_capacity(NAME_CHUNK_SIZE));
            }
            let chunk_idx = (self.name_chunks.len() - 1) as u32;
            let chunk = self.name_chunks.last_mut().unwrap();
            let in_chunk = chunk.len() as u32;
            chunk.push_str(name_slice);
            let name_offset = (chunk_idx << NAME_CHUNK_BITS) | in_chunk;

            if self
                .entry_chunks
                .last()
                .map_or(true, |c| c.len() >= ENTRY_CHUNK_CAP)
            {
                self.entry_chunks.push(Vec::with_capacity(ENTRY_CHUNK_CAP));
            }
            self.entry_chunks
                .last_mut()
                .unwrap()
                .push(FileEntry::new_packed(
                    item.size_packed,
                    item.mtime,
                    gid,
                    name_offset,
                    item.name_len,
                    item.is_dir,
                ));
        }
    }
}

struct WorkerItem {
    size_packed: u32,
    mtime: u32,
    local_dir_idx: u32,
    name_len: u8,
    is_dir: bool,
}

#[derive(Default)]
struct WorkerCollector {
    items: Vec<WorkerItem>,
    names: String,
    local_dirs: Vec<String>,
    dir_map: HashMap<String, u32>,
    last_dir: String,
    last_dir_idx: u32,
}

impl WorkerCollector {
    fn flush(&mut self, acc: &Mutex<IndexAccumulator>) {
        if self.items.is_empty() {
            return;
        }
        {
            let mut guard = acc.lock().unwrap();
            guard.ingest(&self.items, &self.names, &self.local_dirs);
        }
        self.items.clear();
        self.names.clear();
        self.local_dirs.clear();
        self.dir_map.clear();
        self.last_dir.clear();
        self.last_dir_idx = 0;
    }
}

struct ThreadWorker<'a> {
    collector: WorkerCollector,
    target: &'a Mutex<IndexAccumulator>,
}

impl<'a> Drop for ThreadWorker<'a> {
    fn drop(&mut self) {
        self.collector.flush(self.target);
    }
}

pub fn build_index(cfg: &IndexConfig) -> FileIndex {
    let start = Instant::now();
    let roots: Vec<PathBuf> = if cfg.scan_roots.is_empty() {
        vec![PathBuf::from("/")]
    } else {
        cfg.scan_roots.iter().map(PathBuf::from).collect()
    };

    let mut builder = WalkBuilder::new(&roots[0]);
    for extra in &roots[1..] {
        builder.add(extra);
    }

    if let Ok(home) = std::env::var("HOME") {
        let ignore_file_path = PathBuf::from(format!("{}/.config/fast-file-search/ignore", home));
        if ignore_file_path.exists() {
            builder.add_ignore(ignore_file_path);
        }
        let fd_ignore = PathBuf::from(format!("{}/.config/fd/ignore", home));
        if fd_ignore.exists() {
            builder.add_ignore(fd_ignore);
        }
    }

    let filter_cfg = cfg.clone();
    let explicit_roots = roots.clone();
    builder
        .hidden(!cfg.include_hidden)
        .ignore(true)
        .git_ignore(cfg.respect_gitignore)
        .git_global(cfg.respect_gitignore)
        .git_exclude(cfg.respect_gitignore)
        .filter_entry(move |entry| {
            if let Some(name) = entry.file_name().to_str() {
                if filter_cfg.is_junk_dir_name(name) {
                    return false;
                }
            }
            let p = entry.path();
            !filter_cfg.skip_paths.iter().any(|sp| {
                let skip = std::path::Path::new(sp);
                p == skip && !explicit_roots.iter().any(|r| r == skip)
            })
        });

    let accumulator = Mutex::new(IndexAccumulator::new());
    let walker = builder.build_parallel();

    walker.run(|| {
        let mut worker = ThreadWorker {
            collector: WorkerCollector {
                items: Vec::with_capacity(16_384),
                names: String::with_capacity(512 * 1024),
                local_dirs: Vec::with_capacity(2048),
                dir_map: HashMap::with_capacity(2048),
                last_dir: String::new(),
                last_dir_idx: 0,
            },
            target: &accumulator,
        };

        Box::new(move |result| {
            let entry = match result {
                Ok(e) => e,
                Err(_) => return ignore::WalkState::Continue,
            };
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => return ignore::WalkState::Continue,
            };

            let path_str = entry.path().to_string_lossy();
            let Some(slash_idx) = path_str.rfind('/') else {
                return ignore::WalkState::Continue;
            };
            let dir_str = &path_str[..slash_idx];
            let name_str = &path_str[slash_idx + 1..];

            if name_str.is_empty() || name_str.len() > u8::MAX as usize {
                return ignore::WalkState::Continue;
            }

            let mtime = meta
                .modified()
                .unwrap_or(UNIX_EPOCH)
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
                .unwrap_or(0);

            let c = &mut worker.collector;
            let local_dir_idx = if !c.local_dirs.is_empty() && dir_str == c.last_dir {
                c.last_dir_idx
            } else if let Some(&idx) = c.dir_map.get(dir_str) {
                c.last_dir.clear();
                c.last_dir.push_str(dir_str);
                c.last_dir_idx = idx;
                idx
            } else {
                let idx = c.local_dirs.len() as u32;
                let owned = dir_str.to_string();
                c.local_dirs.push(owned.clone());
                c.dir_map.insert(owned.clone(), idx);
                c.last_dir = owned;
                c.last_dir_idx = idx;
                idx
            };

            c.items.push(WorkerItem {
                size_packed: pack_size(meta.len()),
                mtime,
                local_dir_idx,
                name_len: name_str.len() as u8,
                is_dir: meta.is_dir(),
            });
            c.names.push_str(name_str);

            if c.items.len() >= 16_384 || c.names.len() >= 512 * 1024 {
                c.flush(worker.target);
            }

            ignore::WalkState::Continue
        })
    });

    let mut acc = accumulator.into_inner().unwrap();

    // Compute recursive content sizes for all directories before dropping dir_table
    let num_dirs = acc.dir_offsets.len().saturating_sub(1);
    if num_dirs > 0 {
        let mut dir_sizes = vec![0u64; num_dirs];

        // 1. Sum direct file sizes into each file's parent dir_idx
        for chunk in &acc.entry_chunks {
            for e in chunk {
                if !e.is_dir() {
                    let d_idx = e.dir_idx();
                    dir_sizes[d_idx] = dir_sizes[d_idx].saturating_add(e.size());
                }
            }
        }

        // 2. Propagate child directory sizes up to parents (deepest -> shallowest)
        let mut order: Vec<u32> = (0..num_dirs as u32).collect();
        order.par_sort_unstable_by(|&a, &b| {
            let la = acc.dir_offsets[a as usize + 1] - acc.dir_offsets[a as usize];
            let lb = acc.dir_offsets[b as usize + 1] - acc.dir_offsets[b as usize];
            lb.cmp(&la)
        });

        for d_id in order {
            let sz = dir_sizes[d_id as usize];
            if sz == 0 {
                continue;
            }
            let d_str = &acc.dirs_buf[acc.dir_offsets[d_id as usize] as usize
                ..acc.dir_offsets[d_id as usize + 1] as usize];
            let Some(slash_idx) = d_str.rfind('/') else {
                continue;
            };
            let parent_str = &d_str[..slash_idx];
            if let Some(p_id) = acc
                .dir_table
                .find(parent_str, &acc.dirs_buf, &acc.dir_offsets)
            {
                dir_sizes[p_id as usize] = dir_sizes[p_id as usize].saturating_add(sz);
            }
        }

        // 3. Write recursive content sizes back into directory entries (0 for empty dirs)
        let mut path_scratch = String::new();
        for chunk in &mut acc.entry_chunks {
            for e in chunk {
                if e.is_dir() {
                    let d_idx = e.dir_idx();
                    let parent_dir = &acc.dirs_buf
                        [acc.dir_offsets[d_idx] as usize..acc.dir_offsets[d_idx + 1] as usize];
                    let chunk_idx = (e.name_offset >> NAME_CHUNK_BITS) as usize;
                    let start = (e.name_offset & NAME_CHUNK_MASK) as usize;
                    let name = &acc.name_chunks[chunk_idx][start..start + e.name_len()];

                    path_scratch.clear();
                    path_scratch.reserve(parent_dir.len() + 1 + name.len());
                    path_scratch.push_str(parent_dir);
                    path_scratch.push('/');
                    path_scratch.push_str(name);

                    let total = acc
                        .dir_table
                        .find(&path_scratch, &acc.dirs_buf, &acc.dir_offsets)
                        .map_or(0, |id| dir_sizes[id as usize]);
                    e.size_packed = pack_size(total);
                }
            }
        }
    }

    drop(acc.dir_table);
    drop(acc.local_to_global);

    if let Some(last) = acc.name_chunks.last_mut() {
        last.shrink_to_fit();
    }
    acc.name_chunks.shrink_to_fit();
    acc.dirs_buf.shrink_to_fit();
    acc.dir_offsets.shrink_to_fit();

    let total_entries: usize = acc.entry_chunks.iter().map(|c| c.len()).sum();
    let mut final_entries = Vec::with_capacity(total_entries);
    for chunk in acc.entry_chunks {
        final_entries.extend_from_slice(&chunk);
    }

    final_entries.par_sort_unstable_by(|a, b| b.mtime.cmp(&a.mtime));

    let elapsed = start.elapsed();
    let name_bytes: usize = acc.name_chunks.iter().map(|c| c.len()).sum();
    eprintln!(
        "Indexed {} entries ({} unique dirs, {} MB names + {} MB dirs) in {:?}",
        final_entries.len(),
        acc.dir_offsets.len().saturating_sub(1),
        name_bytes / (1024 * 1024),
        acc.dirs_buf.len() / (1024 * 1024),
        elapsed
    );

    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    FileIndex {
        entries: final_entries,
        name_chunks: acc.name_chunks,
        dirs_buf: acc.dirs_buf,
        dir_offsets: acc.dir_offsets,
        last_indexed_ts: now_ts,
        last_scan_ms: elapsed.as_millis() as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_test_index(rows: &[(&str, &str, u32, u64, bool)]) -> FileIndex {
        let mut acc = IndexAccumulator::new();
        for &(dir, name, mtime, size, is_dir) in rows {
            let item = WorkerItem {
                size_packed: pack_size(size),
                mtime,
                local_dir_idx: 0,
                name_len: name.len() as u8,
                is_dir,
            };
            acc.ingest(&[item], name, &[dir.to_string()]);
        }
        let mut entries: Vec<FileEntry> = acc.entry_chunks.into_iter().flatten().collect();
        entries.sort_unstable_by(|a, b| b.mtime.cmp(&a.mtime));
        FileIndex {
            entries,
            name_chunks: acc.name_chunks,
            dirs_buf: acc.dirs_buf,
            dir_offsets: acc.dir_offsets,
            last_indexed_ts: 0,
            last_scan_ms: 0,
        }
    }

    #[test]
    fn search_merges_delta_and_base_by_mtime_and_respects_removed_dirs() {
        let idx = make_test_index(&[
            ("/home/u/docs", "report_new.txt", 300, 10, false),
            ("/home/u/old_dir", "report_ghost.txt", 400, 10, false),
            ("/etc", "report_sys.txt", 500, 10, false),
        ]);
        let mut delta = LiveDelta::default();
        delta.record_upsert("/home/u/docs/report_old.txt".into(), 20, 100, false);
        delta.record_remove("/home/u/old_dir".into(), true);

        let hits = search_top_matches(&idx, &delta, &["report"], "/home/u", "/home/u/", 100);
        let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/etc/report_sys.txt",
                "/home/u/docs/report_new.txt",
                "/home/u/docs/report_old.txt",
            ]
        );
    }

    #[test]
    fn search_prioritizes_prefix_then_home_then_other_then_path() {
        let idx = make_test_index(&[
            ("/opt/notes", "readme.md", 900, 10, false),
            ("/var", "my_note.txt", 800, 10, false),
            ("/home/u", "my_note_home.txt", 700, 10, false),
            ("/home/u", "notes_prefix.txt", 600, 10, false),
        ]);
        let delta = LiveDelta::default();
        let hits = search_top_matches(&idx, &delta, &["note"], "/home/u", "/home/u/", 10);
        let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/home/u/notes_prefix.txt",
                "/home/u/my_note_home.txt",
                "/var/my_note.txt",
                "/opt/notes/readme.md",
            ]
        );
    }

    #[test]
    fn slash_multi_term_and_unicode_queries_work_case_insensitively() {
        let idx = make_test_index(&[
            ("/home/u/Docs", "Q4_Report.pdf", 500, 10, false),
            ("/home/u/Other", "Q4_Report.pdf", 600, 10, false),
            ("/home/u/Prüfung", "Übersicht.txt", 700, 10, false),
        ]);
        let delta = LiveDelta::default();

        let hits = search_top_matches(&idx, &delta, &["docs/q4"], "/home/u", "/home/u/", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/home/u/Docs/Q4_Report.pdf");

        let hits2 =
            search_top_matches(&idx, &delta, &["report", "docs"], "/home/u", "/home/u/", 10);
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].path, "/home/u/Docs/Q4_Report.pdf");

        let uni = search_top_matches(
            &idx,
            &delta,
            &["über", "prüfung"],
            "/home/u",
            "/home/u/",
            10,
        );
        assert_eq!(uni.len(), 1);
        assert_eq!(uni[0].path, "/home/u/Prüfung/Übersicht.txt");

        let empty = search_top_matches(&idx, &delta, &["docs", "nope"], "/home/u", "/home/u/", 10);
        assert!(empty.is_empty());
    }

    #[test]
    fn build_index_honors_respect_gitignore_toggle() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ffs_idx_gi_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        fs::write(root.join("visible.txt"), b"ok").unwrap();
        fs::write(root.join("hidden.log"), b"no").unwrap();

        let mut cfg = IndexConfig::default();
        cfg.scan_roots = vec![root.to_string_lossy().into_owned()];
        cfg.skip_paths.clear();

        cfg.respect_gitignore = true;
        let idx_gi = build_index(&cfg);
        let names_gi: Vec<String> = idx_gi
            .entries
            .iter()
            .map(|e| idx_gi.get_name(e).to_string())
            .collect();
        assert!(names_gi.iter().any(|n| n == "visible.txt"));
        assert!(!names_gi.iter().any(|n| n == "hidden.log"));

        cfg.respect_gitignore = false;
        let idx_all = build_index(&cfg);
        let names_all: Vec<String> = idx_all
            .entries
            .iter()
            .map(|e| idx_all.get_name(e).to_string())
            .collect();
        assert!(names_all.iter().any(|n| n == "visible.txt"));
        assert!(names_all.iter().any(|n| n == "hidden.log"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn root_level_file_has_single_leading_slash() {
        let idx = make_test_index(&[("", "vmlinuz", 500, 1024, false)]);
        let delta = LiveDelta::default();

        assert_eq!(idx.get_full_path(&idx.entries[0]), "/vmlinuz");
        let hits = search_top_matches(&idx, &delta, &["/vmlinuz"], "/home/u", "/home/u/", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/vmlinuz");
    }

    #[test]
    fn shadowed_matches_do_not_starve_limit() {
        let rows: Vec<_> = (100u32..125)
            .map(|m| {
                (
                    "/home/u/docs",
                    Box::leak(format!("item_{m}.txt").into_boxed_str()) as &str,
                    m,
                    10u64,
                    false,
                )
            })
            .collect();
        let idx = make_test_index(&rows);
        let mut delta = LiveDelta::default();
        for m in 105..125 {
            delta.record_remove(format!("/home/u/docs/item_{m}.txt"), false);
        }

        let hits = search_top_matches(&idx, &delta, &["item_"], "/home/u", "/home/u/", 3);
        let mtimes: Vec<u64> = hits.iter().map(|h| h.mtime).collect();
        assert_eq!(mtimes, vec![104, 103, 102]);
    }

    #[test]
    fn name_chunk_rollover_across_4mib_boundary() {
        let mut acc = IndexAccumulator::new();
        let dirs = vec!["/data".to_string()];
        let count = (NAME_CHUNK_SIZE / 200) + 1_000;
        let mut names = String::with_capacity(count * 200);
        let mut items = Vec::with_capacity(count);

        for i in 0..count {
            let name = format!("f_{i:05}_{:_<192}", "");
            items.push(WorkerItem {
                size_packed: pack_size(i as u64),
                mtime: i as u32,
                local_dir_idx: 0,
                name_len: name.len() as u8,
                is_dir: false,
            });
            names.push_str(&name);
        }
        acc.ingest(&items, &names, &dirs);

        assert!(acc.name_chunks.len() >= 2);
        let first = &acc.entry_chunks[0][0];
        let last_chunk = acc.entry_chunks.last().unwrap();
        let last = last_chunk.last().unwrap();

        let idx = FileIndex {
            entries: vec![*first, *last],
            name_chunks: acc.name_chunks,
            dirs_buf: acc.dirs_buf,
            dir_offsets: acc.dir_offsets,
            last_indexed_ts: 0,
            last_scan_ms: 0,
        };
        assert!(idx.get_name(&idx.entries[0]).starts_with("f_00000_"));
        assert!(idx
            .get_name(&idx.entries[1])
            .starts_with(&format!("f_{:05}_", count - 1)));
    }

    #[test]
    fn build_index_computes_recursive_directory_sizes_and_zero_for_empty() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("ffs_dir_size_{}_{}", std::process::id(), nanos));
        let sub = root.join("sub");
        let deep = sub.join("deep");
        let empty = root.join("empty");
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir_all(&empty).unwrap();
        fs::write(root.join("top.bin"), vec![0u8; 100]).unwrap();
        fs::write(deep.join("nested.bin"), vec![0u8; 250]).unwrap();

        let mut cfg = IndexConfig::default();
        cfg.scan_roots = vec![root.to_string_lossy().into_owned()];
        cfg.skip_paths.clear();

        let idx = build_index(&cfg);
        let size_of = |target: &std::path::Path| -> u64 {
            idx.entries
                .iter()
                .find(|e| idx.get_full_path(e) == target.to_string_lossy())
                .map(|e| e.size())
                .expect("entry missing from index")
        };

        assert_eq!(size_of(&deep), 250);
        assert_eq!(size_of(&sub), 250);
        assert_eq!(size_of(&root), 350);
        assert_eq!(size_of(&empty), 0);

        let _ = fs::remove_dir_all(&root);
    }
}
