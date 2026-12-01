use std::cmp::{Ordering as CmpOrdering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use rayon::prelude::*;

use crate::config::{expand_path_vars, AppConfig, IndexConfig, RankingConfig};
use crate::format::{pack_size, unpack_size};
use crate::query::{
    contains_at_word_boundary, contains_prepared, eq_prepared_exact, starts_with_boundary_prepared,
    ParsedQuery, PreparedTerm,
};
use crate::watcher::LiveDelta;

pub use crate::query::{entry_matches_prepared, prepare_terms};

const MAX_UNIQUE_DIRS: usize = 0x007F_FFFF; // 23 bits (8,388,607)

pub const NAME_CHUNK_BITS: u32 = 22; // 4 MiB per chunk
pub const NAME_CHUNK_SIZE: usize = 1 << NAME_CHUNK_BITS;
pub const NAME_CHUNK_MASK: u32 = (NAME_CHUNK_SIZE as u32) - 1;
const ENTRY_CHUNK_CAP: usize = 65_536; // 1 MiB per chunk
const HEAP_LIMIT_THRESHOLD: usize = 4_096;
const SEARCH_CHUNK_SIZE: usize = 4_096;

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

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct DirRankMeta {
    pub root_bonus: i32,
    pub depth: u16,
    pub is_hidden: bool,
}

#[derive(Default)]
pub struct FileIndex {
    pub entries: Vec<FileEntry>,
    pub name_chunks: Vec<String>,
    pub dirs_buf: String,
    pub dir_offsets: Vec<u32>, // length = num_dirs + 1
    pub dir_meta: Vec<DirRankMeta>,
    pub max_dir_root_bonus: i32,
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

    pub fn rebuild_dir_meta(&mut self, cfg: &AppConfig) {
        let num_dirs = self.unique_dirs_count();
        if num_dirs == 0 {
            self.dir_meta.clear();
            self.max_dir_root_bonus = 0;
            return;
        }

        let roots_ctx = RankingRoots::from_config(cfg);
        let dirs_buf = &self.dirs_buf;
        let dir_offsets = &self.dir_offsets;

        let meta: Vec<DirRankMeta> = (0..num_dirs)
            .into_par_iter()
            .map(|i| {
                let d = &dirs_buf[dir_offsets[i] as usize..dir_offsets[i + 1] as usize];
                roots_ctx.compute_dir_meta(d)
            })
            .collect();

        self.max_dir_root_bonus = meta.iter().map(|m| m.root_bonus).max().unwrap_or(0);
        self.dir_meta = meta;
    }
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub path: String,
    pub size: u64,
    pub mtime: u64,
    pub is_dir: bool,
}

#[derive(Default)]
pub struct SearchPool(Mutex<Option<(usize, Arc<rayon::ThreadPool>)>>);

impl SearchPool {
    pub fn install<R: Send>(&self, threads: Option<usize>, f: impl FnOnce() -> R + Send) -> R {
        let Some(n) = threads.filter(|&n| n > 0) else {
            return f();
        };

        let pool = {
            let mut guard = self.0.lock().unwrap();
            if let Some((cached_n, ref cached_pool)) = *guard {
                if cached_n == n {
                    Arc::clone(cached_pool)
                } else {
                    let built = Arc::new(
                        rayon::ThreadPoolBuilder::new()
                            .num_threads(n)
                            .build()
                            .expect("failed to build search rayon pool"),
                    );
                    *guard = Some((n, Arc::clone(&built)));
                    built
                }
            } else {
                let built = Arc::new(
                    rayon::ThreadPoolBuilder::new()
                        .num_threads(n)
                        .build()
                        .expect("failed to build search rayon pool"),
                );
                *guard = Some((n, Arc::clone(&built)));
                built
            }
        };

        pool.install(f)
    }
}

struct RankingRoots {
    ranked: Vec<(PathBuf, i32)>,
    watched: Vec<PathBuf>,
    watch_bonus: i32,
}

impl RankingRoots {
    fn from_config(cfg: &AppConfig) -> Self {
        let ranked = cfg
            .ranking
            .roots
            .iter()
            .filter_map(|r| {
                let expanded = expand_path_vars(&r.path);
                (!expanded.is_empty()).then(|| (PathBuf::from(expanded), r.bonus))
            })
            .collect();

        let watched = if cfg.ranking.watch_root_bonus != 0 {
            cfg.watchers.resolved_paths()
        } else {
            Vec::new()
        };

        Self {
            ranked,
            watched,
            watch_bonus: cfg.ranking.watch_root_bonus,
        }
    }

    fn compute_dir_meta(&self, dir: &str) -> DirRankMeta {
        let dir_path = Path::new(if dir.is_empty() { "/" } else { dir });

        let best_ranked = self
            .ranked
            .iter()
            .filter(|(r, _)| dir_path.starts_with(r))
            .max_by_key(|(r, _)| r.as_os_str().len());

        let best_watched = self
            .watched
            .iter()
            .filter(|w| dir_path.starts_with(w))
            .max_by_key(|w| w.as_os_str().len());

        let mut root_bonus = best_ranked.map_or(0, |(_, b)| *b);
        if best_watched.is_some() {
            root_bonus = root_bonus.saturating_add(self.watch_bonus);
        }

        let nearest_root: &Path = match (best_ranked, best_watched) {
            (Some((r, _)), Some(w)) => {
                if w.as_os_str().len() >= r.as_os_str().len() {
                    w.as_path()
                } else {
                    r.as_path()
                }
            }
            (Some((r, _)), None) => r.as_path(),
            (None, Some(w)) => w.as_path(),
            (None, None) => Path::new("/"),
        };

        let rel = dir_path.strip_prefix(nearest_root).unwrap_or(dir_path);
        let mut depth: u16 = 0;
        let mut is_hidden = false;
        for comp in rel.components() {
            depth = depth.saturating_add(1);
            if !is_hidden {
                if let Some(s) = comp.as_os_str().to_str() {
                    if s.starts_with('.') && s != "." && s != ".." {
                        is_hidden = true;
                    }
                }
            }
        }

        DirRankMeta {
            root_bonus,
            depth,
            is_hidden,
        }
    }
}

#[inline]
pub fn recency_bonus(entry_mtime: u32, now_secs: u64, ranking: &RankingConfig) -> i32 {
    if ranking.recency_max_bonus <= 0 {
        return 0;
    }
    let age_secs = now_secs.saturating_sub(entry_mtime as u64);
    let age_hours = (age_secs / 3600) as u32;
    let bucket = 32 - age_hours.saturating_add(1).leading_zeros();
    let penalty =
        (bucket.saturating_sub(1) as i32).saturating_mul(ranking.recency_step_per_doubling);
    (ranking.recency_max_bonus - penalty).max(0)
}

#[inline]
fn score_name_match(
    name: &str,
    text_terms: &[PreparedTerm],
    all_in_name: bool,
    ranking: &RankingConfig,
) -> i32 {
    let base = if text_terms.is_empty() {
        0
    } else if !all_in_name {
        ranking.path_substring
    } else {
        let t0 = &text_terms[0];
        if text_terms.len() == 1 && eq_prepared_exact(name, t0) {
            ranking.exact_name
        } else if text_terms.len() == 1
            && Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .map_or(false, |stem| eq_prepared_exact(stem, t0))
        {
            ranking.exact_stem
        } else if let Some(at_boundary) =
            starts_with_boundary_prepared(name, t0, &ranking.word_delimiters)
        {
            if at_boundary {
                ranking.prefix_boundary
            } else {
                ranking.prefix
            }
        } else if contains_at_word_boundary(name, t0, &ranking.word_delimiters) {
            ranking.word_boundary
        } else {
            ranking.name_substring
        }
    };

    let len_bonus = (ranking.name_len_bonus_cap - name.len() as i32).max(0);
    base + len_bonus
}

#[inline]
fn score_location_and_recency(
    dir_meta: DirRankMeta,
    name: &str,
    entry_mtime: u32,
    now_secs: u64,
    wants_hidden: bool,
    ranking: &RankingConfig,
) -> i32 {
    let depth_bonus = (ranking.max_depth_bonus
        - (dir_meta.depth as i32).saturating_mul(ranking.depth_penalty))
    .max(0);
    let hidden_pen = if !wants_hidden && (dir_meta.is_hidden || name.starts_with('.')) {
        ranking.hidden_penalty
    } else {
        0
    };
    dir_meta.root_bonus + depth_bonus + recency_bonus(entry_mtime, now_secs, ranking) - hidden_pen
}

#[inline]
fn dir_matches_term_cached(
    dir_idx: usize,
    dir: &str,
    slot: usize,
    term: &PreparedTerm,
    dir_mask: &[AtomicU32],
) -> bool {
    if slot >= 16 || dir_idx >= dir_mask.len() {
        return contains_prepared(dir, term);
    }
    let known_bit = 1u32 << (slot * 2);
    let match_bit = 1u32 << (slot * 2 + 1);
    let cur = dir_mask[dir_idx].load(Ordering::Relaxed);
    if (cur & known_bit) != 0 {
        return (cur & match_bit) != 0;
    }
    let matched = contains_prepared(dir, term);
    let bits = known_bit | if matched { match_bit } else { 0 };
    dir_mask[dir_idx].fetch_or(bits, Ordering::Relaxed);
    matched
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct ScoredEntry {
    score: i32,
    mtime: u32,
    idx: u32,
}

impl Ord for ScoredEntry {
    #[inline]
    fn cmp(&self, other: &Self) -> CmpOrdering {
        (self.score, self.mtime, Reverse(self.idx)).cmp(&(
            other.score,
            other.mtime,
            Reverse(other.idx),
        ))
    }
}

impl PartialOrd for ScoredEntry {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

enum WorkerCollector {
    Heap(BinaryHeap<Reverse<ScoredEntry>>, usize),
    Vec(Vec<ScoredEntry>),
}

impl WorkerCollector {
    fn new(heap_limit: Option<usize>) -> Self {
        match heap_limit {
            Some(k) => Self::Heap(BinaryHeap::with_capacity(k.min(256)), k),
            None => Self::Vec(Vec::new()),
        }
    }

    #[inline]
    fn min_threshold(&self) -> Option<ScoredEntry> {
        match self {
            Self::Heap(h, k) if h.len() >= *k => h.peek().map(|r| r.0),
            _ => None,
        }
    }

    #[inline]
    fn push(&mut self, item: ScoredEntry) -> bool {
        match self {
            Self::Heap(h, k) => {
                if h.len() < *k {
                    h.push(Reverse(item));
                    true
                } else if let Some(mut top) = h.peek_mut() {
                    if item > top.0 {
                        top.0 = item;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            Self::Vec(v) => {
                v.push(item);
                true
            }
        }
    }

    fn merge(mut self, other: Self) -> Self {
        match (&mut self, other) {
            (Self::Heap(dst, k), Self::Heap(src, _)) => {
                for Reverse(item) in src {
                    if dst.len() < *k {
                        dst.push(Reverse(item));
                    } else if let Some(mut top) = dst.peek_mut() {
                        if item > top.0 {
                            top.0 = item;
                        }
                    }
                }
                self
            }
            (Self::Vec(dst), Self::Vec(mut src)) => {
                dst.append(&mut src);
                self
            }
            _ => unreachable!(),
        }
    }

    fn into_vec(self) -> Vec<ScoredEntry> {
        match self {
            Self::Heap(h, _) => h.into_iter().map(|r| r.0).collect(),
            Self::Vec(v) => v,
        }
    }
}

struct WorkerState {
    collector: WorkerCollector,
    scratch: String,
}

pub fn search_top_matches(
    index: &FileIndex,
    delta: &LiveDelta,
    terms: &[&str],
    cfg: &AppConfig,
    pool: &SearchPool,
) -> Vec<SearchHit> {
    let limit = cfg.index.max_results;
    if limit == Some(0) || terms.is_empty() {
        return Vec::new();
    }

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let query = ParsedQuery::parse(terms, now_secs);
    if !query.has_positive_constraint() {
        return Vec::new();
    }

    let ranking = &cfg.ranking;
    let has_delta = !delta.is_empty();
    let roots_ctx = RankingRoots::from_config(cfg);

    // 1. Score matching entries from LiveDelta
    let mut delta_hits: Vec<(i32, u32, &str, u64, bool)> = Vec::new();
    if has_delta {
        let mut scratch = String::new();
        for (path, entry) in &delta.added {
            let Some(slash_idx) = path.rfind('/') else {
                continue;
            };
            let dir = &path[..slash_idx];
            let name = &path[slash_idx + 1..];

            if !query.matches_full(
                dir,
                name,
                entry.size,
                entry.mtime,
                entry.is_dir,
                &mut scratch,
            ) {
                continue;
            }

            let all_in_name = query.text_terms.iter().all(|t| contains_prepared(name, t));
            let dir_meta = roots_ctx.compute_dir_meta(dir);
            let name_score = score_name_match(name, &query.text_terms, all_in_name, ranking);
            let loc_rec = score_location_and_recency(
                dir_meta,
                name,
                entry.mtime,
                now_secs,
                query.wants_hidden,
                ranking,
            );
            delta_hits.push((
                name_score + loc_rec,
                entry.mtime,
                path.as_str(),
                entry.size,
                entry.is_dir,
            ));
        }
    }

    // 2. Parallel search across FileIndex
    let has_any_slash = query.text_terms.iter().any(|t| t.has_slash);
    let dir_mask: Vec<AtomicU32> = if has_any_slash {
        Vec::new()
    } else {
        (0..index.unique_dirs_count())
            .map(|_| AtomicU32::new(0))
            .collect()
    };

    let heap_limit = limit.filter(|&k| k <= HEAP_LIMIT_THRESHOLD);
    let max_loc_bonus = index.max_dir_root_bonus.max(0) + ranking.max_depth_bonus.max(0);
    let max_path_score = ranking.path_substring + ranking.name_len_bonus_cap.max(0);

    let deadline = cfg
        .search
        .timeout_ms
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    let max_candidates = cfg.search.max_candidates;
    let total_candidates = AtomicUsize::new(0);
    let aborted = AtomicBool::new(false);
    let use_dir_meta = index.dir_meta.len() == index.unique_dirs_count();

    let collected = pool.install(cfg.search.threads, || {
        index
            .entries
            .par_chunks(SEARCH_CHUNK_SIZE)
            .enumerate()
            .fold(
                || WorkerState {
                    collector: WorkerCollector::new(heap_limit),
                    scratch: String::new(),
                },
                |mut state, (chunk_idx, chunk)| {
                    if aborted.load(Ordering::Relaxed) {
                        return state;
                    }
                    if let Some(dl) = deadline {
                        if Instant::now() >= dl {
                            aborted.store(true, Ordering::Relaxed);
                            return state;
                        }
                    }
                    if let Some(cap) = max_candidates {
                        if total_candidates.load(Ordering::Relaxed) >= cap {
                            aborted.store(true, Ordering::Relaxed);
                            return state;
                        }
                    }

                    let base_idx = chunk_idx * SEARCH_CHUNK_SIZE;
                    let mut chunk_added = 0usize;

                    for (offset, entry) in chunk.iter().enumerate() {
                        let name = index.get_name(entry);
                        let size = entry.size();
                        if !query.passes_cheap_filters(size, entry.mtime, entry.is_dir(), name) {
                            continue;
                        }

                        let min_top = state.collector.min_threshold();
                        let rec = recency_bonus(entry.mtime, now_secs, ranking);

                        let mut name_mask: u32 = 0;
                        let mut all_in_name = true;
                        for (ti, t) in query.text_terms.iter().enumerate() {
                            if contains_prepared(name, t) {
                                if ti < 32 {
                                    name_mask |= 1u32 << ti;
                                }
                            } else {
                                all_in_name = false;
                            }
                        }

                        if let Some(min_item) = min_top {
                            if !all_in_name {
                                let optimistic = max_path_score + rec + max_loc_bonus;
                                if optimistic < min_item.score {
                                    continue;
                                }
                            }
                        }

                        let dir_idx = entry.dir_idx();
                        let dir = index.get_dir(entry);

                        if !query.in_dirs.is_empty() {
                            let base_slot = query.text_terms.len();
                            let in_ok = query.in_dirs.iter().enumerate().all(|(ii, t)| {
                                dir_matches_term_cached(dir_idx, dir, base_slot + ii, t, &dir_mask)
                            });
                            if !in_ok {
                                continue;
                            }
                        }

                        if !all_in_name {
                            let matched_path = if has_any_slash {
                                state.scratch.clear();
                                state.scratch.reserve(dir.len() + 1 + name.len());
                                state.scratch.push_str(dir);
                                state.scratch.push('/');
                                state.scratch.push_str(name);
                                query.text_terms.iter().enumerate().all(|(ti, t)| {
                                    (ti < 32 && (name_mask & (1u32 << ti)) != 0)
                                        || contains_prepared(&state.scratch, t)
                                })
                            } else {
                                query.text_terms.iter().enumerate().all(|(ti, t)| {
                                    (ti < 32 && (name_mask & (1u32 << ti)) != 0)
                                        || dir_matches_term_cached(dir_idx, dir, ti, t, &dir_mask)
                                })
                            };
                            if !matched_path {
                                continue;
                            }
                        }

                        let name_score =
                            score_name_match(name, &query.text_terms, all_in_name, ranking);
                        if let Some(min_item) = min_top {
                            let optimistic = name_score + rec + max_loc_bonus;
                            if optimistic < min_item.score {
                                continue;
                            }
                        }

                        if query.matches_negations(dir, name, &mut state.scratch) {
                            continue;
                        }

                        let dir_meta = if use_dir_meta {
                            index.dir_meta[dir_idx]
                        } else {
                            roots_ctx.compute_dir_meta(dir)
                        };
                        let loc_rec = score_location_and_recency(
                            dir_meta,
                            name,
                            entry.mtime,
                            now_secs,
                            query.wants_hidden,
                            ranking,
                        );
                        let total_score = name_score + loc_rec;

                        let candidate = ScoredEntry {
                            score: total_score,
                            mtime: entry.mtime,
                            idx: (base_idx + offset) as u32,
                        };
                        if let Some(min_item) = min_top {
                            if candidate <= min_item {
                                continue;
                            }
                        }

                        if has_delta {
                            state.scratch.clear();
                            state.scratch.reserve(dir.len() + 1 + name.len());
                            state.scratch.push_str(dir);
                            state.scratch.push('/');
                            state.scratch.push_str(name);
                            if delta.is_shadowed_or_removed(&state.scratch) {
                                continue;
                            }
                        }

                        if state.collector.push(candidate) {
                            chunk_added += 1;
                        }
                    }

                    if chunk_added > 0 && max_candidates.is_some() {
                        total_candidates.fetch_add(chunk_added, Ordering::Relaxed);
                    }
                    state
                },
            )
            .map(|s| s.collector)
            .reduce(|| WorkerCollector::new(heap_limit), |a, b| a.merge(b))
            .into_vec()
    });

    // 3. Merge FileIndex + LiveDelta results and sort by score desc, mtime desc
    let mut merged: Vec<(i32, u32, usize, Option<usize>)> =
        Vec::with_capacity(delta_hits.len() + collected.len());

    for (di, &(score, mtime, _, _, _)) in delta_hits.iter().enumerate() {
        merged.push((score, mtime, usize::MAX, Some(di)));
    }
    for item in collected {
        merged.push((item.score, item.mtime, item.idx as usize, None));
    }

    if let Some(k) = limit {
        if merged.len() > k {
            merged.select_nth_unstable_by(k - 1, |a, b| (b.0, b.1, a.2).cmp(&(a.0, a.1, b.2)));
            merged.truncate(k);
        }
    }

    if merged.len() > 8_192 {
        merged.par_sort_unstable_by(|a, b| (b.0, b.1, a.2).cmp(&(a.0, a.1, b.2)));
    } else {
        merged.sort_unstable_by(|a, b| (b.0, b.1, a.2).cmp(&(a.0, a.1, b.2)));
    }

    merged
        .into_iter()
        .map(|(_, _, idx, delta_opt)| {
            if let Some(di) = delta_opt {
                let (_, mtime, path, size, is_dir) = delta_hits[di];
                SearchHit {
                    path: path.to_string(),
                    size,
                    mtime: mtime as u64,
                    is_dir,
                }
            } else {
                let e = &index.entries[idx];
                SearchHit {
                    path: index.get_full_path(e),
                    size: e.size(),
                    mtime: e.mtime as u64,
                    is_dir: e.is_dir(),
                }
            }
        })
        .collect()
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
struct WorkerCollectorScan {
    items: Vec<WorkerItem>,
    names: String,
    local_dirs: Vec<String>,
    dir_map: HashMap<String, u32>,
    last_dir: String,
    last_dir_idx: u32,
}

impl WorkerCollectorScan {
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
    collector: WorkerCollectorScan,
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

    for ignore_path in cfg.resolved_ignore_files() {
        if ignore_path.exists() {
            builder.add_ignore(ignore_path);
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
            collector: WorkerCollectorScan {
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

        for chunk in &acc.entry_chunks {
            for e in chunk {
                if !e.is_dir() {
                    let d_idx = e.dir_idx();
                    dir_sizes[d_idx] = dir_sizes[d_idx].saturating_add(e.size());
                }
            }
        }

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
        dir_meta: Vec::new(),
        max_dir_root_bonus: 0,
        last_indexed_ts: now_ts,
        last_scan_ms: elapsed.as_millis() as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RootWeight;
    use std::fs;

    fn test_cfg_with_root(root: &str) -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.ranking.roots = vec![RootWeight {
            path: root.to_string(),
            bonus: 150,
        }];
        cfg.watchers.paths = vec![format!("{root}/Projects")];
        cfg
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn make_test_index(rows: &[(&str, &str, u32, u64, bool)], cfg: &AppConfig) -> FileIndex {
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
        let mut idx = FileIndex {
            entries,
            name_chunks: acc.name_chunks,
            dirs_buf: acc.dirs_buf,
            dir_offsets: acc.dir_offsets,
            dir_meta: Vec::new(),
            max_dir_root_bonus: 0,
            last_indexed_ts: 0,
            last_scan_ms: 0,
        };
        idx.rebuild_dir_meta(cfg);
        idx
    }

    #[test]
    fn search_merges_delta_and_base_by_score_and_respects_removed_dirs() {
        let now = now_secs() as u32;
        let cfg = test_cfg_with_root("/home/u");
        let idx = make_test_index(
            &[
                ("/home/u/docs", "report_new.txt", now - 30, 10, false),
                ("/home/u/old_dir", "report_ghost.txt", now - 20, 10, false),
                ("/etc", "report_sys.txt", now - 10, 10, false),
            ],
            &cfg,
        );
        let mut delta = LiveDelta::default();
        delta.record_upsert("/home/u/docs/report.pdf".into(), 20, now - 50, false);
        delta.record_remove("/home/u/old_dir".into(), true);

        let hits = search_top_matches(&idx, &delta, &["report"], &cfg, &SearchPool::default());
        let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/home/u/docs/report.pdf",     // exact stem in root
                "/home/u/docs/report_new.txt", // prefix boundary in root
                "/etc/report_sys.txt",         // prefix boundary outside root
            ]
        );
    }

    #[test]
    fn dynamic_ranking_prefers_exact_and_penalizes_hidden_cache() {
        let now = now_secs() as u32;
        let cfg = test_cfg_with_root("/home/u");
        let idx = make_test_index(
            &[
                ("/home/u/.cache/pip", "config.json", now - 10, 10, false),
                ("/home/u/Projects/app", "config.toml", now - 3600, 10, false),
                (
                    "/home/u/Downloads",
                    "reconfiguration_notes.txt",
                    now - 10,
                    10,
                    false,
                ),
                ("/home/u/Projects", "config", now - 7200, 10, false),
            ],
            &cfg,
        );
        let delta = LiveDelta::default();
        let hits = search_top_matches(&idx, &delta, &["config"], &cfg, &SearchPool::default());
        let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/home/u/Projects/config",
                "/home/u/Projects/app/config.toml",
                "/home/u/.cache/pip/config.json",
                "/home/u/Downloads/reconfiguration_notes.txt",
            ]
        );
    }

    #[test]
    fn query_operators_filter_base_and_delta_consistently() {
        let now = now_secs() as u32;
        let cfg = test_cfg_with_root("/home/u");
        let idx = make_test_index(
            &[
                (
                    "/home/u/docs",
                    "q4_report.pdf",
                    now - 60,
                    20 * 1024 * 1024,
                    false,
                ),
                (
                    "/home/u/docs",
                    "q4_report_draft.pdf",
                    now - 30,
                    20 * 1024 * 1024,
                    false,
                ),
                ("/home/u/docs", "small.pdf", now - 10, 500, false),
                (
                    "/home/u/other",
                    "q4_other.pdf",
                    now - 10,
                    20 * 1024 * 1024,
                    false,
                ),
                ("/home/u/docs", "pdfs_dir", now - 10, 50 * 1024 * 1024, true),
            ],
            &cfg,
        );
        let mut delta = LiveDelta::default();
        delta.record_upsert(
            "/home/u/docs/live_q4.pdf".into(),
            15 * 1024 * 1024,
            now - 5,
            false,
        );

        let hits = search_top_matches(
            &idx,
            &delta,
            &["ext:pdf", "size:>10M", "in:docs", "-draft", "type:file"],
            &cfg,
            &SearchPool::default(),
        );
        let paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/home/u/docs/live_q4.pdf", "/home/u/docs/q4_report.pdf"]
        );
    }

    #[test]
    fn unbounded_and_large_limits_plus_search_constraints_work() {
        let now = now_secs() as u32;
        let mut cfg = test_cfg_with_root("/home/u");
        cfg.index.max_results = None; // unbounded
        cfg.search.threads = Some(2);

        let rows: Vec<_> = (0u32..50)
            .map(|i| {
                (
                    "/home/u/docs",
                    Box::leak(format!("item_{i:02}.txt").into_boxed_str()) as &str,
                    now - i,
                    100,
                    false,
                )
            })
            .collect();
        let idx = make_test_index(&rows, &cfg);
        let delta = LiveDelta::default();
        let pool = SearchPool::default();

        let all_hits = search_top_matches(&idx, &delta, &["item_"], &cfg, &pool);
        assert_eq!(all_hits.len(), 50);

        cfg.search.max_candidates = Some(10);
        let capped_hits = search_top_matches(&idx, &delta, &["item_"], &cfg, &pool);
        assert!(capped_hits.len() >= 10 && capped_hits.len() <= 50);
    }

    #[test]
    fn root_level_file_has_single_leading_slash() {
        let cfg = AppConfig::default();
        let idx = make_test_index(&[("", "vmlinuz", 500, 1024, false)], &cfg);
        let delta = LiveDelta::default();

        assert_eq!(idx.get_full_path(&idx.entries[0]), "/vmlinuz");
        let hits = search_top_matches(&idx, &delta, &["/vmlinuz"], &cfg, &SearchPool::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/vmlinuz");
    }

    #[test]
    fn slash_multi_term_and_unicode_queries_work_case_insensitively() {
        let cfg = test_cfg_with_root("/home/u");
        let idx = make_test_index(
            &[
                ("/home/u/Docs", "Q4_Report.pdf", 500, 10, false),
                ("/home/u/Other", "Q4_Report.pdf", 600, 10, false),
                ("/home/u/Prüfung", "Übersicht.txt", 700, 10, false),
            ],
            &cfg,
        );
        let delta = LiveDelta::default();
        let pool = SearchPool::default();

        let hits = search_top_matches(&idx, &delta, &["docs/q4"], &cfg, &pool);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/home/u/Docs/Q4_Report.pdf");

        let hits2 = search_top_matches(&idx, &delta, &["report", "docs"], &cfg, &pool);
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].path, "/home/u/Docs/Q4_Report.pdf");

        let uni = search_top_matches(&idx, &delta, &["über", "prüfung"], &cfg, &pool);
        assert_eq!(uni.len(), 1);
        assert_eq!(uni[0].path, "/home/u/Prüfung/Übersicht.txt");

        let empty = search_top_matches(&idx, &delta, &["docs", "nope"], &cfg, &pool);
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
        cfg.ignore_files.clear();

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
            dir_meta: Vec::new(),
            max_dir_root_bonus: 0,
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
        cfg.ignore_files.clear();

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
