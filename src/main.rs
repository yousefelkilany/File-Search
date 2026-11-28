mod watcher;
use watcher::{
    is_junk_dir_name, load_or_init_watches, read_max_user_watches, start_watcher, LiveDelta,
    WatchManager,
};

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local};
use ignore::WalkBuilder;
use rayon::prelude::*;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::{interface, Connection};
use zbus::{OwnedVariant, Variant};

const MAX_RESULTS: usize = 100;
const NO_RESULTS_ID: &str = "__NO_RESULTS__";
const MAX_UNIQUE_DIRS: usize = 0x007F_FFFF; // 23 bits (8,388,607)
const CACHE_MAGIC: &[u8; 8] = b"FFSX0001";

const NAME_CHUNK_BITS: u32 = 22; // 4 MiB per chunk
const NAME_CHUNK_SIZE: usize = 1 << NAME_CHUNK_BITS;
const NAME_CHUNK_MASK: u32 = (NAME_CHUNK_SIZE as u32) - 1;
const ENTRY_CHUNK_CAP: usize = 65_536; // 1 MiB per chunk

// Hook to glibc's memory trimmer to return freed pages to Linux OS
extern "C" {
    fn malloc_trim(pad: usize) -> i32;
}

#[inline]
fn pack_size(size: u64) -> u32 {
    const TWO_GIB: u64 = 1 << 31;
    if size < TWO_GIB {
        size as u32
    } else {
        let kib = (size >> 10).min(TWO_GIB - 1) as u32;
        kib | 0x8000_0000
    }
}

#[inline]
fn unpack_size(packed: u32) -> u64 {
    if (packed & 0x8000_0000) == 0 {
        packed as u64
    } else {
        ((packed & 0x7FFF_FFFF) as u64) << 10
    }
}

#[derive(Clone, Copy)]
struct FileEntry {
    size_packed: u32,
    mtime: u32,
    name_offset: u32, // bits 22..32: chunk_idx | bits 0..22: offset in chunk
    // bits 0..23: dir_idx | bit 23: is_dir | bits 24..32: name_len (0..=255)
    meta_bits: u32,
}

impl FileEntry {
    #[inline]
    fn new_packed(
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
    fn dir_idx(&self) -> usize {
        (self.meta_bits & 0x007F_FFFF) as usize
    }

    #[inline]
    fn is_dir(&self) -> bool {
        (self.meta_bits & 0x0080_0000) != 0
    }

    #[inline]
    fn name_len(&self) -> usize {
        ((self.meta_bits >> 24) & 0xFF) as usize
    }

    #[inline]
    fn size(&self) -> u64 {
        unpack_size(self.size_packed)
    }
}

#[derive(Default)]
struct FileIndex {
    entries: Vec<FileEntry>,
    name_chunks: Vec<String>,
    dirs_buf: String,
    dir_offsets: Vec<u32>, // length = num_dirs + 1
}

impl FileIndex {
    #[inline]
    fn get_name(&self, entry: &FileEntry) -> &str {
        let chunk_idx = (entry.name_offset >> NAME_CHUNK_BITS) as usize;
        let start = (entry.name_offset & NAME_CHUNK_MASK) as usize;
        let end = start + entry.name_len();
        &self.name_chunks[chunk_idx][start..end]
    }

    #[inline]
    fn get_dir(&self, entry: &FileEntry) -> &str {
        let idx = entry.dir_idx();
        let start = self.dir_offsets[idx] as usize;
        let end = self.dir_offsets[idx + 1] as usize;
        &self.dirs_buf[start..end]
    }

    #[inline]
    fn get_full_path(&self, entry: &FileEntry) -> String {
        let dir = self.get_dir(entry);
        let name = self.get_name(entry);
        let mut s = String::with_capacity(dir.len() + 1 + name.len());
        s.push_str(dir);
        s.push('/');
        s.push_str(name);
        s
    }
}

struct TermSpec {
    cmd: &'static str,
    args: &'static [&'static str],
}

fn find_terminal() -> Option<(&'static str, &'static [&'static str])> {
    let path = std::env::var_os("PATH")?;
    let candidates = [
        TermSpec {
            cmd: "ptyxis",
            args: &["--new-window", "--maximize", "--"],
        },
        TermSpec {
            cmd: "gnome-terminal",
            args: &["--geometry=140x38", "--"],
        },
        TermSpec {
            cmd: "alacritty",
            args: &[
                "-o",
                "window.dimensions.columns=140",
                "-o",
                "window.dimensions.lines=38",
                "-e",
            ],
        },
        TermSpec {
            cmd: "kitty",
            args: &[
                "-o",
                "initial_window_width=1350",
                "-o",
                "initial_window_height=850",
                "--",
            ],
        },
        TermSpec {
            cmd: "foot",
            args: &["-w", "1350x850", "--"],
        },
        TermSpec {
            cmd: "kgx",
            args: &["--"],
        },
        TermSpec {
            cmd: "x-terminal-emulator",
            args: &["-geometry", "140x38", "-e"],
        },
    ];

    for spec in candidates {
        for dir in std::env::split_paths(&path) {
            if dir.join(spec.cmd).is_file() {
                return Some((spec.cmd, spec.args));
            }
        }
    }
    None
}

#[inline]
fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

#[inline]
fn entry_matches_path(dir: &str, name: &str, terms: &[&str], scratch: &mut String) -> bool {
    if terms.iter().all(|t| !t.contains('/')) {
        return terms
            .iter()
            .all(|t| contains_ignore_case(name, t) || contains_ignore_case(dir, t));
    }

    scratch.clear();
    scratch.reserve(dir.len() + 1 + name.len());
    scratch.push_str(dir);
    scratch.push('/');
    scratch.push_str(name);
    terms.iter().all(|t| contains_ignore_case(scratch, t))
}

fn format_size(size: u64) -> String {
    if size >= 1_073_741_824 {
        format!("{:.1}G", size as f64 / 1_073_741_824.0)
    } else if size >= 1_048_576 {
        format!("{:.1}M", size as f64 / 1_048_576.0)
    } else {
        format!("{:.1}K", size as f64 / 1024.0)
    }
}

fn trunc_middle(s: &str, size: usize) -> String {
    let char_boundaries: Vec<usize> = s.char_indices().map(|(i, _)| i).collect();
    if char_boundaries.len() <= size {
        return s.to_string();
    }
    let mid = size / 2 - 2;
    let start_idx = char_boundaries[mid];
    let end_idx = char_boundaries[char_boundaries.len() - mid];
    format!("{}...{}", &s[..start_idx], &s[end_idx..])
}

fn get_pretty_date(ts: u64) -> String {
    let dt: DateTime<Local> = DateTime::from(UNIX_EPOCH + Duration::from_secs(ts));
    let now = Local::now();
    if dt.date_naive() == now.date_naive() {
        dt.format("%H:%M").to_string()
    } else if dt.year() == now.year() && dt.month() == now.month() {
        dt.format("%d %H:%M").to_string()
    } else if dt.year() == now.year() {
        dt.format("%b %d %H:%M").to_string()
    } else {
        dt.format("%b %d %Y").to_string()
    }
}

fn guess_gicon(path: &str, is_dir: bool) -> &'static str {
    if is_dir {
        return "folder";
    }
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" => "image-x-generic",
        "mp4" | "mkv" | "webm" | "avi" | "mov" => "video-x-generic",
        "mp3" | "flac" | "ogg" | "wav" | "opus" => "audio-x-generic",
        "pdf" => "application-pdf",
        "zip" | "tar" | "gz" | "xz" | "zst" | "7z" => "package-x-generic",
        "rs" | "py" | "sh" | "c" | "cpp" | "js" | "ts" | "toml" | "json" => "text-x-script",
        _ => "text-x-generic",
    }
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
            dir_table: FlatDirTable::new(524_288), // 2 MB, 0 String allocs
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

fn build_index() -> FileIndex {
    let start = Instant::now();
    let mut builder = WalkBuilder::new("/");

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

    builder.hidden(false).ignore(true).filter_entry(|entry| {
        if let Some(name) = entry.file_name().to_str() {
            if is_junk_dir_name(name) {
                return false;
            }
        }
        !matches!(
            entry.path().to_str(),
            Some("/proc" | "/sys" | "/dev" | "/run" | "/tmp")
        )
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

    let name_bytes: usize = acc.name_chunks.iter().map(|c| c.len()).sum();
    eprintln!(
        "Indexed {} entries ({} unique dirs, {} MB names + {} MB dirs) in {:?}",
        final_entries.len(),
        acc.dir_offsets.len().saturating_sub(1),
        name_bytes / (1024 * 1024),
        acc.dirs_buf.len() / (1024 * 1024),
        start.elapsed()
    );

    FileIndex {
        entries: final_entries,
        name_chunks: acc.name_chunks,
        dirs_buf: acc.dirs_buf,
        dir_offsets: acc.dir_offsets,
    }
}

#[derive(Clone, Copy)]
struct CachedMeta {
    mtime: u64,
    size: u64,
    is_dir: bool,
}

struct FileSearchProvider {
    index: Arc<RwLock<FileIndex>>,
    delta: Arc<RwLock<LiveDelta>>,
    recent_meta: Mutex<HashMap<String, CachedMeta>>,
    home: String,
    home_slash: String,
    rt: tokio::runtime::Handle,
}

struct FileSearchManager {
    watch_mgr: Arc<Mutex<WatchManager>>,
    rt: tokio::runtime::Handle,
}

#[interface(name = "org.local.FileSearch.Manager")]
impl FileSearchManager {
    #[zbus(name = "ReloadWatches")]
    async fn reload_watches(&self) -> bool {
        let reloading = {
            let mgr = self.watch_mgr.lock().unwrap();
            Arc::clone(&mgr.reloading)
        };
        if reloading.swap(true, Ordering::SeqCst) {
            return false; // reload already in progress
        }

        let mgr = Arc::clone(&self.watch_mgr);
        self.rt.spawn_blocking(move || {
            let cfg = load_or_init_watches();
            let count = mgr.lock().unwrap().apply_config(&cfg);
            reloading.store(false, Ordering::SeqCst);
            eprintln!(
                "Reloaded watches: {} directories across {} roots (max_depth={:?}, excludes={})",
                count,
                cfg.paths.len(),
                cfg.max_depth,
                cfg.excludes.len()
            );
        });
        true
    }

    #[zbus(name = "GetWatchStatus")]
    async fn get_watch_status(&self) -> (u32, u64, bool) {
        let mgr = self.watch_mgr.lock().unwrap();
        (
            mgr.active_count(),
            read_max_user_watches(),
            mgr.reloading.load(Ordering::Relaxed),
        )
    }
}

#[interface(name = "org.gnome.Shell.SearchProvider2")]
impl FileSearchProvider {
    #[zbus(name = "GetInitialResultSet")]
    async fn get_initial_result_set(&self, terms: Vec<String>) -> Vec<String> {
        let clean_terms: Vec<&str> = terms
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect();

        if clean_terms.is_empty() {
            return Vec::new();
        }

        let index = self.index.read().unwrap();
        let home = self.home.as_str();
        let home_slash = self.home_slash.as_str();
        let first_term = clean_terms[0];

        let delta = self.delta.read().unwrap();
        let has_delta = !delta.is_empty();

        // 1. Search LiveDelta first (brand-new / recently modified files)
        let mut d_buckets: [Vec<(u32, &str, &watcher::LiveEntry)>; 4] = Default::default();
        if has_delta {
            let mut scratch = String::new();
            for (path, entry) in &delta.added {
                let Some(slash_idx) = path.rfind('/') else {
                    continue;
                };
                let dir = &path[..slash_idx];
                let name = &path[slash_idx + 1..];

                if clean_terms.iter().all(|t| contains_ignore_case(name, t)) {
                    if name.len() >= first_term.len()
                        && name.as_bytes()[..first_term.len()]
                            .eq_ignore_ascii_case(first_term.as_bytes())
                    {
                        d_buckets[0].push((entry.mtime, path.as_str(), entry));
                    } else if !home.is_empty() && (dir == home || dir.starts_with(home_slash)) {
                        d_buckets[1].push((entry.mtime, path.as_str(), entry));
                    } else {
                        d_buckets[2].push((entry.mtime, path.as_str(), entry));
                    }
                } else if entry_matches_path(dir, name, &clean_terms, &mut scratch) {
                    d_buckets[3].push((entry.mtime, path.as_str(), entry));
                }
            }
            for b in &mut d_buckets {
                b.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            }
        }

        #[derive(Default)]
        struct Buckets {
            b0: Vec<usize>,
            b1: Vec<usize>,
            b2: Vec<usize>,
            b3: Vec<usize>,
            scratch: String,
        }

        let buckets = index
            .entries
            .par_iter()
            .enumerate()
            .fold(Buckets::default, |mut acc, (idx, entry)| {
                let name = index.get_name(entry);
                let dir = index.get_dir(entry);

                let mut matched_bucket: Option<usize> = None;
                if clean_terms.iter().all(|t| contains_ignore_case(name, t)) {
                    if name.len() >= first_term.len()
                        && name.as_bytes()[..first_term.len()]
                            .eq_ignore_ascii_case(first_term.as_bytes())
                    {
                        if acc.b0.len() < MAX_RESULTS {
                            matched_bucket = Some(0);
                        }
                    } else if !home.is_empty() && (dir == home || dir.starts_with(home_slash)) {
                        if acc.b1.len() < MAX_RESULTS {
                            matched_bucket = Some(1);
                        }
                    } else if acc.b2.len() < MAX_RESULTS {
                        matched_bucket = Some(2);
                    }
                } else if acc.b3.len() < MAX_RESULTS
                    && entry_matches_path(dir, name, &clean_terms, &mut acc.scratch)
                {
                    matched_bucket = Some(3);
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
                    if dst.len() < MAX_RESULTS {
                        let take = (MAX_RESULTS - dst.len()).min(src.len());
                        dst.extend_from_slice(&src[..take]);
                    }
                }
                a
            });

        let base_buckets = [buckets.b0, buckets.b1, buckets.b2, buckets.b3];
        let mut cache = self.recent_meta.lock().unwrap();
        cache.clear();
        let mut ids = Vec::with_capacity(MAX_RESULTS);

        for b in 0..4 {
            for &(_, path, le) in &d_buckets[b] {
                if ids.len() >= MAX_RESULTS {
                    break;
                }
                let owned = path.to_string();
                cache.insert(
                    owned.clone(),
                    CachedMeta {
                        mtime: le.mtime as u64,
                        size: le.size,
                        is_dir: le.is_dir,
                    },
                );
                ids.push(owned);
            }
            for &idx in &base_buckets[b] {
                if ids.len() >= MAX_RESULTS {
                    break;
                }
                let e = &index.entries[idx];
                let path = index.get_full_path(e);
                cache.insert(
                    path.clone(),
                    CachedMeta {
                        mtime: e.mtime as u64,
                        size: e.size(),
                        is_dir: e.is_dir(),
                    },
                );
                ids.push(path);
            }
        }

        if ids.is_empty() {
            return vec![NO_RESULTS_ID.to_string()];
        }
        ids
    }

    #[zbus(name = "GetSubsearchResultSet")]
    async fn get_subsearch_result_set(
        &self,
        _previous_results: Vec<String>,
        terms: Vec<String>,
    ) -> Vec<String> {
        self.get_initial_result_set(terms).await
    }

    #[zbus(name = "GetResultMetas")]
    async fn get_result_metas(
        &self,
        identifiers: Vec<String>,
    ) -> Vec<HashMap<String, OwnedVariant>> {
        let cache = self.recent_meta.lock().unwrap();

        identifiers
            .into_iter()
            .map(|id| {
                let mut meta = HashMap::new();
                meta.insert(
                    "id".to_string(),
                    Variant::from(id.clone()).try_to_owned().unwrap(),
                );

                if id == NO_RESULTS_ID {
                    meta.insert(
                        "name".to_string(),
                        Variant::from("No matching files").try_to_owned().unwrap(),
                    );
                    meta.insert(
                        "description".to_string(),
                        Variant::from("0 matches in Fast File Search")
                            .try_to_owned()
                            .unwrap(),
                    );
                    meta.insert(
                        "gicon".to_string(),
                        Variant::from("edit-find-symbolic").try_to_owned().unwrap(),
                    );
                    return meta;
                }

                let p = Path::new(&id);
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&id)
                    .to_string();
                let dir = p.parent().and_then(|d| d.to_str()).unwrap_or("");

                let (desc, is_dir) = if let Some(&m) = cache.get(&id) {
                    (
                        format!(
                            "{}  •  {}  •  {}",
                            trunc_middle(dir, 50),
                            format_size(m.size),
                            get_pretty_date(m.mtime)
                        ),
                        m.is_dir,
                    )
                } else {
                    (trunc_middle(dir, 60), p.is_dir())
                };

                meta.insert(
                    "name".to_string(),
                    Variant::from(name).try_to_owned().unwrap(),
                );
                meta.insert(
                    "description".to_string(),
                    Variant::from(desc).try_to_owned().unwrap(),
                );
                meta.insert(
                    "gicon".to_string(),
                    Variant::from(guess_gicon(&id, is_dir))
                        .try_to_owned()
                        .unwrap(),
                );
                meta
            })
            .collect()
    }

    #[zbus(name = "ActivateResult")]
    async fn activate_result(&self, identifier: String, _terms: Vec<String>, _timestamp: u32) {
        if identifier == NO_RESULTS_ID {
            return;
        }
        let _ = Command::new("gio").args(["open", &identifier]).spawn();
    }

    #[zbus(name = "LaunchSearch")]
    async fn launch_search(&self, terms: Vec<String>, _timestamp: u32) {
        let index_arc = Arc::clone(&self.index);
        let delta_arc = Arc::clone(&self.delta);

        let _ = self.rt.spawn_blocking(move || {
            let clean_terms: Vec<&str> = terms
                .iter()
                .map(|t| t.trim())
                .filter(|t| !t.is_empty())
                .collect();
let max_export = 50_000;
            let mut matches = Vec::with_capacity(max_export);
            {
                let index = index_arc.read().unwrap();
                let delta = delta_arc.read().unwrap();
                let has_delta = !delta.is_empty();
                let mut scratch = String::new();

                if has_delta {
                    let mut live_matches = Vec::new();
                    for (path, entry) in &delta.added {
                        let Some(slash_idx) = path.rfind('/') else {
                            continue;
                        };
                        let dir = &path[..slash_idx];
                        let name = &path[slash_idx + 1..];
                        if clean_terms.is_empty()
                            || entry_matches_path(dir, name, &clean_terms, &mut scratch)
                        {
                            live_matches.push((
                                entry.size,
                                entry.mtime as u64,
                                entry.is_dir,
                                dir.to_string(),
                                name.to_string(),
                            ));
                        }
                    }
                    live_matches.sort_unstable_by(|a, b| b.1.cmp(&a.1));
                    live_matches.truncate(max_export);
                    matches.extend(live_matches);
                }

                if matches.len() < max_export {
                    for e in index.entries.iter() {
                        let dir = index.get_dir(e);
                        let name = index.get_name(e);
                        if clean_terms.is_empty()
                            || entry_matches_path(dir, name, &clean_terms, &mut scratch)
                        {
                            if has_delta {
                                scratch.clear();
                                scratch.reserve(dir.len() + 1 + name.len());
                                scratch.push_str(dir);
                                scratch.push('/');
                                scratch.push_str(name);
                                if delta.is_shadowed_or_removed(&scratch) {
                                    continue;
                                }
                            }
                            matches.push((
                                e.size(),
                                e.mtime as u64,
                                e.is_dir(),
                                dir.to_string(),
                                name.to_string(),
                            ));
                            if matches.len() >= max_export {
                                break;
                            }
                        }
                    }
                }
            }

            let tmp_path = "/dev/shm/file_search_launch.tsv";
            if let Ok(f) = File::create(tmp_path) {
                let mut w = BufWriter::new(f);
                for (size, mtime, is_dir, dir, fname) in &matches {
                    let dt: DateTime<Local> =
                        DateTime::from(UNIX_EPOCH + Duration::from_secs(*mtime));
                    let date_str = dt.format("%Y-%m-%d %H:%M").to_string();

                    let size_color = if *size >= 1_073_741_824 {
                        "\x1b[1;38;2;243;139;168m"
                    } else if *size >= 10_485_760 {
                        "\x1b[38;2;250;179;135m"
                    } else if *size >= 1_048_576 {
                        "\x1b[38;2;249;226;175m"
                    } else {
                        "\x1b[38;2;166;227;161m"
                    };
                    let colored_size = format!("{}{:>7}\x1b[0m", size_color, format_size(*size));
                    let colored_date = format!("\x1b[38;2;137;180;250m{}\x1b[0m", date_str);

                    let ext = Path::new(fname.as_str())
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let name_color = if *is_dir {
                        "\x1b[1;38;2;137;220;235m"
                    } else {
                        match ext.as_str() {
                            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" => {
                                "\x1b[1;38;2;245;194;231m"
                            }
                            "mp4" | "mkv" | "webm" | "avi" | "mov" | "mp3" | "flac" | "wav" => {
                                "\x1b[1;38;2;203;166;247m"
                            }
                            "pdf" | "doc" | "docx" | "epub" => "\x1b[1;38;2;250;179;135m",
                            "zip" | "tar" | "gz" | "xz" | "zst" | "7z" => {
                                "\x1b[1;38;2;235;160;172m"
                            }
                            "rs" | "py" | "sh" | "c" | "cpp" | "js" | "ts" | "toml" | "json" => {
                                "\x1b[1;38;2;166;227;161m"
                            }
                            _ => "\x1b[1;38;2;205;214;244m",
                        }
                    };

                    let colored_path = format!(
                        "\x1b[38;2;108;112;134m{}/\x1b[0m{}{}\x1b[0m",
                        dir, name_color, fname
                    );

                    // TSV Columns:
                    // $1: raw_size | $2: raw_mtime | $3: raw_fname | $4: colored_size | $5: colored_date | $6: colored_path | $7: raw_path
                    let _ = writeln!(
                        w,
                        "{size}\t{mtime}\t{fname}\t{colored_size}\t{colored_date}\t{colored_path}\t{dir}/{fname}"
                    );
                }
                let _ = w.flush();
            }

            if let Some((term, term_args)) = find_terminal() {
                let mut cmd = Command::new(term);
                cmd.args(term_args);
                cmd.args(["fast-file-search-fzf", tmp_path]);
                let _ = cmd.spawn();
            }
        })
        .await;
    }
}

fn cache_file_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("fast-file-search/index.zst"));
        }
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".cache/fast-file-search/index.zst"))
}

fn save_index_cache(index: &FileIndex) -> std::io::Result<()> {
    let Some(path) = cache_file_path() else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension("zst.tmp");
    let file = File::create(&tmp_path)?;
    let mut enc = zstd::stream::Encoder::new(BufWriter::new(file), 3)?;

    enc.write_all(CACHE_MAGIC)?;
    enc.write_all(&(index.entries.len() as u64).to_le_bytes())?;
    enc.write_all(&(index.name_chunks.len() as u32).to_le_bytes())?;
    enc.write_all(&(index.dirs_buf.len() as u64).to_le_bytes())?;
    enc.write_all(&(index.dir_offsets.len() as u64).to_le_bytes())?;

    for e in &index.entries {
        enc.write_all(&e.size_packed.to_le_bytes())?;
        enc.write_all(&e.mtime.to_le_bytes())?;
        enc.write_all(&e.name_offset.to_le_bytes())?;
        enc.write_all(&e.meta_bits.to_le_bytes())?;
    }

    for chunk in &index.name_chunks {
        enc.write_all(&(chunk.len() as u32).to_le_bytes())?;
        enc.write_all(chunk.as_bytes())?;
    }

    enc.write_all(index.dirs_buf.as_bytes())?;
    for &off in &index.dir_offsets {
        enc.write_all(&off.to_le_bytes())?;
    }

    let writer = enc.finish()?;
    writer.into_inner()?.sync_all()?;
    std::fs::rename(tmp_path, path)?;
    Ok(())
}

fn read_u32_le<R: Read>(r: &mut R) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64_le<R: Read>(r: &mut R) -> std::io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn load_index_cache() -> Option<FileIndex> {
    let start = Instant::now();
    let path = cache_file_path()?;
    let file = File::open(&path).ok()?;
    let mut dec = zstd::stream::Decoder::new(BufReader::new(file)).ok()?;

    let mut magic = [0u8; 8];
    dec.read_exact(&mut magic).ok()?;
    if &magic != CACHE_MAGIC {
        return None;
    }

    let entries_len = read_u64_le(&mut dec).ok()? as usize;
    let chunks_len = read_u32_le(&mut dec).ok()? as usize;
    let dirs_buf_len = read_u64_le(&mut dec).ok()? as usize;
    let dir_offsets_len = read_u64_le(&mut dec).ok()? as usize;

    if entries_len > 50_000_000 || dirs_buf_len > 1_073_741_824 || dir_offsets_len == 0 {
        return None;
    }

    let mut entries = Vec::with_capacity(entries_len);
    for _ in 0..entries_len {
        entries.push(FileEntry {
            size_packed: read_u32_le(&mut dec).ok()?,
            mtime: read_u32_le(&mut dec).ok()?,
            name_offset: read_u32_le(&mut dec).ok()?,
            meta_bits: read_u32_le(&mut dec).ok()?,
        });
    }

    let mut name_chunks = Vec::with_capacity(chunks_len);
    for _ in 0..chunks_len {
        let len = read_u32_le(&mut dec).ok()? as usize;
        if len > NAME_CHUNK_SIZE {
            return None;
        }
        let mut buf = vec![0u8; len];
        dec.read_exact(&mut buf).ok()?;
        name_chunks.push(String::from_utf8(buf).ok()?);
    }

    let mut dirs_raw = vec![0u8; dirs_buf_len];
    dec.read_exact(&mut dirs_raw).ok()?;
    let dirs_buf = String::from_utf8(dirs_raw).ok()?;

    let mut dir_offsets = Vec::with_capacity(dir_offsets_len);
    let mut prev_off = 0u32;
    for _ in 0..dir_offsets_len {
        let off = read_u32_le(&mut dec).ok()?;
        if off < prev_off || off as usize > dirs_buf.len() {
            return None;
        }
        prev_off = off;
        dir_offsets.push(off);
    }

    let num_dirs = dir_offsets.len() - 1;
    for e in &entries {
        if e.dir_idx() >= num_dirs {
            return None;
        }
        let cidx = (e.name_offset >> NAME_CHUNK_BITS) as usize;
        let start_off = (e.name_offset & NAME_CHUNK_MASK) as usize;
        let end_off = start_off + e.name_len();
        if cidx >= name_chunks.len() || end_off > name_chunks[cidx].len() {
            return None;
        }
    }

    eprintln!(
        "Loaded {} cached entries from {:?} in {:?}",
        entries.len(),
        path,
        start.elapsed()
    );

    Some(FileIndex {
        entries,
        name_chunks,
        dirs_buf,
        dir_offsets,
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().any(|a| a == "--launch") {
        let conn = Connection::session().await?;
        let empty: Vec<String> = Vec::new();
        let _ = conn
            .call_method(
                Some("org.local.FileSearch"),
                "/org/local/FileSearch/SearchProvider",
                Some("org.gnome.Shell.SearchProvider2"),
                "LaunchSearch",
                &(empty, 0u32),
            )
            .await?;
        return Ok(());
    }

    let index = Arc::new(RwLock::new(FileIndex::default()));
    let delta = Arc::new(RwLock::new(LiveDelta::default()));
    let rt = tokio::runtime::Handle::current();

    let home = std::env::var("HOME").unwrap_or_default();
    let home_slash = if home.is_empty() {
        String::new()
    } else {
        format!("{}/", home.trim_end_matches('/'))
    };

    let conn = Connection::session().await?;
    match conn
        .request_name_with_flags("org.local.FileSearch", RequestNameFlags::empty())
        .await
    {
        Ok(RequestNameReply::PrimaryOwner) => {}
        Ok(_) | Err(zbus::Error::NameTaken) => {
            eprintln!("Another instance of file-search-provider is already running.");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    }

    let watch_mgr = start_watcher(Arc::clone(&delta));
    let obj_server = conn.object_server();
    obj_server
        .at(
            "/org/local/FileSearch/SearchProvider",
            FileSearchProvider {
                index: Arc::clone(&index),
                delta: Arc::clone(&delta),
                recent_meta: Mutex::new(HashMap::new()),
                home,
                home_slash,
                rt: rt.clone(),
            },
        )
        .await?;
    obj_server
        .at(
            "/org/local/FileSearch/SearchProvider",
            FileSearchManager {
                watch_mgr: Arc::clone(&watch_mgr),
                rt,
            },
        )
        .await?;

    let refresh_index = Arc::clone(&index);
    let refresh_delta = Arc::clone(&delta);
    tokio::spawn(async move {
        let loaded_from_disk =
            if let Ok(Some(cached)) = tokio::task::spawn_blocking(load_index_cache).await {
                {
                    let mut guard = refresh_index.write().unwrap();
                    *guard = cached;
                }
                unsafe {
                    malloc_trim(0);
                }
                true
            } else {
                false
            };

        if loaded_from_disk {
            tokio::time::sleep(Duration::from_secs(15)).await;
        }

        loop {
            let scan_start_seq = refresh_delta.read().unwrap().seq;

            if let Ok(new_data) = tokio::task::spawn_blocking(|| {
                let idx = build_index();
                if let Err(e) = save_index_cache(&idx) {
                    eprintln!("Failed to save index cache: {e}");
                }
                idx
            })
            .await
            {
                {
                    let mut guard = refresh_index.write().unwrap();
                    *guard = new_data;
                }
                {
                    let mut d_guard = refresh_delta.write().unwrap();
                    d_guard.prune_up_to(scan_start_seq);
                }
                unsafe {
                    malloc_trim(0);
                }
            }
            tokio::time::sleep(Duration::from_secs(7200)).await;
        }
    });

    std::future::pending::<()>().await;
    Ok(())
}
