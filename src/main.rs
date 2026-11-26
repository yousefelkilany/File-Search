use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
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

// Hook to glibc's memory trimmer to return freed pages to Linux OS
extern "C" {
    fn malloc_trim(pad: usize) -> i32;
}

#[derive(Clone, Copy)]
struct FileEntry {
    size: u64,
    mtime: u32,
    path_offset: u32,
    path_len: u16,
}

#[derive(Default)]
struct FileIndex {
    entries: Vec<FileEntry>,
    paths: String,
}

impl FileIndex {
    #[inline]
    fn get_path(&self, entry: &FileEntry) -> &str {
        let start = entry.path_offset as usize;
        let end = start + entry.path_len as usize;
        &self.paths[start..end]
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

fn guess_gicon(path: &str) -> &'static str {
    let p = Path::new(path);
    if p.is_dir() {
        return "folder";
    }
    let ext = p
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

struct WorkerCollector {
    items: Vec<(u64, u32, u16)>, // size, mtime, path_len
    paths: String,
}

struct ThreadWorker<'a> {
    collector: WorkerCollector,
    target: &'a Mutex<Vec<WorkerCollector>>,
}

impl<'a> Drop for ThreadWorker<'a> {
    fn drop(&mut self) {
        let mut empty = WorkerCollector {
            items: Vec::new(),
            paths: String::new(),
        };
        std::mem::swap(&mut self.collector, &mut empty);
        self.target.lock().unwrap().push(empty);
    }
}

fn build_index() -> FileIndex {
    let start = Instant::now();
    let mut builder = WalkBuilder::new("/");

    if let Ok(home) = std::env::var("HOME") {
        let ignore_file_path = PathBuf::from(format!("{}/.config/fast-file-search/ignore", home));
        if ignore_file_path.exists() {
            builder.add_ignore(ignore_file_path);
        } else {
            let fd_ignore = PathBuf::from(format!("{}/.config/fd/ignore", home));
            if fd_ignore.exists() {
                builder.add_ignore(fd_ignore);
            }
        }
    }

    builder.hidden(false).ignore(true).filter_entry(|entry| {
        !matches!(
            entry.path().to_str(),
            Some("/proc" | "/sys" | "/dev" | "/run" | "/tmp" | "/lost+found")
        )
    });

    let collected: Mutex<Vec<WorkerCollector>> = Mutex::new(Vec::new());
    let walker = builder.build_parallel();

    walker.run(|| {
        let mut worker = ThreadWorker {
            collector: WorkerCollector {
                items: Vec::with_capacity(16384),
                paths: String::with_capacity(1024 * 1024),
            },
            target: &collected,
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

            let mtime = meta
                .modified()
                .unwrap_or(UNIX_EPOCH)
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as u32)
                .unwrap_or(0);

            let path_str = entry.path().to_string_lossy();
            let len = path_str.len().min(u16::MAX as usize) as u16;

            worker.collector.items.push((meta.len(), mtime, len));
            worker.collector.paths.push_str(&path_str);

            ignore::WalkState::Continue
        })
    });

    let batches = collected.into_inner().unwrap();
    let total_entries: usize = batches.iter().map(|b| b.items.len()).sum();
    let total_path_bytes: usize = batches.iter().map(|b| b.paths.len()).sum();

    let mut final_paths = String::with_capacity(total_path_bytes);
    let mut final_entries = Vec::with_capacity(total_entries);

    for batch in batches {
        let base_offset = final_paths.len() as u32;
        final_paths.push_str(&batch.paths);

        let mut current_offset = base_offset;
        for (size, mtime, len) in batch.items {
            final_entries.push(FileEntry {
                size,
                mtime,
                path_offset: current_offset,
                path_len: len,
            });
            current_offset += len as u32;
        }
    }

    final_entries.par_sort_unstable_by(|a, b| b.mtime.cmp(&a.mtime));

    eprintln!(
        "Indexed {} entries ({} MB strings) in {:?}",
        final_entries.len(),
        final_paths.len() / (1024 * 1024),
        start.elapsed()
    );

    FileIndex {
        entries: final_entries,
        paths: final_paths,
    }
}

struct FileSearchProvider {
    index: Arc<RwLock<FileIndex>>,
    recent_meta: Mutex<HashMap<String, (u64, u64)>>,
    home: String,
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
        let home = &self.home;
        let first_term = clean_terms[0];

        #[derive(Default)]
        struct Buckets {
            b0: Vec<usize>,
            b1: Vec<usize>,
            b2: Vec<usize>,
            b3: Vec<usize>,
        }

        let buckets = index
            .entries
            .par_iter()
            .enumerate()
            .fold(Buckets::default, |mut acc, (idx, entry)| {
                let path = index.get_path(entry);
                let name = path.rsplit('/').next().unwrap_or(path);

                if clean_terms.iter().all(|t| contains_ignore_case(name, t)) {
                    if name.len() >= first_term.len()
                        && name.as_bytes()[..first_term.len()]
                            .eq_ignore_ascii_case(first_term.as_bytes())
                    {
                        if acc.b0.len() < MAX_RESULTS {
                            acc.b0.push(idx);
                        }
                    } else if !home.is_empty() && path.starts_with(home.as_str()) {
                        if acc.b1.len() < MAX_RESULTS {
                            acc.b1.push(idx);
                        }
                    } else if acc.b2.len() < MAX_RESULTS {
                        acc.b2.push(idx);
                    }
                } else if acc.b3.len() < MAX_RESULTS
                    && clean_terms.iter().all(|t| contains_ignore_case(path, t))
                {
                    acc.b3.push(idx);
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

        let mut picked = Vec::with_capacity(MAX_RESULTS);
        for bucket in [buckets.b0, buckets.b1, buckets.b2, buckets.b3] {
            for idx in bucket {
                picked.push(idx);
                if picked.len() >= MAX_RESULTS {
                    break;
                }
            }
            if picked.len() >= MAX_RESULTS {
                break;
            }
        }

        if picked.is_empty() {
            return vec![NO_RESULTS_ID.to_string()];
        }

        let mut cache = self.recent_meta.lock().unwrap();
        cache.clear();
        let mut ids = Vec::with_capacity(picked.len());
        for idx in picked {
            let e = &index.entries[idx];
            let path = index.get_path(e).to_string();
            cache.insert(path.clone(), (e.mtime as u64, e.size));
            ids.push(path);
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

                let desc = if let Some(&(mtime, size)) = cache.get(&id) {
                    format!(
                        "{}  •  {}  •  {}",
                        trunc_middle(dir, 50),
                        format_size(size),
                        get_pretty_date(mtime)
                    )
                } else {
                    trunc_middle(dir, 60)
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
                    Variant::from(guess_gicon(&id)).try_to_owned().unwrap(),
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
        let clean_terms: Vec<&str> = terms
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect();

        let max_export = 50_000;
        let mut matches = Vec::with_capacity(max_export);
        {
            let index = self.index.read().unwrap();
            for e in index.entries.iter() {
                let path = index.get_path(e);
                if clean_terms.is_empty()
                    || clean_terms.iter().all(|t| contains_ignore_case(path, t))
                {
                    matches.push((e.size, e.mtime as u64, path.to_string()));
                    if matches.len() >= max_export {
                        break;
                    }
                }
            }
        }

        let tmp_path = "/dev/shm/file_search_launch.tsv";
        if let Ok(f) = File::create(tmp_path) {
            let mut w = BufWriter::new(f);
            for (size, mtime, path) in &matches {
                let p = Path::new(&**path);
                let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let dt: DateTime<Local> = DateTime::from(UNIX_EPOCH + Duration::from_secs(*mtime));
                let date_str = dt.format("%Y-%m-%d %H:%M").to_string();

                // 1. Color-coded size badge
                let size_color = if *size >= 1_073_741_824 {
                    "\x1b[1;38;2;243;139;168m" // Pink / Red for >= 1GB
                } else if *size >= 10_485_760 {
                    "\x1b[38;2;250;179;135m" // Peach for >= 10MB
                } else if *size >= 1_048_576 {
                    "\x1b[38;2;249;226;175m" // Yellow for >= 1MB
                } else {
                    "\x1b[38;2;166;227;161m" // Mint Green for small files
                };
                let colored_size = format!("{}{:>7}\x1b[0m", size_color, format_size(*size));

                // 2. Soft sky-blue timestamp
                let colored_date = format!("\x1b[38;2;137;180;250m{}\x1b[0m", date_str);

                // 3. Dimmed directory path + color-coded bold filename
                let (dir_part, name_part) = match path.rfind('/') {
                    Some(idx) => (&path[..=idx], &path[idx + 1..]),
                    None => ("", path.as_str()),
                };

                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let name_color = if p.is_dir() {
                    "\x1b[1;38;2;137;220;235m" // Cyan bold for dirs
                } else {
                    match ext.as_str() {
                        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" => {
                            "\x1b[1;38;2;245;194;231m"
                        } // Flamingo Pink
                        "mp4" | "mkv" | "webm" | "avi" | "mov" | "mp3" | "flac" | "wav" => {
                            "\x1b[1;38;2;203;166;247m"
                        } // Mauve
                        "pdf" | "doc" | "docx" | "epub" => "\x1b[1;38;2;250;179;135m", // Peach
                        "zip" | "tar" | "gz" | "xz" | "zst" | "7z" => "\x1b[1;38;2;235;160;172m", // Coral Red
                        "rs" | "py" | "sh" | "c" | "cpp" | "js" | "ts" | "toml" | "json" => {
                            "\x1b[1;38;2;166;227;161m"
                        } // Mint Green
                        _ => "\x1b[1;38;2;205;214;244m", // Crisp Off-White
                    }
                };

                let colored_path = format!(
                    "\x1b[38;2;108;112;134m{}\x1b[0m{}{}\x1b[0m",
                    dir_part, name_color, name_part
                );

                // TSV Columns:
                // $1: raw_size | $2: raw_mtime | $3: raw_fname | $4: colored_size | $5: colored_date | $6: colored_path | $7: raw_path
                let _ = writeln!(
                    w,
                    "{size}\t{mtime}\t{fname}\t{colored_size}\t{colored_date}\t{colored_path}\t{path}"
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
    }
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

    let conn = Connection::session().await?;
    conn.object_server()
        .at(
            "/org/local/FileSearch/SearchProvider",
            FileSearchProvider {
                index: Arc::clone(&index),
                recent_meta: Mutex::new(HashMap::new()),
                home: std::env::var("HOME").unwrap_or_default(),
            },
        )
        .await?;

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

    let refresh_index = Arc::clone(&index);
    tokio::spawn(async move {
        loop {
            if let Ok(new_data) = tokio::task::spawn_blocking(build_index).await {
                {
                    let mut guard = refresh_index.write().unwrap();
                    *guard = new_data;
                }
                // Force glibc to return unused arena memory back to the OS
                unsafe {
                    malloc_trim(0);
                }
            }
            tokio::time::sleep(Duration::from_secs(1800)).await;
        }
    });

    std::future::pending::<()>().await;
    Ok(())
}
