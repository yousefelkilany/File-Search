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

function findTerminal() {
    const candidates = ['ptyxis', 'kgx', 'gnome-terminal', 'x-terminal-emulator'];
    return candidates.find(cmd => GLib.find_program_in_path(cmd) !== null) || null;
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
    return ['ripdrag', 'dragon-drop', 'dragon'].find(
        cmd => GLib.find_program_in_path(cmd) !== null
    ) || null;
}

export function copyPath(path) {
    St.Clipboard.get_default().set_text(St.ClipboardType.CLIPBOARD, path);
    Main.notify('Fast File Search', `Copied: ${path}`);
}

export function dragFile(path) {
    const dragTool = findDragUtility();
    if (!dragTool) {
        Main.notify('Fast File Search', 'Drag tool not found. Install it: cargo install ripdrag');
        return;
    }
    if (spawnAsync([dragTool, '-x', path]))
        Main.overview.hide();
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
    const dir = GLib.file_test(path, GLib.FileTest.IS_DIR) ? path : GLib.path_get_dirname(path);
    const term = findTerminal();
    if (!term) {
        Main.notify('Fast File Search', 'No supported terminal emulator found.');
        return;
    }
    const argsByTerm = {
        ptyxis: ['ptyxis', '--new-window', '-d', dir],
        kgx: ['kgx', '--working-directory', dir],
        'gnome-terminal': ['gnome-terminal', '--working-directory', dir],
    };
    const ok = argsByTerm[term] ? spawnAsync(argsByTerm[term]) : spawnAsync([term], dir);
    if (ok)
        Main.overview.hide();
}

export function openPath(path) {
    if (spawnAsync(['gio', 'open', path]))
        Main.overview.hide();
}