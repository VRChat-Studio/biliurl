import { patchKeyedList } from '../core/dom.js';
import { flip, reducedMotion, cancelMotion, replayMotion } from '../core/motion.js';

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

const show = (node, visible) => { node.hidden = node.inert = !visible; };

function playbackStatus({ connection, sync, status }) {
    if (sync !== 'synced') return ({
        stale: '同步中断，显示上次数据', retrying: '正在重试同步', error: '同步失败', idle: '尚未同步'
    })[sync] || '同步中';
    if (status !== 'active') return '同步中';
    return ({ connected: '播放中', offline: 'VRChat 已离线', 'claim-expired': '认领窗口已结束' })[connection] || '等待 VRChat 认领';
}

// The displayed order can wrap or skip ahead. Keep the original index on every instance.
function project(rows, room) {
    if (!rows.length) return [];
    const { current_index: current, play_mode: mode, prefetch_index: next } = room;
    const indexed = rows.map((row, index) => ({ ...row, index }));
    const result = [];
    function group(items, name, label) {
        items.forEach((row, i) => result.push({ ...row, group: name, label: i ? '' : label }));
    }
    if (current < 0) {
        group(indexed, 'upcoming', '待播放');
        return result;
    }
    group([indexed[current]], 'current', '当前播放');
    const before = indexed.slice(0, current);
    const after = indexed.slice(current + 1);
    if (mode === 0 || mode === 1) {
        group(mode === 1 ? after.concat(before) : after, 'upcoming', '接下来播放');
        if (mode === 0) group(before, 'other', '其余曲目');
    } else {
        const upcoming = mode === 3 && current !== next && indexed[next];
        if (upcoming) group([upcoming], 'upcoming', '接下来播放');
        group(before.concat(after).filter(row => row !== upcoming), 'other', '其余曲目');
    }
    return result;
}

export function createFeature(ctx) {
    const { root, store, api, services: { queueCommands: commands }, signal } = ctx;
    const find = q => root.querySelector(q);
    const reduce = () => reducedMotion() || store.get('shell').reducedMotion;
    let list, previous, hint, pending, coverKey, previousStatus;
    let serial = 0, rows = [];
    const allocate = item => ({ id: identity(item), key: 'item-' + ++serial });

    function cover(t, large) {
        return api.media.coverUrl(t.song_id, {
            picUrl: t.pic_url, source: source(t), size: large ? '480y480' : '60y60'
        });
    }

    function stage(room, status) {
        const item = room?.queue[room.current_index];
        const video = !!item && (room.current_media_type ? room.current_media_type === 'video' : source(item) !== 'ncm');
        const state = !room ? 'no-room' : !room.queue.length ? 'empty' : item ? 'playing' : 'idle';
        const playing = !!item && status === '播放中';
        const node = find('.now-playing');
        node.dataset.playback = state;
        node.dataset.playing = String(playing);
        node.dataset.media = video ? 'video' : 'audio';
        const text = item ? title(item) : { 'no-room': '尚未创建房间', empty: '队列为空', idle: '暂无播放' }[state];
        const { main, sub, full } = splitTrackTitle(text);
        find('.now-playing__title').title = full;
        find('.track-title__main').textContent = main;
        const subtitle = find('.track-title__sub');
        subtitle.textContent = sub;
        show(subtitle, !!sub);
        find('.now-playing__meta').textContent = item ? meta(item) : state === 'idle'
            ? '选择队列中的曲目开始播放' : '搜索歌曲、导入歌单或粘贴 B站链接点歌';
        find('.now-playing__position').textContent = item ? `第 ${room.current_index + 1} / ${room.queue.length} 首` : '';
        find('.now-playing__duration').textContent = item ? duration(item.duration_ms) : '';
        find('.now-playing__badges').innerHTML = item ? badges(item, playing ? 'playing' : 'normal') +
            (playing ? '' : `<span class="badge">${status}</span>`) : '';
        show(find('.visualizer-bars'), playing);
        const art = find('.now-playing__artwork');
        const url = item && cover(item, true);
        const key = item ? rows[room.current_index].key + ':' + url + ':' + video : state;
        if (coverKey !== key) {
            const hadCover = coverKey !== undefined;
            coverKey = key;
            art.dataset.state = url ? 'loading' : 'empty';
            art.innerHTML = `<span class="player-glow" aria-hidden="true"></span>${icon(video ? 'video' : 'music')}`;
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
        show(find('.player-glow'), playing);
        const next = room?.queue[room.prefetch_index];
        const loop = next && room.prefetch_index === room.current_index;
        const nextButton = find('.next-up__item');
        show(find('.next-up'), !!room?.queue.length);
        const name = next ? title(next) : '暂无预加载曲目';
        nextButton.title = name + ' · 查看完整队列';
        nextButton.querySelector('.media-row__title').textContent = name;
        nextButton.querySelector('.media-row__meta').textContent = loop ? '循环播放当前曲目' : next ? meta(next) : '查看播放队列';
        thumbnail(nextButton.querySelector('.media-row__cover'), next);
    }

    function thumbnail(art, item) {
        const src = item && cover(item, false) || '';
        const symbol = item ? (source(item) === 'ncm' ? 'music' : 'video') : 'list-music';
        if (art.dataset.url === src && art.dataset.icon === symbol) return;
        art.dataset.url = src;
        art.dataset.icon = symbol;
        art.dataset.state = src ? 'loading' : 'empty';
        art.innerHTML = src ? '<img alt="" loading="lazy" referrerpolicy="no-referrer">' : icon(symbol);
        if (src) art.firstElementChild.src = src;
    }

    function create() {
        const el = root.ownerDocument.createElement('li');
        el.className = 'media-row queue-row';
        el.dataset.slot = 'queue-item';
        el.innerHTML = `<h3 class="queue-group__title"></h3>
          <span class="media-row__index" data-numeric></span><span class="media-row__cover"></span>
          <div class="media-row__body"><div class="media-row__title"></div><div class="media-row__meta"></div>
          <div class="media-row__badges"></div></div>
          <span class="media-row__duration" data-numeric></span>
          <div class="media-row__actions queue-row__actions">
            <button class="icon-button media-row__primary" data-action="jump" aria-label="跳播" title="跳播">${icon('play')}</button>
            <button class="icon-button media-row__overflow" data-action="more" aria-haspopup="menu" aria-expanded="false" aria-label="更多操作">${icon('ellipsis')}</button>
          </div>`;
        return el;
    }

    function patch(room, animate, playing) {
        pending?.cancel();
        pending = undefined;
        const display = project(rows, room);
        const keys = new Set(rows.map(row => row.key));
        const apply = () => {
            if (signal.aborted) return;
            pending = undefined;
            const motion = animate && !reduce() && !find('.queue').hidden;
            const update = (node, { item, key, index, group, label }, position) => {
                const track = index === room.current_index ? 'playing' : index === room.prefetch_index ? 'prefetch' : 'normal';
                const active = track === 'playing' && playing;
                const fresh = !node.dataset.key;
                const changed = node.dataset.track !== track || node.dataset.playing !== String(active);
                if (motion && fresh) node.dataset.motion = 'entering';
                else if (motion && node.dataset.position !== String(position)) node.dataset.motion = 'moving';
                else delete node.dataset.motion;
                node.inert = false;
                Object.assign(node.dataset, { key, index, position, group, track, playing: active,
                    source: source(item), media: source(item) === 'ncm' ? 'audio' : 'video' });
                node.setAttribute('aria-current', String(track === 'playing'));
                const [heading, idx, art, body, time] = node.children;
                heading.textContent = label;
                show(heading, !!label);
                idx.textContent = index + 1;
                thumbnail(art, item);
                body.children[0].textContent = title(item);
                body.children[0].title = title(item);
                body.children[1].textContent = meta(item);
                time.textContent = duration(item.duration_ms);
                if (fresh || changed) body.children[2].innerHTML = badges(item, active || track === 'prefetch' ? track : 'normal');
            };
            const diff = () => patchKeyedList(list, display, { key: r => r.key, create, update });
            if (motion) return flip(list, diff, { duration: 380, signal });
            diff();
        };
        let leaving = false;
        for (const el of list.children) {
            el.inert = !keys.has(el.dataset.key);
            if (animate && el.inert) {
                el.dataset.motion = 'leaving';
                leaving = true;
            }
        }
        if (leaving) pending = { cancel: ctx.timeout(apply, 200), apply };
        else return apply();
    }

    function stopMotion() {
        for (const node of list.children) {
            cancelMotion(node);
            delete node.dataset.motion;
        }
        if (pending) {
            pending.cancel();
            return pending.apply();
        }
    }

    function renderSection(section) {
        show(find('.now-playing'), section === 'stage');
        show(find('.queue'), section === 'queue');
        if (section !== 'queue') return stopMotion();
    }

    function render() {
        const state = store.get('room');
        const room = state.snapshot;
        const status = playbackStatus(state);
        const same = previous && room && previous.session_id === room.session_id && previous.room_id === room.room_id;
        const unchanged = same && previous.rev === room.rev && previous.current_index === room.current_index &&
            previous.prefetch_index === room.prefetch_index && previous.play_mode === room.play_mode &&
            previous.current_media_type === room.current_media_type;
        const edit = same && hint?.after === room && hint.before.rev === previous.rev ? hint : null;
        hint = null;
        previous = room;
        if (unchanged && previousStatus === status) return;
        previousStatus = status;
        if (!unchanged) rows = room ? reconcile(same ? rows : [], room, edit, allocate) : [];
        stage(room, status);
        const queue = find('.queue');
        const full = rows.length >= 500;
        find('.queue__revision').textContent = room ? 'rev ' + room.rev : '';
        find('.queue__clear').disabled = !rows.length;
        queue.dataset.hasItems = String(rows.length > 0);
        queue.dataset.capacity = full ? 'full' : 'available';
        const limit = find('.queue-limit');
        show(limit, full);
        limit.textContent = !full ? '' : room.current_index < 0 ?
            '队列已满 · 500 / 500。当前暂无播放，插播或立即播放会替换整个队列。' :
            '队列已满 · 500 / 500。请先移除部分曲目。插播或立即播放会替换队尾曲目。';
        show(find('.empty-state'), !rows.length);
        show(list, !!rows.length);
        if (!same) list.scrollTop = 0;
        return patch(room, same && rows.length && !queue.hidden && !reduce(), status === '播放中');
    }

    async function click(event) {
        const button = event.target.closest('button');
        if (button?.dataset.source) return ctx.bus.emit('search:focus', { source: button.dataset.source });
        const action = button?.dataset.action;
        if (action === 'queue') return ctx.bus.emit('panel:open', { section: 'queue' });
        if (action === 'clear') return commands.clearQueue({ signal });
        const row = event.target.closest('.queue-row');
        if (!row || row.inert || event.target.closest('.queue-group__title')) return;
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
        if (signal.aborted || !selection || find('.queue').hidden) return;
        index = rows.findIndex(r => r.key === key);
        if (index < 0) return;
        if (selection === 'pin' && index > 0) return commands.pinToTop(index, { signal });
        if (selection === 'remove') return commands.remove(index, { signal });
        if (selection === 'up' && index > 0) return commands.move(index, index - 1, { signal });
        if (selection === 'down' && index < rows.length - 1) return commands.move(index, index + 1, { signal });
    }

    function mount() {
        root.innerHTML = `<section class="now-playing" data-slot="now-playing" hidden inert>
            <div class="now-playing__artwork"></div>
            <span class="visualizer-bars" aria-hidden="true">${'<span></span>'.repeat(7)}</span>
            <div class="now-playing__body">
                <div class="now-playing__badges"></div>
                <h2 class="now-playing__title"><span class="track-title__main"></span><span class="track-title__sub"></span></h2>
                <p class="now-playing__meta"></p>
                <span class="now-playing__position" data-numeric></span> <span class="now-playing__duration" data-numeric></span>
            </div>
            <section class="next-up">
                <header class="next-up__header"><h3>接下来播放</h3>
                    <button class="button button--text" data-action="queue">查看队列</button>
                </header>
                <button class="next-up__item" data-action="queue">
                    <span class="media-row__cover"></span>
                    <span class="media-row__body"><span class="media-row__title"></span><span class="media-row__meta"></span></span>
                    ${icon('arrow-right')}
                </button>
            </section>
        </section>
        <section class="queue" hidden inert>
            <header class="queue__header">
                <span class="queue__revision badge" data-numeric></span>
                <button class="queue__clear button button--text" data-action="clear">${icon('trash-2')}清空队列</button>
            </header>
            <div class="queue-limit" role="status" hidden inert></div>
            <ol class="queue-list" data-slot="queue-list" aria-label="播放队列"></ol>
            <div class="empty-state"><p>队列中暂无曲目</p>
                <div class="button-group">
                    <button class="button button--tonal" data-source="ncm">搜歌</button>
                    <button class="button button--text" data-source="playlist">导入歌单</button>
                    <button class="button button--text" data-source="bili">B站</button>
                </div>
            </div>
        </section>`;
        list = find('.queue-list');
        ctx.listen(root, 'click', click);
        ctx.listen(root, 'error', e => {
            if (e.target.tagName !== 'IMG' || !root.contains(e.target)) return;
            const art = e.target.parentElement;
            art.dataset.state = 'error';
            if (art.classList.contains('media-row__cover')) art.innerHTML = icon(art.dataset.icon);
            else e.target.remove();
        }, true);
        ctx.listen(root, 'load', e => {
            if (e.target.tagName === 'IMG' && root.contains(e.target)) e.target.parentElement.dataset.state = 'ready';
        }, true);
        ctx.listen(list, 'animationend', e => {
            if (e.target.dataset.motion !== 'leaving') delete e.target.dataset.motion;
        });
        ctx.on('queue:identity', value => { hint = value; });
        ctx.subscribe('room', s => s, render);
        ctx.subscribe('shell', s => s.activeSection, renderSection, { immediate: true });
        ctx.subscribe('shell', s => s.reducedMotion, value => { if (value) return stopMotion(); });
        const media = root.ownerDocument.defaultView.matchMedia('(prefers-reduced-motion: reduce)');
        ctx.listen(media, 'change', event => { if (event.matches) return stopMotion(); });
    }
    return { mount, render };
}
