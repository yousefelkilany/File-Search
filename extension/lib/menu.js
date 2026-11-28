import Clutter from 'gi://Clutter';
import St from 'gi://St';
import { PopupAnimation } from 'resource:///org/gnome/shell/ui/boxpointer.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

import { copyPath, dragFile, openPath, openTerminalInDir, showInFileManager } from './actions.js';

export function attachLazyResultMenu(actor, path, activeCleanups) {
    let menu = null;
    let menuManager = null;
    let disposed = false;

    const ensureMenu = () => {
        if (menu)
            return menu;

        menu = new PopupMenu.PopupMenu(actor, 0.5, St.Side.TOP);
        // Prevent Down Arrow on the result actor from toggling the menu
        actor.disconnectObject(menu);
        actor.connectObject('notify::mapped', () => {
            if (!actor.mapped)
                menu?.close();
        }, menu);

        Main.uiGroup.add_child(menu.actor);
        menu.actor.hide();

        menuManager = new PopupMenu.PopupMenuManager(actor);
        menuManager.addMenu(menu);

        menu.addAction('Copy Path', () => copyPath(path));
        menu.addAction('Drag File', () => dragFile(path));
        menu.addAction('Open Location', () => {
            showInFileManager(path);
            Main.overview.hide();
        });
        menu.addAction('Open in Terminal', () => openTerminalInDir(path));
        menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        menu.addAction('Open', () => openPath(path));

        return menu;
    };

    const pressId = actor.connect('button-press-event', (_a, event) => {
        if (event.get_button() === Clutter.BUTTON_SECONDARY) {
            actor.fake_release?.();
            ensureMenu().open(PopupAnimation.FULL);
            return Clutter.EVENT_STOP;
        }
        return Clutter.EVENT_PROPAGATE;
    });

    const keyPressId = actor.connect('key-press-event', (_a, event) => {
        const symbol = event.get_key_symbol();
        const state = event.get_state();
        const isMenuKey = symbol === Clutter.KEY_Menu;
        const isShiftF10 =
            (state & Clutter.ModifierType.SHIFT_MASK) && symbol === Clutter.KEY_F10;
        if (isMenuKey || isShiftF10) {
            ensureMenu().open(PopupAnimation.FULL);
            return Clutter.EVENT_STOP;
        }
        return Clutter.EVENT_PROPAGATE;
    });

    const cleanup = () => {
        if (disposed)
            return;
        disposed = true;
        activeCleanups.delete(cleanup);
        actor.disconnect(pressId);
        actor.disconnect(keyPressId);
        actor.disconnect(destroyId);
        if (menu) {
            actor.disconnectObject(menu);
            menuManager?.removeMenu(menu);
            menu.destroy();
            menu = null;
            menuManager = null;
        }
    };

    const destroyId = actor.connect('destroy', cleanup);
    activeCleanups.add(cleanup);
}