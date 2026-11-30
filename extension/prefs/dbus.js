import Gio from 'gi://Gio';

export function callManagerDbus(method, paramsVariant = null) {
    return new Promise((resolve, reject) => {
        Gio.DBus.session.call(
            'org.local.FileSearch',
            '/org/local/FileSearch/SearchProvider',
            'org.local.FileSearch.Manager',
            method,
            paramsVariant,
            null,
            Gio.DBusCallFlags.NONE,
            30000,
            null,
            (conn, res) => {
                try {
                    resolve(conn.call_finish(res).deepUnpack());
                } catch (e) {
                    reject(e);
                }
            }
        );
    });
}
