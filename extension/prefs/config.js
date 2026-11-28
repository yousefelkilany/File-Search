import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

const SKIP_DIRS = new Set([
    'proc', 'sys', 'dev', 'run', 'tmp', 'lost+found',
    '.git', '.Spotlight-V100', '.fseventsd', '.Trashes',
]);
const SKIP_DIRS_LOWER = new Set([
    '$recycle.bin', 'system volume information', '$winreagent', 'config.msi',
]);

export const DEPTH_OPTIONS = [
    { label: 'Depth 2', value: 2 },
    { label: 'Depth 3 (Recommended)', value: 3 },
    { label: 'Depth 4', value: 4 },
    { label: 'Depth 5', value: 5 },
    { label: 'Unlimited', value: null },
];

export function isSkippedDir(name) {
    return SKIP_DIRS.has(name) || SKIP_DIRS_LOWER.has(name.toLowerCase()) || name.startsWith('.Trash-');
}

export function getWatchesConfigPath() {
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

export function serializeConfig(pathsSet, excludesSet, maxDepth) {
    return JSON.stringify({
        paths: Array.from(pathsSet).sort(),
        excludes: Array.from(excludesSet).sort(),
        max_depth: maxDepth,
    }, null, 2);
}

export function loadWatchesConfig() {
    try {
        const [ok, bytes] = GLib.file_get_contents(getWatchesConfigPath());
        if (ok) {
            const parsed = JSON.parse(new TextDecoder().decode(bytes));
            return {
                paths: new Set(Array.isArray(parsed.paths) ? parsed.paths : []),
                excludes: new Set(Array.isArray(parsed.excludes) ? parsed.excludes : []),
                maxDepth: parsed.max_depth === undefined ? 3 : parsed.max_depth,
            };
        }
    } catch (_e) { }
    return { paths: new Set(), excludes: new Set(), maxDepth: 3 };
}

export function saveWatchesConfig(pathsSet, excludesSet, maxDepth) {
    const path = getWatchesConfigPath();
    GLib.mkdir_with_parents(GLib.path_get_dirname(path), 0o755);
    const data = serializeConfig(pathsSet, excludesSet, maxDepth);
    GLib.file_set_contents(path, data);
    return data;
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