use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::WalkBuilder;
use notify::event::{AccessKind, AccessMode, ModifyKind, RenameMode};
use notify::{Config, ErrorKind, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::config::{AppConfig, IndexConfig, WatchConfig};

pub fn read_max_user_watches() -> u64 {
    fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(65_536)
}

#[derive(Clone)]
pub struct LiveEntry {
    pub size: u64,
    pub mtime: u32,
    pub is_dir: bool,
    pub seq: u64,
}

#[derive(Default)]
pub struct LiveDelta {
    pub seq: u64,
    pub added: HashMap<String, LiveEntry>,
    pub removed: HashMap<String, u64>,
    pub removed_dirs: HashMap<String, u64>,
}

impl LiveDelta {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.removed_dirs.is_empty()
    }

    #[inline]
    pub fn is_shadowed_or_removed(&self, path: &str) -> bool {
        if self.added.contains_key(path) || self.removed.contains_key(path) {
            return true;
        }
        if !self.removed_dirs.is_empty() {
            for (idx, _) in path.match_indices('/') {
                if idx > 0 && self.removed_dirs.contains_key(&path[..idx]) {
                    return true;
                }
            }
        }
        false
    }

    fn adjust_ancestors(&mut self, path: &str, delta_bytes: i128) {
        if delta_bytes == 0 || self.added.is_empty() {
            return;
        }
        for (idx, _) in path.match_indices('/') {
            if idx == 0 {
                continue;
            }
            if let Some(entry) = self.added.get_mut(&path[..idx]) {
                if entry.is_dir {
                    if delta_bytes > 0 {
                        entry.size = entry.size.saturating_add(delta_bytes as u64);
                    } else {
                        entry.size = entry.size.saturating_sub((-delta_bytes) as u64);
                    }
                }
            }
        }
    }

    pub fn record_upsert_exact(&mut self, path: String, size: u64, mtime: u32, is_dir: bool) {
        self.seq += 1;
        let seq = self.seq;
        self.removed.remove(&path);
        self.added.insert(
            path,
            LiveEntry {
                size,
                mtime,
                is_dir,
                seq,
            },
        );
    }

    pub fn record_upsert(&mut self, path: String, size: u64, mtime: u32, is_dir: bool) {
        let delta_bytes = if !is_dir {
            let old_size = self
                .added
                .get(&path)
                .filter(|e| !e.is_dir)
                .map_or(0, |e| e.size);
            size as i128 - old_size as i128
        } else {
            0
        };

        self.record_upsert_exact(path.clone(), size, mtime, is_dir);
        if delta_bytes != 0 {
            self.adjust_ancestors(&path, delta_bytes);
        }
    }

    pub fn record_remove(&mut self, path: String, treat_as_dir: bool) {
        self.seq += 1;
        let seq = self.seq;
        let removed_entry = self.added.remove(&path);
        let was_in_added = removed_entry.is_some();
        let was_dir = treat_as_dir || removed_entry.as_ref().map_or(false, |e| e.is_dir);

        let mut removed_bytes: u64 = removed_entry.as_ref().map_or(0, |e| e.size);
        let mut has_children = false;

        if !self.added.is_empty() {
            let dir_prefix = format!("{path}/");
            let before = self.added.len();
            self.added.retain(|k, entry| {
                if k.starts_with(&dir_prefix) {
                    if !was_in_added && !entry.is_dir {
                        removed_bytes = removed_bytes.saturating_add(entry.size);
                    }
                    false
                } else {
                    true
                }
            });
            has_children = self.added.len() < before;
        }

        if removed_bytes > 0 {
            self.adjust_ancestors(&path, -(removed_bytes as i128));
        }
        if was_dir || has_children {
            self.removed_dirs.insert(path.clone(), seq);
        }
        self.removed.insert(path, seq);
    }

    pub fn prune_up_to(&mut self, cutoff_seq: u64) {
        self.added.retain(|_, e| e.seq > cutoff_seq);
        self.removed.retain(|_, s| *s > cutoff_seq);
        self.removed_dirs.retain(|_, s| *s > cutoff_seq);
    }
}

fn build_user_gitignore() -> Gitignore {
    let mut gb = GitignoreBuilder::new("/");
    if let Ok(home) = std::env::var("HOME") {
        let p1 = PathBuf::from(format!("{home}/.config/fast-file-search/ignore"));
        if p1.exists() {
            let _ = gb.add(p1);
        }
        let p2 = PathBuf::from(format!("{home}/.config/fd/ignore"));
        if p2.exists() {
            let _ = gb.add(p2);
        }
    }
    gb.build()
        .unwrap_or_else(|_| GitignoreBuilder::new("/").build().unwrap())
}

fn build_dir_gitignore(dir: &Path, respect_gitignore: bool) -> Option<Gitignore> {
    let gi = dir.join(".gitignore");
    let ig = dir.join(".ignore");
    let has_gi = respect_gitignore && gi.is_file();
    let has_ig = ig.is_file();
    if !has_gi && !has_ig {
        return None;
    }

    let mut gb = GitignoreBuilder::new(dir);
    // Add .gitignore before .ignore so .ignore rules override .gitignore
    if has_gi {
        let _ = gb.add(&gi);
    }
    if has_ig {
        let _ = gb.add(&ig);
    }
    gb.build().ok()
}

/// Longest matching prefix between `roots` and `excludes` wins.
fn is_excluded_by_config(path: &Path, roots: &[PathBuf], excludes: &[PathBuf]) -> bool {
    let best_root_len = roots
        .iter()
        .filter(|r| path.starts_with(r))
        .map(|r| r.as_os_str().len())
        .max()
        .unwrap_or(0);
    let best_excl_len = excludes
        .iter()
        .filter(|ex| path.starts_with(ex))
        .map(|ex| ex.as_os_str().len())
        .max()
        .unwrap_or(0);
    best_excl_len > best_root_len
}

fn best_enclosing_root<'a>(path: &Path, roots: &'a [PathBuf]) -> Option<&'a PathBuf> {
    roots
        .iter()
        .filter(|r| path.starts_with(r))
        .max_by_key(|r| r.as_os_str().len())
}

fn depth_from_roots(path: &Path, roots: &[PathBuf]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for root in roots {
        if let Ok(rel) = path.strip_prefix(root) {
            let d = rel.components().count();
            best = Some(best.map_or(d, |prev| prev.min(d)));
        }
    }
    best
}

fn make_walk_builder(
    root: &Path,
    roots: Vec<PathBuf>,
    excludes: Vec<PathBuf>,
    max_depth: Option<usize>,
    index_cfg: IndexConfig,
) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    if let Some(d) = max_depth {
        builder.max_depth(Some(d));
    }
    if let Ok(home) = std::env::var("HOME") {
        let p1 = PathBuf::from(format!("{home}/.config/fast-file-search/ignore"));
        if p1.exists() {
            builder.add_ignore(p1);
        }
        let p2 = PathBuf::from(format!("{home}/.config/fd/ignore"));
        if p2.exists() {
            builder.add_ignore(p2);
        }
    }
    builder
        .hidden(!index_cfg.include_hidden)
        .ignore(true)
        .git_ignore(index_cfg.respect_gitignore)
        .git_global(index_cfg.respect_gitignore)
        .git_exclude(index_cfg.respect_gitignore)
        .filter_entry(move |entry| {
            if entry.file_name() == ".git" {
                return false;
            }
            if let Some(name) = entry.file_name().to_str() {
                if index_cfg.is_junk_dir_name(name) {
                    return false;
                }
            }
            let p = entry.path();
            if index_cfg.is_skipped_path(p, &roots) {
                return false;
            }
            !is_excluded_by_config(p, &roots, &excludes)
        });
    builder
}

fn collect_desired_dirs(cfg: &WatchConfig, index_cfg: &IndexConfig) -> HashSet<PathBuf> {
    let roots: Vec<PathBuf> = cfg.paths.iter().map(PathBuf::from).collect();
    let excludes: Vec<PathBuf> = cfg.excludes.iter().map(PathBuf::from).collect();
    let mut desired_dirs = HashSet::new();

    for root in &roots {
        if !root.is_dir() {
            continue;
        }
        let wb = make_walk_builder(
            root,
            roots.clone(),
            excludes.clone(),
            cfg.max_depth,
            index_cfg.clone(),
        );
        for result in wb.build() {
            if let Ok(entry) = result {
                if entry.file_type().map_or(false, |ft| ft.is_dir()) {
                    desired_dirs.insert(entry.into_path());
                }
            }
        }
    }
    desired_dirs
}

#[derive(Default)]
pub struct WatchStatus {
    pub active_count: AtomicU32,
    pub reloading: AtomicBool,
}

pub struct WatchManager {
    watcher: RecommendedWatcher,
    watched_dirs: HashSet<PathBuf>,
    gitignore: Gitignore,
    local_ignores: HashMap<PathBuf, Option<Gitignore>>,
    roots: Vec<PathBuf>,
    excludes: Vec<PathBuf>,
    max_depth: Option<usize>,
    index_cfg: IndexConfig,
    status: Arc<WatchStatus>,
}

impl WatchManager {
    fn new_with_gitignore(
        watcher: RecommendedWatcher,
        status: Arc<WatchStatus>,
        index_cfg: IndexConfig,
        gitignore: Gitignore,
    ) -> Self {
        Self {
            watcher,
            watched_dirs: HashSet::new(),
            gitignore,
            local_ignores: HashMap::new(),
            roots: Vec::new(),
            excludes: Vec::new(),
            max_depth: Some(3),
            index_cfg,
            status,
        }
    }

    fn sync_active_count(&self) {
        self.status
            .active_count
            .store(self.watched_dirs.len() as u32, Ordering::Relaxed);
    }

    fn invalidate_ignore_for_path(&mut self, path: &Path) {
        if matches!(
            path.file_name().and_then(|n| n.to_str()),
            Some(".gitignore" | ".ignore")
        ) {
            if let Some(parent) = path.parent() {
                self.local_ignores.remove(parent);
            }
        }
    }

    fn is_ignored(&mut self, path: &Path, is_dir: bool) -> bool {
        if self.index_cfg.is_skipped_path(path, &self.roots) {
            return true;
        }

        if path.components().any(|c| {
            let s = c.as_os_str();
            s == ".git"
                || s.to_str()
                    .map_or(false, |n| self.index_cfg.is_junk_dir_name(n))
        }) {
            return true;
        }

        if !self.index_cfg.include_hidden {
            let check_path = best_enclosing_root(path, &self.roots)
                .and_then(|r| path.strip_prefix(r).ok())
                .unwrap_or(path);
            if check_path.components().any(|c| {
                c.as_os_str()
                    .to_str()
                    .map_or(false, |n| n.starts_with('.') && n != "." && n != "..")
            }) {
                return true;
            }
        }

        if is_excluded_by_config(path, &self.roots, &self.excludes) {
            return true;
        }

        if self
            .gitignore
            .matched_path_or_any_parents(path, is_dir)
            .is_ignore()
        {
            return true;
        }

        // Check local .gitignore / .ignore files bottom-up to the enclosing watch root
        let stop_root = best_enclosing_root(path, &self.roots).cloned();
        let respect_gi = self.index_cfg.respect_gitignore;
        let mut cursor = path.parent();

        while let Some(dir) = cursor {
            if !self.local_ignores.contains_key(dir) {
                let compiled = build_dir_gitignore(dir, respect_gi);
                self.local_ignores.insert(dir.to_path_buf(), compiled);
            }

            if let Some(Some(matcher)) = self.local_ignores.get(dir) {
                let m = matcher.matched_path_or_any_parents(path, is_dir);
                if m.is_ignore() {
                    return true;
                }
                if m.is_whitelist() {
                    return false;
                }
            }

            if stop_root.as_deref() == Some(dir) {
                break;
            }
            cursor = dir.parent();
        }

        false
    }

    fn collect_and_watch_recursive(
        &mut self,
        dir: &Path,
        cur_depth: usize,
        discovered: &mut Vec<(String, u64, u32, bool)>,
    ) {
        let within_watch_limit = self.max_depth.map_or(true, |md| cur_depth <= md);
        if within_watch_limit && !self.watched_dirs.contains(dir) {
            if self.watcher.watch(dir, RecursiveMode::NonRecursive).is_ok() {
                self.watched_dirs.insert(dir.to_path_buf());
            }
        }

        let Ok(meta) = fs::symlink_metadata(dir) else {
            return;
        };
        let mtime = meta
            .modified()
            .unwrap_or(UNIX_EPOCH)
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
            .unwrap_or(0);
        discovered.push((dir.to_string_lossy().into_owned(), 0, mtime, true));

        // Still inspect direct children of a max_depth directory, then stop descending
        if !within_watch_limit {
            return;
        }

        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(cmeta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let is_dir = cmeta.is_dir();
            if self.is_ignored(&path, is_dir) {
                continue;
            }
            if is_dir {
                let next_depth = depth_from_roots(&path, &self.roots).unwrap_or(cur_depth + 1);
                self.collect_and_watch_recursive(&path, next_depth, discovered);
            } else {
                let cmtime = cmeta
                    .modified()
                    .unwrap_or(UNIX_EPOCH)
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
                    .unwrap_or(0);
                discovered.push((
                    path.to_string_lossy().into_owned(),
                    cmeta.len(),
                    cmtime,
                    false,
                ));
            }
        }
    }

    fn watch_new_subtree(&mut self, dir: &Path) -> Vec<(String, u64, u32, bool)> {
        let cur_depth = depth_from_roots(dir, &self.roots).unwrap_or(0);
        let mut discovered = Vec::new();
        self.collect_and_watch_recursive(dir, cur_depth, &mut discovered);

        // Bottom-up sum of discovered files into discovered directories
        let mut dir_totals: HashMap<String, u64> = discovered
            .iter()
            .filter(|(_, _, _, is_dir)| *is_dir)
            .map(|(p, _, _, _)| (p.clone(), 0u64))
            .collect();

        if !dir_totals.is_empty() {
            for (p, sz, _, is_dir) in &discovered {
                if *is_dir {
                    continue;
                }
                let mut cur = p.as_str();
                while let Some(slash) = cur.rfind('/') {
                    if slash == 0 {
                        break;
                    }
                    let parent = &cur[..slash];
                    if let Some(total) = dir_totals.get_mut(parent) {
                        *total = total.saturating_add(*sz);
                        cur = parent;
                    } else {
                        break;
                    }
                }
            }

            for (p, sz, _, is_dir) in &mut discovered {
                if *is_dir {
                    if let Some(&total) = dir_totals.get(p) {
                        *sz = total;
                    }
                }
            }
        }

        self.sync_active_count();
        discovered
    }

    fn unwatch_prefix(&mut self, dir: &Path) {
        let gone: Vec<PathBuf> = self
            .watched_dirs
            .iter()
            .filter(|w| *w == dir || w.starts_with(dir))
            .cloned()
            .collect();
        for d in gone {
            let _ = self.watcher.unwatch(&d);
            self.watched_dirs.remove(&d);
            self.local_ignores.remove(&d);
        }
        self.sync_active_count();
    }
}

/// Applies `cfg` without blocking `GetWatchStatus` or starving the inotify thread.
pub fn apply_watches_config(mgr_arc: &Arc<Mutex<WatchManager>>, cfg: &AppConfig) -> u32 {
    apply_watches_config_inner(mgr_arc, cfg, true)
}

fn apply_watches_config_inner(
    mgr_arc: &Arc<Mutex<WatchManager>>,
    cfg: &AppConfig,
    load_user_ignore: bool,
) -> u32 {
    let desired_dirs = collect_desired_dirs(&cfg.watchers, &cfg.index);
    let new_gitignore = if load_user_ignore {
        build_user_gitignore()
    } else {
        Gitignore::empty()
    };

    let new_roots: Vec<PathBuf> = cfg.watchers.paths.iter().map(PathBuf::from).collect();
    let new_excludes: Vec<PathBuf> = cfg.watchers.excludes.iter().map(PathBuf::from).collect();
    let batch_size = cfg.watchers.apply_batch_size.max(1);

    let (to_unwatch, to_watch) = {
        let mut mgr = mgr_arc.lock().unwrap();
        mgr.gitignore = new_gitignore;
        mgr.local_ignores.clear();
        mgr.roots = new_roots;
        mgr.excludes = new_excludes;
        mgr.max_depth = cfg.watchers.max_depth;
        mgr.index_cfg = cfg.index.clone();

        let unwatch: Vec<PathBuf> = mgr
            .watched_dirs
            .difference(&desired_dirs)
            .cloned()
            .collect();
        let watch: Vec<PathBuf> = desired_dirs
            .difference(&mgr.watched_dirs)
            .cloned()
            .collect();
        (unwatch, watch)
    };

    for chunk in to_unwatch.chunks(batch_size) {
        let mut mgr = mgr_arc.lock().unwrap();
        for dir in chunk {
            let _ = mgr.watcher.unwatch(dir);
            mgr.watched_dirs.remove(dir);
        }
        mgr.sync_active_count();
    }

    let mut limit_hit = false;
    for chunk in to_watch.chunks(batch_size) {
        if limit_hit {
            break;
        }
        let mut mgr = mgr_arc.lock().unwrap();
        for dir in chunk {
            match mgr.watcher.watch(dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    mgr.watched_dirs.insert(dir.clone());
                }
                Err(e) if matches!(e.kind, ErrorKind::MaxFilesWatch) => {
                    eprintln!(
                        "inotify watch limit reached at {} watches; skipping remaining dirs",
                        mgr.watched_dirs.len()
                    );
                    limit_hit = true;
                    break;
                }
                Err(_) => {}
            }
        }
        mgr.sync_active_count();
    }

    mgr_arc.lock().unwrap().watched_dirs.len() as u32
}

fn handle_upsert(
    path: &Path,
    watch_mgr: &Arc<Mutex<WatchManager>>,
    delta: &Arc<RwLock<LiveDelta>>,
) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        handle_remove(path, watch_mgr, delta);
        return;
    };
    let is_dir = meta.is_dir();

    if is_dir {
        let entries = {
            let mut mgr = watch_mgr.lock().unwrap();
            if mgr.is_ignored(path, true) {
                return;
            }
            mgr.watch_new_subtree(path)
        };
        if entries.is_empty() {
            return;
        }
        let dir_key = path.to_string_lossy();
        let mut d = delta.write().unwrap();
        let prev_root_size = d.added.get(dir_key.as_ref()).map_or(0, |e| e.size);
        let new_root_size = entries
            .iter()
            .find(|(p, _, _, is_d)| *is_d && p == dir_key.as_ref())
            .map_or(0, |(_, sz, _, _)| *sz);

        for (p, size, mtime, entry_is_dir) in entries {
            d.record_upsert_exact(p, size, mtime, entry_is_dir);
        }
        let net_delta = new_root_size as i128 - prev_root_size as i128;
        if net_delta != 0 {
            d.adjust_ancestors(dir_key.as_ref(), net_delta);
        }
    } else {
        {
            let mut mgr = watch_mgr.lock().unwrap();
            mgr.invalidate_ignore_for_path(path);
            if mgr.is_ignored(path, false) {
                return;
            }
        }
        let mtime = meta
            .modified()
            .unwrap_or(UNIX_EPOCH)
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
            .unwrap_or(0);
        let mut d = delta.write().unwrap();
        d.record_upsert(
            path.to_string_lossy().into_owned(),
            meta.len(),
            mtime,
            false,
        );
    }
}

fn handle_remove(
    path: &Path,
    watch_mgr: &Arc<Mutex<WatchManager>>,
    delta: &Arc<RwLock<LiveDelta>>,
) {
    let was_watched_dir = {
        let mut mgr = watch_mgr.lock().unwrap();
        mgr.invalidate_ignore_for_path(path);
        if mgr.watched_dirs.contains(path) {
            mgr.unwatch_prefix(path);
            true
        } else {
            false
        }
    };
    let mut d = delta.write().unwrap();
    d.record_remove(path.to_string_lossy().into_owned(), was_watched_dir);
}

fn cancel_pending_prefix(pending: &mut HashMap<PathBuf, Instant>, path: &Path) {
    pending.retain(|k, _| k != path && !k.starts_with(path));
}

fn flush_expired_modifies(
    pending: &mut HashMap<PathBuf, Instant>,
    watch_mgr: &Arc<Mutex<WatchManager>>,
    delta: &Arc<RwLock<LiveDelta>>,
) {
    let now = Instant::now();
    let expired: Vec<PathBuf> = pending
        .iter()
        .filter(|&(_, &deadline)| deadline <= now)
        .map(|(p, _)| p.clone())
        .collect();
    for p in expired {
        pending.remove(&p);
        handle_upsert(&p, watch_mgr, delta);
    }
}

pub fn start_watcher(
    delta: Arc<RwLock<LiveDelta>>,
    cfg_arc: Arc<RwLock<AppConfig>>,
) -> (Arc<Mutex<WatchManager>>, Arc<WatchStatus>) {
    start_watcher_with_options(delta, cfg_arc, true)
}

fn start_watcher_with_options(
    delta: Arc<RwLock<LiveDelta>>,
    cfg_arc: Arc<RwLock<AppConfig>>,
    load_user_ignore: bool,
) -> (Arc<Mutex<WatchManager>>, Arc<WatchStatus>) {
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let watcher = RecommendedWatcher::new(
        move |res| {
            let _ = tx.send(res);
        },
        Config::default(),
    )
    .expect("failed to initialize inotify watcher");

    let cfg_snapshot = cfg_arc.read().unwrap().clone();
    let status = Arc::new(WatchStatus::default());
    let gi = if load_user_ignore {
        build_user_gitignore()
    } else {
        Gitignore::empty()
    };
    let watch_mgr = Arc::new(Mutex::new(WatchManager::new_with_gitignore(
        watcher,
        Arc::clone(&status),
        cfg_snapshot.index.clone(),
        gi,
    )));
    let count = apply_watches_config_inner(&watch_mgr, &cfg_snapshot, load_user_ignore);
    eprintln!(
        "Watching {} directories across {} roots (max_depth={:?}, excludes={})",
        count,
        cfg_snapshot.watchers.paths.len(),
        cfg_snapshot.watchers.max_depth,
        cfg_snapshot.watchers.excludes.len()
    );

    let mgr_bg = Arc::clone(&watch_mgr);
    std::thread::Builder::new()
        .name("fs-watcher".into())
        .spawn(move || {
            let mut pending_modifies: HashMap<PathBuf, Instant> = HashMap::new();

            loop {
                let res = if let Some(&earliest) = pending_modifies.values().min() {
                    let now = Instant::now();
                    if earliest <= now {
                        flush_expired_modifies(&mut pending_modifies, &mgr_bg, &delta);
                        continue;
                    }
                    match rx.recv_timeout(earliest - now) {
                        Ok(ev) => ev,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            flush_expired_modifies(&mut pending_modifies, &mgr_bg, &delta);
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match rx.recv() {
                        Ok(ev) => ev,
                        Err(_) => break,
                    }
                };

                if let Ok(event) = res {
                    match event.kind {
                        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                            if event.paths.len() >= 2 {
                                cancel_pending_prefix(&mut pending_modifies, &event.paths[0]);
                                pending_modifies.remove(&event.paths[1]);
                                handle_remove(&event.paths[0], &mgr_bg, &delta);
                                handle_upsert(&event.paths[1], &mgr_bg, &delta);
                            }
                        }
                        EventKind::Modify(ModifyKind::Name(RenameMode::From))
                        | EventKind::Remove(_) => {
                            for p in &event.paths {
                                cancel_pending_prefix(&mut pending_modifies, p);
                                handle_remove(p, &mgr_bg, &delta);
                            }
                        }
                        EventKind::Create(_)
                        | EventKind::Access(AccessKind::Close(AccessMode::Write))
                        | EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Any)) => {
                            for p in &event.paths {
                                pending_modifies.remove(p);
                                handle_upsert(p, &mgr_bg, &delta);
                            }
                        }
                        EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_)) => {
                            let debounce_ms = cfg_arc.read().unwrap().watchers.debounce_ms;
                            if debounce_ms == 0 {
                                for p in &event.paths {
                                    handle_upsert(p, &mgr_bg, &delta);
                                }
                            } else {
                                let deadline = Instant::now() + Duration::from_millis(debounce_ms);
                                for p in &event.paths {
                                    pending_modifies.entry(p.clone()).or_insert(deadline);
                                }
                            }
                        }
                        _ => {}
                    }
                }

                if !pending_modifies.is_empty() {
                    flush_expired_modifies(&mut pending_modifies, &mgr_bg, &delta);
                }
            }
        })
        .expect("failed to spawn fs-watcher thread");

    (watch_mgr, status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn removing_watched_dir_not_in_delta_shadows_descendants_without_sibling_collision() {
        let mut delta = LiveDelta::default();
        delta.record_remove("/home/u/project".into(), true);

        assert!(delta.is_shadowed_or_removed("/home/u/project"));
        assert!(delta.is_shadowed_or_removed("/home/u/project/src/main.rs"));
        assert!(delta.is_shadowed_or_removed("/home/u/project/a/b/c/d.txt"));
        assert!(!delta.is_shadowed_or_removed("/home/u/project_other/main.rs"));
    }

    #[test]
    fn removing_regular_file_does_not_add_removed_dir_prefix() {
        let mut delta = LiveDelta::default();
        delta.record_remove("/home/u/notes.txt".into(), false);

        assert!(delta.is_shadowed_or_removed("/home/u/notes.txt"));
        assert!(delta.removed_dirs.is_empty());
    }

    #[test]
    fn prune_up_to_keeps_newer_events() {
        let mut delta = LiveDelta::default();
        delta.record_upsert("/a".into(), 1, 10, false); // seq 1
        delta.record_remove("/b".into(), true); // seq 2
        let cutoff = delta.seq;
        delta.record_upsert("/c".into(), 2, 20, false); // seq 3

        delta.prune_up_to(cutoff);
        assert!(!delta.added.contains_key("/a"));
        assert!(!delta.removed.contains_key("/b"));
        assert!(!delta.removed_dirs.contains_key("/b"));
        assert!(delta.added.contains_key("/c"));
    }

    #[test]
    fn exclude_longest_prefix_wins() {
        let roots = vec![
            PathBuf::from("/home/u"),
            PathBuf::from("/home/u/cache/keep"),
        ];
        let excludes = vec![PathBuf::from("/home/u/cache")];

        assert!(!is_excluded_by_config(
            Path::new("/home/u/docs"),
            &roots,
            &excludes
        ));
        assert!(is_excluded_by_config(
            Path::new("/home/u/cache/tmp"),
            &roots,
            &excludes
        ));
        assert!(!is_excluded_by_config(
            Path::new("/home/u/cache/keep/file"),
            &roots,
            &excludes
        ));
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("ffs_test_{label}_{}_{}", std::process::id(), nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("condition not met within 3s");
    }

    #[test]
    fn delete_recreate_dir_keeps_stale_children_shadowed() {
        let mut delta = LiveDelta::default();
        delta.record_remove("/home/u/proj".into(), true);
        delta.record_upsert("/home/u/proj".into(), 0, 200, true);
        delta.record_upsert("/home/u/proj/new.rs".into(), 10, 201, false);

        assert!(delta.added.contains_key("/home/u/proj"));
        assert!(!delta.removed.contains_key("/home/u/proj"));
        assert!(delta.added.contains_key("/home/u/proj/new.rs"));
    }

    #[test]
    fn is_ignored_checks_git_junk_system_and_local_gitignore() {
        let root = unique_temp_dir("gitignore");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join(".gitignore"), "*.log\nignored_dir/\n").unwrap();
        fs::write(sub.join(".gitignore"), "!keep.log\n").unwrap();

        let watcher = RecommendedWatcher::new(|_| {}, Config::default()).unwrap();
        let mut mgr = WatchManager::new_with_gitignore(
            watcher,
            Arc::new(WatchStatus::default()),
            IndexConfig::default(),
            Gitignore::empty(),
        );
        mgr.roots = vec![root.clone()];

        assert!(mgr.is_ignored(Path::new("/home/u/repo/.git/config"), false));
        assert!(!mgr.is_ignored(&root.join(".gitignore"), false));
        assert!(mgr.is_ignored(&root.join("app.log"), false));
        assert!(mgr.is_ignored(&root.join("ignored_dir"), true));
        // Inner whitelist overrides outer *.log
        assert!(!mgr.is_ignored(&sub.join("keep.log"), false));

        // Invalidating .gitignore picks up edits
        fs::write(root.join(".gitignore"), "").unwrap();
        mgr.invalidate_ignore_for_path(&root.join(".gitignore"));
        assert!(!mgr.is_ignored(&root.join("app.log"), false));

        // Disabling respect_gitignore exposes *.log while keeping .git/junk hidden
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        mgr.local_ignores.clear();
        mgr.index_cfg.respect_gitignore = false;
        assert!(!mgr.is_ignored(&root.join("app.log"), false));
        assert!(mgr.is_ignored(Path::new("/home/u/.Trash-1000/old.txt"), false));
        assert!(mgr.is_ignored(Path::new("/proc/1/status"), false));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collect_desired_dirs_respects_max_depth_and_excludes() {
        let root = unique_temp_dir("depth");
        let d1 = root.join("d1");
        let d2 = d1.join("d2");
        let d3 = d2.join("d3");
        let git = root.join(".git/objects");
        let skip = root.join("skip/sub");
        for p in [&d3, &git, &skip] {
            fs::create_dir_all(p).unwrap();
        }

        let watch_cfg = WatchConfig {
            paths: vec![root.to_string_lossy().into_owned()],
            excludes: vec![root.join("skip").to_string_lossy().into_owned()],
            max_depth: Some(2),
            ..WatchConfig::default()
        };
        let dirs = collect_desired_dirs(&watch_cfg, &IndexConfig::default());

        assert!(dirs.contains(&root));
        assert!(dirs.contains(&d1));
        assert!(dirs.contains(&d2));
        assert!(!dirs.contains(&d3));
        assert!(!dirs
            .iter()
            .any(|p| p.ends_with(".git") || p.ends_with("objects")));
        assert!(!dirs
            .iter()
            .any(|p| p.ends_with("skip") || p.ends_with("sub")));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn inotify_tracks_create_burst_modify_rename_and_dir_delete() {
        let root = unique_temp_dir("inotify");
        let delta = Arc::new(RwLock::new(LiveDelta::default()));
        let mut app_cfg = AppConfig::default();
        app_cfg.watchers = WatchConfig {
            paths: vec![root.to_string_lossy().into_owned()],
            excludes: Vec::new(),
            max_depth: Some(2),
            apply_batch_size: 256,
            debounce_ms: 80,
        };
        let cfg_arc = Arc::new(RwLock::new(app_cfg));
        let (mgr, _status) = start_watcher_with_options(Arc::clone(&delta), cfg_arc, false);

        let a = root.join("a.txt");
        let b = root.join("b.txt");
        {
            let mut f = fs::File::create(&a).unwrap();
            for _ in 0..20 {
                f.write_all(b"chunk").unwrap();
                f.flush().unwrap();
            }
        }
        wait_until(|| {
            delta
                .read()
                .unwrap()
                .added
                .get(a.to_str().unwrap())
                .map_or(false, |e| e.size == 100)
        });

        fs::rename(&a, &b).unwrap();
        wait_until(|| {
            let d = delta.read().unwrap();
            d.added.contains_key(b.to_str().unwrap())
                && d.is_shadowed_or_removed(a.to_str().unwrap())
        });

        let sub = root.join("sub");
        let inner = sub.join("inner.txt");
        fs::create_dir(&sub).unwrap();
        fs::write(&inner, b"123").unwrap();
        wait_until(|| {
            delta
                .read()
                .unwrap()
                .added
                .contains_key(inner.to_str().unwrap())
        });

        fs::remove_dir_all(&sub).unwrap();
        wait_until(|| {
            let d = delta.read().unwrap();
            !d.added.contains_key(inner.to_str().unwrap())
                && d.is_shadowed_or_removed(inner.to_str().unwrap())
        });

        drop(mgr);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn live_delta_tracks_directory_content_sizes_across_writes_and_deletes() {
        let mut delta = LiveDelta::default();
        delta.record_upsert("/home/u/dl/bundle".into(), 0, 100, true);
        delta.record_upsert("/home/u/dl/bundle/part1.bin".into(), 400, 101, false);
        delta.record_upsert("/home/u/dl/bundle/part1.bin".into(), 900, 102, false);
        delta.record_upsert("/home/u/dl/bundle/part2.bin".into(), 100, 103, false);

        assert_eq!(delta.added["/home/u/dl/bundle"].size, 1000);

        delta.record_remove("/home/u/dl/bundle/part2.bin".into(), false);
        assert_eq!(delta.added["/home/u/dl/bundle"].size, 900);
    }

    #[test]
    fn inotify_updates_new_directory_size_after_writing_child_files() {
        let root = unique_temp_dir("dirsize_inotify");
        let delta = Arc::new(RwLock::new(LiveDelta::default()));
        let mut app_cfg = AppConfig::default();
        app_cfg.watchers = WatchConfig {
            paths: vec![root.to_string_lossy().into_owned()],
            excludes: Vec::new(),
            max_depth: Some(3),
            apply_batch_size: 256,
            debounce_ms: 50,
        };
        let (mgr, _status) =
            start_watcher_with_options(Arc::clone(&delta), Arc::new(RwLock::new(app_cfg)), false);

        let bundle = root.join("bundle");
        let inner_dir = bundle.join("inner");
        fs::create_dir_all(&inner_dir).unwrap();
        fs::write(inner_dir.join("payload.bin"), vec![0u8; 2048]).unwrap();

        wait_until(|| {
            let d = delta.read().unwrap();
            d.added
                .get(bundle.to_str().unwrap())
                .map_or(false, |e| e.is_dir && e.size == 2048)
                && d.added
                    .get(inner_dir.to_str().unwrap())
                    .map_or(false, |e| e.is_dir && e.size == 2048)
        });

        drop(mgr);
        let _ = fs::remove_dir_all(&root);
    }
}
