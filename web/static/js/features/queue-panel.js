import { patchKeyedList } from '../core/dom.js';
import { flip, reducedMotion, cancelMotion, replayMotion } from '../core/motion.js';

const modes = [['arrow-right', '顺序播放'], ['repeat', '列表循环'], ['repeat-1', '单曲循环'], ['shuffle', '随机播放']];
const icon = id => `<svg class="icon" aria-hidden="true" focusable="false"><use href="#i-${id}"></use></svg>`;
const eqBars = '<span class="playing-eq" aria-hidden="true"><span></span><span></span><span></span></span>';
const source = t => t.source || (t.bvid ? 'bili' : 'ncm');
const identity = t => source(t) === 'bili' ? `b:${t.bvid}:${t.bili_cid}:${t.bili_page}`
    : source(t) === 'ncm_mv' ? `m:${t.mv_id}:${t.song_id}` : 'n:' + t.song_id;
const title = t => t.title || t.bvid || (t.mv_id ? 'MV ' + t.mv_id : '歌曲 ' + t.song_id);
const meta = t => (source(t) === 'bili' ? [t.artist && 'UP 主 ' + t.artist, t.bvid] : [t.artist, t.album]).filter(Boolean).join(' · ');
function duration(ms) {
    const sec = Math.floor(ms / 1000);
    return sec > 0 ? Math.floor(sec / 60) + ':' + String(sec % 60).padStart(2, '0') : '';
}

function badges(t, state) {
    const src = source(t);
    const label = src === 'bili' ? 'B站' : src === 'ncm_mv' ? '网易云 MV' : '网易云';
    return `<span class="badge" data-kind="source" data-source="${src === 'bili' || src === 'ncm_mv' ? src : 'ncm'}">${label}</span>`
        + (src === 'bili' && t.bili_page > 1 ? `<span class="badge" data-kind="page">P${Number(t.bili_page)}</span>` : '')
        + (state === 'playing' ? `<span class="badge" data-kind="playing">${eqBars}播放中</span>`
            : state === 'prefetch' ? '<span class="badge" data-kind="prefetch">预加载</span>' : '');
}

// Replay a known edit on instance keys only if the authoritative order agrees.
function reconcile(old, room, hint, allocate) {
    let candidates = old.slice();
    if (hint) {
        const { cmd, result } = hint;
        if (cmd.kind === 'move') candidates.splice(cmd.to, 0, candidates.splice(cmd.from, 1)[0]);
        if (cmd.kind === 'remove') candidates.splice(cmd.index, 1);
        if (cmd.body?.replace) candidates = [];
        if (cmd.kind === 'add' && result?.accepted) {
            candidates.splice(candidates.length - result.evicted, result.evicted);
            const mode = cmd.body.mode;
            if (mode !== 'append' && hint.before.current_index < 0) candidates = [];
            const pos = mode === 'append' ? candidates.length : Math.min(candidates.length, hint.before.current_index + 1);
            candidates.splice(pos, 0, ...room.queue.slice(pos, pos + result.accepted).map(allocate));
        }
        if (candidates.length !== room.queue.length ||
            candidates.some((r, i) => r?.id !== identity(room.queue[i]))) candidates = cmd.body?.replace ? [] : old;
    }
    const groups = new Map();
    for (const row of candidates) {
        if (!groups.has(row.id)) groups.set(row.id, []);
        groups.get(row.id).push(row);
    }
    return room.queue.map(item => ({ ...(groups.get(identity(item))?.shift() ?? allocate(item)), item }));
}

export function createFeature(ctx) {
    const { root, store, api, services: { queueCommands: commands }, signal } = ctx;
    const find = q => root.querySelector(q);
    const reduce = () => reducedMotion() || store.get('shell').reducedMotion;
    let list, previous, hint, finish, serial = 0, rows = [], coverKey, revision = 0;
    const allocate = item => ({ id: identity(item), key: 'item-' + ++serial });

    function cover(t, large) {
        return api.media.coverUrl(t.song_id, {
            picUrl: t.pic_url, source: source(t), size: large ? '480y480' : '60y60'
        });
    }

    function stage(room) {
        const t = room?.queue[room.current_index];
        const video = !!t && room.current_media_type === 'video';
        const state = !room ? 'no-room' : !room.queue.length ? 'empty' : t ? 'playing' : 'idle';
        const node = find('.now-playing');
        node.dataset.playback = state;
        node.dataset.media = video ? 'video' : 'audio';
        find('.now-playing__title').textContent = t ? title(t) :
            { 'no-room': '尚未创建房间', empty: '队列为空', idle: '暂无播放' }[state];
        find('.now-playing__meta').textContent = t ? meta(t) : state === 'idle'
            ? '选择队列中的曲目开始播放' : '搜索歌曲、导入歌单或粘贴 B站链接点歌';
        find('.now-playing__position').textContent = room ? `${room.current_index + 1} / ${room.queue.length}` : '';
        find('.now-playing__duration').textContent = t ? duration(t.duration_ms) : '';
        find('.now-playing__badges').innerHTML = t ? badges(t, 'playing') + (video ?
            (source(t) === 'ncm_mv' ? '网易云 MV · 全屏播放' : 'B站视频 · 全屏播放') : '') : '';
        const art = find('.now-playing__artwork');
        const url = t && cover(t, true);
        const key = t ? identity(t) + url : state;
        if (coverKey !== key) {
            const hadCover = coverKey !== undefined;
            coverKey = key;
            art.dataset.state = url ? 'loading' : 'empty';
            art.innerHTML = icon(video ? 'video' : 'music');
            if (url) {
                const image = root.ownerDocument.createElement('img');
                image.alt = '';
                image.referrerPolicy = 'no-referrer';
                if (!reduce()) image.dataset.motion = 'entering';
                art.append(image);
                image.src = url;
            }
            if (hadCover && !reduce()) replayMotion(find('.now-playing__body'), 'swapping');
        }
        const mode = find('.playback-controls__mode');
        const nextMode = String(room?.play_mode ?? 1);
        const modeChanged = mode.dataset.mode && mode.dataset.mode !== nextMode;
        const [id, text] = modes[room?.play_mode ?? 1];
        mode.dataset.mode = nextMode;
        mode.innerHTML = icon(id) + text;
        if (modeChanged && !reduce()) replayMotion(mode, 'mode-pop');
        for (const button of find('.playback-controls').children) {
            button.disabled = !room || (button !== mode && !room.queue.length);
        }
    }

    function create() {
        const el = root.ownerDocument.createElement('li');
        el.className = 'media-row queue-row';
        el.dataset.slot = 'queue-item';
        el.innerHTML = `<span class="media-row__index"></span><span class="media-row__cover"></span>
          <div class="media-row__body"><div class="media-row__title"></div><div class="media-row__meta"></div>
          <div class="media-row__badges"></div></div>
          <div class="media-row__actions queue-row__actions">
            <button class="icon-button media-row__primary" data-action="jump" aria-label="跳播" title="跳播">${icon('play')}</button>
            <button class="icon-button media-row__overflow" data-action="more" aria-haspopup="menu" aria-expanded="false" aria-label="更多操作">${icon('ellipsis')}</button>
          </div>`;
        return el;
    }

    function patch(room, animate) {
        const current = ++revision;
        const keys = new Set(rows.map(r => r.key));
        const apply = () => {
            if (signal.aborted || current !== revision) return;
            const update = (node, { item, key }, i) => {
                const track = i === room.current_index ? 'playing' : i === room.prefetch_index ? 'prefetch' : 'normal';
                const fresh = !node.dataset.key;
                const changed = node.dataset.track !== track;
                if (animate && fresh) node.dataset.motion = 'entering';
                else if (animate && node.dataset.index !== String(i)) node.dataset.motion = 'moving';
                else delete node.dataset.motion;
                node.dataset.index = String(i);
                node.dataset.key = key;
                node.dataset.track = track;
                node.dataset.source = source(item);
                node.dataset.media = source(item) === 'ncm' ? 'audio' : 'video';
                node.setAttribute('aria-current', String(track === 'playing'));
                const [idx, art, body] = node.children;
                idx.textContent = i + 1;
                const src = cover(item, false);
                if (fresh || art.dataset.url !== src) {
                    art.dataset.url = src;
                    art.dataset.state = 'ready';
                    art.innerHTML = src ? '<img alt="" loading="lazy" referrerpolicy="no-referrer">' : icon('music');
                    if (src) art.firstElementChild.src = src;
                }
                body.children[0].textContent = title(item);
                body.children[0].title = title(item);
                body.children[1].textContent = [duration(item.duration_ms), meta(item)].filter(Boolean).join(' · ');
                if (fresh || changed) body.children[2].innerHTML = badges(item, track);
            };
            const diff = () => patchKeyedList(list, rows, { key: r => r.key, create, update });
            if (animate && !reduce()) return flip(list, diff, { duration: 380, signal });
            diff();
        };
        finish?.();
        let leaving = false;
        for (const el of list.children) {
            el.inert = !keys.has(el.dataset.key);
            if (animate && el.inert) {
                el.dataset.motion = 'leaving';
                leaving = true;
            }
        }
        if (leaving) finish = ctx.timeout(apply, 200);
        else return apply();
    }

    function render() {
        const room = store.get('room').snapshot;
        if (previous && room && previous.session_id === room.session_id && previous.rev === room.rev &&
            previous.current_index === room.current_index && previous.prefetch_index === room.prefetch_index &&
            previous.play_mode === room.play_mode) { previous = room; return; }
        const same = previous && room && previous.session_id === room.session_id;
        const edit = hint?.after === room && hint?.before.rev === previous?.rev ? hint : null;
        hint = null;
        rows = room ? reconcile(same ? rows : [], room, edit, allocate) : [];
        previous = room;
        stage(room);
        find('.queue__count').textContent = rows.length + ' / 500';
        find('.queue__revision').textContent = room ? 'rev ' + room.rev : '';
        find('.queue').dataset.hasItems = String(rows.length > 0);
        find('.queue').dataset.capacity = rows.length >= 500 ? 'full' : 'available';
        find('.queue-limit').textContent = room?.current_index < 0 ?
            '队列已满 · 500 / 500。当前暂无播放，插播或立即播放会替换整个队列。' :
            '队列已满 · 500 / 500。请先移除部分曲目。插播或立即播放会替换队尾曲目。';
        find('.empty-state').hidden = !!rows.length;
        return patch(room, same && !reduce());
    }

    async function click(event) {
        const button = event.target.closest('button');
        if (button?.dataset.source) return ctx.bus.emit('search:focus', { source: button.dataset.source });
        const action = button?.dataset.action;
        if (action === 'mode') return commands.cyclePlayMode({ signal });
        if (action === 'clear') return commands.clearQueue({ signal });
        if (['prev', 'next', 'shuffle'].includes(action)) return commands.control(action, { signal });
        const row = event.target.closest('.queue-row');
        if (!row || row.inert) return;
        const key = row.dataset.key;
        let index = rows.findIndex(r => r.key === key);
        if (index < 0) return;
        if (action !== 'more') return commands.jump(index, { signal });
        const selection = await ctx.overlays.popover.open(button, [
            { id: 'pin', icon: 'arrow-up-to-line', label: '置顶', disabled: !index },
            { id: 'up', icon: 'arrow-up', label: '上移', disabled: !index },
            { id: 'down', icon: 'arrow-down', label: '下移', disabled: index === rows.length - 1 },
            { id: 'remove', icon: 'trash-2', tone: 'danger', label: '从队列移除' }
        ], { signal });
        if (signal.aborted || !selection) return;
        index = rows.findIndex(r => r.key === key);
        if (index < 0) return;
        if (selection === 'pin') return commands.pinToTop(index, { signal });
        if (selection === 'remove') return commands.remove(index, { signal });
        return commands.move(index, index + (selection === 'up' ? -1 : 1), { signal });
    }
    function mount() {
        root.innerHTML = `<section class="now-playing" data-slot="now-playing">
          <div class="now-playing__artwork"></div><div class="now-playing__body">
            <div class="now-playing__badges"></div><h2 class="now-playing__title"></h2>
            <p class="now-playing__meta"></p><span class="now-playing__position"></span> <span class="now-playing__duration"></span>
          </div></section>
          <div class="playback-controls" data-slot="playback-controls">
            <button class="icon-button" aria-label="上一首" data-action="prev">${icon('skip-back')}</button>
            <button class="icon-button" aria-label="下一首" data-action="next">${icon('skip-forward')}</button>
            <button class="button playback-controls__mode" data-action="mode" title="切换播放模式"></button>
            <button class="icon-button" aria-label="洗牌" data-action="shuffle">${icon('shuffle')}</button>
            <button class="icon-button" aria-label="清空队列" data-action="clear">${icon('trash-2')}</button>
          </div>
          <section class="panel queue">
            <div class="queue__header">
              <div class="vrc-queue-title-group"><h2>同步队列</h2><span class="queue__count"></span></div>
              <span class="queue__revision"></span></div>
            <div class="queue-limit" role="status"></div>
            <div class="panel__actions"><button class="button button--text" data-source="ncm">搜歌</button>
              <button class="button button--text" data-source="playlist">歌单导入</button>
              <button class="button button--text" data-source="bili">B站视频</button></div>
            <ol class="queue-list" data-slot="queue-list"></ol><div class="empty-state">队列中暂无曲目</div>
          </section>`;
        list = find('.queue-list');
        ctx.listen(root, 'click', click);
        ctx.listen(root, 'error', e => {
            if (e.target.tagName !== 'IMG') return;
            const art = e.target.parentElement;
            art.dataset.state = 'error';
            if (art.classList.contains('media-row__cover')) art.innerHTML = icon('music');
        }, true);
        ctx.listen(root, 'load', e => {
            if (e.target.tagName === 'IMG') e.target.parentElement.dataset.state = 'ready';
        }, true);
        ctx.listen(list, 'animationend', e => {
            if (e.target.dataset.motion !== 'leaving') delete e.target.dataset.motion;
        });
        ctx.on('queue:identity', value => { hint = value; });
        ctx.subscribe('room', s => s.snapshot, render);
        ctx.subscribe('shell', s => s.reducedMotion, value => {
            if (value) for (const node of list.children) cancelMotion(node);
        });
    }
    return { mount, render };
}
