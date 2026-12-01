use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub fn expand_path_vars(raw: &str) -> String {
    let trimmed = raw.trim();
    let home = std::env::var("HOME").unwrap_or_default();
    let xdg_config = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if home.is_empty() {
                String::new()
            } else {
                format!("{home}/.config")
            }
        });

    let mut out = trimmed.to_string();
    if !home.is_empty() {
        if out == "~" {
            out = home.clone();
        } else if let Some(rest) = out.strip_prefix("~/") {
            out = format!("{home}/{rest}");
        }
        if out.contains("$HOME") {
            out = out.replace("$HOME", &home);
        }
    }
    if !xdg_config.is_empty() && out.contains("$XDG_CONFIG_HOME") {
        out = out.replace("$XDG_CONFIG_HOME", &xdg_config);
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub index: IndexConfig,
    pub watchers: WatchConfig,
    pub search: SearchConfig,
    pub ranking: RankingConfig,
    pub terminal: TerminalConfig,
    pub drag: DragConfig,
    pub ui: UiConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            index: IndexConfig::default(),
            watchers: WatchConfig::default(),
            search: SearchConfig::default(),
            ranking: RankingConfig::default(),
            terminal: TerminalConfig::default(),
            drag: DragConfig::default(),
            ui: UiConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexConfig {
    pub scan_roots: Vec<String>,
    pub refresh_interval_secs: u64,
    pub boot_scan_delay_secs: u64,
    /// None = unbounded; Some(n) = cap GNOME Overview D-Bus results
    pub max_results: Option<usize>,
    pub max_fzf_export: usize,
    pub skip_paths: Vec<String>,
    pub junk_dir_names: Vec<String>,
    pub junk_dir_prefixes: Vec<String>,
    pub ignore_files: Vec<String>,
    pub respect_gitignore: bool,
    pub include_hidden: bool,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            scan_roots: vec!["/".into()],
            refresh_interval_secs: 7200,
            boot_scan_delay_secs: 15,
            max_results: Some(100),
            max_fzf_export: 50_000,
            skip_paths: vec![
                "/proc".into(),
                "/sys".into(),
                "/dev".into(),
                "/run".into(),
                "/tmp".into(),
            ],
            junk_dir_names: vec![
                "$RECYCLE.BIN".into(),
                "System Volume Information".into(),
                "$WinREAgent".into(),
                "Config.Msi".into(),
                "lost+found".into(),
                ".Spotlight-V100".into(),
                ".fseventsd".into(),
                ".Trashes".into(),
            ],
            junk_dir_prefixes: vec![".Trash-".into()],
            ignore_files: vec![
                "~/.config/fast-file-search/ignore".into(),
                "~/.config/fd/ignore".into(),
            ],
            respect_gitignore: true,
            include_hidden: true,
        }
    }
}

impl IndexConfig {
    #[inline]
    pub fn is_junk_dir_name(&self, name: &str) -> bool {
        self.junk_dir_names
            .iter()
            .any(|j| name.eq_ignore_ascii_case(j))
            || self
                .junk_dir_prefixes
                .iter()
                .any(|p| !p.is_empty() && name.starts_with(p))
    }

    #[inline]
    pub fn is_skipped_path(&self, path: &Path, explicit_roots: &[PathBuf]) -> bool {
        self.skip_paths.iter().any(|sp| {
            let skip = Path::new(sp);
            path.starts_with(skip) && !explicit_roots.iter().any(|r| r.starts_with(skip))
        })
    }

    pub fn resolved_ignore_files(&self) -> Vec<PathBuf> {
        self.ignore_files
            .iter()
            .map(|p| expand_path_vars(p))
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchConfig {
    pub paths: Vec<String>,
    pub excludes: Vec<String>,
    pub max_depth: Option<usize>,
    pub apply_batch_size: usize,
    pub debounce_ms: u64,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            excludes: Vec::new(),
            max_depth: Some(3),
            apply_batch_size: 256,
            debounce_ms: 200,
        }
    }
}

impl WatchConfig {
    pub fn resolved_paths(&self) -> Vec<PathBuf> {
        self.paths
            .iter()
            .map(|p| expand_path_vars(p))
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect()
    }

    pub fn resolved_excludes(&self) -> Vec<PathBuf> {
        self.excludes
            .iter()
            .map(|p| expand_path_vars(p))
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SearchConfig {
    /// None = all Rayon worker threads; Some(n) = dedicated search pool with n threads
    pub threads: Option<usize>,
    /// None = unbounded; Some(ms) = soft time budget per search query
    pub timeout_ms: Option<u64>,
    /// None = unbounded; Some(n) = cap matched candidates collected per query
    pub max_candidates: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RootWeight {
    pub path: String,
    pub bonus: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RankingConfig {
    pub roots: Vec<RootWeight>,
    pub watch_root_bonus: i32,
    pub exact_name: i32,
    pub exact_stem: i32,
    pub prefix_boundary: i32,
    pub prefix: i32,
    pub word_boundary: i32,
    pub name_substring: i32,
    pub path_substring: i32,
    pub max_depth_bonus: i32,
    pub depth_penalty: i32,
    pub recency_max_bonus: i32,
    pub recency_step_per_doubling: i32,
    pub hidden_penalty: i32,
    pub name_len_bonus_cap: i32,
    pub word_delimiters: String,
}

impl Default for RankingConfig {
    fn default() -> Self {
        Self {
            roots: vec![RootWeight {
                path: "~".into(),
                bonus: 150,
            }],
            watch_root_bonus: 50,
            exact_name: 1000,
            exact_stem: 850,
            prefix_boundary: 700,
            prefix: 600,
            word_boundary: 500,
            name_substring: 300,
            path_substring: 100,
            max_depth_bonus: 120,
            depth_penalty: 20,
            recency_max_bonus: 350,
            recency_step_per_doubling: 25,
            hidden_penalty: 180,
            name_len_bonus_cap: 40,
            word_delimiters: "_-. /".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalCandidate {
    pub cmd: String,
    pub dir_args: Vec<String>,
    pub exec_args: Vec<String>,
}

impl Default for TerminalCandidate {
    fn default() -> Self {
        Self {
            cmd: String::new(),
            dir_args: Vec::new(),
            exec_args: vec!["-e".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    /// "auto" or "custom"
    pub mode: String,
    pub respect_env_terminal: bool,
    pub custom: Option<TerminalCandidate>,
    pub candidates: Vec<TerminalCandidate>,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            respect_env_terminal: true,
            custom: None,
            candidates: vec![
                TerminalCandidate {
                    cmd: "xdg-terminal-exec".into(),
                    dir_args: vec!["--dir={dir}".into()],
                    exec_args: vec!["--".into()],
                },
                TerminalCandidate {
                    cmd: "ptyxis".into(),
                    dir_args: vec!["--new-window".into(), "-d".into(), "{dir}".into()],
                    exec_args: vec!["--new-window".into(), "--maximize".into(), "--".into()],
                },
                TerminalCandidate {
                    cmd: "ghostty".into(),
                    dir_args: vec!["--working-directory={dir}".into()],
                    exec_args: vec!["-e".into()],
                },
                TerminalCandidate {
                    cmd: "kgx".into(),
                    dir_args: vec!["--working-directory={dir}".into()],
                    exec_args: vec!["--".into()],
                },
                TerminalCandidate {
                    cmd: "gnome-terminal".into(),
                    dir_args: vec!["--working-directory={dir}".into()],
                    exec_args: vec!["--geometry=140x38".into(), "--".into()],
                },
                TerminalCandidate {
                    cmd: "alacritty".into(),
                    dir_args: vec!["--working-directory".into(), "{dir}".into()],
                    exec_args: vec![
                        "-o".into(),
                        "window.dimensions.columns=140".into(),
                        "-o".into(),
                        "window.dimensions.lines=38".into(),
                        "-e".into(),
                    ],
                },
                TerminalCandidate {
                    cmd: "kitty".into(),
                    dir_args: vec!["--directory".into(), "{dir}".into()],
                    exec_args: vec![
                        "-o".into(),
                        "initial_window_width=1350".into(),
                        "-o".into(),
                        "initial_window_height=850".into(),
                        "--".into(),
                    ],
                },
                TerminalCandidate {
                    cmd: "foot".into(),
                    dir_args: vec!["--working-directory={dir}".into()],
                    exec_args: vec!["-w".into(), "1350x850".into(), "--".into()],
                },
                TerminalCandidate {
                    cmd: "wezterm".into(),
                    dir_args: vec!["start".into(), "--cwd".into(), "{dir}".into()],
                    exec_args: vec!["start".into(), "--".into()],
                },
                TerminalCandidate {
                    cmd: "x-terminal-emulator".into(),
                    dir_args: Vec::new(),
                    exec_args: vec!["-geometry".into(), "140x38".into(), "-e".into()],
                },
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DragConfig {
    pub candidates: Vec<String>,
    pub args: Vec<String>,
}

impl Default for DragConfig {
    fn default() -> Self {
        Self {
            candidates: vec![
                "$HOME/.cargo/bin/ripdrag".into(),
                "ripdrag".into(),
                "dragon-drop".into(),
                "dragon".into(),
            ],
            args: vec!["-x".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub recent_meta_cap: usize,
    pub desc_dir_max_chars: usize,
    pub desc_dir_fallback_chars: usize,
    pub fzf_stale_temp_secs: u64,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            recent_meta_cap: 2_000,
            desc_dir_max_chars: 50,
            desc_dir_fallback_chars: 60,
            fzf_stale_temp_secs: 600,
        }
    }
}

#[derive(Debug, Deserialize)]
struct LegacyWatchesConfig {
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    excludes: Vec<String>,
    #[serde(default = "default_legacy_depth")]
    max_depth: Option<usize>,
}

fn default_legacy_depth() -> Option<usize> {
    Some(3)
}

fn config_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("fast-file-search"));
        }
    }
    std::env::var("HOME")
        .ok()
        .map(|h| PathBuf::from(h).join(".config/fast-file-search"))
}

pub fn config_file_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("config.json"))
}

fn legacy_watches_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("watches.json"))
}

fn default_watch_roots() -> Vec<String> {
    let mut defaults = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        for sub in ["Desktop", "Documents", "Downloads", "Projects"] {
            let p = PathBuf::from(&home).join(sub);
            if p.is_dir() {
                defaults.push(p.to_string_lossy().into_owned());
            }
        }
    }
    defaults
}

pub fn load_or_init_config() -> AppConfig {
    let Some(cfg_path) = config_file_path() else {
        return AppConfig::default();
    };

    if cfg_path.exists() {
        match fs::read_to_string(&cfg_path) {
            Ok(raw) => match serde_json::from_str::<AppConfig>(&raw) {
                Ok(parsed) => return parsed,
                Err(e) => {
                    eprintln!("Invalid config.json ({e}); using defaults in memory.");
                    return AppConfig::default();
                }
            },
            Err(e) => {
                eprintln!("Failed to read config.json ({e}); using defaults.");
                return AppConfig::default();
            }
        }
    }

    let mut cfg = AppConfig::default();
    if let Some(legacy_path) = legacy_watches_path() {
        if let Ok(raw) = fs::read_to_string(&legacy_path) {
            if let Ok(legacy) = serde_json::from_str::<LegacyWatchesConfig>(&raw) {
                cfg.watchers.paths = legacy.paths;
                cfg.watchers.excludes = legacy.excludes;
                cfg.watchers.max_depth = legacy.max_depth;
            }
        }
    }
    if cfg.watchers.paths.is_empty() && cfg.watchers.excludes.is_empty() {
        cfg.watchers.paths = default_watch_roots();
    }

    if let Some(parent) = cfg_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&cfg) {
        let _ = fs::write(&cfg_path, json);
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_json_deserializes_with_defaults_and_null_limits() {
        let parsed: AppConfig = serde_json::from_str(
            r#"{
                "index": { "respect_gitignore": false, "max_results": null },
                "watchers": { "paths": ["/tmp/x"] },
                "search": { "threads": 4 },
                "ranking": { "exact_name": 1500 }
            }"#,
        )
        .unwrap();

        assert!(!parsed.index.respect_gitignore);
        assert_eq!(parsed.index.max_results, None);
        assert_eq!(parsed.watchers.paths, vec!["/tmp/x"]);
        assert_eq!(parsed.search.threads, Some(4));
        assert_eq!(parsed.search.timeout_ms, None);
        assert_eq!(parsed.search.max_candidates, None);
        assert_eq!(parsed.ranking.exact_name, 1500);
        assert_eq!(parsed.ranking.exact_stem, 850);
    }

    #[test]
    fn junk_and_skipped_paths_match_config() {
        let cfg = IndexConfig::default();
        assert!(cfg.is_junk_dir_name("$RECYCLE.BIN"));
        assert!(cfg.is_junk_dir_name("$recycle.bin"));
        assert!(cfg.is_junk_dir_name(".Trash-1000"));
        assert!(!cfg.is_junk_dir_name("src"));

        let roots = vec![PathBuf::from("/home/u")];
        assert!(cfg.is_skipped_path(Path::new("/proc/1"), &roots));
        assert!(cfg.is_skipped_path(Path::new("/tmp/foo"), &roots));

        let tmp_roots = vec![PathBuf::from("/tmp/watch_me")];
        assert!(!cfg.is_skipped_path(Path::new("/tmp/watch_me/a"), &tmp_roots));
    }
}
