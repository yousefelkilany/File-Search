import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

export const DEPTH_OPTIONS = [
    { label: 'Depth 2', value: 2 },
    { label: 'Depth 3 (Recommended)', value: 3 },
    { label: 'Depth 4', value: 4 },
    { label: 'Depth 5', value: 5 },
    { label: 'Unlimited', value: null },
];

const DEFAULT_INDEX_CFG = {
    skip_paths: ['/proc', '/sys', '/dev', '/run', '/tmp'],
    junk_dir_names: [
        '$RECYCLE.BIN',
        'System Volume Information',
        '$WinREAgent',
        'Config.Msi',
        'lost+found',
        '.Spotlight-V100',
        '.fseventsd',
        '.Trashes',
    ],
    junk_dir_prefixes: ['.Trash-'],
    respect_gitignore: true,
    include_hidden: true,
};

export function isSkippedDir(name, fullPath, indexCfg = DEFAULT_INDEX_CFG) {
    if (name === '.git')
        return true;

    const junkNames = indexCfg?.junk_dir_names ?? DEFAULT_INDEX_CFG.junk_dir_names;
    const lower = name.toLowerCase();
    if (junkNames.some(j => j.toLowerCase() === lower))
        return true;

    const prefixes = indexCfg?.junk_dir_prefixes ?? DEFAULT_INDEX_CFG.junk_dir_prefixes;
    if (prefixes.some(p => p && name.startsWith(p)))
        return true;

    const skipPaths = indexCfg?.skip_paths ?? DEFAULT_INDEX_CFG.skip_paths;
    if (skipPaths.includes(fullPath))
        return true;

    return false;
}

export function getConfigPath() {
    return GLib.build_filenamev([GLib.get_user_config_dir(), 'fast-file-search', 'config.json']);
}

function getLegacyWatchesPath() {
    return GLib.build_filenamev([GLib.get_user_config_dir(), 'fast-file-search', 'watches.json']);
}

export function openIgnoreFile() {
    const path = GLib.build_filenamev([GLib.get_user_config_dir(), 'fast-file-search', 'ignore']);
    GLib.mkdir_with_parents(GLib.path_get_dirname(path), 0o755);
    if (!GLib.file_test(path, GLib.FileTest.EXISTS)) {
        GLib.file_set_contents(
            path,
            '# One pattern per line (.gitignore syntax)\n# Examples:\n# node_modules/\n# *.iso\n'
        );
    }
    const uri = Gio.File.new_for_path(path).get_uri();
    Gio.AppInfo.launch_default_for_uri(uri, null);
}

export function openConfigFile() {
    const path = getConfigPath();
    const uri = Gio.File.new_for_path(path).get_uri();
    Gio.AppInfo.launch_default_for_uri(uri, null);
}

export function serializeStateSnapshot(selected, excluded, maxDepth, respectGitignore) {
    return JSON.stringify({
        paths: Array.from(selected).sort(),
        excludes: Array.from(excluded).sort(),
        max_depth: maxDepth,
        respect_gitignore: respectGitignore,
    });
}

export function loadConfigState() {
    let rawConfig = {};
    try {
        const [ok, bytes] = GLib.file_get_contents(getConfigPath());
        if (ok)
            rawConfig = JSON.parse(new TextDecoder().decode(bytes)) || {};
    } catch (_e) { }

    if (!rawConfig.watchers) {
        try {
            const [ok, bytes] = GLib.file_get_contents(getLegacyWatchesPath());
            if (ok) {
                const legacy = JSON.parse(new TextDecoder().decode(bytes));
                rawConfig.watchers = {
                    paths: Array.isArray(legacy.paths) ? legacy.paths : [],
                    excludes: Array.isArray(legacy.excludes) ? legacy.excludes : [],
                    max_depth: legacy.max_depth === undefined ? 3 : legacy.max_depth,
                };
            }
        } catch (_e) { }
    }

    const watchers = rawConfig.watchers ?? {};
    const indexCfg = { ...DEFAULT_INDEX_CFG, ...(rawConfig.index ?? {}) };

    return {
        rawConfig,
        indexCfg,
        selected: new Set(Array.isArray(watchers.paths) ? watchers.paths : []),
        excluded: new Set(Array.isArray(watchers.excludes) ? watchers.excludes : []),
        maxDepth: watchers.max_depth === undefined ? 3 : watchers.max_depth,
        respectGitignore: indexCfg.respect_gitignore !== false,
    };
}

export function saveConfigState(state) {
    const path = getConfigPath();
    GLib.mkdir_with_parents(GLib.path_get_dirname(path), 0o755);

    // Re-read on save so manual terminal/drag/ui edits aren't overwritten
    let latest = state.rawConfig ?? {};
    try {
        const [ok, bytes] = GLib.file_get_contents(path);
        if (ok)
            latest = JSON.parse(new TextDecoder().decode(bytes)) || latest;
    } catch (_e) { }

    latest.index = {
        ...(latest.index ?? {}),
        respect_gitignore: state.respectGitignore,
    };
    latest.watchers = {
        ...(latest.watchers ?? {}),
        paths: Array.from(state.selected).sort(),
        excludes: Array.from(state.excluded).sort(),
        max_depth: state.maxDepth,
    };

    state.rawConfig = latest;
    GLib.file_set_contents(path, JSON.stringify(latest, null, 2));
    return serializeStateSnapshot(
        state.selected,
        state.excluded,
        state.maxDepth,
        state.respectGitignore
    );
}

export function longestMatch(path, set) {
    let best = null;
    for (const p of set) {
        if (path === p || path.startsWith(p === '/' ? '/' : `${p}/`)) {
            if (!best || p.length > best.length)
                best = p;
        }
    }
    return best;
}

export function getDepthFrom(path, root) {
    if (path === root)
        return 0;
    const rel = root === '/' ? path.slice(1) : path.slice(root.length + 1);
    return rel ? rel.split('/').length : 0;
}

export function isEffectivelyWatched(path, state) {
    const ancRoot = longestMatch(path, state.selected);
    if (!ancRoot)
        return false;
    const ancExcl = longestMatch(path, state.excluded);
    if (ancExcl && ancExcl.length >= ancRoot.length)
        return false;
    if (state.maxDepth !== null && getDepthFrom(path, ancRoot) > state.maxDepth)
        return false;
    return true;
}

export function hasWatchedDescendant(path, state) {
    const prefix = path === '/' ? '/' : `${path}/`;
    for (const p of state.selected) {
        if (p.startsWith(prefix) && isEffectivelyWatched(p, state))
            return true;
    }
    return false;
}

export function hasParentRoot(path, selected) {
    for (const r of selected) {
        if (r !== path && path.startsWith(r === '/' ? '/' : `${r}/`))
            return true;
    }
    return false;
}
