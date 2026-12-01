use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::Notify;
use zbus::{interface, OwnedVariant, Variant};

use crate::config::{load_or_init_config, AppConfig};
use crate::format::{format_size, get_pretty_date, guess_gicon, trunc_middle};
use crate::index::{search_top_matches, FileIndex, SearchPool};
use crate::launcher::{drag_file, launch_search_blocking, open_terminal_in_dir};
use crate::watcher::{
    apply_watches_config, read_max_user_watches, LiveDelta, WatchManager, WatchStatus,
};

const NO_RESULTS_ID: &str = "__NO_RESULTS__";

#[derive(Clone, Copy)]
pub struct CachedMeta {
    pub mtime: u64,
    pub size: u64,
    pub is_dir: bool,
}

pub struct FileSearchProvider {
    pub index: Arc<RwLock<FileIndex>>,
    pub delta: Arc<RwLock<LiveDelta>>,
    pub cfg: Arc<RwLock<AppConfig>>,
    pub recent_meta: Mutex<HashMap<String, CachedMeta>>,
    pub search_pool: SearchPool,
    pub rt: tokio::runtime::Handle,
}

pub struct FileSearchManager {
    pub watch_mgr: Arc<Mutex<WatchManager>>,
    pub watch_status: Arc<WatchStatus>,
    pub index: Arc<RwLock<FileIndex>>,
    pub cfg: Arc<RwLock<AppConfig>>,
    pub indexing: Arc<AtomicBool>,
    pub rebuild_notify: Arc<Notify>,
    pub rt: tokio::runtime::Handle,
}

impl FileSearchManager {
    fn trigger_config_and_watch_reload(&self) -> bool {
        if self.watch_status.reloading.swap(true, Ordering::SeqCst) {
            return false;
        }

        let mgr = Arc::clone(&self.watch_mgr);
        let status = Arc::clone(&self.watch_status);
        let cfg_arc = Arc::clone(&self.cfg);
        let index_arc = Arc::clone(&self.index);
        self.rt.spawn_blocking(move || {
            let new_cfg = load_or_init_config();
            {
                let mut guard = cfg_arc.write().unwrap();
                *guard = new_cfg.clone();
            }
            {
                let mut idx_guard = index_arc.write().unwrap();
                idx_guard.rebuild_dir_meta(&new_cfg);
            }
            let count = apply_watches_config(&mgr, &new_cfg);
            status.reloading.store(false, Ordering::SeqCst);
            eprintln!(
                "Reloaded config & watches: {} directories across {} roots (max_depth={:?}, excludes={}, respect_gitignore={})",
                count,
                new_cfg.watchers.paths.len(),
                new_cfg.watchers.max_depth,
                new_cfg.watchers.excludes.len(),
                new_cfg.index.respect_gitignore
            );
        });
        true
    }
}

#[interface(name = "org.local.FileSearch.Manager")]
impl FileSearchManager {
    #[zbus(name = "ReloadConfig")]
    async fn reload_config(&self) -> bool {
        self.trigger_config_and_watch_reload()
    }

    #[zbus(name = "GetConfig")]
    async fn get_config(&self) -> String {
        let cfg = self.cfg.read().unwrap().clone();
        serde_json::to_string_pretty(&cfg).unwrap_or_else(|_| "{}".into())
    }

    #[zbus(name = "ReloadWatches")]
    async fn reload_watches(&self) -> bool {
        self.trigger_config_and_watch_reload()
    }

    #[zbus(name = "GetWatchStatus")]
    async fn get_watch_status(&self) -> (u32, u64, bool) {
        (
            self.watch_status.active_count.load(Ordering::Relaxed),
            read_max_user_watches(),
            self.watch_status.reloading.load(Ordering::Relaxed),
        )
    }

    #[zbus(name = "RebuildIndex")]
    async fn rebuild_index(&self) -> bool {
        if self.indexing.load(Ordering::Acquire) {
            return false;
        }
        let new_cfg = load_or_init_config();
        *self.cfg.write().unwrap() = new_cfg;
        self.rebuild_notify.notify_one();
        true
    }

    #[zbus(name = "GetIndexStats")]
    async fn get_index_stats(&self) -> (u64, u64, u64, u64, bool) {
        let index = self.index.read().unwrap();
        (
            index.entries.len() as u64,
            index.unique_dirs_count() as u64,
            index.last_indexed_ts,
            index.last_scan_ms,
            self.indexing.load(Ordering::Relaxed),
        )
    }

    #[zbus(name = "OpenTerminal")]
    async fn open_terminal(&self, path: String) -> (bool, String) {
        let term_cfg = self.cfg.read().unwrap().terminal.clone();
        match open_terminal_in_dir(&term_cfg, &path) {
            Ok(()) => (true, String::new()),
            Err(err) => (false, err),
        }
    }

    #[zbus(name = "DragFile")]
    async fn drag_file_dbus(&self, path: String) -> (bool, String) {
        let drag_cfg = self.cfg.read().unwrap().drag.clone();
        match drag_file(&drag_cfg, &path) {
            Ok(()) => (true, String::new()),
            Err(err) => (false, err),
        }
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

        let cfg_snapshot = self.cfg.read().unwrap().clone();
        let recent_meta_cap = cfg_snapshot.ui.recent_meta_cap;

        let hits = {
            let index = self.index.read().unwrap();
            let delta = self.delta.read().unwrap();
            search_top_matches(
                &index,
                &delta,
                &clean_terms,
                &cfg_snapshot,
                &self.search_pool,
            )
        };

        if hits.is_empty() {
            return vec![NO_RESULTS_ID.to_string()];
        }

        let mut cache = self.recent_meta.lock().unwrap();
        if cache.len() + hits.len() > recent_meta_cap {
            cache.clear();
        }
        let mut ids = Vec::with_capacity(hits.len());
        for hit in hits {
            cache.insert(
                hit.path.clone(),
                CachedMeta {
                    mtime: hit.mtime,
                    size: hit.size,
                    is_dir: hit.is_dir,
                },
            );
            ids.push(hit.path);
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
        let (dir_max, dir_fallback) = {
            let cfg = self.cfg.read().unwrap();
            (cfg.ui.desc_dir_max_chars, cfg.ui.desc_dir_fallback_chars)
        };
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
                            trunc_middle(dir, dir_max),
                            format_size(m.size),
                            get_pretty_date(m.mtime)
                        ),
                        m.is_dir,
                    )
                } else {
                    (trunc_middle(dir, dir_fallback), p.is_dir())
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
        let cfg_arc = Arc::clone(&self.cfg);

        let _ = self
            .rt
            .spawn_blocking(move || {
                launch_search_blocking(&index_arc, &delta_arc, &cfg_arc, &terms);
            })
            .await;
    }
}
