mod cache;
mod dbus;
mod format;
mod index;
mod launcher;
mod watcher;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::sync::Notify;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::Connection;

use cache::{load_index_cache, save_index_cache};
use dbus::{FileSearchManager, FileSearchProvider};
use index::{build_index, FileIndex};
use watcher::{start_watcher, LiveDelta};

const REFRESH_INTERVAL: Duration = Duration::from_secs(7200);
const BOOT_SCAN_DELAY: Duration = Duration::from_secs(15);

extern "C" {
    fn malloc_trim(pad: usize) -> i32;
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
    let indexing = Arc::new(AtomicBool::new(false));
    let rebuild_notify = Arc::new(Notify::new());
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

    let (watch_mgr, watch_status) = start_watcher(Arc::clone(&delta));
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
                watch_mgr,
                watch_status,
                index: Arc::clone(&index),
                indexing: Arc::clone(&indexing),
                rebuild_notify: Arc::clone(&rebuild_notify),
                rt,
            },
        )
        .await?;

    tokio::spawn(async move {
        let loaded_from_disk =
            if let Ok(Some(cached)) = tokio::task::spawn_blocking(load_index_cache).await {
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
            tokio::select! {
                _ = tokio::time::sleep(BOOT_SCAN_DELAY) => {}
                _ = rebuild_notify.notified() => {}
            }
        }

        loop {
            indexing.store(true, Ordering::Release);
            let scan_start_seq = delta.read().unwrap().seq;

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

            tokio::select! {
                _ = tokio::time::sleep(REFRESH_INTERVAL) => {}
                _ = rebuild_notify.notified() => {}
            }
        }
    });

    std::future::pending::<()>().await;
    Ok(())
}
