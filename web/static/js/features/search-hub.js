import { escapeHtml as esc, safeImageUrl } from '../core/dom.js';
import { reducedMotion } from '../core/motion.js';

const icon = name => `<svg class="icon" aria-hidden="true" focusable="false"><use href="#i-${name}"></use></svg>`;
const sources = { ncm: '网易云', playlist: '歌单', bili: 'B站' };
const labels = { play_next: '插播', play_now: '立即播放', mv_append: 'MV 入队', mv_play_now: '播放 MV' };
const actionIcons = { play_next: 'skip-forward', play_now: 'play', mv_append: 'plus', mv_play_now: 'video' };
const badgeLabels = { unblock: '解灰', vip: 'VIP', mv: 'MV', lossless: '无损' };
const recentKey = 'vrc_recent_tracks';
const show = (node, visible) => { node.hidden = node.inert = !visible; };

// Local to both renderers so a failed feature import cannot take down its sibling.
function splitTrackTitle(raw) {
    const full = String(raw ?? '');
    const text = full.trim();
    const single = { full, main: text, sub: '' };
    const pairs = { '（': '）', '(': ')', '《': '》' };
    const stack = [];
    const starts = new Map();
    for (let i = 0; i < text.length; i++) {
        const ch = text[i];
        if (pairs[ch]) stack.push(i);
        else if ('）)》'.includes(ch)) {
            const start = stack.pop();
            if (start === undefined || pairs[text[start]] !== ch) return single;
            starts.set(i, start);
        }
    }
    if (stack.length) return single;
    let left = 0, right = text.length - 1;
    if (text[left] === '《' && starts.get(right) === left) { left++; right--; }
    const notes = [];
    while (right >= left) {
        if (/\s/.test(text[right])) { right--; continue; }
        if (!'）)'.includes(text[right])) break;
        const start = starts.get(right);
        const note = text.slice(start + 1, right).trim();
        if (!note) return single;
        notes.push(note);
        right = start - 1;
    }
    const main = text.slice(left, right + 1).trim();
    if (!main) return single;
    if (notes.length) return { full, main, sub: notes.reverse().join(' · ') };
    const match = /^([^《（(]+?)\s+(?:-|—|–|\||｜)\s+(.+)$/.exec(main);
    return match ? { full, main: match[1].trim(), sub: match[2].trim() } : single;
}

function titleMarkup(value, cls) {
    const { main, sub, full } = splitTrackTitle(value);
    return `<div class="${cls}" title="${esc(full)}"><span class="track-title__main">${esc(main)}</span>${sub ?
        `<span class="track-title__sub">${esc(sub)}</span>` : ''}</div>`;
}

function duration(ms) {
    const seconds = Math.floor(ms / 1000);
    return seconds > 0 ? Math.floor(seconds / 60) + ':' + String(seconds % 60).padStart(2, '0') : '';
}

function image(url, video = false) {
    return url ? `<img alt="" loading="lazy" referrerpolicy="no-referrer" src="${esc(url)}">` : icon(video ? 'video' : 'music');
}

function badges(item) {
    if (item.kind === 'page') return `<span class="badge" data-kind="page">P${Number(item.page)}</span>` +
        (item.isDefault ? '<span class="badge">默认分P</span>' : '');
    const source = item.bvid ? 'B站' : item.source === 'ncm_mv' ? '网易云 MV' : '网易云';
    return `<span class="badge" data-kind="source">${source}</span>` +
        (item.bili_page > 1 ? `<span class="badge" data-kind="page">P${Number(item.bili_page)}</span>` : '') +
        (item.badges ?? []).filter(key => Object.hasOwn(badgeLabels, key))
            .map(key => `<span class="badge" data-kind="${esc(key)}">${badgeLabels[key]}</span>`).join('');
}

function row(item, index) {
    const page = item.kind === 'page';
    const video = page || item.kind === 'video';
    return `<li class="media-row${page ? ' episode-row' : ''}" data-index="${index}" data-default="${!!item.isDefault}"
            data-media="${video ? 'video' : 'audio'}" data-motion="stagger">
        <span class="media-row__index" data-numeric>${index + 1}</span>
        <div class="media-row__cover">${page ? icon('video') : image(item.cover, video)}</div>
        <div class="media-row__body">
            ${titleMarkup(item.title || '第 ' + item.page + ' 集', 'media-row__title')}
            ${item.subtitle ? `<div class="media-row__meta">${esc(item.subtitle)}</div>` : ''}
            <div class="media-row__badges">${badges(item)}</div>
        </div>
        <span class="media-row__duration" data-numeric>${duration(item.durationMs)}</span>
        <div class="media-row__actions">
            <button class="icon-button media-row__primary" data-action="append" aria-label="加入队列" title="加入队列">${icon('plus')}</button>
            <button class="icon-button media-row__overflow" data-action="more" aria-label="更多操作" aria-haspopup="menu" aria-expanded="false">${icon('ellipsis')}</button>
        </div></li>`;
}

function hotRow(item, index) {
    const detail = [item.artist, duration(item.durationMs)].filter(Boolean).join(' · ');
    return `<li class="media-row hot-row" data-shelf="hot" data-index="${index}">
        <span class="media-row__index" data-numeric>${index + 1}</span>
        <div class="media-row__cover">${image(item.cover)}</div>
        <div class="media-row__body">
            <div class="media-row__title" title="${esc(item.title)}">${esc(splitTrackTitle(item.title).main)}</div>
            <div class="media-row__meta">${esc(detail)}</div>
        </div>
        <div class="media-row__badges">${badges(item)}</div>
        <div class="media-row__actions">
            <button class="icon-button" data-action="append" aria-label="加入队列 ${esc(item.title)}" title="加入队列">${icon('plus')}</button>
            <button class="icon-button" data-action="play_now" aria-label="立即播放 ${esc(item.title)}" title="立即播放">${icon('play')}</button>
        </div>
    </li>`;
}

function hero(s) {
    const model = s.playlist ?? s.biliVideo;
    const video = !!s.biliVideo;
    const kind = video ? 'video' : 'playlist';
    const details = video ? [model.subtitle, duration(model.durationMs), model.children.length + ' 个分P']
        : [model.subtitle, model.trackCount + ' 首', '播放 ' + Number(model.playCount).toLocaleString() + ' 次'];
    const disabled = model.children.length ? '' : 'disabled';
    const play = video ? '立即播放默认分P' : '替换队列并立即播放';
    return `<section class="collection-hero ${kind}-preview" data-kind="${kind}">
        <div class="collection-hero__cover">${image(model.cover, video)}</div>
        <div class="collection-hero__body">
            <p class="collection-hero__eyebrow">${video ? 'B站视频' : '网易云歌单'}</p>
            <h3 class="collection-hero__title" title="${esc(model.title)}">${esc(model.title)}</h3>
            <p class="collection-hero__meta">${esc(details.filter(Boolean).join(' · '))}</p>
            <div class="collection-hero__actions">
                <button class="fab fab--large collection-hero__play" data-action="${video ? 'play_now' : 'replace'}"
                    title="${play}" aria-label="${play}" ${disabled}>${icon('play')}</button>
                <button class="button button--tonal" data-action="${video ? 'append_all' : 'import'}" ${disabled}>
                    ${icon('plus')}${video ? (model.children.length > 1 ? '全部分P加入队列' : '加入队列') : '整单加入队列'}
                </button>
            </div>
        </div>
    </section>`;
}

// Only persist the media fields needed for display and replay. Never store a room or account snapshot.
function recentTrack(item) {
    const source = item.bvid ? 'bili' : item.source === 'ncm_mv' ? 'ncm_mv' : 'ncm';
    const number = value => Number.isSafeInteger(Number(value)) && Number(value) > 0 ? Number(value) : 0;
    const song_id = number(item.song_id ?? item.id);
    const bvid = source === 'bili' ? String(item.bvid).trim() : '';
    const id = source === 'bili' ? bvid : source === 'ncm_mv' ? number(item.mv_id ?? item.id) : song_id;
    if (!id) return null;
    return {
        id, source, song_id, bvid, bili_page: bvid ? number(item.bili_page) || 1 : 0, bili_cid: number(item.bili_cid),
        title: String(item.title || bvid || '歌曲 ' + id), artist: String(item.artist || ''), album: String(item.album || ''),
        cover: safeImageUrl(item.pic_url || item.cover), durationMs: number(item.duration_ms ?? item.durationMs),
        count: number(item.count) || 1, lastAt: number(item.lastAt)
    };
}

const keyOf = item => [item.source, item.id, item.bili_page].join(':');
const rank = items => items.sort((a, b) => b.count - a.count || b.lastAt - a.lastAt).slice(0, 12);

function readRecent(storage) {
    try {
        const entries = JSON.parse(storage.get(recentKey) || '[]');
        if (Array.isArray(entries)) return rank(entries.filter(Boolean).map(recentTrack).filter(Boolean));
    } catch { /* Storage may be unavailable or contain an older format. */ }
    return [];
}

// queue:identity covers Shell quick orders as well as all local commands, once per successful write.
function acceptedTracks({ before, after, cmd, result }) {
    if (!after || !['add', 'importPlaylist'].includes(cmd.kind)) return [];
    const replace = cmd.body.replace || (cmd.kind === 'add' && cmd.body.mode !== 'append' && before.current_index < 0);
    const count = result?.accepted ?? after.queue.length - (replace ? 0 : before.queue.length);
    if (count <= 0 || count > after.queue.length) return [];
    const tail = after.queue.length - count;
    const start = cmd.kind === 'importPlaylist' || cmd.body.mode === 'append' ? tail :
        Math.min(tail, before.current_index + 1);
    return after.queue.slice(start, start + count);
}

export function createFeature(ctx) {
    const { store, root, signal, storage, api, overlays, services: { queueCommands: commands } } = ctx;
    const registry = ctx.sourceRegistry ?? ctx.sources;
    const state = () => store.get('search');
    const snapshot = () => store.get('room').snapshot;
    const full = () => snapshot()?.queue.length >= 500;
    const find = selector => root.querySelector(selector);
    const emit = (name, payload) => ctx.bus.emit(name, payload);
    const cover = item => api.media.coverUrl(item.song_id ?? item.id, {
        picUrl: item.sourceData?.pic_url || item.picUrl || item.pic_url || item.cover,
        source: item.source, size: '320y320'
    });
    let home, results, rendered, linkForm, linkInput;
    let ordering = false;
    let clickMode = 'append';
    let recent = readRecent(storage);
    let hot;

    function capacity() {
        const atLimit = full();
        const submit = linkForm.querySelector('[type="submit"]');
        const append = clickMode === 'append';
        submit.disabled = ordering || (append && atLimit);
        submit.textContent = ordering ? '提交中…' : append ? '解析并加入' : '解析并播放';
        for (const button of root.querySelectorAll('[data-action="append"], [data-action="import"], [data-action="append_all"]')) {
            button.disabled = atLimit || (button.dataset.action !== 'append' && !state().items.length);
        }
    }

    function recentCards(items) {
        return `<div class="shelf-grid">${items.map((item, index) => `
            <article class="track-card" data-shelf="recent" data-index="${index}" data-media="${item.bvid ? 'video' : 'audio'}">
                <div class="track-card__cover">
                    ${image(cover(item), !!item.bvid)}
                    <button class="fab track-card__play" data-action="play_now" aria-label="立即播放 ${esc(item.title)}" title="立即播放">${icon('play')}</button>
                    <button class="icon-button track-card__add" data-action="append" aria-label="加入队列 ${esc(item.title)}" title="加入队列">${icon('plus')}</button>
                </div>
                <div class="track-card__body">
                    <div class="track-card__title" title="${esc(item.title)}">${esc(splitTrackTitle(item.title).main)}</div>
                    <p class="track-card__meta">${esc(item.artist)}</p>
                    <div class="track-card__badges">${badges(item)}
                        <span class="badge">点过 ${esc(item.count)} 次</span>
                    </div>
                </div>
            </article>`).join('')}</div>`;
    }

    function renderRecent() {
        const section = find('[data-slot="recent-tracks"]');
        section.innerHTML = `<header class="shelf__header">
            <h3 class="shelf__title">最近常点</h3>
            ${recent.length ? '<button class="button button--text" data-action="clear-recent">清空记录</button>' : ''}
            </header>${recent.length ? recentCards(recent.slice(0, 4)) : '<p class="field__hint">点播后，常听的曲目会显示在这里。</p>'}`;
        capacity();
    }

    function saveRecent(items) {
        recent = items;
        try {
            if (recent.length) storage.set(recentKey, JSON.stringify(recent));
            else storage.remove(recentKey);
        } catch { /* Private mode or a full storage quota: keep this session's list. */ }
        renderRecent();
    }

    function remember(event) {
        const tracks = acceptedTracks(event);
        if (!tracks.length) return;
        const entries = new Map(recent.map(entry => [keyOf(entry), entry]));
        const lastAt = Date.now();
        for (const track of tracks) {
            const item = recentTrack(track);
            if (!item) continue;
            const key = keyOf(item);
            const count = (entries.get(key)?.count ?? 0) + 1;
            entries.set(key, { ...item, count, lastAt });
        }
        saveRecent(rank([...entries.values()]));
    }

    async function loadHot() {
        if (hot) return;
        hot = [];
        const section = find('[data-slot="hot-tracks"]');
        section.setAttribute('aria-busy', 'true');
        try {
            const result = await registry.run('ncm', 'resolve', '热门', { page: 1, pageSize: 4, signal });
            if (signal.aborted) return;
            if (result.ok) hot = (result.value.items ?? []).filter(item => item.kind === 'track').slice(0, 4);
        } catch { /* Optional recommendations must not interrupt search or ordering. */ }
        if (signal.aborted) return;
        section.setAttribute('aria-busy', 'false');
        section.innerHTML = hot.length ? `<ol class="media-list">${hot.map(hotRow).join('')}</ol>` :
            '<p class="field__hint">暂无热门曲目 <button class="button button--text" data-action="retry-hot">重试</button></p>';
        capacity();
    }

    function toggleLink(open) {
        show(linkForm, open);
        const button = find('[data-action="link"]');
        button.setAttribute('aria-expanded', String(open));
        (open ? linkInput : button).focus({ preventScroll: true });
    }

    async function submitLink(event) {
        event.preventDefault();
        const value = linkInput.value.trim();
        if (!value) return linkInput.focus();
        if (ordering || (full() && clickMode === 'append')) return;
        ordering = true;
        capacity();
        try {
            const data = await commands.quickOrder(value, clickMode, { signal });
            if (data && !signal.aborted && linkInput.value.trim() === value) {
                linkInput.value = '';
                if (!linkForm.hidden) toggleLink(false);
            }
        } finally {
            ordering = false;
            if (!signal.aborted) capacity();
        }
    }

    function modes() {
        return `<div class="button-group click-modes" role="group" aria-label="点击曲目时">
            ${[['append', '直接加入', 'plus'], ['play_now', '直接播放', 'play']].map(([mode, label, symbol]) =>
                `<button class="button mode-chip ${mode === clickMode ? 'button--tonal' : 'button--outlined'}" data-click-mode="${mode}"
                    aria-pressed="${mode === clickMode}">${icon(symbol)}${label}</button>`).join('')}
        </div>`;
    }

    function resultBody(s) {
        if (s.state === 'loading') return '<div class="skeleton skeleton--row" aria-hidden="true"></div>'.repeat(4);
        const collection = s.playlist || s.biliVideo;
        const heading = collection ? hero(s) : '';
        if (s.state !== 'ready' || !s.items.length) {
            const message = s.error || (s.playlist ? (s.playlist.trackCount ? '未获取到歌单曲目' : '歌单为空') : '未找到相关结果');
            return `${heading}<div class="empty-state" data-kind="${s.state === 'error' ? 'error' : 'empty'}">
                <p>${esc(message)}</p><button class="button button--outlined" data-action="retry">重新尝试</button></div>`;
        }
        return `${heading}
            <section class="track-table">
                <header class="track-table__header" aria-hidden="true"><span>#</span><span>${s.biliVideo ? '分P 选集' : '标题'}</span><span>时长</span><span></span></header>
                <ol class="media-list${s.biliVideo ? ' episode-list' : ''}">${s.items.map(row).join('')}</ol>
            </section>`;
    }

    function render() {
        const s = state();
        if (s === rendered) return;
        rendered = s;
        const idle = s.state === 'idle';
        show(home, idle);
        show(results, !idle);
        results.dataset.state = s.state;
        results.dataset.resultType = s.resultType ?? '';
        results.setAttribute('aria-busy', String(s.state === 'loading'));
        const count = s.state === 'loading' ? '正在搜索或解析' : s.state === 'error' ? '搜索失败' :
            s.biliVideo ? s.total + ' 个分P' : s.playlist ? '歌单 ' + s.total + ' 首' : '本页 ' + s.total + ' 项';
        find('[data-slot="search-summary"]').textContent = idle ? '当前音源：' + sources[s.source] : count;
        show(find('[data-action="clear"]'), !idle);
        if (idle) {
            results.replaceChildren();
            if (!hot) ctx.guard('render', loadHot)();
            return;
        }
        results.innerHTML = `${resultBody(s)}
            ${(s.hasMore || s.page > 1) && s.state !== 'loading' ?
                `<div class="pagination"><button class="button button--outlined" data-action="prev" ${s.page <= 1 ? 'disabled' : ''}>上一页</button>
                第 ${esc(s.page)} 页<button class="button button--outlined" data-action="next" ${!s.hasMore ? 'disabled' : ''}>下一页</button></div>` : ''}`;
        capacity();
        // Offset the existing CSS keyframes without generating style attributes.
        if (!reducedMotion() && !store.get('shell').reducedMotion) {
            for (const animation of results.getAnimations?.({ subtree: true }) ?? []) {
                const node = animation.effect?.target;
                if (node?.dataset.motion === 'stagger') {
                    animation.effect.updateTiming({ delay: Math.min(Number(node.dataset.index), 8) * 38 });
                }
            }
        }
    }

    function order(source, item, action, page) {
        if (!item || (full() && ['append', 'append_all', 'mv_append'].includes(action))) return;
        return commands.orderFromSource(source, item, action, page, { signal });
    }

    function replay(item, action) {
        if (item.bvid) {
            return order('bili', { ...item, picUrl: item.cover, defaultPage: item.bili_page, cid: item.bili_cid }, action);
        }
        const mode = item.source === 'ncm_mv' ? 'mv_' + action : action;
        return order('ncm', {
            kind: 'track', actions: [mode], mvId: item.id,
            sourceData: { source: 'ncm', song_id: item.song_id, title: item.title, artist: item.artist,
                album: item.album, pic_url: item.cover, duration_ms: item.durationMs }
        }, mode);
    }

    async function click(event) {
        const button = event.target.closest('button');
        if (button?.disabled) return;
        const s = state();
        if (button?.dataset.query) return emit('search:submit', { source: 'ncm', query: button.dataset.query, page: 1 });
        if (button?.dataset.clickMode) {
            clickMode = button.dataset.clickMode;
            for (const chip of root.querySelectorAll('[data-click-mode]')) {
                const active = chip.dataset.clickMode === clickMode;
                chip.setAttribute('aria-pressed', String(active));
                chip.classList.toggle('button--tonal', active);
                chip.classList.toggle('button--outlined', !active);
            }
            capacity();
            return;
        }
        let action = button?.dataset.action;
        if (action === 'clear-recent') return saveRecent([]);
        if (action === 'link') return toggleLink(linkForm.hidden);
        if (action === 'close-link') return toggleLink(false);
        if (action === 'retry-hot') {
            hot = null;
            return loadHot();
        }
        if (action === 'clear') return emit('search:clear', {});
        if (['prev', 'next', 'retry'].includes(action)) {
            const page = s.page + (action === 'prev' ? -1 : action === 'next' ? 1 : 0);
            return emit('search:submit', { source: s.source, query: s.query, page });
        }
        if (action === 'import' || action === 'replace') {
            return order('playlist', s.playlist, action === 'replace' ? 'play_now' : 'append');
        }
        if (action === 'append_all') return order('bili', s.biliVideo, action);
        if (action === 'play_now' && s.biliVideo && button.closest('.collection-hero')) {
            return order('bili', s.biliVideo, action, s.items.find(item => item.isDefault) ?? s.items[0]);
        }

        const node = event.target.closest('[data-index]');
        if (!node) return;
        const { shelf, index } = node.dataset;
        const item = (shelf === 'recent' ? recent : shelf === 'hot' ? hot : s.items)[Number(index)];
        if (!item) return;
        if (!action) action = clickMode;
        if (shelf === 'recent') return replay(item, action);
        if (shelf === 'hot') return order('ncm', item, action);
        if (action === 'more') {
            const actions = Object.entries(labels).filter(([id]) => item.actions.includes(id))
                .map(([id, label]) => ({ id, label, icon: actionIcons[id], disabled: id === 'mv_append' && full() }));
            if (item.kind === 'video') actions.push({ id: 'pages', label: '查看分P', icon: 'list-music' });
            action = await overlays.popover.open(button, actions, { signal });
            if (!action || signal.aborted || s.requestId !== state().requestId || item !== state().items[index]) return;
            if (action === 'pages') return emit('search:submit', { source: 'bili', query: item.bvid, page: 1 });
        }
        if (s.biliVideo) return order('bili', s.biliVideo, action, item);
        return order(s.playlist ? 'playlist' : item.bvid ? 'bili' : 'ncm', item, action);
    }

    function mount() {
        root.innerHTML = `<section class="search">
            <div class="search-toolbar">
                <div class="search-toolbar__actions">
                    ${modes()}
                    <button class="button button--outlined mode-chip" data-action="link" aria-controls="link-order" aria-expanded="false">
                        ${icon('link')}链接点歌
                    </button>
                </div>
                <div class="search-toolbar__summary">
                    <span data-slot="search-summary" role="status"></span>
                    <button class="button button--text" data-action="clear" hidden>清空结果</button>
                </div>
            </div>
            <form id="link-order" class="link-order" hidden inert>
                <input class="field__control" aria-label="点歌链接或 ID" placeholder="粘贴歌曲链接、歌单 ID 或 BV 号" autocomplete="off" required>
                <button class="button button--filled" type="submit">解析并加入</button>
                <button class="icon-button" type="button" data-action="close-link" aria-label="收起链接点歌">${icon('x')}</button>
            </form>
            <div class="discovery-home">
                <section class="home-shelf shelf" data-slot="recent-tracks"></section>
                <section class="home-shelf shelf">
                    <header class="shelf__header"><h3 class="shelf__title">热门点歌</h3>
                        <button class="button button--text" data-query="热门">查看更多</button></header>
                    <div data-slot="hot-tracks"><div class="skeleton skeleton--row" aria-hidden="true"></div></div>
                </section>
            </div>
            <section class="search-results" data-slot="search-results" hidden inert></section>
        </section>`;
        home = find('.discovery-home');
        results = find('.search-results');
        linkForm = find('#link-order');
        linkInput = linkForm.querySelector('input');
        ctx.listen(linkForm, 'submit', submitLink);
        ctx.listen(linkForm, 'keydown', event => {
            if (event.key === 'Escape' && !event.isComposing) {
                event.preventDefault();
                toggleLink(false);
            }
        });
        ctx.listen(root, 'click', click);
        ctx.listen(root, 'error', event => {
            const img = event.target;
            if (img.tagName !== 'IMG' || !root.contains(img)) return;
            img.insertAdjacentHTML('afterend', icon(img.closest('[data-media="video"], .video-preview') ? 'video' : 'music'));
            img.remove();
        }, true);
        ctx.on('queue:identity', remember);
        ctx.subscribe('search', s => s, render);
        ctx.subscribe('room', s => s.snapshot?.queue.length, capacity);
        renderRecent();
        capacity();
    }
    return { mount, render };
}
