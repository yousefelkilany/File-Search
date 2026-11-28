import * as Search from 'resource:///org/gnome/shell/ui/search.js';
import { Extension, InjectionManager } from 'resource:///org/gnome/shell/extensions/extension.js';

import { attachLazyResultMenu } from './lib/menu.js';

const PROVIDER_ID = 'org.local.FileSearch.desktop';
const NO_RESULTS_ID = '__NO_RESULTS__';

export default class FileSearchMenuExtension extends Extension {
    enable() {
        this._cleanups = new Set();
        this._injectionManager = new InjectionManager();
        const cleanups = this._cleanups;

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

                    attachLazyResultMenu(this, path, cleanups);
                };
            }
        );
    }

    disable() {
        for (const cleanup of Array.from(this._cleanups ?? []))
            cleanup();
        this._cleanups = null;
        this._injectionManager?.clear();
        this._injectionManager = null;
    }
}