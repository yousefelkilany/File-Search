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

function loadWatchesSet() {
    const path = getWatchesConfigPath();
    try {
        const [ok, bytes] = GLib.file_get_contents(path);
        if (ok) {
            const text = new TextDecoder().decode(bytes);
            const parsed = JSON.parse(text);
            if (Array.isArray(parsed.paths))
                return new Set(parsed.paths.filter(p => typeof p === 'string'));
        }
    } catch (_e) {
        // Fall through to empty set
    }
    return new Set();
}

function saveWatchesSet(set) {
    const path = getWatchesConfigPath();
    GLib.mkdir_with_parents(GLib.path_get_dirname(path), 0o755);
    const data = JSON.stringify({ paths: Array.from(set).sort() }, null, 2);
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

        const selected = loadWatchesSet();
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
        page.add(statusGroup);

        const updateStatusLabel = () => {
            callManagerDbus('GetWatchStatus', (err, vals) => {
                if (err) {
                    statusRow.set_subtitle('Daemon not running (restart file-search-provider.service)');
                    return;
                }
                const [active, limit] = vals;
                statusRow.set_subtitle(
                    `${active.toLocaleString()} / ${limit.toLocaleString()} kernel inotify watches in use`
                );
            });
        };
        updateStatusLabel();

        applyBtn.connect('clicked', () => {
            applyBtn.set_sensitive(false);
            statusRow.set_subtitle('Applying watches…');
            saveWatchesSet(selected);
            callManagerDbus('ReloadWatches', err => {
                applyBtn.set_sensitive(true);
                if (err) {
                    statusRow.set_subtitle('Saved watches.json, but D-Bus ReloadWatches failed');
                    return;
                }
                updateStatusLabel();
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

        const hasSelectedAncestor = path => {
            for (const p of selected) {
                if (path !== p && path.startsWith(p === '/' ? '/' : `${p}/`))
                    return p;
            }
            return null;
        };

        const hasSelectedDescendant = path => {
            const prefix = path === '/' ? '/' : `${path}/`;
            for (const p of selected) {
                if (p.startsWith(prefix))
                    return true;
            }
            return false;
        };

        const syncRowWidget = state => {
            const { path, check, hint } = state;
            if (!path)
                return;

            state.updating = true;
            const ancestor = hasSelectedAncestor(path);
            if (ancestor) {
                check.set_inconsistent(false);
                check.set_active(true);
                check.set_sensitive(false);
                hint.set_text(`via ${ancestor}`);
            } else if (selected.has(path)) {
                check.set_inconsistent(false);
                check.set_active(true);
                check.set_sensitive(true);
                hint.set_text('');
            } else if (hasSelectedDescendant(path)) {
                check.set_active(false);
                check.set_inconsistent(true);
                check.set_sensitive(true);
                hint.set_text('partial');
            } else {
                check.set_inconsistent(false);
                check.set_active(false);
                check.set_sensitive(true);
                hint.set_text('');
            }
            state.updating = false;
        };

        const refreshAllVisible = () => {
            for (const state of boundRows)
                syncRowWidget(state);
        };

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

            rowBox.append(check);
            rowBox.append(icon);
            rowBox.append(label);
            rowBox.append(hint);
            expander.set_child(rowBox);
            listItem.set_child(expander);

            const state = { path: null, check, label, hint, expander, updating: false };
            listItem._state = state;

            check.connect('toggled', () => {
                if (state.updating || !state.path)
                    return;
                const p = state.path;
                if (check.get_active()) {
                    const prefix = `${p}/`;
                    for (const existing of Array.from(selected)) {
                        if (existing.startsWith(prefix))
                            selected.delete(existing);
                    }
                    selected.add(p);
                } else {
                    selected.delete(p);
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