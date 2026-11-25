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

function openTerminalInDir(dir) {
    const candidates = ['ptyxis', 'kgx', 'gnome-terminal', 'x-terminal-emulator'];
    const term = candidates.find(cmd => GLib.find_program_in_path(cmd) !== null);
    if (!term) {
        Main.notify('Fast File Search', 'No supported terminal emulator found.');
        return;
    }

    const launcher = Gio.SubprocessLauncher.new(Gio.SubprocessFlags.NONE);
    launcher.set_cwd(dir);
    launcher.spawnv([term]);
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

                    menu.addAction('Open Location', () => {
                        if (GLib.find_program_in_path('nautilus')) {
                            Gio.Subprocess.new(
                                ['nautilus', '--select', path],
                                Gio.SubprocessFlags.NONE
                            );
                        } else {
                            const dir = GLib.file_test(path, GLib.FileTest.IS_DIR)
                                ? path
                                : GLib.path_get_dirname(path);
                            Gio.Subprocess.new(
                                ['gio', 'open', dir],
                                Gio.SubprocessFlags.NONE
                            );
                        }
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

                    this.connect('destroy', () => {
                        this.disconnect(pressId);
                        menu.destroy();
                    });
                };
            }
        );

        this._injectionManager.overrideMethod(
            Search.ListSearchResults.prototype,
            '_getMaxDisplayedResults',
            originalMethod => {
                return function () {
                    if (this.provider?.id === PROVIDER_ID)
                        return 15; // show up to 15 rows instead of 5
                    return originalMethod.call(this);
                };
            }
        );
    }

    disable() {
        this._injectionManager?.clear();
        this._injectionManager = null;
    }
}
