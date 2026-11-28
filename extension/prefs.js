import Adw from 'gi://Adw';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Gtk from 'gi://Gtk';

import { ExtensionPreferences } from 'resource:///org/gnome/Shell/Extensions/js/extensions/prefs.js';

const SKIP_DIRS = new Set([
    'proc', 'sys', 'dev', 'run', 'tmp', 'lost+found',
    '.git', '.Spotlight-V100', '.fseventsd', '.Trashes',
]);
const SKIP_DIRS_LOWER = new Set([
    '$recycle.bin', 'system volume information', '$winreagent', 'config.msi',
]);

function isSkippedDir(name) {
    return SKIP_DIRS.has(name) || SKIP_DIRS_LOWER.has(name.toLowerCase()) || name.startsWith('.Trash-');
}

function getWatchesConfigPath() {
    const cfgDir = GLib.get_user_config_dir();
    return GLib.build_filenamev([cfgDir, 'fast-file-search', 'watches.json']);
}

const DEPTH_OPTIONS = [
    { label: 'Depth 2', value: 2 },
    { label: 'Depth 3 (Recommended)', value: 3 },
    { label: 'Depth 4', value: 4 },
    { label: 'Depth 5', value: 5 },
    { label: 'Unlimited', value: null },
];

function loadWatchesConfig() {
    const path = getWatchesConfigPath();
    try {
        const [ok, bytes] = GLib.file_get_contents(path);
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

function saveWatchesConfig(pathsSet, excludesSet, maxDepth) {
    const path = getWatchesConfigPath();
    GLib.mkdir_with_parents(GLib.path_get_dirname(path), 0o755);
    const data = JSON.stringify({
        paths: Array.from(pathsSet).sort(),
        excludes: Array.from(excludesSet).sort(),
        max_depth: maxDepth,
    }, null, 2);
    GLib.file_set_contents(path, data);
}

const DirNode = GObject.registerClass({
    Properties: {
        'name': GObject.ParamSpec.string('name', 'Name', 'Directory name', GObject.ParamFlags.READABLE, ''),
        'path': GObject.ParamSpec.string('path', 'Path', 'Full path', GObject.ParamFlags.READABLE, ''),
    },
}, class DirNode extends GObject.Object {
    _init(name, path) {
        super._init();
        this._name = name;
        this._path = path;
    }

    get name() {
        return this._name;
    }

    get path() {
        return this._path;
    }
});

function listChildDirs(dirPath) {
    const dir = Gio.File.new_for_path(dirPath);
    let enumerator;
    try {
        enumerator = dir.enumerate_children(
            'standard::name,standard::type',
            Gio.FileQueryInfoFlags.NOFOLLOW_SYMLINKS,
            null
        );
    } catch (_e) {
        return null;
    }

    const children = [];
    let info;
    while ((info = enumerator.next_file(null)) !== null) {
        if (info.get_file_type() !== Gio.FileType.DIRECTORY)
            continue;
        const name = info.get_name();
        if (isSkippedDir(name))
            continue;
        const childPath = dirPath === '/' ? `/${name}` : `${dirPath}/${name}`;
        children.push(new DirNode(name, childPath));
    }
    enumerator.close(null);

    if (children.length === 0)
        return null;

    children.sort((a, b) => a.name.localeCompare(b.name));
    const store = Gio.ListStore.new(DirNode);
    for (const child of children)
        store.append(child);
    return store;
}

function callManagerDbus(method, callback) {
    Gio.DBus.session.call(
        'org.local.FileSearch',
        '/org/local/FileSearch/SearchProvider',
        'org.local.FileSearch.Manager',
        method,
        null,
        null,
        Gio.DBusCallFlags.NONE,
        30000,
        null,
        (conn, res) => {
            try {
                const variant = conn.call_finish(res);
                callback(null, variant.deepUnpack());
            } catch (e) {
                callback(e, null);
            }
        }
    );
}

export default class FileSearchPreferences extends ExtensionPreferences {
    fillPreferencesWindow(window) {

        window.set_default_size(640, 700);

        const boundRows = new Set();

        const page = new Adw.PreferencesPage({
            title: 'Watchers',
            icon_name: 'folder-saved-search-symbolic',
        });

        const statusGroup = new Adw.PreferencesGroup({
            title: 'Live Directory Watchers',
            description: 'Checked folders are watched recursively (respecting .fd/ignore and .git).',
        });

        const statusRow = new Adw.ActionRow({
            title: 'Active Kernel Watches',
            subtitle: 'Querying daemon…',
        });

        const applyBtn = new Gtk.Button({
            label: 'Apply & Reload',
            valign: Gtk.Align.CENTER,
            css_classes: ['suggested-action'],
        });
        statusRow.add_suffix(applyBtn);
        statusGroup.add(statusRow);

        let { paths: selected, excludes: excluded, maxDepth } = loadWatchesConfig();

        const depthRow = new Adw.ComboRow({
            title: 'Watch Depth Limit',
            subtitle: 'Subfolder levels watched inside each checked directory',
            model: new Gtk.StringList({ strings: DEPTH_OPTIONS.map(o => o.label) }),
        });
        const initialIdx = DEPTH_OPTIONS.findIndex(o => o.value === maxDepth);
        depthRow.set_selected(initialIdx >= 0 ? initialIdx : 1);
        statusGroup.add(depthRow);

        page.add(statusGroup);

        let pollId = 0;
        const stopPolling = () => {
            if (pollId) {
                GLib.source_remove(pollId);
                pollId = 0;
            }
        };
        window.connect('close-request', () => {
            stopPolling();
            return false;
        });

        const updateStatusLabel = () => {
            callManagerDbus('GetWatchStatus', (err, vals) => {
                if (err) {
                    statusRow.set_subtitle('Daemon not running (restart file-search-provider.service)');
                    applyBtn.set_sensitive(true);
                    stopPolling();
                    return;
                }
                const [active, limit, reloading] = vals;
                if (reloading) {
                    statusRow.set_subtitle(
                        `Applying watches… (${active.toLocaleString()} / ${limit.toLocaleString()} so far)`
                    );
                } else {
                    statusRow.set_subtitle(
                        `${active.toLocaleString()} / ${limit.toLocaleString()} kernel inotify watches in use`
                    );
                    applyBtn.set_sensitive(true);
                    stopPolling();
                }
            });
        };
        updateStatusLabel();

        applyBtn.connect('clicked', () => {
            applyBtn.set_sensitive(false);
            statusRow.set_subtitle('Starting watch reload…');
            saveWatchesConfig(selected, excluded, maxDepth);
            callManagerDbus('ReloadWatches', err => {
                if (err) {
                    applyBtn.set_sensitive(true);
                    statusRow.set_subtitle('Saved watches.json, but D-Bus ReloadWatches failed');
                    return;
                }
                stopPolling();
                pollId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 400, () => {
                    updateStatusLabel();
                    return GLib.SOURCE_CONTINUE;
                });
            });
        });

        const treeGroup = new Adw.PreferencesGroup({
            title: 'Watched Directories',
        });

        const rootModel = listChildDirs('/') ?? Gio.ListStore.new(DirNode);
        const treeModel = Gtk.TreeListModel.new(
            rootModel,
            false,
            false,
            item => listChildDirs(item.path)
        );

        const longestMatch = (path, set) => {
            let best = null;
            for (const p of set) {
                if (path === p || path.startsWith(p === '/' ? '/' : `${p}/`)) {
                    if (!best || p.length > best.length)
                        best = p;
                }
            }
            return best;
        };

        const getDepthFrom = (path, root) => {
            if (path === root)
                return 0;
            const rel = root === '/' ? path.slice(1) : path.slice(root.length + 1);
            return rel ? rel.split('/').length : 0;
        };

        const isEffectivelyWatched = path => {
            const ancRoot = longestMatch(path, selected);
            if (!ancRoot)
                return false;
            const ancExcl = longestMatch(path, excluded);
            if (ancExcl && ancExcl.length >= ancRoot.length)
                return false;
            if (maxDepth !== null && getDepthFrom(path, ancRoot) > maxDepth)
                return false;
            return true;
        };

        const hasWatchedDescendant = path => {
            const prefix = path === '/' ? '/' : `${path}/`;
            for (const p of selected) {
                if (p.startsWith(prefix) && isEffectivelyWatched(p))
                    return true;
            }
            return false;
        };

        const hasParentRoot = path => {
            for (const r of selected) {
                if (r !== path && path.startsWith(r === '/' ? '/' : `${r}/`))
                    return true;
            }
            return false;
        };

        const syncRowWidget = state => {
            const { path, check, hint, pinBtn } = state;
            if (!path)
                return;

            state.updating = true;
            check.set_sensitive(true);
            if (isEffectivelyWatched(path)) {
                check.set_inconsistent(false);
                check.set_active(true);
                const ancRoot = longestMatch(path, selected);
                if (selected.has(path) && hasParentRoot(path)) {
                    pinBtn.set_visible(true);
                    pinBtn.set_active(true);
                    hint.set_text('pinned root');
                } else if (ancRoot && ancRoot !== path) {
                    pinBtn.set_visible(true);
                    pinBtn.set_active(false);
                    hint.set_text(`via ${ancRoot}`);
                } else {
                    pinBtn.set_visible(false);
                    pinBtn.set_active(false);
                    hint.set_text('');
                }
            } else if (hasWatchedDescendant(path)) {
                check.set_active(false);
                check.set_inconsistent(true);
                pinBtn.set_visible(false);
                pinBtn.set_active(false);
                hint.set_text('partial');
            } else {
                check.set_inconsistent(false);
                check.set_active(false);
                pinBtn.set_visible(false);
                pinBtn.set_active(false);
                if (excluded.has(path)) {
                    hint.set_text('excluded');
                } else {
                    const ancRoot = longestMatch(path, selected);
                    const ancExcl = longestMatch(path, excluded);
                    const coveredByRoot = ancRoot && (!ancExcl || ancRoot.length > ancExcl.length);
                    if (coveredByRoot && maxDepth !== null && getDepthFrom(path, ancRoot) > maxDepth)
                        hint.set_text(`beyond depth ${maxDepth}`);
                    else
                        hint.set_text('');
                }
            }
            state.updating = false;
        };

        const refreshAllVisible = () => {
            for (const state of boundRows)
                syncRowWidget(state);
        };

        depthRow.connect('notify::selected', () => {
            maxDepth = DEPTH_OPTIONS[depthRow.get_selected()]?.value ?? 3;
            refreshAllVisible();
        });

        const factory = new Gtk.SignalListItemFactory();
        factory.connect('setup', (_f, listItem) => {
            const expander = new Gtk.TreeExpander();
            const rowBox = new Gtk.Box({
                orientation: Gtk.Orientation.HORIZONTAL,
                spacing: 8,
                margin_top: 4,
                margin_bottom: 4,
            });
            const check = new Gtk.CheckButton();
            const icon = new Gtk.Image({ icon_name: 'folder-symbolic' });
            const label = new Gtk.Label({ xalign: 0, hexpand: true });
            const hint = new Gtk.Label({
                xalign: 1,
                css_classes: ['dim-label', 'caption'],
            });

            const pinBtn = new Gtk.ToggleButton({
                icon_name: 'view-pin-symbolic',
                tooltip_text: 'Pin as watch root (reset depth limit from here)',
                css_classes: ['flat', 'circular'],
                valign: Gtk.Align.CENTER,
                visible: false,
            });

            rowBox.append(check);
            rowBox.append(icon);
            rowBox.append(label);
            rowBox.append(hint);
            rowBox.append(pinBtn);
            expander.set_child(rowBox);
            listItem.set_child(expander);

            const state = { path: null, check, label, hint, pinBtn, expander, updating: false };
            listItem._state = state;

            pinBtn.connect('toggled', () => {
                if (state.updating || !state.path)
                    return;
                const p = state.path;
                if (pinBtn.get_active()) {
                    excluded.delete(p);
                    selected.add(p);
                } else {
                    selected.delete(p);
                }
                refreshAllVisible();
            });

            check.connect('toggled', () => {
                if (state.updating || !state.path)
                    return;
                const p = state.path;
                const prefix = `${p}/`;
                if (check.get_active()) {
                    for (const e of Array.from(excluded)) {
                        if (e === p || e.startsWith(prefix))
                            excluded.delete(e);
                    }
                    for (const s of Array.from(selected)) {
                        if (s.startsWith(prefix))
                            selected.delete(s);
                    }
                    if (!isEffectivelyWatched(p))
                        selected.add(p);
                } else {
                    for (const s of Array.from(selected)) {
                        if (s === p || s.startsWith(prefix))
                            selected.delete(s);
                    }
                    for (const e of Array.from(excluded)) {
                        if (e.startsWith(prefix))
                            excluded.delete(e);
                    }
                    if (isEffectivelyWatched(p))
                        excluded.add(p);
                }
                refreshAllVisible();
            });
        });

        factory.connect('bind', (_f, listItem) => {
            const state = listItem._state;
            const listRow = listItem.get_item();
            const node = listRow.get_item();
            state.expander.set_list_row(listRow);
            state.path = node.path;
            state.label.set_text(node.name);
            boundRows.add(state);
            syncRowWidget(state);
        });

        factory.connect('unbind', (_f, listItem) => {
            const state = listItem._state;
            boundRows.delete(state);
            state.path = null;
        });

        const selection = new Gtk.NoSelection({ model: treeModel });
        const listView = new Gtk.ListView({
            model: selection,
            factory,
        });

        const scrolled = new Gtk.ScrolledWindow({
            min_content_height: 440,
            vexpand: true,
            child: listView,
            css_classes: ['card'],
        });

        treeGroup.add(scrolled);
        page.add(treeGroup);
        window.add(page);
    }
}