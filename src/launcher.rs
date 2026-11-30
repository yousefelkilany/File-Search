use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local};

use crate::config::{AppConfig, DragConfig, TerminalCandidate, TerminalConfig};
use crate::format::format_size;
use crate::index::{entry_matches_prepared, prepare_terms, FileIndex};
use crate::watcher::LiveDelta;

static LAUNCH_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct ResolvedTerminal {
    pub cmd: PathBuf,
    pub dir_args: Vec<String>,
    pub exec_args: Vec<String>,
}

fn expand_home(raw: &str) -> String {
    if let Ok(home) = std::env::var("HOME") {
        if raw == "~" {
            return home;
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return format!("{home}/{rest}");
        }
        if raw.contains("$HOME") {
            return raw.replace("$HOME", &home);
        }
    }
    raw.to_string()
}

fn resolve_executable(cmd: &str) -> Option<PathBuf> {
    let expanded = expand_home(cmd.trim());
    if expanded.is_empty() {
        return None;
    }
    let p = Path::new(&expanded);
    if expanded.contains('/') {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(&expanded);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn find_terminal(cfg: &TerminalConfig) -> Option<ResolvedTerminal> {
    if cfg.mode.eq_ignore_ascii_case("custom") {
        if let Some(ref custom) = cfg.custom {
            if let Some(cmd) = resolve_executable(&custom.cmd) {
                return Some(ResolvedTerminal {
                    cmd,
                    dir_args: custom.dir_args.clone(),
                    exec_args: custom.exec_args.clone(),
                });
            }
        }
    }

    if cfg.respect_env_terminal {
        if let Ok(env_term) = std::env::var("TERMINAL") {
            if let Some(cmd) = resolve_executable(&env_term) {
                let base = cmd.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                if let Some(matched) = cfg.candidates.iter().find(|c| c.cmd == base) {
                    return Some(ResolvedTerminal {
                        cmd,
                        dir_args: matched.dir_args.clone(),
                        exec_args: matched.exec_args.clone(),
                    });
                }
                return Some(ResolvedTerminal {
                    cmd,
                    dir_args: Vec::new(),
                    exec_args: vec!["-e".into()],
                });
            }
        }
    }

    for cand in &cfg.candidates {
        if let Some(cmd) = resolve_executable(&cand.cmd) {
            return Some(ResolvedTerminal {
                cmd,
                dir_args: cand.dir_args.clone(),
                exec_args: cand.exec_args.clone(),
            });
        }
    }
    None
}

fn build_dir_args(template: &[String], dir: &str) -> Vec<String> {
    template
        .iter()
        .map(|arg| arg.replace("{dir}", dir))
        .collect()
}

pub fn open_terminal_in_dir(cfg: &TerminalConfig, target_path: &str) -> Result<(), String> {
    let p = Path::new(target_path);
    let dir = if p.is_dir() {
        p
    } else {
        p.parent().unwrap_or_else(|| Path::new("/"))
    };
    let dir_str = dir.to_str().unwrap_or("/");

    let term =
        find_terminal(cfg).ok_or_else(|| "No supported terminal emulator found.".to_string())?;
    let args = build_dir_args(&term.dir_args, dir_str);

    let mut cmd = Command::new(&term.cmd);
    cmd.args(&args);
    cmd.current_dir(dir);
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to run {}: {e}", term.cmd.display()))
}

pub fn drag_file(cfg: &DragConfig, target_path: &str) -> Result<(), String> {
    let tool = cfg
        .candidates
        .iter()
        .find_map(|c| resolve_executable(c))
        .ok_or_else(|| "Drag tool not found. Install it: cargo install ripdrag".to_string())?;

    let mut cmd = Command::new(&tool);
    cmd.args(&cfg.args);
    cmd.arg(target_path);
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to run {}: {e}", tool.display()))
}

fn sweep_stale_temp_tsvs(max_age_secs: u64) {
    let cutoff = Duration::from_secs(max_age_secs);
    let now = SystemTime::now();
    let Ok(entries) = fs::read_dir("/dev/shm") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("file_search_launch_") || !name_str.ends_with(".tsv") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if now
                    .duration_since(modified)
                    .map_or(false, |age| age >= cutoff)
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

fn write_tsv_row<W: Write>(
    w: &mut W,
    size: u64,
    mtime: u64,
    is_dir: bool,
    dir: &str,
    fname: &str,
) -> std::io::Result<()> {
    let dt: DateTime<Local> = DateTime::from(UNIX_EPOCH + Duration::from_secs(mtime));
    let date_str = dt.format("%Y-%m-%d %H:%M");

    let size_color = if size >= 1_073_741_824 {
        "\x1b[1;38;2;243;139;168m"
    } else if size >= 10_485_760 {
        "\x1b[38;2;250;179;135m"
    } else if size >= 1_048_576 {
        "\x1b[38;2;249;226;175m"
    } else {
        "\x1b[38;2;166;227;161m"
    };

    let name_color = if is_dir {
        "\x1b[1;38;2;137;220;235m"
    } else {
        let ext = Path::new(fname)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if ext.eq_ignore_ascii_case("png")
            || ext.eq_ignore_ascii_case("jpg")
            || ext.eq_ignore_ascii_case("jpeg")
            || ext.eq_ignore_ascii_case("gif")
            || ext.eq_ignore_ascii_case("webp")
            || ext.eq_ignore_ascii_case("svg")
        {
            "\x1b[1;38;2;245;194;231m"
        } else if ext.eq_ignore_ascii_case("mp4")
            || ext.eq_ignore_ascii_case("mkv")
            || ext.eq_ignore_ascii_case("webm")
            || ext.eq_ignore_ascii_case("avi")
            || ext.eq_ignore_ascii_case("mov")
            || ext.eq_ignore_ascii_case("mp3")
            || ext.eq_ignore_ascii_case("flac")
            || ext.eq_ignore_ascii_case("wav")
        {
            "\x1b[1;38;2;203;166;247m"
        } else if ext.eq_ignore_ascii_case("pdf")
            || ext.eq_ignore_ascii_case("doc")
            || ext.eq_ignore_ascii_case("docx")
            || ext.eq_ignore_ascii_case("epub")
        {
            "\x1b[1;38;2;250;179;135m"
        } else if ext.eq_ignore_ascii_case("zip")
            || ext.eq_ignore_ascii_case("tar")
            || ext.eq_ignore_ascii_case("gz")
            || ext.eq_ignore_ascii_case("xz")
            || ext.eq_ignore_ascii_case("zst")
            || ext.eq_ignore_ascii_case("7z")
        {
            "\x1b[1;38;2;235;160;172m"
        } else if ext.eq_ignore_ascii_case("rs")
            || ext.eq_ignore_ascii_case("py")
            || ext.eq_ignore_ascii_case("sh")
            || ext.eq_ignore_ascii_case("c")
            || ext.eq_ignore_ascii_case("cpp")
            || ext.eq_ignore_ascii_case("js")
            || ext.eq_ignore_ascii_case("ts")
            || ext.eq_ignore_ascii_case("toml")
            || ext.eq_ignore_ascii_case("json")
        {
            "\x1b[1;38;2;166;227;161m"
        } else {
            "\x1b[1;38;2;205;214;244m"
        }
    };

    let size_fmt = format_size(size);
    // TSV Columns:
    // $1: raw_size | $2: raw_mtime | $3: raw_fname | $4: colored_size | $5: colored_date | $6: colored_path | $7: raw_path
    writeln!(
        w,
        "{size}\t{mtime}\t{fname}\t{size_color}{size_fmt:>7}\x1b[0m\t\x1b[38;2;137;180;250m{date_str}\x1b[0m\t\x1b[38;2;108;112;134m{dir}/\x1b[0m{name_color}{fname}\x1b[0m\t{dir}/{fname}"
    )
}

pub fn launch_search_blocking(
    index_arc: &Arc<RwLock<FileIndex>>,
    delta_arc: &Arc<RwLock<LiveDelta>>,
    cfg_arc: &Arc<RwLock<AppConfig>>,
    terms: &[String],
) {
    let cfg = cfg_arc.read().unwrap().clone();
    let Some(term) = find_terminal(&cfg.terminal) else {
        eprintln!("No supported terminal emulator found for LaunchSearch.");
        return;
    };

    sweep_stale_temp_tsvs(cfg.ui.fzf_stale_temp_secs);

    let clean_terms: Vec<&str> = terms
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect();
    let prepared = prepare_terms(&clean_terms);
    let max_export = cfg.index.max_fzf_export;

    let seq = LAUNCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = format!(
        "/dev/shm/file_search_launch_{}_{}.tsv",
        std::process::id(),
        seq
    );

    if let Ok(f) = File::create(&tmp_path) {
        let mut w = BufWriter::with_capacity(256 * 1024, f);
        let mut written = 0usize;
        let mut scratch = String::new();

        let index = index_arc.read().unwrap();
        let delta = delta_arc.read().unwrap();
        let has_delta = !delta.is_empty();

        if has_delta && max_export > 0 {
            let mut live_matches = Vec::new();
            for (path, entry) in &delta.added {
                let Some(slash_idx) = path.rfind('/') else {
                    continue;
                };
                let dir = &path[..slash_idx];
                let name = &path[slash_idx + 1..];
                if prepared.is_empty() || entry_matches_prepared(dir, name, &prepared, &mut scratch)
                {
                    live_matches.push((entry.mtime as u64, entry.size, entry.is_dir, dir, name));
                }
            }
            live_matches.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            live_matches.truncate(max_export);

            for (mtime, size, is_dir, dir, fname) in live_matches {
                if write_tsv_row(&mut w, size, mtime, is_dir, dir, fname).is_err() {
                    break;
                }
                written += 1;
            }
        }

        if written < max_export {
            for e in &index.entries {
                let dir = index.get_dir(e);
                let name = index.get_name(e);
                if prepared.is_empty() || entry_matches_prepared(dir, name, &prepared, &mut scratch)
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
                    if write_tsv_row(&mut w, e.size(), e.mtime as u64, e.is_dir(), dir, name)
                        .is_err()
                    {
                        break;
                    }
                    written += 1;
                    if written >= max_export {
                        break;
                    }
                }
            }
        }
        let _ = w.flush();
    } else {
        return;
    }

    let mut cmd = Command::new(&term.cmd);
    cmd.args(&term.exec_args);
    cmd.args(["fast-file-search-fzf", &tmp_path]);
    if cmd.spawn().is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_tsv_row_matches_fzf_7_column_contract() {
        let mut buf = Vec::new();
        write_tsv_row(
            &mut buf,
            2048,
            1_700_000_000,
            false,
            "/home/u/src",
            "main.rs",
        )
        .unwrap();
        let line = String::from_utf8(buf).unwrap();
        let cols: Vec<&str> = line.trim_end_matches('\n').split('\t').collect();

        assert_eq!(cols.len(), 7);
        assert_eq!(cols[0], "2048");
        assert_eq!(cols[1], "1700000000");
        assert_eq!(cols[2], "main.rs");
        assert!(cols[3].contains("2.0K"));
        assert!(cols[5].contains("main.rs"));
        assert_eq!(cols[6], "/home/u/src/main.rs");

        let mut root_buf = Vec::new();
        write_tsv_row(&mut root_buf, 0, 1_700_000_000, true, "", "opt").unwrap();
        let root_line = String::from_utf8(root_buf).unwrap();
        let root_cols: Vec<&str> = root_line.trim_end_matches('\n').split('\t').collect();
        assert_eq!(root_cols.len(), 7);
        assert_eq!(root_cols[6], "/opt");
    }

    #[test]
    fn custom_terminal_and_dir_placeholder_expansion() {
        let cfg = TerminalConfig {
            mode: "custom".into(),
            respect_env_terminal: false,
            custom: Some(TerminalCandidate {
                cmd: "/bin/sh".into(),
                dir_args: vec!["--dir={dir}".into(), "extra".into()],
                exec_args: vec!["-c".into()],
            }),
            candidates: Vec::new(),
        };
        let resolved = find_terminal(&cfg).expect("custom /bin/sh should resolve");
        assert_eq!(resolved.cmd, PathBuf::from("/bin/sh"));
        assert_eq!(
            build_dir_args(&resolved.dir_args, "/home/u/work"),
            vec!["--dir=/home/u/work", "extra"]
        );
    }
}
