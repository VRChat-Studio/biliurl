import { ncmTrack, ncmQueueItem } from '../api/media.js';
import { required, integer } from '../api/contracts.js';

function songId(input) {
    const match = input.match(/(?:[?&]id=|song\/)(\d+)/i) ?? input.match(/^(\d+)$/);
    return match && Number(match[1]) > 0 ? integer(Number(match[1]), 1) : null;
}

export function createAdapter({ api }) {
    const mapResult = (song, privilege) => ncmTrack(song, privilege, api.media.coverUrl);
    async function search(input, { page = 1, pageSize = 10, signal } = {}) {
        integer(page, 1);
        const data = await api.media.search(input, { limit: pageSize, offset: (page - 1) * pageSize, signal });
        return { kind: 'results', page, hasNext: data.songs.length >= pageSize,
            items: data.songs.map(song => mapResult(song)) };
    }

    async function resolve(input, options = {}) {
        const query = required(input, 'input');
        const id = songId(query);
        if (!id || (options.page ?? 1) !== 1) return search(query, options);
        let data;
        try {
            data = await api.media.songDetail(id, { signal: options.signal });
        } catch (error) {
            if (error.kind === 'aborted' || error.kind === 'rate_limited') throw error;
            // Keep the ID orderable even when metadata is unavailable.
        }
        return mapResult(data?.songs?.[0] ?? { id }, data?.privileges?.[0]);
    }

    function buildOrder(input, action = 'append') {
        if (typeof input !== 'string') {
            return { kind: 'add', body: { mode: action.replace(/^mv_/, ''), items: [ncmQueueItem(input, action)] } };
        }
        const query = required(input, 'query');
        return {
            kind: 'add', body: { source: 'auto', mode: action, query },
            async fallback(error, { signal } = {}) {
                if (error.status !== 400) throw error;
                const id = songId(query);
                const item = id ? { source: 'ncm', song_id: id }
                    : (await search(query, { pageSize: 1, signal })).items[0]?.sourceData;
                if (!item) throw new Error('未找到匹配歌曲');
                return { kind: 'add', body: { mode: action, items: [item] } };
            }
        };
    }

    return {
        id: 'ncm', label: '网易云音乐', capabilities: ['search', 'song', 'mv'],
        detect: input => input.trim() ? 10 : 0,
        search, resolve, mapResult, buildQueueItem: ncmQueueItem, buildOrder,
        describeTrack: item => ({
            title: item.title || '歌曲 ID ' + item.song_id,
            subtitle: [item.artist, item.album].filter(Boolean).join(' · '),
            badges: [item.source === 'ncm_mv' ? 'mv' : 'ncm']
        })
    };
}
