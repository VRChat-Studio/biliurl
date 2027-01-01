import { integer, required } from '../api/contracts.js';
import { safeImageUrl } from '../core/dom.js';

const cleanTitle = title => String(title ?? '').replace(/<\/?em\b[^>]*>/gi, '');
const actions = ['append', 'play_next', 'play_now'];

export function isBiliQuery(input) {
    return /(?:^|[^a-z0-9])(?:BV[a-z0-9]{10}|av\d{1,12})(?:[^a-z0-9]|$)|(?:www\.|m\.)?bilibili\.com\/video\/|b23\.tv\/[a-z0-9]+/i.test(input);
}

function playCount(value) {
    if (value >= 100000000) return (value / 100000000).toFixed(1) + '亿播放';
    if (value >= 10000) return (value / 10000).toFixed(1) + '万播放';
    return value > 0 ? value + ' 播放' : '';
}

function buildQueueItem(video, page) {
    const part = page ?? video.children?.find(child => child.isDefault) ?? video.children?.[0];
    const title = video.title;
    const multi = video.children?.length > 1;
    const suffix = multi && part.title && part.title !== title
        ? ' - P' + part.page + ' ' + part.title : multi ? ' (P' + part.page + ')' : '';
    return {
        source: 'bili', song_id: 0, bvid: video.bvid, bili_page: part?.page ?? video.defaultPage,
        bili_cid: part?.cid || video.cid || 0, title: title + suffix,
        artist: video.artist, album: multi ? title : '', duration_ms: part?.durationMs || video.durationMs,
        pic_url: video.picUrl
    };
}

export function createAdapter({ api }) {
    function mapResult(raw) {
        const bvid = required(raw.bvid, 'bvid');
        const title = cleanTitle(raw.title || bvid);
        const defaultPage = integer(Number(raw.default_page || 1), 1);
        const artist = raw.artist || '未知 UP主';
        const durationMs = Number(raw.duration_ms || 0);
        const pages = raw.pages?.length ? raw.pages : [{ page: defaultPage, cid: raw.cid, duration_ms: durationMs }];
        const children = pages.map((part, index) => {
            const page = integer(Number(part.page || index + 1), 1);
            return {
                kind: 'page', page, cid: Number(part.cid || 0), isDefault: page === defaultPage,
                title: cleanTitle(part.part), durationMs: Number(part.duration_ms || 0), actions: [...actions]
            };
        });
        return {
            kind: 'video', source: 'bili', bvid, aid: raw.aid, cid: raw.cid, title, artist, durationMs,
            defaultPage, children, play: raw.play, description: raw.description,
            subtitle: ['UP: ' + artist, playCount(raw.play), bvid].filter(Boolean).join(' · '),
            cover: api.media.coverUrl(null, { picUrl: raw.pic_url, size: '', source: 'bili' }),
            picUrl: safeImageUrl(raw.pic_url), badges: ['bili'],
            actions: children.length > 1 ? [...actions, 'append_all'] : [...actions]
        };
    }

    async function search(input, { page = 1, pageSize = 10, signal } = {}) {
        const data = await api.media.biliSearch(input, { page, limit: pageSize, signal });
        return { kind: 'results', page, hasNext: data.videos.length >= pageSize, items: data.videos.map(mapResult) };
    }

    async function resolve(input, options = {}) {
        if (!isBiliQuery(input)) return search(input, options);
        const data = await api.media.biliInfo(input, { signal: options.signal });
        return mapResult(data.video);
    }

    function buildOrder(input, action = 'append', page) {
        if (action === 'append_all') {
            // Server-side import_all_pages expands at most 100 pages.
            const items = input.children.map(child => buildQueueItem(input, child));
            return { kind: 'add', body: { mode: 'append', items } };
        }
        if (!actions.includes(action)) throw new TypeError('Invalid video action');
        if (typeof input === 'string') {
            const source = isBiliQuery(input) ? 'auto' : 'bili';
            return { kind: 'add', body: { mode: action, source, query: input } };
        }
        return { kind: 'add', body: { mode: action, items: [buildQueueItem(input, page)] } };
    }

    return {
        id: 'bili', label: '哔哩哔哩', capabilities: ['search', 'video', 'pages'],
        detect(input, { selected } = {}) {
            return isBiliQuery(input) ? 100 : selected === 'bili' && input.trim() ? 60 : 0;
        },
        search, resolve, mapResult, buildQueueItem, buildOrder,
        describeTrack: item => ({
            title: cleanTitle(item.title || item.bvid),
            subtitle: [item.artist, item.bvid].filter(Boolean).join(' · '),
            badges: item.bili_page > 1 ? ['bili', 'P' + item.bili_page] : ['bili']
        })
    };
}
