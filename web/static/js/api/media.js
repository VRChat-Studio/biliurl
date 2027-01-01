import { expect, integer, required, send, success } from './contracts.js';
import { safeImageUrl } from '../core/dom.js';

// Common wire format for the three NCM responses. Neither source plugin has
// to load the other plugin to decode a track or construct an MV queue item.
export function ncmTrack(song, privilege, coverUrl) {
    const id = integer(Number(song.id), 1);
    const title = song.name || '歌曲 ID ' + id;
    const artist = song.artist || song.ar?.map(a => a.name).filter(Boolean).join(', ') || '未知歌手';
    const album = song.album || song.al?.name || '';
    const picUrl = song.picUrl || song.al?.picUrl || '';
    const durationMs = Number(song.duration ?? song.dt ?? 0);
    const mvId = Number(song.mvId || song.mv || 0);
    const st = Number(privilege?.st ?? song.privilege?.st ?? song.st ?? 0);
    const isGrey = Boolean(song.isGrey || st < 0 || song.noCopyrightRcmd);
    const badges = [];
    if (isGrey) badges.push('unblock');
    if (Number(song.fee) === 1) badges.push('vip');
    if (mvId > 0) badges.push('mv');
    const actions = ['append', 'play_next', 'play_now'];
    if (mvId > 0) actions.push('mv_append', 'mv_play_now');
    return {
        kind: 'track', source: 'ncm', id, title, artist, album, durationMs, mvId, isGrey, st,
        subtitle: [artist, album].filter(Boolean).join(' · '), badges, actions,
        cover: coverUrl(id, { picUrl, size: '60y60' }),
        sourceData: { source: 'ncm', song_id: id, title, artist, album,
            duration_ms: durationMs, pic_url: safeImageUrl(picUrl) }
    };
}

export function ncmQueueItem(track, action = 'append') {
    if (!track.actions.includes(action)) throw new TypeError('Invalid song action');
    if (action.startsWith('mv_')) {
        return { ...track.sourceData, source: 'ncm_mv', mv_id: integer(track.mvId, 1) };
    }
    return { ...track.sourceData };
}

export function createMediaApi(http, coverResolver) {
    return {
        async search(keywords, { limit = 10, offset = 0, ...options } = {}) {
            const query = { keywords: required(keywords, 'keywords'), limit: integer(limit, 1), offset: integer(offset) };
            const data = success(await send(http, '/search', options, { query }));
            return expect(data, Array.isArray(data.songs), 'songs');
        },
        async songDetail(id, { level, unblock, ...options } = {}) {
            const query = { id: integer(Number(id), 1), level, unblock };
            const data = success(await send(http, '/song/detail', options, { query }));
            return expect(data, Array.isArray(data.songs), 'songs');
        },
        async playlistTracks(id, options) {
            const query = { id: required(String(id ?? ''), 'id') };
            const data = success(await send(http, '/playlist/tracks', options, { query }));
            return expect(data, Array.isArray(data.songs), 'songs');
        },
        async biliSearch(keywords, { page = 1, limit = 10, ...options } = {}) {
            const query = { keywords: required(keywords, 'keywords'), page: integer(page, 1), limit: integer(limit, 1, 30) };
            const data = await send(http, '/api/bili/search', options, { query });
            return expect(data, data.ok === true && Array.isArray(data.videos), 'videos');
        },
        async biliInfo(input, options) {
            const data = await send(http, '/api/bili/info', options, { query: { q: required(input, 'q') } });
            return expect(data, data.ok === true && typeof data.video?.bvid === 'string', 'video.bvid');
        },
        coverUrl(id, { picUrl, size = '160y160', source = 'ncm' } = {}) {
            const url = safeImageUrl(picUrl, size);
            const fallback = source !== 'bili' && Number.isSafeInteger(Number(id)) && Number(id) > 0
                ? '/play/vrc/cover?id=' + encodeURIComponent(id) : '';
            return coverResolver ? coverResolver(id, { url, fallback, size, source }) : url || fallback;
        }
    };
}
