import { attachSlidingPill, replayMotion } from './core/motion.js';
import { isBiliQuery, isPlaylistQuery } from './sources/registry.js';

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

const sources = {
    ncm: '搜索歌曲、歌手或粘贴链接',
    playlist: '粘贴网易云歌单链接或 ID',
    bili: '搜索视频、UP 主、BV 或链接'
};
const modes = [['arrow-right', '顺序播放'], ['repeat', '列表循环'], ['repeat-1', '单曲循环'], ['shuffle', '随机播放']];
const connections = { connected: '已连接', waiting: '待连接', offline: '已离线', 'claim-expired': '认领过期' };
const syncLabels = { idle: '尚未同步', syncing: '同步中', stale: '同步中断，显示上次数据', retrying: '正在重试同步', error: '同步失败' };
const action = name => '[data-shell-action="' + name + '"]';
const show = (node, visible) => { node.hidden = node.inert = !visible; };
const focus = node => node?.focus({ preventScroll: true });

function bindSearch({ form, store, bus, sourceRegistry, queueCommands, signal, reveal, listen }) {
    const input = form.querySelector('input');
    const chips = form.querySelector('.source-switch');
    const quick = form.querySelector('[data-slot="search-quick"]');
    const toggle = form.querySelector(action('quick-toggle'));
    const clearButton = form.querySelector(action('search-clear'));
    const append = form.querySelector(action('quick-append'));
    const play = form.querySelector(action('quick-now'));
    const state = () => store.get('search');
    const patch = values => store.update('search', s => ({ ...s, ...values }));
    const empty = { state: 'idle', query: '', page: 1, resultType: null, error: null, items: [],
        total: 0, hasMore: false, playlist: null, biliVideo: null };
    let timer, controller, composing = false, ordering = false;

    function showQuick(open) {
        show(quick, open);
        toggle.setAttribute('aria-expanded', String(open));
    }
    function capacity() {
        append.disabled = ordering || store.get('room').snapshot?.queue.length >= 500;
        play.disabled = ordering;
    }
    function render(s) {
        if (!composing && input.value !== s.draft) input.value = s.draft;
        input.placeholder = sources[s.source];
        form.setAttribute('aria-busy', String(s.state === 'loading'));
        clearButton.hidden = !s.draft;
        toggle.hidden = !s.draft.trim();
        for (const btn of chips.querySelectorAll('button')) {
            btn.setAttribute('aria-pressed', String(s.source === btn.dataset.source));
        }
        const playlist = s.source === 'playlist';
        append.querySelector('span').textContent = playlist ? '整单加入' : '直接加入';
        play.querySelector('span').textContent = playlist ? '替换播放' : '直接播放';
    }
    function cancel() {
        clearTimeout(timer);
        controller?.abort();
    }
    function reset(source, draft = '') {
        cancel();
        showQuick(false);
        patch({ ...empty, source, draft, requestId: state().requestId + 1 });
    }
    function clear() {
        reset(state().source);
        focus(input);
    }
    // The request belongs to the shell, so reloading a results renderer cannot cancel it.
    async function resolve(query, source, page, requestId) {
        const local = controller = new AbortController();
        const current = () => !local.signal.aborted && !signal.aborted && requestId === state().requestId;
        try {
            const adapter = await sourceRegistry.resolve(query, { selected: source, intent: 'search' });
            if (!current()) return;
            if (!adapter) throw new Error('暂无可用来源');
            if (adapter.id !== source) patch({ source: adapter.id });
            const result = await sourceRegistry.run(adapter.id, 'resolve', query, { page, pageSize: 10, signal: local.signal });
            if (!current()) return;
            if (!result.ok) throw result.error;
            const model = result.value;
            const playlist = model.kind === 'collection' ? model : null;
            const biliVideo = model.kind === 'video' ? model : null;
            const items = model.items ?? model.children ?? [model];
            const resultType = playlist ? 'ncm_playlist' : biliVideo ? 'bili_info' : adapter.id === 'bili' ? 'bili_search' : 'ncm';
            patch({ items, playlist, biliVideo, resultType, total: items.length, hasMore: !!model.hasNext,
                state: items.length ? 'ready' : 'empty' });
        } catch (error) {
            if (current()) patch({ state: 'error', error: error.message || '搜索失败' });
        }
    }
    function submit({ query: draft = input.value, source = state().source, page = 1 } = {}, debounce = false) {
        if (composing || !Object.hasOwn(sources, source) || typeof draft !== 'string' || !Number.isInteger(page) || page < 1) return;
        reveal(false);
        const query = draft.trim();
        if (!query) return reset(source, draft);
        cancel();
        // Mirror the registry's explicit-link precedence for the quick action labels.
        const song = /music\.163\.com\/(?:#\/)?song\b|(?:^|\/)song\/\d+/i.test(query);
        const bili = isBiliQuery(query);
        const playlist = isPlaylistQuery(query);
        source = bili ? 'bili' : playlist ? 'playlist' : song ? 'ncm' : source;
        const requestId = state().requestId + 1;
        patch({ ...empty, draft, query, source, page, requestId, state: 'loading' });
        showQuick(debounce && (song || bili || playlist || /^\d+$/.test(query)));
        const run = () => resolve(query, source, page, requestId);
        if (debounce) timer = setTimeout(run, 300);
        else return run();
    }
    function focusSource(payload) {
        const source = payload?.source ?? payload ?? state().source;
        if (!Object.hasOwn(sources, source)) return;
        reveal(true);
        if (source !== state().source) reset(source, input.value);
        focus(input);
        input.select();
    }
    async function order(mode) {
        const { requestId, draft, source } = state();
        if (ordering || !draft.trim()) return;
        ordering = true;
        capacity();
        try {
            const data = await queueCommands.quickOrder(draft, mode, { signal });
            if (data && !signal.aborted && requestId === state().requestId && source === state().source && input.value === draft) clear();
        } finally {
            ordering = false;
            if (!signal.aborted) capacity();
        }
    }

    listen(form, 'submit', event => {
        event.preventDefault();
        if (composing) return;
        showQuick(false);
        return submit();
    });
    listen(input, 'compositionstart', () => { composing = true; cancel(); showQuick(false); });
    listen(input, 'compositionend', () => { composing = false; submit({}, true); });
    listen(input, 'input', event => {
        if (!composing && !event.isComposing) submit({}, true);
    });
    listen(input, 'keydown', event => {
        if (event.key === 'Enter' && event.isComposing) event.preventDefault();
    });
    listen(chips, 'click', event => {
        const button = event.target.closest('button[data-source]');
        if (!button) return;
        submit({ source: button.dataset.source });
        focus(input);
    });
    listen(clearButton, 'click', clear);
    listen(toggle, 'click', () => showQuick(quick.hidden));
    listen(append, 'click', () => order('append'));
    listen(play, 'click', () => order('play_now'));
    listen(form.ownerDocument, 'pointerdown', event => {
        if (!form.contains(event.target)) showQuick(false);
    });
    listen(form, 'focusout', event => {
        if (event.relatedTarget && !form.contains(event.relatedTarget)) showQuick(false);
    });
    signal.addEventListener('abort', cancel, { once: true });
    bus.on('search:focus', focusSource, { signal });
    bus.on('search:submit', payload => submit(payload), { signal });
    bus.on('search:clear', clear, { signal });
    store.subscribe('search', s => s, render, { signal, immediate: true });
    store.subscribe('room', s => s.snapshot?.queue.length, capacity, { signal, immediate: true });
    return {
        focusSource,
        dismiss() {
            if (quick.hidden) return false;
            showQuick(false);
            focus(input);
            return true;
        }
    };
}

function bindPlayer({ bar, mini, mobileControls, badge, tabs, store, api, queueCommands, signal, listen }) {
    const controls = bar.querySelector('.playback-controls').cloneNode(true);
    controls.removeAttribute('data-slot');
    mobileControls.replaceChildren(controls, bar.querySelector('.player-bar__status').cloneNode(false));
    const players = [bar, mobileControls, mini];
    const covers = players.flatMap(node => [...node.querySelectorAll('img')]);
    const commands = {
        'player-prev': () => queueCommands.control('prev', { signal }),
        'player-next': () => queueCommands.control('next', { signal }),
        'player-shuffle': () => queueCommands.control('shuffle', { signal }),
        'player-mode': () => queueCommands.cyclePlayMode({ signal }),
        'player-clear': () => queueCommands.clearQueue({ signal }),
        'player-primary': () => store.get('room').snapshot?.current_index < 0
            ? queueCommands.jump(0, { signal }) : queueCommands.control('next', { signal })
    };
    const buttons = players.flatMap(node => [...node.querySelectorAll('[data-shell-action^="player-"]')]);
    for (const button of buttons) listen(button, 'click', commands[button.dataset.shellAction]);
    for (const img of covers) listen(img, 'error', () => { img.hidden = true; });

    function render({ status, snapshot: room, sync, connection }) {
        const active = status === 'active' && !!room;
        const count = room?.queue.length ?? 0;
        const song = room?.queue[room.current_index];
        const src = song?.source || (song?.bvid ? 'bili' : 'ncm');
        const title = song ? song.title || song.bvid || '歌曲 ' + song.song_id :
            !room ? '尚未创建房间' : count ? '暂无播放' : '队列为空';
        const meta = song ? [song.artist, song.album].filter(Boolean).join(' · ') :
            count ? '选择队列中的曲目开始播放' : '搜索歌曲或粘贴链接点歌';
        const playing = active && !!song && connection === 'connected' && sync === 'synced';
        const seconds = Math.floor(song?.duration_ms / 1000);
        const duration = seconds > 0 ? Math.floor(seconds / 60) + ':' + String(seconds % 60).padStart(2, '0') : '';
        const detail = sync === 'synced' ? (connection === 'connected' ? 'VRChat 已同步' : connections[connection]) : syncLabels[sync];
        const position = song ? '第 ' + (room.current_index + 1) + ' / ' + count + ' 首' : count ? '共 ' + count + ' 首' : title;
        const line = room ? [position, duration, detail].filter(Boolean).join(' · ') :
            status === 'restoring' ? '正在恢复房间' : status === 'expired' ? '房间已过期' : title;
        const url = song && api.media.coverUrl(song.song_id, { picUrl: song.pic_url, source: src, size: '160y160' });

        for (const img of covers) {
            if (!url) {
                img.removeAttribute('src');
                img.hidden = true;
            } else if (img.getAttribute('src') !== url) {
                img.src = url;
                img.hidden = false;
                replayMotion(img, 'entering');
            }
        }
        for (const node of players) {
            for (const [selector, text] of [['[data-track-title]', title], ['[data-track-meta]', meta], ['.player-bar__status', line]]) {
                const field = node.querySelector(selector);
                if (field && field.textContent !== text) field.title = field.textContent = text;
            }
        }
        const sourceBadge = bar.querySelector('[data-kind="source"]');
        sourceBadge.hidden = !song;
        sourceBadge.dataset.source = src;
        sourceBadge.textContent = src === 'bili' ? 'B站' : src === 'ncm_mv' ? '网易云 MV' : '网易云';
        bar.querySelector('[data-kind="playing"]').hidden = !playing;
        bar.dataset.playing = String(playing);
        bar.querySelector('[data-player-count]').textContent = count;
        bar.querySelector(action('panel-queue')).setAttribute('aria-label', '播放队列 ' + count + ' 项');
        tabs.querySelector('[data-queue-count]').textContent = '(' + count + '/500)';
        badge.hidden = bar.querySelector('.player-bar__room').hidden = !active;
        const code = room?.room_code || '';
        for (const block of [badge, bar]) {
            block.querySelector('[data-room-code]').textContent = code;
            const copy = block.querySelector(action('copy-room'));
            copy.title = '复制房间号 ' + code;
            copy.setAttribute('aria-label', copy.title + '，' + connections[connection]);
        }
        const label = badge.querySelector('[data-connection]');
        label.dataset.connection = connection;
        label.textContent = connections[connection];
        badge.dataset.connection = connection;
        badge.title = detail;
        for (const button of buttons) {
            const name = button.dataset.shellAction;
            button.disabled = !active || (name !== 'player-mode' && count === 0) || (name === 'player-shuffle' && count < 2);
            if (name === 'player-mode') {
                const index = String(room?.play_mode ?? 1);
                const [icon, text] = modes[index];
                if (button.dataset.playMode !== index) {
                    if (button.dataset.playMode) replayMotion(button, 'mode-pop');
                    button.dataset.playMode = index;
                    button.querySelector('use').setAttribute('href', '#i-' + icon);
                    button.title = text + '，切换播放模式';
                    button.setAttribute('aria-label', button.title);
                }
            } else if (name === 'player-primary') {
                button.classList.toggle('is-playing', !!song);
                button.title = song ? '切歌，播放下一首' : '播放';
                button.setAttribute('aria-label', button.title);
                button.querySelector('use').setAttribute('href', song ? '#i-skip-forward' : '#i-play');
            }
        }
    }
    store.subscribe('room', s => s, render, { signal, immediate: true });
}

export function createShell({ root, store, storage, api, overlays, bus, sourceRegistry, roomSession, queueCommands }) {
    const doc = root.ownerDocument || root;
    const view = doc.defaultView;
    const owner = new AbortController();
    const { signal } = owner;
    const slot = name => root.querySelector('[data-slot="' + name + '"]');
    const app = root.matches?.('[data-slot="app"]') ? root : slot('app');
    const top = slot('top-bar');
    const form = slot('global-search');
    const library = slot('library-pane');
    const main = slot('main-stage');
    const panel = slot('playback-pane');
    const tabs = slot('panel-tabs');
    const tabButtons = [...tabs.querySelectorAll('[role="tab"]')];
    const bar = slot('player-bar');
    const mini = slot('mini-player');
    const mobileControls = slot('mobile-controls');
    const bottom = slot('bottom-nav');
    const nav = slot('main-nav');
    const scrim = slot('drawer-scrim');
    const shortcuts = slot('source-shortcuts');
    const appearance = slot('appearance-controls');
    const appearanceButton = top.querySelector(action('appearance'));
    const searchButton = top.querySelector(action('search-open'));
    const shellAreas = [top, nav, bottom, bar, mini, panel.querySelector('header')];
    const buttons = selector => shellAreas.flatMap(area => [...area.querySelectorAll(selector)]);
    const modeButtons = buttons('[data-mode]');
    const libraryButtons = buttons(action('library-toggle'));
    const panelButtons = buttons(action('panel-stage') + ',' + action('panel-queue'));
    const mobile = view.matchMedia('(width < 720px)');
    const desktop = view.matchMedia('(width >= 1100px)');
    const state = () => store.get('shell');
    const patch = values => {
        if (Object.keys(values).some(key => state()[key] !== values[key])) store.update('shell', s => ({ ...s, ...values }));
    };
    const listen = (node, type, fn) => node.addEventListener(type, event => {
        const report = error => { if (!signal.aborted) overlays.toast.show(error.message, 'error', { signal }); };
        try { Promise.resolve(fn(event)).catch(report); }
        catch (error) { report(error); }
    }, { signal });
    const onAction = (name, fn) => {
        for (const button of buttons(action(name))) listen(button, 'click', fn);
    };
    let search, returnTarget;
    let desktopSection = 'stage';
    const pageOffsets = { room: 0, login: 0 };

    function resize() {
        const viewport = desktop.matches ? 'desktop' : mobile.matches ? 'mobile' : 'medium';
        const previous = state();
        if (previous.viewport === 'desktop' && viewport !== 'desktop') desktopSection = previous.activeSection;
        const restore = panel.contains(doc.activeElement) || library.contains(doc.activeElement);
        patch({ viewport, activeSection: desktop.matches ? desktopSection : 'discover',
            libraryOpen: false, appearanceOpen: false, searchOpen: mobile.matches && form.contains(doc.activeElement) });
        if (restore && !desktop.matches) focus(main);
    }
    function restoreFocus() {
        const target = returnTarget;
        returnTarget = null;
        if (target?.isConnected && target.getClientRects().length) focus(target);
        else focus(main);
    }
    function closePanel() {
        const restore = panel.contains(doc.activeElement) || mobile.matches;
        patch({ activeSection: 'discover' });
        if (restore) restoreFocus();
    }
    function openPanel(section) {
        if (section !== 'stage' && section !== 'queue') return;
        if (!panel.contains(doc.activeElement)) returnTarget = doc.activeElement;
        patch({ activeSection: section, libraryOpen: false, appearanceOpen: false, searchOpen: false });
        focus(tabs.querySelector('[data-panel-target="' + section + '"]'));
    }
    function openLibrary() {
        if (desktop.matches) {
            library.scrollTop = 0;
            focus(library);
            return;
        }
        returnTarget = doc.activeElement;
        patch({ libraryOpen: true, activeSection: 'discover', mode: 'room', appearanceOpen: false, searchOpen: false });
        focus(library);
    }
    function closeLibrary() {
        patch({ libraryOpen: false });
        restoreFocus();
    }
    function setMode(mode) {
        const fromDrawer = !desktop.matches && library.contains(doc.activeElement);
        patch({ mode: mode === 'login' ? 'login' : 'room', libraryOpen: false, searchOpen: false, appearanceOpen: false,
            ...(!desktop.matches && { activeSection: 'discover' }) });
        if (fromDrawer) focus(main);
    }
    function jumpToSection(name) {
        if (name === 'discover') {
            setMode('room');
            closePanel();
            focus(main);
        } else openPanel(name);
    }
    function revealSearch(selecting) {
        patch({ mode: 'room', libraryOpen: false, appearanceOpen: false,
            searchOpen: mobile.matches && (selecting || form.contains(doc.activeElement)),
            ...(!desktop.matches && { activeSection: 'discover' }) });
        main.scrollTop = 0;
    }
    function renderShell(s, previous) {
        const open = s.activeSection !== 'discover';
        const modal = s.viewport === 'mobile' && open;
        const drawer = s.viewport === 'medium' && (open || s.libraryOpen);
        Object.assign(app.dataset, {
            view: s.mode, panel: open ? s.activeSection : 'closed', libraryOpen: s.libraryOpen,
            searchOpen: s.searchOpen, appearanceOpen: s.appearanceOpen
        });
        if (previous?.mode !== s.mode) {
            if (previous) pageOffsets[previous.mode] = main.scrollTop;
            for (const [mode, page] of [['room', slot('room-page')], ['login', slot('admin-page')]]) {
                show(page, s.mode === mode);
                if (s.mode === mode) replayMotion(page, 'page-enter');
            }
            main.scrollTop = pageOffsets[s.mode];
        }
        for (const button of modeButtons) {
            const active = button.dataset.mode === s.mode && !(bottom.contains(button) && (s.libraryOpen || open));
            button.setAttribute('aria-current', active ? 'page' : 'false');
        }
        for (const button of libraryButtons) {
            button.setAttribute('aria-expanded', String(s.libraryOpen));
            button.setAttribute('aria-current', s.libraryOpen ? 'page' : 'false');
        }
        for (const button of panelButtons) {
            const selected = button.dataset.shellAction === 'panel-' + s.activeSection;
            button.setAttribute('aria-pressed', String(selected));
            if (bottom.contains(button)) button.setAttribute('aria-current', open ? 'page' : 'false');
        }
        for (const tab of tabButtons) {
            const selected = tab.dataset.panelTarget === s.activeSection;
            tab.setAttribute('aria-selected', String(selected));
            tab.tabIndex = selected ? 0 : -1;
            if (selected) panel.querySelector('#panel-body').setAttribute('aria-labelledby', tab.id);
        }
        panel.inert = !open;
        if (modal) {
            panel.setAttribute('role', 'dialog');
            panel.setAttribute('aria-modal', 'true');
        } else {
            panel.removeAttribute('role');
            panel.removeAttribute('aria-modal');
        }
        library.inert = s.viewport !== 'desktop' && !s.libraryOpen;
        main.inert = modal || drawer || s.libraryOpen;
        top.inert = mini.inert = bottom.inert = modal;
        scrim.hidden = !drawer;
        searchButton.setAttribute('aria-expanded', String(s.searchOpen));
        searchButton.querySelector('use').setAttribute('href', s.searchOpen ? '#i-x' : '#i-search');
        searchButton.title = s.searchOpen ? '收起搜索' : '打开搜索';
        searchButton.setAttribute('aria-label', searchButton.title);
        appearanceButton.setAttribute('aria-expanded', String(s.appearanceOpen));
        show(appearance, s.viewport === 'desktop' || s.appearanceOpen);
    }

    function navigation(container, selector, attribute) {
        const items = [...container.querySelectorAll(selector)];
        attachSlidingPill(container, selector, button => {
            const value = button.getAttribute(attribute);
            return value && value !== 'false';
        }, { signal });
        listen(container, 'keydown', event => {
            const index = items.indexOf(event.target);
            if (index < 0) return;
            const next = { ArrowLeft: index - 1, ArrowRight: index + 1, ArrowUp: index - 1,
                ArrowDown: index + 1, Home: 0, End: items.length - 1 }[event.key];
            if (next === undefined) return;
            event.preventDefault();
            const button = items[(next + items.length) % items.length];
            focus(button);
            if (container === tabs) openPanel(button.dataset.panelTarget);
        });
    }
    function escape(event) {
        if (event.key !== 'Escape' || event.isComposing || event.defaultPrevented) return;
        if (slot('overlay-root').querySelector('dialog[open], [role="menu"]')) return;
        const s = state();
        if (s.appearanceOpen) {
            patch({ appearanceOpen: false });
            focus(appearanceButton);
        } else if (s.libraryOpen) closeLibrary();
        else if (panel.contains(doc.activeElement) && s.activeSection !== 'discover') closePanel();
        else if (search.dismiss()) { /* keep the search field open */ }
        else if (s.searchOpen) {
            patch({ searchOpen: false });
            focus(searchButton);
        } else if (s.activeSection !== 'discover') closePanel();
        else return;
        event.preventDefault();
    }
    function mount() {
        resize();
        bindAppearance(root, storage, signal, patch);
        store.subscribe('shell', s => s, renderShell, { signal, immediate: true });
        const locks = buttons('[data-lock]');
        store.subscribe('admin', s => s.status, status => {
            const unlocked = status === 'unlocked';
            for (const use of locks) {
                use.setAttribute('href', unlocked ? '#i-lock-keyhole-open' : '#i-lock-keyhole');
                use.closest('button').title = unlocked ? '登录管理，已解锁' : '登录管理，未解锁';
            }
        }, { signal, immediate: true });
        search = bindSearch({ form, store, bus, sourceRegistry, queueCommands, signal, reveal: revealSearch, listen });
        bindPlayer({ bar, mini, mobileControls, badge: slot('room-mini'), tabs, store, api, queueCommands, signal, listen });

        navigation(nav, 'button', 'aria-current');
        navigation(bottom, 'button', 'aria-current');
        navigation(tabs, '[role="tab"]', 'aria-selected');
        navigation(slot('source-switch'), 'button', 'aria-pressed');
        for (const button of modeButtons) listen(button, 'click', () => setMode(button.dataset.mode));
        for (const tab of tabButtons) listen(tab, 'click', () => openPanel(tab.dataset.panelTarget));
        for (const button of shortcuts.querySelectorAll('[data-source]')) {
            listen(button, 'click', () => search.focusSource(button.dataset.source));
        }
        onAction('copy-room', () => roomSession.copyRoomCode());
        onAction('library-toggle', () => state().libraryOpen ? closeLibrary() : openLibrary());
        onAction('show-stage', () => openPanel('stage'));
        onAction('panel-close', closePanel);
        for (const name of ['stage', 'queue']) {
            onAction('panel-' + name, () => state().activeSection === name ? closePanel() : openPanel(name));
        }
        onAction('appearance', () => patch({ appearanceOpen: !state().appearanceOpen }));
        onAction('search-open', () => {
            if (state().searchOpen) patch({ searchOpen: false });
            else search.focusSource();
        });
        listen(doc, 'pointerdown', event => {
            if (state().appearanceOpen && !appearance.contains(event.target) && !appearanceButton.contains(event.target)) {
                patch({ appearanceOpen: false });
            }
        });
        listen(scrim, 'click', () => state().libraryOpen ? closeLibrary() : closePanel());
        listen(doc, 'keydown', escape);
        listen(mobile, 'change', resize);
        listen(desktop, 'change', resize);
        bus.on('panel:open', payload => openPanel(payload?.section), { signal });
        bus.on('panel:close', closePanel, { signal });
        bus.on('library:open', openLibrary, { signal });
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
