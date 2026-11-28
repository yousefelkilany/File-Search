import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';

import { PopupAnimation } from 'resource:///org/gnome/shell/ui/boxpointer.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import * as Search from 'resource:///org/gnome/shell/ui/search.js';
import { Extension, InjectionManager } from 'resource:///org/gnome/shell/extensions/extension.js';

const PROVIDER_ID = 'org.local.FileSearch.desktop';
const NO_RESULTS_ID = '__NO_RESULTS__';

function findTerminalInPath() {
    const candidates = ['ptyxis', 'kgx', 'gnome-terminal', 'x-terminal-emulator'];
    return candidates.find(cmd => GLib.find_program_in_path(cmd) !== null) || null;
}

function openTerminalInDir(dir) {
    const term = findTerminalInPath();
    if (!term) {
        Main.notify('Fast File Search', 'No supported terminal emulator found.');
        return;
    }

    const argsByTerm = {
        'ptyxis': ['ptyxis', '--new-window', '-d', dir],
        'kgx': ['kgx', '--working-directory', dir],
        'gnome-terminal': ['gnome-terminal', '--working-directory', dir],
    };

    if (argsByTerm[term]) {
        Gio.Subprocess.new(argsByTerm[term], Gio.SubprocessFlags.NONE);
    } else {
        const launcher = Gio.SubprocessLauncher.new(Gio.SubprocessFlags.NONE);
        launcher.set_cwd(dir);
        launcher.spawnv([term]);
    }
}

function findDragUtility() {
    const home = GLib.get_home_dir();
    const explicitPaths = [
        `${home}/.cargo/bin/ripdrag`,
        '/usr/local/bin/ripdrag',
        '/usr/bin/ripdrag',
        '/usr/local/bin/dragon-drop',
        '/usr/local/bin/dragon',
    ];
    for (const p of explicitPaths) {
        if (GLib.file_test(p, GLib.FileTest.IS_EXECUTABLE))
            return p;
    }
    const candidates = ['ripdrag', 'dragon-drop', 'dragon'];
    return candidates.find(cmd => GLib.find_program_in_path(cmd) !== null) || null;
}

function showInFileManager(path) {
    const uri = GLib.filename_to_uri(path, null);

    Gio.DBus.session.call(
        'org.freedesktop.FileManager1',
        '/org/freedesktop/FileManager1',
        'org.freedesktop.FileManager1',
        'ShowItems',
        new GLib.Variant('(ass)', [[uri], '']),
        null,
        Gio.DBusCallFlags.NONE,
        5000,
        null,
        (conn, res) => {
            try {
                conn.call_finish(res);
            } catch (_err) {
                const dir = GLib.file_test(path, GLib.FileTest.IS_DIR)
                    ? path
                    : GLib.path_get_dirname(path);
                Gio.Subprocess.new(['gio', 'open', dir], Gio.SubprocessFlags.NONE);
            }
        }
    );
}

export default class FileSearchMenuExtension extends Extension {
    enable() {
        this._injectionManager = new InjectionManager();

        this._injectionManager.overrideMethod(
            Search.ListSearchResult.prototype,
            '_init',
            originalMethod => {
                return function (provider, metaInfo, resultsView) {
                    originalMethod.call(this, provider, metaInfo, resultsView);

                    if (provider?.id !== PROVIDER_ID)
                        return;

                    const path = metaInfo?.id;
                    if (!path || path === NO_RESULTS_ID)
                        return;

                    const menu = new PopupMenu.PopupMenu(this, 0.5, St.Side.TOP);

                    // Prevent Down Arrow from toggling the menu
                    this.disconnectObject(menu);
                    this.connectObject('notify::mapped', () => {
                        if (!this.mapped)
                            menu.close();
                    }, menu);

                    Main.uiGroup.add_child(menu.actor);
                    menu.actor.hide();

                    const menuManager = new PopupMenu.PopupMenuManager(this);
                    menuManager.addMenu(menu);

                    menu.addAction('Copy Path', () => {
                        St.Clipboard.get_default().set_text(
                            St.ClipboardType.CLIPBOARD,
                            path
                        );
                        Main.notify('Fast File Search', `Copied: ${path}`);
                    });

                    menu.addAction('Drag File', () => {
                        const dragTool = findDragUtility();
                        if (!dragTool) {
                            Main.notify(
                                'Fast File Search',
                                'Drag tool not found. Install it: cargo install ripdrag'
                            );
                            return;
                        }
                        // -x exits automatically as soon as the file is dropped
                        Gio.Subprocess.new(
                            [dragTool, '-x', path],
                            Gio.SubprocessFlags.NONE
                        );
                        Main.overview.hide();
                    });

                    menu.addAction('Open Location', () => {
                        showInFileManager(path);
                        Main.overview.hide();
                    });

                    menu.addAction('Open in Terminal', () => {
                        const dir = GLib.file_test(path, GLib.FileTest.IS_DIR)
                            ? path
                            : GLib.path_get_dirname(path);
                        openTerminalInDir(dir);
                        Main.overview.hide();
                    });

                    menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

                    menu.addAction('Open', () => {
                        Gio.Subprocess.new(
                            ['gio', 'open', path],
                            Gio.SubprocessFlags.NONE
                        );
                        Main.overview.hide();
                    });

                    const pressId = this.connect('button-press-event', (_actor, event) => {
                        if (event.get_button() === Clutter.BUTTON_SECONDARY) {
                            this.fake_release?.();
                            menu.open(PopupAnimation.FULL);
                            return Clutter.EVENT_STOP;
                        }
                        return Clutter.EVENT_PROPAGATE;
                    });

                    const keyPressId = this.connect('key-press-event', (_actor, event) => {
                        const symbol = event.get_key_symbol();
                        const state = event.get_state();
                        const isMenuKey = symbol === Clutter.KEY_Menu;
                        const isShiftF10 = (state & Clutter.ModifierType.SHIFT_MASK) && (symbol === Clutter.KEY_F10);
                        if (isMenuKey || isShiftF10) {
                            menu.open(PopupAnimation.FULL);
                            return Clutter.EVENT_STOP;
                        }
                        return Clutter.EVENT_PROPAGATE;
                    });

                    this.connect('destroy', () => {
                        this.disconnect(pressId);
                        this.disconnect(keyPressId);
                        menu.destroy();
                    });
                };
            }
        );
    }

    disable() {
        this._injectionManager?.clear();
        this._injectionManager = null;
    }
}
