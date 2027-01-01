import { reportError } from '../core/event-bus.js';

export function isBiliQuery(input) {
    return /(?:^|[^a-z0-9])(?:BV[a-z0-9]{10}|av\d{1,12})(?:[^a-z0-9]|$)|(?:www\.|m\.)?bilibili\.com\/video\/|b23\.tv\/[a-z0-9]+/i.test(input);
}

export function isPlaylistQuery(input) {
    return /music\.163\.com\/(?:#\/)?playlist\b|(?:^|\/)playlist\/\d+|playlist\?[^#\s]*id=\d+/i.test(input);
}

function plugin(path) {
    let retry = 0;
    return async () => {
        try { return await import(retry ? path + '?retry=' + retry : path); }
        catch (error) { retry++; throw error; }
    };
}

/**
 * A loader returns a module with createAdapter({api}) or an adapter directly.
 * detect(input, {selected, intent}) gives a positive score for a match.
 * search/resolve return media models. buildOrder returns {kind, body} for
 * queue.add or queue.importPlaylist. No plugin owns a room or performs writes.
 */
export function createSourceRegistry({ api, onError = console.error, defaults = true } = {}) {
    const entries = new Map();

    function register(id, load) {
        if (!id || entries.has(id) || typeof load !== 'function') throw new TypeError('Invalid source registration');
        const entry = { load, instance: null };
        entries.set(id, entry);
        return () => {
            if (entries.get(id) === entry) entries.delete(id);
        };
    }

    async function get(id) {
        const entry = entries.get(id);
        if (!entry) throw new RangeError('Unknown media source ' + id);
        if (!entry.instance) {
            entry.instance = Promise.resolve().then(entry.load).then(async module => {
                const adapter = module.createAdapter ? await module.createAdapter({ api }) : module;
                if (adapter?.id !== id || typeof adapter.detect !== 'function') {
                    throw new TypeError('Invalid media source ' + id);
                }
                return adapter;
            }).catch(error => {
                entry.instance = null;
                throw error;
            });
        }
        return entry.instance;
    }

    // An explicit operation always reports its own failure. Never submit a
    // failed source's order to another provider as a silent fallback.
    async function run(id, operation, ...args) {
        try {
            const adapter = await get(id);
            const value = await adapter[operation](...args);
            return { ok: true, value };
        } catch (error) {
            if (error?.kind !== 'aborted') reportError(onError, error, { id, operation });
            return { ok: false, error };
        }
    }

    async function resolve(input, options = {}) {
        // Resolve unambiguous input before loading any plugins. A failed
        // detector cannot make an explicit order eligible for another source.
        const target = isBiliQuery(input) ? 'bili' : isPlaylistQuery(input) ? 'playlist'
            : /music\.163\.com\/(?:#\/)?song\b|(?:^|\/)song\/\d+/i.test(input) ? 'ncm'
            : ['playlist', 'bili'].includes(options.selected) ? options.selected : null;
        if (target) {
            try { return await get(target); }
            catch (error) {
                reportError(onError, error, { id: target, operation: 'load' });
                const label = { playlist: '歌单', bili: 'B站', ncm: '网易云' }[target];
                throw new Error(label + '来源加载失败，请重试', { cause: error });
            }
        }
        const matches = await Promise.all([...entries.keys()].map(async id => {
            const result = await run(id, 'detect', input, { ...options });
            return result.ok && Number.isFinite(result.value) && result.value > 0
                ? { id, score: result.value } : null;
        }));
        const best = matches.filter(Boolean).sort((a, b) => b.score - a.score)[0];
        return best ? get(best.id) : null;
    }

    async function list() {
        const results = await Promise.all([...entries.keys()].map(async id => {
            try {
                const { label, capabilities } = await get(id);
                return { id, label, capabilities };
            } catch (error) {
                reportError(onError, error, { id, operation: 'load' });
                return null;
            }
        }));
        return results.filter(Boolean);
    }

    if (defaults) {
        register('ncm', plugin('./ncm.js'));
        register('playlist', plugin('./playlist.js'));
        register('bili', plugin('./bilibili.js'));
    }
    return { register, get, run, list, resolve };
}
