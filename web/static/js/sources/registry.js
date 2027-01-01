import { reportError } from '../core/event-bus.js';

export function isBiliQuery(input) {
    return /(?:^|[^a-z0-9])(?:BV[a-z0-9]{10}|av\d{1,12})(?:[^a-z0-9]|$)|(?:www\.|m\.)?bilibili\.com\/video\/|b23\.tv\/[a-z0-9]+/i.test(input);
}

export function isPlaylistQuery(input) {
    return /music\.163\.com\/(?:#\/)?playlist\b|(?:^|\/)playlist\/\d+|playlist\?[^#\s]*id=\d+/i.test(input);
}

function explicitSource(input) {
    if (isBiliQuery(input)) return 'bili';
    if (isPlaylistQuery(input)) return 'playlist';
    if (/music\.163\.com\/(?:#\/)?song\b|(?:^|\/)song(?:\/\d+|\?[^#\s]*\bid=\d+)/i.test(input)) return 'ncm';
    return null;
}

// ncm.resolve keeps an ID orderable even when songDetail returned no metadata.
function hasSongMetadata(track) {
    if (track?.kind !== 'track') return false;
    const title = track.title?.trim();
    const artist = track.artist?.trim();
    return (title && !/^歌曲\s*ID\s*\d+$/i.test(title)) || (artist && artist !== '未知歌手');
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
        const target = explicitSource(input) ??
            (['playlist', 'bili'].includes(options.selected) ? options.selected : null);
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

    async function searchAll(input, options = {}) {
        const query = input.trim();
        const { page = 1, signal } = options;
        if (signal?.aborted) return { ok: false, error: signal.reason };
        const source = explicitSource(query);
        if (source) {
            const result = await run(source, 'resolve', query, { ...options, page: 1 });
            return { source, ...result };
        }

        const numeric = /^\d{5,}$/.test(query);
        const requests = numeric
            ? [run('ncm', 'resolve', query, { ...options, page: 1 }), run('playlist', 'resolve', query, options)]
            : [run('ncm', 'search', query, options), run('bili', 'search', query, options)];
        // run() also represents adapter failures as fulfilled { ok: false } results.
        const [ncm, other] = (await Promise.allSettled(requests)).map(result =>
            result.status === 'fulfilled' ? result.value : { ok: false, error: result.reason });
        if (signal?.aborted) return { ok: false, error: signal.reason };
        if (!ncm.ok && !other.ok) return ncm;
        if (numeric) {
            if (other.ok && other.value?.kind === 'collection' && other.value.children?.length) {
                return { source: 'playlist', ...other };
            }
            if (ncm.ok && hasSongMetadata(ncm.value)) return { source: 'ncm', ...ncm };
            return { ok: false, error: new Error('未找到有效的歌单或歌曲') };
        }

        const ncmItems = ncm.ok ? ncm.value.items : [];
        const biliItems = other.ok ? other.value.items : [];
        const hasNext = Boolean((ncm.ok && ncm.value.hasNext) || (other.ok && other.value.hasNext));
        return {
            ok: true, source: 'all',
            value: { kind: 'aggregated', page, ncmItems, biliItems, items: [...ncmItems, ...biliItems], hasNext }
        };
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
    return { register, get, run, list, resolve, searchAll };
}
