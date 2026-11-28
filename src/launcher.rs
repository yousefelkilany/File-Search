use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use chrono::{DateTime, Local};

use crate::format::format_size;
use crate::index::{entry_matches_path, FileIndex};
use crate::watcher::LiveDelta;

const MAX_EXPORT: usize = 50_000;
static LAUNCH_SEQ: AtomicU64 = AtomicU64::new(0);

struct TermSpec {
    cmd: &'static str,
    args: &'static [&'static str],
}

pub fn find_terminal() -> Option<(&'static str, &'static [&'static str])> {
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
    terms: &[String],
) {
    let clean_terms: Vec<&str> = terms
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect();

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

        if has_delta {
            let mut live_matches = Vec::new();
            for (path, entry) in &delta.added {
                let Some(slash_idx) = path.rfind('/') else {
                    continue;
                };
                let dir = &path[..slash_idx];
                let name = &path[slash_idx + 1..];
                if clean_terms.is_empty()
                    || entry_matches_path(dir, name, &clean_terms, &mut scratch)
                {
                    live_matches.push((entry.mtime as u64, entry.size, entry.is_dir, dir, name));
                }
            }
            live_matches.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            live_matches.truncate(MAX_EXPORT);

            for (mtime, size, is_dir, dir, fname) in live_matches {
                if write_tsv_row(&mut w, size, mtime, is_dir, dir, fname).is_err() {
                    break;
                }
                written += 1;
            }
        }

        if written < MAX_EXPORT {
            for e in &index.entries {
                let dir = index.get_dir(e);
                let name = index.get_name(e);
                if clean_terms.is_empty()
                    || entry_matches_path(dir, name, &clean_terms, &mut scratch)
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
                    if written >= MAX_EXPORT {
                        break;
                    }
                }
            }
        }
        let _ = w.flush();
    }

    if let Some((term, term_args)) = find_terminal() {
        let mut cmd = Command::new(term);
        cmd.args(term_args);
        cmd.args(["fast-file-search-fzf", &tmp_path]);
        let _ = cmd.spawn();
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

        // Root-level directory (dir == "") must produce single leading slash
        let mut root_buf = Vec::new();
        write_tsv_row(&mut root_buf, 0, 1_700_000_000, true, "", "opt").unwrap();
        let root_line = String::from_utf8(root_buf).unwrap();
        let root_cols: Vec<&str> = root_line.trim_end_matches('\n').split('\t').collect();
        assert_eq!(root_cols.len(), 7);
        assert_eq!(root_cols[6], "/opt");
    }
}
