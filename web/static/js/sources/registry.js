import { reportError } from '../core/event-bus.js';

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
        register('ncm', () => import('./ncm.js'));
        register('playlist', () => import('./playlist.js'));
        register('bili', () => import('./bilibili.js'));
    }
    return { register, get, run, list, resolve };
}
