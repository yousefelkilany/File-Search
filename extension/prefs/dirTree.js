import Gio from 'gi://Gio';
import GObject from 'gi://GObject';
import Gtk from 'gi://Gtk';

import {
    getDepthFrom,
    hasParentRoot,
    hasWatchedDescendant,
    isEffectivelyWatched,
    isSkippedDir,
    longestMatch,
} from './config.js';

const DirNode = GObject.registerClass({
    Properties: {
        name: GObject.ParamSpec.string('name', 'Name', 'Directory name', GObject.ParamFlags.READABLE, ''),
        path: GObject.ParamSpec.string('path', 'Path', 'Full path', GObject.ParamFlags.READABLE, ''),
    },
}, class DirNode extends GObject.Object {
    _init(name, path) {
        super._init();
        this._name = name;
        this._path = path;
    }

    get name() { return this._name; }
    get path() { return this._path; }
});

function listChildDirs(dirPath, indexCfg) {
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
    try {
        let info;
        while ((info = enumerator.next_file(null)) !== null) {
            if (info.get_file_type() !== Gio.FileType.DIRECTORY)
                continue;
            const name = info.get_name();
            const childPath = dirPath === '/' ? `/${name}` : `${dirPath}/${name}`;
            if (isSkippedDir(name, childPath, indexCfg))
                continue;
            children.push(new DirNode(name, childPath));
        }
    } catch (_e) {
    } finally {
        try { enumerator.close(null); } catch (_e) { }
    }

    if (children.length === 0)
        return null;

    children.sort((a, b) => a.name.localeCompare(b.name));
    const store = Gio.ListStore.new(DirNode);
    for (const child of children)
        store.append(child);
    return store;
}

export function createWatcherTree(state, onMutated) {
    const boundRows = new Set();

    const syncRow = row => {
        const { path, check, hint, pinBtn } = row;
        if (!path)
            return;

        row.updating = true;
        check.set_sensitive(true);
        if (isEffectivelyWatched(path, state)) {
            check.set_inconsistent(false);
            check.set_active(true);
            const ancRoot = longestMatch(path, state.selected);
            if (state.selected.has(path) && hasParentRoot(path, state.selected)) {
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
        } else if (hasWatchedDescendant(path, state)) {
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
            if (state.excluded.has(path)) {
                hint.set_text('excluded');
            } else {
                const ancRoot = longestMatch(path, state.selected);
                const ancExcl = longestMatch(path, state.excluded);
                const covered = ancRoot && (!ancExcl || ancRoot.length > ancExcl.length);
                hint.set_text(
                    covered && state.maxDepth !== null && getDepthFrom(path, ancRoot) > state.maxDepth
                        ? `beyond depth ${state.maxDepth}`
                        : ''
                );
            }
        }
        row.updating = false;
    };

    const refreshAllVisible = () => {
        for (const row of boundRows)
            syncRow(row);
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
        const hint = new Gtk.Label({ xalign: 1, css_classes: ['dim-label', 'caption'] });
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

        const row = { path: null, check, label, hint, pinBtn, expander, updating: false };
        listItem._state = row;

        pinBtn.connect('toggled', () => {
            if (row.updating || !row.path)
                return;
            if (pinBtn.get_active()) {
                state.excluded.delete(row.path);
                state.selected.add(row.path);
            } else {
                state.selected.delete(row.path);
            }
            refreshAllVisible();
            onMutated();
        });

        check.connect('toggled', () => {
            if (row.updating || !row.path)
                return;
            const p = row.path;
            const prefix = `${p}/`;
            if (check.get_active()) {
                for (const e of Array.from(state.excluded)) {
                    if (e === p || e.startsWith(prefix))
                        state.excluded.delete(e);
                }
                for (const s of Array.from(state.selected)) {
                    if (s.startsWith(prefix))
                        state.selected.delete(s);
                }
                if (!isEffectivelyWatched(p, state))
                    state.selected.add(p);
            } else {
                for (const s of Array.from(state.selected)) {
                    if (s === p || s.startsWith(prefix))
                        state.selected.delete(s);
                }
                for (const e of Array.from(state.excluded)) {
                    if (e.startsWith(prefix))
                        state.excluded.delete(e);
                }
                if (isEffectivelyWatched(p, state))
                    state.excluded.add(p);
            }
            refreshAllVisible();
            onMutated();
        });
    });

    factory.connect('bind', (_f, listItem) => {
        const row = listItem._state;
        const listRow = listItem.get_item();
        const node = listRow.get_item();
        row.expander.set_list_row(listRow);
        row.path = node.path;
        row.label.set_text(node.name);
        boundRows.add(row);
        syncRow(row);
    });

    factory.connect('unbind', (_f, listItem) => {
        const row = listItem._state;
        boundRows.delete(row);
        row.path = null;
    });

    const rootModel = listChildDirs('/', state.indexCfg) ?? Gio.ListStore.new(DirNode);
    const treeModel = Gtk.TreeListModel.new(
        rootModel,
        false,
        false,
        item => listChildDirs(item.path, state.indexCfg)
    );
    const listView = new Gtk.ListView({
        model: new Gtk.NoSelection({ model: treeModel }),
        factory,
    });

    const scrolled = new Gtk.ScrolledWindow({
        min_content_height: 400,
        vexpand: true,
        child: listView,
        css_classes: ['card'],
    });

    return { widget: scrolled, refreshAllVisible };
}