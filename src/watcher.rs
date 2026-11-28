use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::time::UNIX_EPOCH;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::WalkBuilder;
use notify::event::{AccessKind, AccessMode, ModifyKind, RenameMode};
use notify::{Config, ErrorKind, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchesConfig {
    pub paths: Vec<String>,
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

pub fn load_or_init_watches() -> Vec<PathBuf> {
    if let Some(cfg_path) = watches_config_path() {
        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            if let Ok(parsed) = serde_json::from_str::<WatchesConfig>(&raw) {
                return parsed.paths.into_iter().map(PathBuf::from).collect();
            }
        }

        // First-run defaults: existing user folders under $HOME
        let mut defaults = Vec::new();
        if let Ok(home) = std::env::var("HOME") {
            for sub in ["Desktop", "Documents", "Downloads", "Projects"] {
                let p = PathBuf::from(&home).join(sub);
                if p.is_dir() {
                    defaults.push(p.to_string_lossy().into_owned());
                }
            }
        }
        if let Some(parent) = cfg_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let cfg = WatchesConfig {
            paths: defaults.clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&cfg) {
            let _ = fs::write(&cfg_path, json);
        }
        return defaults.into_iter().map(PathBuf::from).collect();
    }
    Vec::new()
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
    pub removed_dirs: HashMap<String, u64>, // keys end with '/'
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

    pub fn record_remove(&mut self, path: String) {
        self.seq += 1;
        let seq = self.seq;
        let was_dir = self.added.get(&path).map(|e| e.is_dir).unwrap_or(false);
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

fn make_walk_builder(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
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
    builder.hidden(false).ignore(true).filter_entry(|entry| {
        if entry.file_name() == ".git" {
            return false;
        }

        if is_junk_dir_name(entry.file_name().to_str().unwrap_or("")) {
            return false;
        }

        !matches!(
            entry.path().to_str(),
            Some("/proc" | "/sys" | "/dev" | "/run" | "/tmp" | "/lost+found")
        )
    });
    builder
}

pub struct WatchManager {
    watcher: RecommendedWatcher,
    watched_dirs: HashSet<PathBuf>,
    gitignore: Gitignore,
}

impl WatchManager {
    fn new(watcher: RecommendedWatcher) -> Self {
        Self {
            watcher,
            watched_dirs: HashSet::new(),
            gitignore: build_user_gitignore(),
        }
    }

    pub fn active_count(&self) -> u32 {
        self.watched_dirs.len() as u32
    }

    pub fn apply_roots(&mut self, roots: &[PathBuf]) -> u32 {
        self.gitignore = build_user_gitignore();

        let mut desired_dirs = HashSet::new();
        for root in roots {
            if !root.is_dir() {
                continue;
            }
            for result in make_walk_builder(root).build() {
                if let Ok(entry) = result {
                    if entry.file_type().map_or(false, |ft| ft.is_dir()) {
                        desired_dirs.insert(entry.into_path());
                    }
                }
            }
        }

        let to_unwatch: Vec<PathBuf> = self
            .watched_dirs
            .difference(&desired_dirs)
            .cloned()
            .collect();
        for dir in to_unwatch {
            let _ = self.watcher.unwatch(&dir);
            self.watched_dirs.remove(&dir);
        }

        let to_watch: Vec<PathBuf> = desired_dirs
            .difference(&self.watched_dirs)
            .cloned()
            .collect();
        for dir in to_watch {
            match self.watcher.watch(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.watched_dirs.insert(dir);
                }
                Err(e) if matches!(e.kind, ErrorKind::MaxFilesWatch) => {
                    eprintln!(
                        "inotify watch limit reached at {} watches; skipping remaining dirs",
                        self.watched_dirs.len()
                    );
                    break;
                }
                Err(_) => {}
            }
        }

        self.watched_dirs.len() as u32
    }

    fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        if path
            .components()
            .any(|c| c.as_os_str().to_str().map_or(false, is_junk_dir_name))
        {
            return true;
        }
        self.gitignore
            .matched_path_or_any_parents(path, is_dir)
            .is_ignore()
    }

    fn watch_new_subtree(&mut self, dir: &Path) -> Vec<(String, u64, u32, bool)> {
        let mut discovered = Vec::new();
        for result in make_walk_builder(dir).build() {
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
                if self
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
    }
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
    {
        let mut mgr = watch_mgr.lock().unwrap();
        if mgr.watched_dirs.contains(path) {
            mgr.unwatch_prefix(path);
        }
    }
    let mut d = delta.write().unwrap();
    d.record_remove(path.to_string_lossy().into_owned());
}

pub fn start_watcher(delta: Arc<RwLock<LiveDelta>>) -> Arc<Mutex<WatchManager>> {
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let watcher = RecommendedWatcher::new(
        move |res| {
            let _ = tx.send(res);
        },
        Config::default(),
    )
    .expect("failed to initialize inotify watcher");

    let watch_mgr = Arc::new(Mutex::new(WatchManager::new(watcher)));
    let roots = load_or_init_watches();
    let count = watch_mgr.lock().unwrap().apply_roots(&roots);
    eprintln!(
        "Watching {} directories across {} configured roots",
        count,
        roots.len()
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

    watch_mgr
}
