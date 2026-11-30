import Adw from 'gi://Adw';
import GLib from 'gi://GLib';
import Gtk from 'gi://Gtk';
import { ExtensionPreferences } from 'resource:///org/gnome/Shell/Extensions/js/extensions/prefs.js';

import {
    DEPTH_OPTIONS,
    loadConfigState,
    openConfigFile,
    openIgnoreFile,
    saveConfigState,
    serializeStateSnapshot,
} from './prefs/config.js';
import { callManagerDbus } from './prefs/dbus.js';
import { createWatcherTree } from './prefs/dirTree.js';

function formatRelativeTime(unixSecs) {
    if (!unixSecs)
        return 'never';
    const diff = Math.max(0, Math.floor(Date.now() / 1000) - unixSecs);
    if (diff < 60)
        return 'just now';
    if (diff < 3600)
        return `${Math.floor(diff / 60)}m ago`;
    if (diff < 86400)
        return `${Math.floor(diff / 3600)}h ago`;
    return `${Math.floor(diff / 86400)}d ago`;
}

export default class FileSearchPreferences extends ExtensionPreferences {
    fillPreferencesWindow(window) {
        window.set_default_size(640, 780);

        const state = loadConfigState();
        let savedSnapshot = serializeStateSnapshot(
            state.selected,
            state.excluded,
            state.maxDepth,
            state.respectGitignore
        );

        const page = new Adw.PreferencesPage({
            title: 'Search & Watchers',
            icon_name: 'folder-saved-search-symbolic',
        });

        // --- Search Index Group ---
        const indexGroup = new Adw.PreferencesGroup({ title: 'Search Index' });
        const indexRow = new Adw.ActionRow({
            title: 'Indexed Files',
            subtitle: 'Querying daemon…',
        });
        const rebuildBtn = new Gtk.Button({
            label: 'Rebuild Index',
            valign: Gtk.Align.CENTER,
        });
        indexRow.add_suffix(rebuildBtn);
        indexGroup.add(indexRow);

        const gitignoreRow = new Adw.SwitchRow({
            title: 'Respect .gitignore Files',
            subtitle: 'Skip gitignored paths in both index scans and live watchers',
            active: state.respectGitignore,
        });
        indexGroup.add(gitignoreRow);

        const ignoreRow = new Adw.ActionRow({
            title: 'Ignore Patterns',
            subtitle: '~/.config/fast-file-search/ignore (.gitignore syntax)',
            activatable: true,
        });
        ignoreRow.add_suffix(new Gtk.Image({ icon_name: 'document-edit-symbolic' }));
        ignoreRow.connect('activated', () => {
            try { openIgnoreFile(); } catch (_e) { }
        });
        indexGroup.add(ignoreRow);

        const configRow = new Adw.ActionRow({
            title: 'Advanced Configuration',
            subtitle: '~/.config/fast-file-search/config.json (terminals, drag, intervals)',
            activatable: true,
        });
        configRow.add_suffix(new Gtk.Image({ icon_name: 'preferences-system-symbolic' }));
        configRow.connect('activated', () => {
            try { openConfigFile(); } catch (_e) { }
        });
        indexGroup.add(configRow);
        page.add(indexGroup);

        // --- Live Watchers Group ---
        const statusGroup = new Adw.PreferencesGroup({
            title: 'Live Directory Watchers',
            description: 'Checked folders are watched recursively (respecting ignore rules).',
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

        const depthRow = new Adw.ComboRow({
            title: 'Watch Depth Limit',
            subtitle: 'Subfolder levels watched inside each checked directory',
            model: new Gtk.StringList({ strings: DEPTH_OPTIONS.map(o => o.label) }),
        });
        const initialIdx = DEPTH_OPTIONS.findIndex(o => o.value === state.maxDepth);
        depthRow.set_selected(initialIdx >= 0 ? initialIdx : 1);
        statusGroup.add(depthRow);
        page.add(statusGroup);

        // --- Polling & Actions ---
        let watchPollId = 0;
        let indexPollId = 0;
        const stopWatchPoll = () => {
            if (watchPollId) { GLib.source_remove(watchPollId); watchPollId = 0; }
        };
        const stopIndexPoll = () => {
            if (indexPollId) { GLib.source_remove(indexPollId); indexPollId = 0; }
        };
        window.connect('close-request', () => {
            stopWatchPoll();
            stopIndexPoll();
            return false;
        });

        const isDirty = () =>
            serializeStateSnapshot(
                state.selected,
                state.excluded,
                state.maxDepth,
                state.respectGitignore
            ) !== savedSnapshot;

        const updateApplyBadge = () => {
            applyBtn.set_label(isDirty() ? 'Apply & Reload*' : 'Apply & Reload');
        };

        const refreshIndexStats = async () => {
            try {
                const [entries, dirs, lastTs, scanMs, indexing] = await callManagerDbus('GetIndexStats');
                if (indexing) {
                    indexRow.set_subtitle(
                        `Rebuilding full index… (${entries.toLocaleString()} entries currently searchable)`
                    );
                    rebuildBtn.set_sensitive(false);
                    if (!indexPollId) {
                        indexPollId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 1000, () => {
                            refreshIndexStats();
                            return GLib.SOURCE_CONTINUE;
                        });
                    }
                } else {
                    const sourceNote = scanMs > 0
                        ? `${(scanMs / 1000).toFixed(1)}s scan`
                        : 'loaded from cache';
                    indexRow.set_subtitle(
                        `${entries.toLocaleString()} entries (${dirs.toLocaleString()} dirs) • updated ${formatRelativeTime(lastTs)} (${sourceNote})`
                    );
                    rebuildBtn.set_sensitive(true);
                    stopIndexPoll();
                }
            } catch (_e) {
                indexRow.set_subtitle('Daemon not running');
                rebuildBtn.set_sensitive(false);
                stopIndexPoll();
            }
        };

        const refreshWatchStatus = async () => {
            try {
                const [active, limit, reloading] = await callManagerDbus('GetWatchStatus');
                if (reloading) {
                    statusRow.set_subtitle(
                        `Applying watches… (${active.toLocaleString()} / ${limit.toLocaleString()} so far)`
                    );
                } else {
                    const dirtyNote = isDirty() ? ' • unsaved changes' : '';
                    statusRow.set_subtitle(
                        `${active.toLocaleString()} / ${limit.toLocaleString()} kernel inotify watches in use${dirtyNote}`
                    );
                    applyBtn.set_sensitive(true);
                    stopWatchPoll();
                }
            } catch (_e) {
                statusRow.set_subtitle('Daemon not running (restart file-search-provider.service)');
                applyBtn.set_sensitive(true);
                stopWatchPoll();
            }
        };

        rebuildBtn.connect('clicked', async () => {
            rebuildBtn.set_sensitive(false);
            if (isDirty()) {
                savedSnapshot = saveConfigState(state);
                updateApplyBadge();
            }
            try {
                await callManagerDbus('RebuildIndex');
                refreshIndexStats();
            } catch (_e) {
                rebuildBtn.set_sensitive(true);
            }
        });

        applyBtn.connect('clicked', async () => {
            applyBtn.set_sensitive(false);
            statusRow.set_subtitle('Starting config & watch reload…');
            savedSnapshot = saveConfigState(state);
            updateApplyBadge();
            try {
                await callManagerDbus('ReloadConfig');
                stopWatchPoll();
                watchPollId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 400, () => {
                    refreshWatchStatus();
                    return GLib.SOURCE_CONTINUE;
                });
            } catch (_e) {
                applyBtn.set_sensitive(true);
                statusRow.set_subtitle('Saved config.json, but D-Bus ReloadConfig failed');
            }
        });

        // --- Directory Tree Group ---
        const treeGroup = new Adw.PreferencesGroup({ title: 'Watched Directories' });
        const { widget: treeWidget, refreshAllVisible } = createWatcherTree(state, () => {
            updateApplyBadge();
            refreshWatchStatus();
        });
        treeGroup.add(treeWidget);
        page.add(treeGroup);

        depthRow.connect('notify::selected', () => {
            state.maxDepth = DEPTH_OPTIONS[depthRow.get_selected()]?.value ?? 3;
            refreshAllVisible();
            updateApplyBadge();
            refreshWatchStatus();
        });

        gitignoreRow.connect('notify::active', () => {
            state.respectGitignore = gitignoreRow.get_active();
            updateApplyBadge();
            refreshWatchStatus();
        });

        window.add(page);
        refreshIndexStats();
        refreshWatchStatus();
    }
}
