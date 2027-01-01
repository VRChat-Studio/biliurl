import { escapeHtml as esc } from '../core/dom.js';
import { reducedMotion } from '../core/motion.js';

const icon = name => `<svg class="icon" aria-hidden="true" focusable="false"><use href="#i-${name}"></use></svg>`;
const options = {
    ncm: ['网易云', '歌名、歌手、歌曲 ID 或链接'],
    playlist: ['歌单', '网易云歌单链接或歌单 ID'],
    bili: ['B站', '视频、UP 主、BV、av 或 b23.tv 链接']
};
const labels = { play_next: '插播', play_now: '立即播放', mv_append: 'MV 入队', mv_play_now: '播放 MV' };
const empty = { page: 1, resultType: null, state: 'idle', error: null, items: [], total: 0,
    hasMore: false, playlist: null, biliVideo: null };
const image = (url, cls) => url ? `<img class="${cls}" alt="" loading="lazy" referrerpolicy="no-referrer" src="${esc(url)}">` : '';
function duration(ms) {
    const s = Math.floor(ms / 1000);
    return s > 0 ? Math.floor(s / 60) + ':' + String(s % 60).padStart(2, '0') : '';
}

function row(item, i) {
    const page = item.kind === 'page';
    const video = item.kind === 'video';
    const badges = (item.badges ?? []).map(b => ({
        unblock: '<span class="badge" data-kind="unblock" title="播放时自动尝试解灰">解灰</span>',
        vip: '<span class="badge" data-kind="vip">VIP</span>',
        mv: '<span class="badge" data-kind="mv">MV</span>'
    })[b] ?? '').join('');
    return `<li class="media-row ${page ? 'episode-row' : ''}" data-index="${i}" data-default="${!!item.isDefault}"
        data-media="${video || page ? 'video' : 'audio'}">
      ${page ? `<span class="badge" data-kind="page">P${Number(item.page)}</span>` :
        `<span class="media-row__index">${i + 1}</span><div class="media-row__cover">${image(item.cover, '') || icon(video ? 'video' : 'music')}</div>`}
      <div class="media-row__body">
        <div class="media-row__title" title="${esc(item.title)}">${esc(item.title || '第 ' + item.page + ' 集')}</div>
        <div class="media-row__meta">${esc([duration(item.durationMs), item.subtitle].filter(Boolean).join(' · '))}</div>
        <div class="media-row__badges">${page ? (item.isDefault ? '默认分P' : '') :
            `<span class="badge" data-kind="source" data-source="${video ? 'bili' : 'ncm'}">${video ? 'B站' : '网易云'}</span>`}${badges}</div>
      </div>
      <div class="media-row__actions">
        <button class="icon-button media-row__primary" data-action="append" aria-label="加入队列" title="加入队列">${icon('plus')}</button>
        <button class="icon-button media-row__overflow" data-action="more" aria-label="更多操作" aria-haspopup="menu" aria-expanded="false">${icon('ellipsis')}</button>
      </div></li>`;
}

function preview(s) {
    const p = s.playlist;
    const v = s.biliVideo;
    if (p) return `<div class="playlist-preview"><div class="playlist-preview__header">
        ${image(p.cover, 'playlist-preview__cover')}<div class="playlist-preview__body">
        <h3>${esc(p.title)}</h3><p class="playlist-preview__meta">${esc(p.subtitle)} · 共 ${Number(p.trackCount)} 首 · 播放 ${Number(p.playCount).toLocaleString()} 次</p></div></div>
        <div class="playlist-preview__actions">
          <button class="button button--tonal" data-action="import">整单加入队列</button>
          <button class="button button--filled" data-action="replace" ${p.children.length ? '' : 'disabled'}>替换队列并立即播放</button>
        </div></div>`;
    if (!v) return '';
    return `<div class="video-preview"><div class="video-preview__header">
        ${image(v.cover, 'video-preview__cover')}<div class="video-preview__body"><h3>${esc(v.title)}</h3>
        <p class="video-preview__meta">${esc(v.subtitle)} · ${duration(v.durationMs)}</p></div></div>
        ${v.children.length > 1 ? '<button class="button button--tonal" data-action="append_all">全部分P加入队列</button>' : ''}</div>`;
}

export function createFeature(ctx) {
    const { store, root, signal, services: { queueCommands: commands }, overlays } = ctx;
    const registry = ctx.sourceRegistry ?? ctx.sources;
    const state = () => store.get('search');
    const update = patch => store.update('search', s => ({ ...s, ...patch }));
    const full = () => store.get('room').snapshot?.queue.length >= 500;
    const find = selector => root.querySelector(selector);
    let input, results, request, rendered, ordering = false;

    function select(source) {
        if (!Object.hasOwn(options, source) || source === state().source) return;
        request?.abort();
        update({ ...empty, source, query: input.value });
    }

    async function search(page = 1, query = input.value.trim()) {
        if (!query) {
            input.focus();
            overlays.toast.show('请输入关键词、歌曲 ID 或链接', 'error', { signal });
            return;
        }
        request?.abort();
        request = new AbortController();
        const local = request.signal;
        const selected = state().source;
        update({ ...empty, query, page, state: 'loading' });
        try {
            const adapter = await registry.resolve(query, { selected, intent: 'search' });
            if (local.aborted) return;
            if (!adapter) throw new Error('暂无可用来源');
            const result = await registry.run(adapter.id, 'resolve', query, { page, pageSize: 10, signal: local });
            if (local.aborted) return;
            if (!result.ok) throw result.error;
            const model = result.value;
            const playlist = model.kind === 'collection' ? model : null;
            const biliVideo = model.kind === 'video' ? model : null;
            const items = model.items ?? model.children ?? [model];
            const resultType = playlist ? 'ncm_playlist' : biliVideo ? 'bili_info' : adapter.id === 'bili' ? 'bili_search' : 'ncm';
            update({ resultType, items, playlist, biliVideo, total: items.length,
                hasMore: !!model.hasNext, state: items.length ? 'ready' : 'empty' });
        } catch (error) {
            if (!local.aborted) update({ state: 'error', error: error.message || '搜索失败' });
        }
    }

    function capacity() {
        for (const button of root.querySelectorAll('[data-action="append"],[data-action="direct"],[data-action="append_all"],[data-action="import"]')) {
            button.disabled = full() || (button.dataset.action === 'import' && !state().items.length);
        }
    }

    function render() {
        const s = state();
        if (s === rendered) return;
        rendered = s;
        const pl = s.source === 'playlist';
        const track = find('.source-switch');
        track.style.setProperty('--active-index', Object.keys(options).indexOf(s.source));
        for (const button of track.querySelectorAll('button')) button.setAttribute('aria-pressed', String(button.dataset.source === s.source));
        input.placeholder = options[s.source][1];
        find('[data-action="direct"]').textContent = pl ? '整单加入' : '直接加入';
        find('[data-action="now"]').textContent = pl ? '替换播放' : '直接播放';
        results.hidden = s.state === 'idle';
        results.dataset.state = s.state;
        results.dataset.resultType = s.resultType ?? '';
        results.setAttribute('aria-busy', String(s.state === 'loading'));
        const pages = s.biliVideo && s.total > 1;
        const list = `<ol class="${pages ? 'episode-list' : 'media-list'}">${s.items.map(row).join('')}</ol>`;
        const message = s.error || (s.playlist ? (s.playlist.trackCount ? '未获取到歌单曲目' : '歌单为空') : '未找到相关结果');
        const body = s.state === 'loading' ? '<div class="skeleton skeleton--row" aria-hidden="true"></div>'.repeat(4)
            : s.state === 'ready' ? (pages ? `<details class="disclosure" open><summary class="disclosure__trigger">分P 选集${icon('chevron-down')}</summary>
                <div class="disclosure__content">${list}</div></details>` : list)
            : `<div class="empty-state" data-kind="${s.state === 'error' ? 'error' : 'empty'}"><p>${esc(message)}</p>
                <button class="button" data-action="retry">重新尝试</button></div>`;
        results.innerHTML = `<div class="search-results__header"><h3>${s.state === 'loading' ? '正在搜索或解析' :
            '本次结果 · ' + s.total + (pages ? 'P' : ' 项')}</h3><button class="button button--text" data-action="clear">清空结果</button></div>
            ${preview(s)}${body}${(s.hasMore || s.page > 1) && s.state !== 'loading' ?
            `<div class="pagination"><button class="button" data-action="prev" ${s.page <= 1 ? 'disabled' : ''}>上一页</button>
             第 ${s.page} 页<button class="button" data-action="next" ${!s.hasMore ? 'disabled' : ''}>下一页</button></div>` : ''}`;
        capacity();
    }

    async function order(s, action, item) {
        const id = s.playlist ? 'playlist' : s.biliVideo || item?.kind === 'video' ? 'bili' : 'ncm';
        const result = await registry.run(id, 'buildOrder', s.biliVideo ?? item, action, s.biliVideo ? item : undefined);
        if (signal.aborted || s !== state()) return;
        if (!result.ok) return overlays.toast.show(result.error.message, 'error', { signal });
        const cmd = result.value;
        return cmd.kind === 'importPlaylist' ? commands.importPlaylist(cmd.body) : commands.addItems(cmd.body);
    }

    async function click(event) {
        const button = event.target.closest('button');
        if (button?.dataset.source) return select(button.dataset.source);
        const s = state();
        let action = button?.dataset.action;
        if (action === 'clear') { request?.abort(); return update({ ...empty, query: '' }); }
        if (action === 'prev' || action === 'next') return search(s.page + (action === 'prev' ? -1 : 1), s.query);
        if (action === 'retry') return search(s.page, s.query);
        const li = event.target.closest('[data-index]');
        const item = li && s.items[Number(li.dataset.index)];
        if (action === 'more') {
            const actions = Object.entries(labels).filter(([id]) => item.actions.includes(id))
                .map(([id, label]) => ({ id, label, disabled: id === 'mv_append' && full() }));
            if (item.kind === 'video') actions.push({ id: 'pages', label: '查看分P' });
            action = await overlays.popover.open(button, actions, { signal });
            if (!action || signal.aborted || s !== state()) return;
            if (action === 'pages') return search(1, item.bvid);
        }
        if (ordering || (!item && !action)) return;
        ordering = true;
        try {
            if (action === 'direct' || action === 'now') {
                const raw = input.value;
                const data = await commands.quickOrder(raw, action === 'now' ? 'play_now' : 'append');
                if (data && !signal.aborted && input.value === raw) input.value = '';
            } else if (action === 'import' || action === 'replace') {
                await order(s, action === 'replace' ? 'play_now' : 'append', s.playlist);
            } else if (action === 'append_all' || item) {
                await order(s, action || 'append', item);
            }
        } finally { ordering = false; }
    }

    function mount() {
        root.innerHTML = `<section class="search panel"><h2>搜索与快速点歌</h2>
          <div class="source-switch segmented-control" role="group" aria-label="来源">
            <span class="segmented-control__indicator"></span>
            ${Object.entries(options).map(([id, [name]]) => `<button class="source-switch__item segmented-control__item" data-source="${id}">${name}</button>`).join('')}
          </div>
          <form class="search__form"><input class="search__input" aria-label="搜索关键词或链接">
            <button class="button button--filled">${icon('search')}搜索</button></form>
          <div class="search__actions"><button class="button button--tonal" data-action="direct"></button>
            <button class="button" data-action="now"></button></div>
          <div class="search-results" data-slot="search-results"></div></section>`;
        input = find('input');
        input.value = state().query;
        results = find('.search-results');
        ctx.listen(root, 'click', click);
        ctx.listen(root, 'submit', e => { e.preventDefault(); return search(); });
        ctx.listen(root, 'error', e => {
            if (e.target.tagName === 'IMG') e.target.replaceWith(root.ownerDocument.createTextNode('暂无封面'));
        }, true);
        ctx.on('search:focus', payload => {
            select(payload?.source ?? payload);
            input.scrollIntoView({ block: 'center', behavior: reducedMotion() || store.get('shell').reducedMotion ? 'auto' : 'smooth' });
            input.focus({ preventScroll: true });
        });
        ctx.subscribe('search', s => s, render);
        ctx.subscribe('room', s => s.snapshot?.queue.length, capacity);
        ctx.onDispose(() => request?.abort());
        if (state().state === 'loading') return search(state().page, state().query);
    }
    return { mount, render };
}
