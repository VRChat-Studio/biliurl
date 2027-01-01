import { ncmTrack, ncmQueueItem } from '../api/media.js';
import { required } from '../api/contracts.js';

function playlistId(input) {
    const text = required(input, 'playlist');
    const match = text.match(/(?:[?&]id=|playlist\/)(\d+)/i) ?? text.match(/^(\d+)$/);
    if (!match) throw new TypeError('请输入有效的网易云歌单链接或歌单 ID');
    return match[1];
}

export function createAdapter({ api }) {
    const mapResult = song => ncmTrack(song, undefined, api.media.coverUrl);
    async function resolve(input, { signal } = {}) {
        const id = playlistId(input);
        const { playlist_info: info = {}, songs } = await api.media.playlistTracks(id, { signal });
        return {
            kind: 'collection', source: 'playlist', id: String(info.id ?? id),
            title: info.name || '歌单 ' + id, subtitle: info.creator || '网易云歌单',
            cover: api.media.coverUrl(null, { picUrl: info.coverImgUrl, source: 'playlist' }),
            trackCount: info.trackCount ?? songs.length, playCount: info.playCount ?? 0,
            actions: ['append', 'play_now'], children: songs.map(mapResult)
        };
    }

    function buildOrder(input, action = 'append') {
        if (input?.kind === 'track') {
            return { kind: 'add', body: { mode: action.replace(/^mv_/, ''), items: [ncmQueueItem(input, action)] } };
        }
        if (!['append', 'play_now'].includes(action)) throw new TypeError('Invalid playlist action');
        const playlist_id = playlistId(input?.kind === 'collection' ? input.id : input);
        const replace = action === 'play_now';
        return { kind: 'importPlaylist', body: { playlist_id, replace, play_now: replace } };
    }

    return {
        id: 'playlist', label: '网易云歌单', capabilities: ['collection', 'song', 'mv'],
        detect(input, { selected, intent } = {}) {
            if (!input.trim()) return 0;
            if (selected === 'playlist' && intent === 'quick') return 110;
            if (/music\.163\.com\/(?:#\/)?playlist\b|(?:^|\/)playlist\/\d+|playlist\?[^#\s]*id=\d+/i.test(input)) return 90;
            return selected === 'playlist' ? 80 : 0;
        },
        search: resolve, resolve, mapResult, buildOrder, buildQueueItem: ncmQueueItem,
        describeTrack: item => ({ title: item.title, subtitle: item.artist, badges: ['ncm'] })
    };
}
