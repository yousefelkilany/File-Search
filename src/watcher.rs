use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::UNIX_EPOCH;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::WalkBuilder;
use notify::event::{AccessKind, AccessMode, ModifyKind, RenameMode};
use notify::{Config, ErrorKind, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

const WATCH_APPLY_BATCH_SIZE: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchesConfig {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub excludes: Vec<String>,
    #[serde(default = "default_max_depth")]
    pub max_depth: Option<usize>,
}

fn default_max_depth() -> Option<usize> {
    Some(3)
}

#[inline]
pub fn is_junk_dir_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("$RECYCLE.BIN")
        || name.eq_ignore_ascii_case("System Volume Information")
        || name.eq_ignore_ascii_case("$WinREAgent")
        || name.eq_ignore_ascii_case("Config.Msi")
        || name == "lost+found"
        || name == ".Spotlight-V100"
        || name == ".fseventsd"
        || name == ".Trashes"
        || name.starts_with(".Trash-")
}

pub fn watches_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("fast-file-search/watches.json"));
        }
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".config/fast-file-search/watches.json"))
}

pub fn load_or_init_watches() -> WatchesConfig {
    if let Some(cfg_path) = watches_config_path() {
        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            if let Ok(parsed) = serde_json::from_str::<WatchesConfig>(&raw) {
                return parsed;
            }
        }

        let mut defaults = Vec::new();
        if let Ok(home) = std::env::var("HOME") {
            for sub in ["Desktop", "Documents", "Downloads", "Projects"] {
                let p = PathBuf::from(&home).join(sub);
                if p.is_dir() {
                    defaults.push(p.to_string_lossy().into_owned());
                }
            }
        }
        let cfg = WatchesConfig {
            paths: defaults,
            excludes: Vec::new(),
            max_depth: default_max_depth(),
        };
        if let Some(parent) = cfg_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&cfg) {
            let _ = fs::write(&cfg_path, json);
        }
        return cfg;
    }
    WatchesConfig {
        paths: Vec::new(),
        excludes: Vec::new(),
        max_depth: default_max_depth(),
    }
}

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
            return self
                .removed_dirs
                .keys()
                .any(|prefix| path.starts_with(prefix));
        }
        false
    }

    pub fn record_upsert(&mut self, path: String, size: u64, mtime: u32, is_dir: bool) {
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

    pub fn record_remove(&mut self, path: String, treat_as_dir: bool) {
        self.seq += 1;
        let seq = self.seq;
        let was_dir = treat_as_dir || self.added.get(&path).map(|e| e.is_dir).unwrap_or(false);
        self.added.remove(&path);

        let dir_prefix = format!("{path}/");
        let had_children = self.added.keys().any(|k| k.starts_with(&dir_prefix));
        if was_dir || had_children {
            self.added.retain(|k, _| !k.starts_with(&dir_prefix));
            self.removed_dirs.insert(dir_prefix, seq);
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
        .hidden(false)
        .ignore(true)
        .filter_entry(move |entry| {
            if entry.file_name() == ".git" {
                return false;
            }
            if let Some(name) = entry.file_name().to_str() {
                if is_junk_dir_name(name) {
                    return false;
                }
            }
            let p = entry.path();
            if matches!(
                p.to_str(),
                Some("/proc" | "/sys" | "/dev" | "/run" | "/tmp")
            ) {
                return false;
            }
            !is_excluded_by_config(p, &roots, &excludes)
        });
    builder
}

fn collect_desired_dirs(cfg: &WatchesConfig) -> HashSet<PathBuf> {
    let roots: Vec<PathBuf> = cfg.paths.iter().map(PathBuf::from).collect();
    let excludes: Vec<PathBuf> = cfg.excludes.iter().map(PathBuf::from).collect();
    let mut desired_dirs = HashSet::new();

    for root in &roots {
        if !root.is_dir() {
            continue;
        }
        let wb = make_walk_builder(root, roots.clone(), excludes.clone(), cfg.max_depth);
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
    roots: Vec<PathBuf>,
    excludes: Vec<PathBuf>,
    max_depth: Option<usize>,
    status: Arc<WatchStatus>,
}

impl WatchManager {
    fn new(watcher: RecommendedWatcher, status: Arc<WatchStatus>) -> Self {
        Self {
            watcher,
            watched_dirs: HashSet::new(),
            gitignore: build_user_gitignore(),
            roots: Vec::new(),
            excludes: Vec::new(),
            max_depth: default_max_depth(),
            status,
        }
    }

    fn sync_active_count(&self) {
        self.status
            .active_count
            .store(self.watched_dirs.len() as u32, Ordering::Relaxed);
    }

    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        if ["/proc", "/sys", "/dev", "/run"]
            .iter()
            .any(|p| path.starts_with(p))
            || (path.starts_with("/tmp") && !self.roots.iter().any(|r| r.starts_with("/tmp")))
        {
            return true;
        }

        if path.components().any(|c| {
            let s = c.as_os_str();
            s == ".git" || s.to_str().map_or(false, is_junk_dir_name)
        }) {
            return true;
        }
        if is_excluded_by_config(path, &self.roots, &self.excludes) {
            return true;
        }
        self.gitignore
            .matched_path_or_any_parents(path, is_dir)
            .is_ignore()
    }

    fn watch_new_subtree(&mut self, dir: &Path) -> Vec<(String, u64, u32, bool)> {
        let cur_depth = depth_from_roots(dir, &self.roots).unwrap_or(0);
        let within_limit = self.max_depth.map_or(true, |md| cur_depth <= md);
        if !within_limit {
            if let Ok(meta) = fs::symlink_metadata(dir) {
                let mtime = meta
                    .modified()
                    .unwrap_or(UNIX_EPOCH)
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
                    .unwrap_or(0);
                return vec![(dir.to_string_lossy().into_owned(), meta.len(), mtime, true)];
            }
            return Vec::new();
        }

        // Walk 1 level deeper than remaining watch depth so direct children of a
        // newly moved/created `max_depth` folder are still recorded in LiveDelta.
        let walk_depth = self
            .max_depth
            .map(|md| md.saturating_sub(cur_depth).saturating_add(1));
        let mut discovered = Vec::new();
        let wb = make_walk_builder(dir, self.roots.clone(), self.excludes.clone(), walk_depth);

        for result in wb.build() {
            let Ok(entry) = result else { continue };
            let Ok(meta) = entry.metadata() else { continue };
            let is_dir = meta.is_dir();
            let path = entry.path().to_path_buf();
            let mtime = meta
                .modified()
                .unwrap_or(UNIX_EPOCH)
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
                .unwrap_or(0);

            if is_dir && !self.watched_dirs.contains(&path) {
                let entry_depth = depth_from_roots(&path, &self.roots).unwrap_or(cur_depth);
                if self.max_depth.map_or(true, |md| entry_depth <= md)
                    && self
                        .watcher
                        .watch(&path, RecursiveMode::NonRecursive)
                        .is_ok()
                {
                    self.watched_dirs.insert(path.clone());
                }
            }
            discovered.push((
                path.to_string_lossy().into_owned(),
                meta.len(),
                mtime,
                is_dir,
            ));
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
        }
        self.sync_active_count();
    }
}

/// Applies `cfg` without blocking `GetWatchStatus` or starving the inotify thread.
pub fn apply_watches_config(mgr_arc: &Arc<Mutex<WatchManager>>, cfg: &WatchesConfig) -> u32 {
    let desired_dirs = collect_desired_dirs(cfg);
    let new_gitignore = build_user_gitignore();
    let new_roots: Vec<PathBuf> = cfg.paths.iter().map(PathBuf::from).collect();
    let new_excludes: Vec<PathBuf> = cfg.excludes.iter().map(PathBuf::from).collect();

    let (to_unwatch, to_watch) = {
        let mut mgr = mgr_arc.lock().unwrap();
        mgr.gitignore = new_gitignore;
        mgr.roots = new_roots;
        mgr.excludes = new_excludes;
        mgr.max_depth = cfg.max_depth;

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

    for chunk in to_unwatch.chunks(WATCH_APPLY_BATCH_SIZE) {
        let mut mgr = mgr_arc.lock().unwrap();
        for dir in chunk {
            let _ = mgr.watcher.unwatch(dir);
            mgr.watched_dirs.remove(dir);
        }
        mgr.sync_active_count();
    }

    let mut limit_hit = false;
    for chunk in to_watch.chunks(WATCH_APPLY_BATCH_SIZE) {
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
        let mut d = delta.write().unwrap();
        for (p, size, mtime, entry_is_dir) in entries {
            d.record_upsert(p, size, mtime, entry_is_dir);
        }
    } else {
        {
            let mgr = watch_mgr.lock().unwrap();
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

pub fn start_watcher(
    delta: Arc<RwLock<LiveDelta>>,
) -> (Arc<Mutex<WatchManager>>, Arc<WatchStatus>) {
    start_watcher_with_config(delta, load_or_init_watches())
}

pub fn start_watcher_with_config(
    delta: Arc<RwLock<LiveDelta>>,
    cfg: WatchesConfig,
) -> (Arc<Mutex<WatchManager>>, Arc<WatchStatus>) {
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let watcher = RecommendedWatcher::new(
        move |res| {
            let _ = tx.send(res);
        },
        Config::default(),
    )
    .expect("failed to initialize inotify watcher");

    let status = Arc::new(WatchStatus::default());
    let watch_mgr = Arc::new(Mutex::new(WatchManager::new(watcher, Arc::clone(&status))));
    let count = apply_watches_config(&watch_mgr, &cfg);
    eprintln!(
        "Watching {} directories across {} roots (max_depth={:?}, excludes={})",
        count,
        cfg.paths.len(),
        cfg.max_depth,
        cfg.excludes.len()
    );

    let mgr_bg = Arc::clone(&watch_mgr);
    std::thread::Builder::new()
        .name("fs-watcher".into())
        .spawn(move || {
            while let Ok(res) = rx.recv() {
                let Ok(event) = res else { continue };
                match event.kind {
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                        if event.paths.len() >= 2 {
                            handle_remove(&event.paths[0], &mgr_bg, &delta);
                            handle_upsert(&event.paths[1], &mgr_bg, &delta);
                        }
                    }
                    EventKind::Modify(ModifyKind::Name(RenameMode::From))
                    | EventKind::Remove(_) => {
                        for p in &event.paths {
                            handle_remove(p, &mgr_bg, &delta);
                        }
                    }
                    EventKind::Create(_)
                    | EventKind::Access(AccessKind::Close(AccessMode::Write))
                    | EventKind::Modify(
                        ModifyKind::Data(_)
                        | ModifyKind::Metadata(_)
                        | ModifyKind::Name(RenameMode::To | RenameMode::Any),
                    ) => {
                        for p in &event.paths {
                            handle_upsert(p, &mgr_bg, &delta);
                        }
                    }
                    _ => {}
                }
            }
        })
        .expect("failed to spawn fs-watcher thread");

    (watch_mgr, status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_watched_dir_not_in_delta_shadows_descendants() {
        let mut delta = LiveDelta::default();
        delta.record_remove("/home/u/project".into(), true);

        assert!(delta.is_shadowed_or_removed("/home/u/project"));
        assert!(delta.is_shadowed_or_removed("/home/u/project/src/main.rs"));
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
        assert!(!delta.removed_dirs.contains_key("/b/"));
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
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("condition not met within 2s");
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
    fn is_ignored_checks_git_junk_and_system_paths() {
        let watcher = RecommendedWatcher::new(|_| {}, Config::default()).unwrap();
        let mgr = WatchManager::new(watcher, Arc::new(WatchStatus::default()));

        assert!(mgr.is_ignored(Path::new("/home/u/repo/.git/config"), false));
        assert!(!mgr.is_ignored(Path::new("/home/u/repo/.gitignore"), false));
        assert!(mgr.is_ignored(Path::new("/home/u/.Trash-1000/old.txt"), false));
        assert!(mgr.is_ignored(Path::new("/mnt/$RECYCLE.BIN/x"), true));
        assert!(mgr.is_ignored(Path::new("/proc/1/status"), false));
    }

    #[test]
    fn collect_desired_dirs_respects_max_depth_and_excludes() {
        let root = unique_temp_dir("depth");
        let d1 = root.join("d1");
        let d2 = d1.join("d2");
        let d3 = d2.join("d3"); // beyond max_depth = 2
        let git = root.join(".git/objects");
        let skip = root.join("skip/sub");
        for p in [&d3, &git, &skip] {
            fs::create_dir_all(p).unwrap();
        }

        let cfg = WatchesConfig {
            paths: vec![root.to_string_lossy().into_owned()],
            excludes: vec![root.join("skip").to_string_lossy().into_owned()],
            max_depth: Some(2),
        };
        let dirs = collect_desired_dirs(&cfg);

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
    fn inotify_tracks_create_rename_and_dir_delete() {
        let root = unique_temp_dir("inotify");
        let delta = Arc::new(RwLock::new(LiveDelta::default()));
        let cfg = WatchesConfig {
            paths: vec![root.to_string_lossy().into_owned()],
            excludes: Vec::new(),
            max_depth: Some(2),
        };
        let (mgr, _status) = start_watcher_with_config(Arc::clone(&delta), cfg);

        let a = root.join("a.txt");
        let b = root.join("b.txt");
        fs::write(&a, b"hello").unwrap();
        wait_until(|| {
            delta
                .read()
                .unwrap()
                .added
                .contains_key(a.to_str().unwrap())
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
}
