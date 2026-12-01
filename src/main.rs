mod cache;
mod config;
mod dbus;
mod format;
mod index;
mod launcher;
mod query;
mod watcher;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::sync::Notify;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::Connection;

use cache::{load_index_cache, save_index_cache};
use config::load_or_init_config;
use dbus::{FileSearchManager, FileSearchProvider};
use index::{build_index, FileIndex, SearchPool};
use launcher::{drag_file, open_terminal_in_dir};
use watcher::{start_watcher, LiveDelta};

extern "C" {
    fn malloc_trim(pad: usize) -> i32;
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    if let Some(flag) = args.next() {
        match flag.as_str() {
            "--launch" => {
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
            "--open-terminal" => {
                let target = args
                    .next()
                    .unwrap_or_else(|| std::env::var("HOME").unwrap_or_else(|_| "/".into()));
                let cfg = load_or_init_config();
                if let Err(err) = open_terminal_in_dir(&cfg.terminal, &target) {
                    eprintln!("{err}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            "--drag" => {
                let Some(target) = args.next() else {
                    eprintln!("Usage: file-search-provider --drag <path>");
                    std::process::exit(2);
                };
                let cfg = load_or_init_config();
                if let Err(err) = drag_file(&cfg.drag, &target) {
                    eprintln!("{err}");
                    std::process::exit(1);
                }
                return Ok(());
            }
            _ => {}
        }
    }

    let cfg = Arc::new(RwLock::new(load_or_init_config()));
    let index = Arc::new(RwLock::new(FileIndex::default()));
    let delta = Arc::new(RwLock::new(LiveDelta::default()));
    let indexing = Arc::new(AtomicBool::new(false));
    let rebuild_notify = Arc::new(Notify::new());
    let rt = tokio::runtime::Handle::current();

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

    let (watch_mgr, watch_status) = start_watcher(Arc::clone(&delta), Arc::clone(&cfg));
    let obj_server = conn.object_server();
    obj_server
        .at(
            "/org/local/FileSearch/SearchProvider",
            FileSearchProvider {
                index: Arc::clone(&index),
                delta: Arc::clone(&delta),
                cfg: Arc::clone(&cfg),
                recent_meta: Mutex::new(HashMap::new()),
                search_pool: SearchPool::default(),
                rt: rt.clone(),
            },
        )
        .await?;
    obj_server
        .at(
            "/org/local/FileSearch/SearchProvider",
            FileSearchManager {
                watch_mgr,
                watch_status,
                index: Arc::clone(&index),
                cfg: Arc::clone(&cfg),
                indexing: Arc::clone(&indexing),
                rebuild_notify: Arc::clone(&rebuild_notify),
                rt,
            },
        )
        .await?;

    tokio::spawn(async move {
        let loaded_from_disk =
            if let Ok(Some(mut cached)) = tokio::task::spawn_blocking(load_index_cache).await {
                let cfg_snapshot = cfg.read().unwrap().clone();
                cached.rebuild_dir_meta(&cfg_snapshot);
                {
                    let mut guard = index.write().unwrap();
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
            let boot_delay = Duration::from_secs(cfg.read().unwrap().index.boot_scan_delay_secs);
            tokio::select! {
                _ = tokio::time::sleep(boot_delay) => {}
                _ = rebuild_notify.notified() => {}
            }
        }

        loop {
            indexing.store(true, Ordering::Release);
            let scan_start_seq = delta.read().unwrap().seq;
            let app_cfg = cfg.read().unwrap().clone();

            if let Ok(new_data) = tokio::task::spawn_blocking(move || {
                let mut idx = build_index(&app_cfg.index);
                if let Err(e) = save_index_cache(&idx) {
                    eprintln!("Failed to save index cache: {e}");
                }
                idx.rebuild_dir_meta(&app_cfg);
                idx
            })
            .await
            {
                {
                    let mut guard = index.write().unwrap();
                    *guard = new_data;
                }
                {
                    let mut d_guard = delta.write().unwrap();
                    d_guard.prune_up_to(scan_start_seq);
                }
                unsafe {
                    malloc_trim(0);
                }
            }
            indexing.store(false, Ordering::Release);

            let refresh_interval =
                Duration::from_secs(cfg.read().unwrap().index.refresh_interval_secs.max(60));
            tokio::select! {
                _ = tokio::time::sleep(refresh_interval) => {}
                _ = rebuild_notify.notified() => {}
            }
        }
    });

    std::future::pending::<()>().await;
    Ok(())
}
