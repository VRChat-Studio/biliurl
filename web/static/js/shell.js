import { attachSlidingPill, replayMotion } from './core/motion.js';

const themes = { auto: ['跟随系统', 'monitor'], light: ['浅色', 'sun'], dark: ['深色', 'moon'] };

export function readAppearance(storage) {
    const theme = storage.get('theme');
    return {
        theme: Object.hasOwn(themes, theme) ? theme : 'auto',
        material: storage.get('material') === 'solid' ? 'solid' : 'frosted',
        reducedMotion: storage.get('reducedMotion') === 'true'
    };
}

export function bindAppearance(root, storage, signal, update) {
    const doc = root.ownerDocument || root;
    const theme = root.querySelector('[data-slot="theme-switch"]');
    const material = root.querySelector('[data-slot="material-switch"]');
    const motion = root.querySelector('[data-slot="motion-switch"]');
    function sync() {
        const prefs = readAppearance(storage);
        Object.assign(doc.documentElement.dataset, prefs);
        const [label, icon] = themes[prefs.theme];
        const use = theme.querySelector('use');
        use.setAttribute('href', use.getAttribute('href').split('#')[0] + '#i-' + icon);
        theme.title = '主题为' + label + '，点击切换';
        theme.setAttribute('aria-label', theme.title);
        if (material) {
            material.textContent = prefs.material === 'solid' ? '实色' : '磨砂';
            material.setAttribute('aria-label', '磨砂材质');
            material.setAttribute('aria-pressed', String(prefs.material === 'frosted'));
            material.title = '切换磨砂与实色';
        }
        if (motion) {
            motion.setAttribute('aria-pressed', String(prefs.reducedMotion));
            motion.title = prefs.reducedMotion ? '恢复动画' : '减弱动画';
        }
        update?.(prefs);
    }
    function bind(button, key, next, onToggle) {
        button?.addEventListener('click', () => {
            storage.set(key, next(readAppearance(storage)[key]));
            sync();
            onToggle?.();
        }, { signal });
    }
    bind(theme, 'theme', current => ({ auto: 'light', light: 'dark', dark: 'auto' })[current], () => {
        replayMotion(theme?.querySelector('svg'), 'icon-pop');
    });
    bind(material, 'material', current => current === 'frosted' ? 'solid' : 'frosted', () => {
        replayMotion(material, 'mode-pop');
    });
    bind(motion, 'reducedMotion', current => !current, () => {
        replayMotion(motion?.querySelector('svg'), 'icon-pop');
    });
    doc.defaultView.addEventListener('storage', sync, { signal });
    sync();
}

export function createShell({ root, store, storage, api, overlays, roomSession, queueCommands }) {
    const doc = root.ownerDocument || root;
    const view = doc.defaultView;
    const owner = new AbortController();
    const { signal } = owner;
    const find = selector => root.querySelector(selector);
    const slot = name => find('[data-slot="' + name + '"]');
    const mini = slot('room-mini');
    const player = slot('mini-player');
    const cover = player.querySelector('img');
    const mobile = view.matchMedia('(width < 720px)');
    const medium = view.matchMedia('(720px <= width < 1100px)');
    const modes = [...root.querySelectorAll('[data-mode]')];
    const sections = [...slot('section-nav').querySelectorAll('[data-section]')];
    const state = () => store.get('shell');
    const patch = values => store.update('shell', s => ({ ...s, ...values }));
    const setMode = mode => patch({ mode: mode === 'login' ? 'login' : 'room' });
    const listen = (node, type, fn) => node.addEventListener(type, fn, { signal });
    const target = name => {
        const queue = slot('queue');
        if (name === 'discover') return slot('search');
        if (name === 'stage') return slot('now-playing') || find('.now-playing') || queue;
        return queue.querySelector('.queue__header, [data-slot="queue-header"], .queue-list') || queue;
    };

    function jumpToSection(name) {
        if (!sections.some(button => button.dataset.section === name)) return;
        patch({ mode: 'room', activeSection: name });
        const node = target(name);
        node.tabIndex = -1;
        node.focus({ preventScroll: true });
        const reduced = state().reducedMotion || view.matchMedia('(prefers-reduced-motion: reduce)').matches;
        node.scrollIntoView({ block: 'start', behavior: reduced ? 'auto' : 'smooth' });
    }

    function renderRoom() {
        const { status, snapshot: room, connection, sync } = store.get('room');
        const active = status === 'active' && !!room;
        mini.hidden = player.hidden = !active;
        find('.top-bar__brand').hidden = active && (mobile.matches || medium.matches);
        if (!active) return;
        const song = room.queue[room.current_index];
        const pos = song ? (room.current_index + 1) + '/' + room.queue.length : room.queue.length + ' 首';
        const source = song?.source === 'bili' || song?.bvid ? 'B站' : song?.source === 'ncm_mv' ? '网易云 MV' : '网易云';
        const title = song ? [source, song.title || song.bvid || '歌曲 ' + song.song_id, song.artist].filter(Boolean).join(' · ')
            : room.queue.length ? '暂无播放' : '队列为空';
        const statusText = { connected: '已连接', offline: '已离线', waiting: '待连接', 'claim-expired': '认领过期' };
        const badge = find('[data-connection]');
        badge.dataset.connection = connection;
        badge.textContent = statusText[connection];
        badge.title = ({ stale: '数据可能过期', retrying: '同步重试中', error: '同步失败', synced: '已同步' })[sync] || '';
        find('[data-room-code]').textContent = room.room_code;
        find('[data-action="copy"]').setAttribute('aria-label', '复制房间号 ' + room.room_code);
        const track = find('[data-room-track]');
        track.hidden = mobile.matches;
        track.textContent = [room.username && '@' + room.username, title, pos].filter(Boolean).join(' · ');
        track.title = track.textContent;
        find('[data-action="return"]').hidden = state().mode === 'room' || mobile.matches;
        find('.mini-player__title').textContent = title + ' · ' + pos;
        find('[data-action="next"]').disabled = !room.queue.length;
        const url = song && mobile.matches && api.media.coverUrl(song.song_id, {
            picUrl: song.pic_url, source: song.source, size: '80y80'
        });
        if (!url) {
            cover.hidden = true;
            cover.removeAttribute('src');
        } else if (cover.getAttribute('src') !== url) {
            cover.hidden = false;
            cover.src = url;
        }
    }

    let activeMode = null;
    function renderMode(mode) {
        const changed = activeMode !== mode;
        activeMode = mode;
        for (const [name, page] of [['room', slot('room-page')], ['login', slot('admin-page')]]) {
            const visible = mode === name;
            page.hidden = page.inert = !visible;
            if (visible && changed) replayMotion(page, 'page-enter');
        }
        for (const button of modes) button.setAttribute('aria-current', button.dataset.mode === mode ? 'page' : 'false');
        renderRoom();
    }

    function mount() {
        bindAppearance(root, storage, signal, patch);
        const subscription = { signal, immediate: true };
        store.subscribe('shell', s => s.mode, renderMode, subscription);
        store.subscribe('shell', s => s.activeSection, name => {
            for (const button of sections) button.setAttribute('aria-current', button.dataset.section === name ? 'location' : 'false');
        }, subscription);
        store.subscribe('room', s => s, renderRoom, subscription);
        store.subscribe('admin', s => s.status, status => {
            for (const use of root.querySelectorAll('[data-lock]')) {
                use.setAttribute('href', status === 'unlocked' ? '#i-lock-keyhole-open' : '#i-lock-keyhole');
            }
        }, subscription);
        for (const nav of [slot('main-nav'), slot('bottom-nav'), slot('section-nav')]) {
            attachSlidingPill(nav, 'button', btn => {
                const cur = btn.getAttribute('aria-current');
                return !!cur && cur !== 'false';
            }, { signal });
        }
        for (const button of modes) listen(button, 'click', () => setMode(button.dataset.mode));
        for (const button of sections) listen(button, 'click', () => jumpToSection(button.dataset.section));
        for (const nav of [slot('main-nav'), slot('bottom-nav'), slot('section-nav')]) {
            listen(nav, 'keydown', event => {
                const items = [...nav.querySelectorAll('button')];
                const index = items.indexOf(event.target);
                const next = { ArrowLeft: index - 1, ArrowRight: index + 1, Home: 0, End: items.length - 1 }[event.key];
                if (next === undefined) return;
                event.preventDefault();
                items[(next + items.length) % items.length].focus();
            });
        }
        listen(cover, 'error', () => { cover.hidden = true; });
        listen(mobile, 'change', renderRoom);
        listen(medium, 'change', renderRoom);
        listen(view, 'scroll', () => {
            if (!medium.matches || state().mode !== 'room') return;
            const offset = slot('section-nav').getBoundingClientRect().bottom + 32;
            const name = sections.map(button => button.dataset.section)
                .filter(key => target(key).getBoundingClientRect().top <= offset).pop() || 'discover';
            if (name !== state().activeSection) patch({ activeSection: name });
        });
        const actions = {
            copy: () => roomSession.copyRoomCode(), return: () => setMode('room'),
            stage: () => jumpToSection('stage'), next: () => queueCommands.control('next', { signal })
        };
        for (const [action, run] of Object.entries(actions)) {
            listen(find('[data-action="' + action + '"]'), 'click', async () => {
                try { await run(); }
                catch (error) { overlays.toast.show(error.message, 'error', { signal }); }
            });
        }
    }
    return { mount, setMode, jumpToSection, dispose: () => owner.abort() };
}

// Each disclosure owns its requests, image, clock and polling channel.
// The platform supplies the wire format and the meaning of each status code.
export function createQrDisclosure(ctx, { label, lifetime, generate, check, states, success }) {
    const { root, signal, store } = ctx;
    const section = root.querySelector('.qr-login');
    const trigger = root.querySelector('[data-qr-trigger]');
    const epoch = store.get('admin').epoch;
    section.innerHTML = `<div>
        <div class="qr-login__frame" hidden>
            <img class="qr-login__image" data-slot="qr-image" alt="登录二维码">
        </div>
        <p class="qr-login__status" data-slot="qr-status" role="status"></p>
        <p class="field__hint" data-countdown></p>
        <div class="qr-login__actions button-group">
            <button type="button" class="button button--tonal" data-refresh>刷新二维码</button>
            <button type="button" class="button button--text" data-cancel>取消扫码</button>
        </div>
    </div>`;
    const frame = section.querySelector('.qr-login__frame');
    const status = section.querySelector('.qr-login__status');
    const countdown = section.querySelector('[data-countdown]');
    const refresh = section.querySelector('[data-refresh]');
    let generation = 0;
    let operation, cancelClock;
    function invalidate() {
        generation++;
        operation?.abort();
        cancelClock?.();
        frame.hidden = true;
        frame.querySelector('img').removeAttribute('src');
        countdown.textContent = '';
    }
    function paint(state, message) {
        section.dataset.qr = state;
        status.textContent = message;
        refresh.disabled = state === 'generating';
    }
    function finish(state, message) {
        invalidate();
        paint(state, message);
    }
    function close() {
        if (section.contains(root.ownerDocument.activeElement)) trigger.focus();
        trigger.setAttribute('aria-expanded', 'false');
        if (trigger.hasAttribute('data-method')) trigger.setAttribute('aria-pressed', 'false');
        section.dataset.open = 'false';
        section.inert = true;
        finish('idle', '');
    }
    async function start() {
        if (signal.aborted || store.get('admin').status !== 'unlocked' || store.get('shell').mode !== 'login') return;
        invalidate();
        const token = generation;
        const current = () => token === generation && !signal.aborted && store.get('admin').epoch === epoch &&
            store.get('admin').status === 'unlocked' && store.get('shell').mode === 'login';
        operation = new AbortController();
        const owner = operation.signal;
        section.inert = false;
        section.dataset.open = 'true';
        trigger.setAttribute('aria-expanded', 'true');
        if (trigger.hasAttribute('data-method')) trigger.setAttribute('aria-pressed', 'true');
        paint('generating', '正在生成二维码…');
        let result;
        try {
            result = await generate(owner);
        } catch (error) {
            if (current()) finish('error', error.message || '二维码生成失败，请重试');
            return;
        }
        if (!current()) return;
        const { key, image } = result;
        if (typeof image !== 'string' || !/^data:image\/(?:png|jpeg|webp|svg\+xml);base64,[a-z0-9+/]+={0,2}$/i.test(image)) {
            finish('error', '未收到有效的二维码图片，请刷新');
            return;
        }
        const previous = frame.querySelector('img');
        const img = previous.cloneNode(false);
        previous.replaceWith(img);
        img.addEventListener('error', ctx.guard('event', () => {
            if (current()) finish('error', '二维码图片加载失败，请刷新');
        }), { signal: owner });
        img.src = image;
        frame.hidden = false;
        const waiting = '请使用' + label + ' APP 扫码登录';
        paint('waiting', waiting);
        const deadline = Date.now() + lifetime;
        const tick = () => {
            if (!current()) return false;
            const left = Math.ceil((deadline - Date.now()) / 1000);
            if (left <= 0) {
                finish('timeout', '二维码已超时，请刷新');
                return false;
            }
            countdown.textContent = left + ' 秒后超时';
            return true;
        };
        tick();
        cancelClock = ctx.interval(tick, 1000);
        ctx.poller.register(ctx.id + ':qr', {
            signal: owner, intervalMs: 2000, immediate: false, visibility: true, backoff: 1,
            task: ctx.guard('timer', async ({ signal: requestSignal }) => {
                if (!tick()) return;
                let data;
                try {
                    data = await check(key, { signal: requestSignal });
                } catch (error) {
                    if (!current() || requestSignal.aborted) return;
                    if (['network', 'timeout'].includes(error.kind)) status.textContent = '连接暂时中断，正在重试…';
                    else finish('error', '扫码状态检查失败，请刷新');
                    return;
                }
                if (!tick() || requestSignal.aborted) return;
                const state = states[data.code];
                if (state === 'success') {
                    finish('success', '扫码确认成功，正在检查账号');
                    const completed = generation;
                    const ok = await success();
                    if (completed === generation && !signal.aborted) {
                        if (ok) paint('success', label + '登录成功');
                        else paint('error', '未能确认登录状态，请刷新账号信息');
                    }
                } else if (state === 'expired') finish(state, '二维码已失效，请刷新');
                else paint(state, state === 'scanned' ? '已扫码，请在手机上确认登录' : waiting);
            })
        });
    }
    ctx.listen(refresh, 'click', start);
    ctx.listen(section.querySelector('[data-cancel]'), 'click', close);
    ctx.onDispose(invalidate);
    close();
    return { start, close, toggle: () => section.dataset.open === 'true' ? close() : start() };
}
