use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use tokio::sync::Notify;
use zbus::{interface, OwnedVariant, Variant};

use crate::format::{format_size, get_pretty_date, guess_gicon, trunc_middle};
use crate::index::{search_top_matches, FileIndex, MAX_RESULTS};
use crate::launcher::launch_search_blocking;
use crate::watcher::{
    apply_watches_config, load_or_init_watches, read_max_user_watches, LiveDelta, WatchManager,
    WatchStatus,
};

const NO_RESULTS_ID: &str = "__NO_RESULTS__";
const RECENT_META_CAP: usize = 2_000;

#[derive(Clone, Copy)]
pub struct CachedMeta {
    pub mtime: u64,
    pub size: u64,
    pub is_dir: bool,
}

pub struct FileSearchProvider {
    pub index: Arc<RwLock<FileIndex>>,
    pub delta: Arc<RwLock<LiveDelta>>,
    pub recent_meta: Mutex<HashMap<String, CachedMeta>>,
    pub home: String,
    pub home_slash: String,
    pub rt: tokio::runtime::Handle,
}

pub struct FileSearchManager {
    pub watch_mgr: Arc<Mutex<WatchManager>>,
    pub watch_status: Arc<WatchStatus>,
    pub index: Arc<RwLock<FileIndex>>,
    pub indexing: Arc<AtomicBool>,
    pub rebuild_notify: Arc<Notify>,
    pub rt: tokio::runtime::Handle,
}

#[interface(name = "org.local.FileSearch.Manager")]
impl FileSearchManager {
    #[zbus(name = "ReloadWatches")]
    async fn reload_watches(&self) -> bool {
        if self.watch_status.reloading.swap(true, Ordering::SeqCst) {
            return false;
        }

        let mgr = Arc::clone(&self.watch_mgr);
        let status = Arc::clone(&self.watch_status);
        self.rt.spawn_blocking(move || {
            let cfg = load_or_init_watches();
            let count = apply_watches_config(&mgr, &cfg);
            status.reloading.store(false, Ordering::SeqCst);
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

        let hits = {
            let index = self.index.read().unwrap();
            let delta = self.delta.read().unwrap();
            search_top_matches(
                &index,
                &delta,
                &clean_terms,
                &self.home,
                &self.home_slash,
                MAX_RESULTS,
            )
        };

        if hits.is_empty() {
            return vec![NO_RESULTS_ID.to_string()];
        }

        let mut cache = self.recent_meta.lock().unwrap();
        if cache.len() > RECENT_META_CAP {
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

        let _ = self
            .rt
            .spawn_blocking(move || {
                launch_search_blocking(&index_arc, &delta_arc, &terms);
            })
            .await;
    }
}
