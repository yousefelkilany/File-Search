import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

function spawnAsync(argv, cwd = null) {
    try {
        if (cwd) {
            const launcher = Gio.SubprocessLauncher.new(Gio.SubprocessFlags.NONE);
            launcher.set_cwd(cwd);
            launcher.spawnv(argv);
        } else {
            Gio.Subprocess.new(argv, Gio.SubprocessFlags.NONE);
        }
        return true;
    } catch (e) {
        Main.notify('Fast File Search', `Failed to run ${argv[0]}: ${e.message}`);
        return false;
    }
}

function callManagerAction(method, path, onSuccess) {
    Gio.DBus.session.call(
        'org.local.FileSearch',
        '/org/local/FileSearch/SearchProvider',
        'org.local.FileSearch.Manager',
        method,
        new GLib.Variant('(s)', [path]),
        null,
        Gio.DBusCallFlags.NONE,
        5000,
        null,
        (conn, res) => {
            try {
                const [ok, errMsg] = conn.call_finish(res).deepUnpack();
                if (ok) {
                    onSuccess?.();
                } else {
                    Main.notify('Fast File Search', errMsg || `${method} failed.`);
                }
            } catch (e) {
                Main.notify('Fast File Search', `Service unavailable: ${e.message}`);
            }
        }
    );
}

export function copyPath(path) {
    St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, path);
    Main.notify('Fast File Search', `Copied: ${path}`);
}

export function dragFile(path) {
    callManagerAction('DragFile', path, () => Main.overview.hide());
}

export function showInFileManager(path) {
    let uri;
    try {
        uri = GLib.filename_to_uri(path, null);
    } catch (_e) {
        openContainingDir(path);
        return;
    }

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
                openContainingDir(path);
            }
        }
    );
}

function openContainingDir(path) {
    const dir = GLib.file_test(path, GLib.FileTest.IS_DIR) ? path : GLib.path_get_dirname(path);
    spawnAsync(['gio', 'open', dir]);
}

export function openTerminalInDir(path) {
    callManagerAction('OpenTerminal', path, () => Main.overview.hide());
}

export function openPath(path) {
    if (spawnAsync(['gio', 'open', path]))
        Main.overview.hide();
}

