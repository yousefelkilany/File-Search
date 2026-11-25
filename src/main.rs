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

struct FileEntry {
    path: Box<str>,
    mtime: u64,
    size: u64,
}

struct TermSpec {
    cmd: &'static str,
    args: &'static [&'static str],
}

fn find_terminal() -> Option<(&'static str, &'static [&'static str])> {
    let path = std::env::var_os("PATH")?;
    let candidates = [
        // Ptyxis (GNOME 48 default on Debian 13) - launches in a spacious maximized window
        TermSpec {
            cmd: "ptyxis",
            args: &["--new-window", "--maximize", "--"],
        },
        // GNOME Terminal - opens comfortable 140 columns x 38 rows (or use "--maximize")
        TermSpec {
            cmd: "gnome-terminal",
            args: &["--geometry=140x38", "--"],
        },
        // Alacritty (explicit columns and lines)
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
        // Kitty (explicit initial width and height in px)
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
        // Foot
        TermSpec {
            cmd: "foot",
            args: &["-w", "1350x850", "--"],
        },
        // GNOME Console (kgx)
        TermSpec {
            cmd: "kgx",
            args: &["--"],
        },
        // Generic fallback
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

fn build_index() -> Vec<FileEntry> {
    let start = Instant::now();
    let mut builder = WalkBuilder::new("/");

    if let Ok(home) = std::env::var("HOME") {
        let ignore_file_path = PathBuf::from(format!("{}/.config/fd/ignore", home));
        if ignore_file_path.exists() {
            builder.add_ignore(ignore_file_path);
        }
    }

    builder.hidden(false).ignore(true).filter_entry(|entry| {
        !matches!(
            entry.path().to_str(),
            Some("/proc" | "/sys" | "/dev" | "/run" | "/tmp" | "/lost+found")
        )
    });

    let collected: Mutex<Vec<FileEntry>> = Mutex::new(Vec::with_capacity(100_000));
    let walker = builder.build_parallel();

    walker.run(|| {
        let collected = &collected;
        let mut local_entries = Vec::with_capacity(1024);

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
                .map(|d| d.as_secs())
                .unwrap_or(0);

            local_entries.push(FileEntry {
                path: entry.path().to_string_lossy().into_owned().into_boxed_str(),
                mtime,
                size: meta.len(),
            });

            if local_entries.len() >= 1024 {
                collected.lock().unwrap().append(&mut local_entries);
            }
            ignore::WalkState::Continue
        })
    });

    let mut entries = collected.into_inner().unwrap();
    entries.sort_unstable_by(|a, b| b.mtime.cmp(&a.mtime));

    eprintln!("Indexed {} entries in {:?}", entries.len(), start.elapsed());
    entries
}

struct FileSearchProvider {
    index: Arc<RwLock<Vec<FileEntry>>>,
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

        let entries = self.index.read().unwrap();
        let home = &self.home;
        let first_term = clean_terms[0];

        #[derive(Default)]
        struct Buckets {
            b0: Vec<usize>,
            b1: Vec<usize>,
            b2: Vec<usize>,
            b3: Vec<usize>,
        }

        let buckets = entries
            .par_iter()
            .enumerate()
            .fold(Buckets::default, |mut acc, (idx, entry)| {
                let path = &*entry.path;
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
            let e = &entries[idx];
            let path = e.path.to_string();
            cache.insert(path.clone(), (e.mtime, e.size));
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

        // Collect matches up to 100,000 entries
        let max_export = 100_000;
        let mut matches = Vec::with_capacity(max_export);
        {
            let entries = self.index.read().unwrap();
            for e in entries.iter() {
                if clean_terms.is_empty()
                    || clean_terms.iter().all(|t| contains_ignore_case(&e.path, t))
                {
                    matches.push((e.size, e.mtime, e.path.clone()));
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
                let date_str = dt.format("%Y-%m-%d %H:%M");
                let size_str = format!("{:>7}", format_size(*size));

                // TSV Format:
                // $1: size_bytes | $2: mtime_epoch | $3: fname | $4: pretty_size | $5: pretty_date | $6: full_path
                let _ = writeln!(
                    w,
                    "{size}\t{mtime}\t{fname}\t{size_str}\t{date_str}\t{path}"
                );
            }
            let _ = w.flush();
        }

        let script = r#"
TAB=$'\t'
DATA_FILE="/dev/shm/file_search_launch.tsv"

sel=$(fzf --reverse \
  --delimiter="$TAB" \
  --with-nth="4,5,6" \
  --nth="3,6" \
  --tiebreak=index \
  --prompt="Files [Date ▼] > " \
  --header="Enter: open | ^O: dir | ^Y: copy | ^R: strict/fuzzy | Alt-M: date | Alt-S: size | Alt-N: name" \
  --expect=ctrl-o,ctrl-y \
  --bind="alt-m:reload(sort -t\"$TAB\" -k2,2nr \"$DATA_FILE\")+change-prompt(Files [Date ▼] > )" \
  --bind="alt-s:reload(sort -t\"$TAB\" -k1,1nr \"$DATA_FILE\")+change-prompt(Files [Size ▼] > )" \
  --bind="alt-n:reload(sort -t\"$TAB\" -k3,3f \"$DATA_FILE\")+change-prompt(Files [Name ▲] > )" \
  --bind="alt-p:reload(sort -t\"$TAB\" -k6,6 \"$DATA_FILE\")+change-prompt(Files [Path ▲] > )" \
  --bind="ctrl-r:toggle-sort" \
  --bind="ctrl-/:toggle-preview" \
  --preview='if [ -d {6} ]; then ls -la --color=always {6}; else file {6}; echo ""; head -n 40 {6} 2>/dev/null; fi' \
  --preview-window="right:50%:hidden" \
  < "$DATA_FILE")

key=$(head -1 <<< "$sel")
raw=$(tail -n +2 <<< "$sel")

if [ -n "$raw" ]; then
  IFS=$'\t' read -r _ _ _ _ _ file <<< "$raw"

  if [ -n "$file" ]; then
    case "$key" in
      ctrl-o)
        if command -v nautilus >/dev/null 2>&1; then
          nautilus --select "$file" >/dev/null 2>&1 &
        else
          gio open "$(dirname "$file")" >/dev/null 2>&1 &
        fi
        disown -a 2>/dev/null || true
        ;;
      ctrl-y)
        if command -v wl-copy >/dev/null 2>&1; then
          printf "%s" "$file" | wl-copy
          command -v notify-send >/dev/null 2>&1 && notify-send "Fast File Search" "Copied to clipboard: $file"
        elif command -v xclip >/dev/null 2>&1; then
          printf "%s" "$file" | xclip -selection clipboard
        fi
        ;;
      *)
        gio open "$file" >/dev/null 2>&1 &
        disown -a 2>/dev/null || true
        ;;
    esac
  fi
fi

exit 0
"#;

        if let Some((term, term_args)) = find_terminal() {
            let mut cmd = Command::new(term);
            cmd.args(term_args);
            cmd.args(["bash", "-c", script]);
            let _ = cmd.spawn();
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // If launched via desktop shortcut or terminal with --launch, trigger LaunchSearch via D-Bus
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

    let index = Arc::new(RwLock::new(Vec::new()));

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
                let mut guard = refresh_index.write().unwrap();
                *guard = Vec::new();
                *guard = new_data;
            }
            tokio::time::sleep(Duration::from_secs(300)).await;
        }
    });

    std::future::pending::<()>().await;
    Ok(())
}
