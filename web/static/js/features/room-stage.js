const levels = {
    standard: '标准音质', higher: '较高音质', exhigh: '极高音质',
    lossless: '无损音质', hires: 'Hi-Res 音质'
};
const connections = {
    waiting: '等待 VRChat 认领', connected: 'VRChat 已连接',
    offline: 'VRChat 已离线', 'claim-expired': '认领窗口已结束'
};
const syncLabels = {
    idle: '尚未同步', syncing: '同步中', synced: '已同步',
    stale: '同步中断，显示上次数据', retrying: '正在重试同步', error: '同步失败'
};
const icon = name => `<svg slot="icon" class="icon" aria-hidden="true" focusable="false"><use href="#i-${name}"></use></svg>`;

export function createFeature(ctx) {
    const { root, store, services: { roomSession: service } } = ctx;
    const find = selector => root.querySelector(selector);
    const slot = key => find(`[data-slot="${key}"]`);
    const show = (node, visible) => { node.hidden = node.inert = !visible; };
    let busy = false;
    let session;
    let cancelCopy;

    function drawer(open) {
        const panel = slot('room-bind');
        const trigger = find('[data-action="bind"]');
        panel.dataset.open = String(open);
        const restore = !open && panel.contains(root.ownerDocument.activeElement);
        show(panel, open);
        trigger.setAttribute('aria-expanded', String(open));
        if (open) {
            find('#room-bind-name').value = service.getSnapshot()?.username || store.get('preferences').username;
            find('#room-bind-name').focus();
        } else if (restore) trigger.focus();
    }

    function tick() {
        const { snapshot: room, lastSyncedAt, sync } = store.get('room');
        if (!room) return;
        const elapsed = Math.max(0, Math.floor((Date.now() - lastSyncedAt) / 1000));
        const details = [];
        if (room.last_heartbeat_ago_sec != null) {
            details.push(`上次心跳距今约 ${Math.round(room.last_heartbeat_ago_sec + elapsed)} 秒`);
        }
        if (!room.claimed) {
            const seconds = Math.max(0, room.claim_open_seconds - elapsed);
            details.push(seconds ? `认领窗口剩余 ${seconds} 秒` : '可重新开放认领');
        } else if (!room.vrc_connected) details.push('已认领，断开后可重新开放');
        if (sync !== 'synced') details.push(`上次同步于 ${elapsed} 秒前`);
        slot('room-heartbeat').textContent = details.join(' · ');
    }

    function renderPool() {
        const { status, data: p, error } = store.get('pool');
        const bar = slot('pool-status');
        bar.dataset.state = status;
        const stats = slot('pool-stats');
        show(stats, !!p);
        if (p) {
            slot('pool-rooms').textContent = (p.active_rooms ?? p.comm_slots_used) + ' / ' + p.comm_slots_total + ' 槽';
            slot('pool-audio').textContent = p.audio_pool_pinned + ' / ' + p.audio_pool_total;
            slot('pool-covers').textContent = p.cover_pool_pinned + ' / ' + p.cover_pool_total;
        }
        const failed = status === 'error';
        const message = slot('pool-message');
        message.textContent = failed ? '资源池更新失败 · ' + error : '正在读取服务器资源池';
        show(message, failed || !p);
        show(find('[data-action="pool"]'), failed);
    }

    function render() {
        const { snapshot: room, status, connection, sync, syncError } = store.get('room');
        const pending = busy || ['joining', 'creating'].includes(status) || (status === 'restoring' && sync === 'syncing');
        const prefs = store.get('preferences');
        root.dataset.room = status;
        show(slot('room-setup'), !room);
        show(slot('room-active'), !!room);
        const message = { creating: '正在申请房间号', joining: '正在加入房间', restoring: '正在恢复房间',
            expired: '原房间已过期或已关闭' }[status];
        slot('room-message').textContent = message ?? '';
        show(slot('room-message'), !!message);
        const label = slot('sync-status');
        label.dataset.sync = sync;
        label.textContent = syncLabels[sync];
        slot('sync-error').textContent = syncError || '';
        show(slot('sync-error'), !!syncError);
        show(label, sync !== 'idle');
        show(find('[data-action="refresh"]'), ['error', 'stale'].includes(sync));
        for (const node of root.querySelectorAll(
            'md-outlined-text-field, md-outlined-select, md-filled-button, md-filled-tonal-button, md-outlined-button, md-text-button'
        )) {
            node.disabled = pending;
        }
        if (find('#room-name') !== root.ownerDocument.activeElement) find('#room-name').value = prefs.username;
        find('#room-quality').value = levels[prefs.audioLevel] ? prefs.audioLevel : 'standard';
        renderPool();
        if (session !== room?.session_id) {
            session = room?.session_id;
            drawer(false);
            cancelCopy?.();
            slot('copy-text').textContent = '复制房间号';
        }
        const code = slot('room-code');
        code.textContent = code.dataset.roomCode = room?.room_code ?? '';
        if (!room) return;
        slot('room-connection').dataset.connection = connection;
        slot('room-connection').textContent = connections[connection];
        slot('room-user').dataset.user = room.username ? 'bound' : 'anonymous';
        slot('room-user').textContent = room.username ? '用户 ' + room.username : '匿名临时房间';
        slot('bind-label').textContent = room.username ? '切换用户' : '绑定用户';
        slot('quality').dataset.level = room.audio_level;
        slot('quality').textContent = '优先使用' + (levels[room.audio_level] || room.audio_level);
        slot('slots').textContent = [['通信', room.comm_slot], ['音频', room.audio_slot], ['封面', room.cover_slot]]
            .map(([name, id]) => name + (id != null && id >= 0 ? ' #' + id : '未分配')).join(' · ');
        tick();
    }

    async function perform(task) {
        if (busy) return;
        busy = true;
        render();
        try { return await task(); }
        finally {
            busy = false;
            if (!ctx.signal.aborted) render();
        }
    }

    async function click(event) {
        const button = event.target.closest('[data-action]');
        if (!button || button.disabled) return;
        switch (button.dataset.action) {
            case 'bind': return drawer(slot('room-bind').dataset.open !== 'true');
            case 'cancel': return drawer(false);
            case 'refresh': return service.refreshRoom();
            case 'pool': return service.refreshPool();
            case 'reopen': return perform(() => service.reopenRoom({ signal: ctx.signal }));
            case 'switch': return perform(() => service.switchRoom({ signal: ctx.signal }));
            case 'close': return perform(() => service.closeRoom({ signal: ctx.signal }));
            case 'copy': {
                const original = session;
                if (await service.copyRoomCode() && !ctx.signal.aborted && session === original) {
                    cancelCopy?.();
                    slot('copy-text').textContent = '已复制';
                    cancelCopy = ctx.timeout(() => { slot('copy-text').textContent = '复制房间号'; }, 1600);
                }
            }
        }
    }

    async function submit(event) {
        event.preventDefault();
        const kind = event.target.dataset.form;
        if (kind === 'create') return perform(() => service.createRoom({ username: find('#room-name').value }, { signal: ctx.signal }));
        if (kind === 'join') {
            const input = find('#room-join-code');
            if (await perform(() => service.joinRoom(input.value, { signal: ctx.signal })) && !ctx.signal.aborted) input.value = '';
        } else if (kind === 'bind') {
            const input = find('#room-bind-name');
            if (!input.value.trim()) return input.focus();
            if (await perform(() => service.bindUser(input.value, { signal: ctx.signal })) && !ctx.signal.aborted) drawer(false);
        }
    }

    function mount() {
        root.innerHTML = `<section class="room-pane room" aria-label="房间控制台">
          <header class="pane-header room-pane__header">
            <h2 class="pane-header__title">房间控制台</h2>
            <span class="badge room-sync-badge" data-sync data-slot="sync-status" role="status"></span>
          </header>
          <md-divider></md-divider>
          <div class="pane-scroll room-pane__body">
            <div class="room-setup" data-slot="room-setup">
              <p class="room-setup__description">在 VRChat 中输入 4 位房间号即可同步队列。直接点歌也会自动申请房间。</p>
              <form class="room-setup__form" data-form="create">
                <div class="room-setup__fields">
                  <md-outlined-text-field id="room-name" label="绑定用户名（可选）" maxlength="32"
                    placeholder="留空创建匿名房间" supporting-text="绑定用户名可跨会话保存队列。"></md-outlined-text-field>
                  <md-outlined-select id="room-quality" class="quality-selector" data-slot="room-quality" label="优先音质">
                    ${Object.entries(levels).map(([value, name]) =>
                        `<md-select-option value="${value}"><span slot="headline">${name}</span></md-select-option>`).join('')}
                  </md-outlined-select>
                </div>
                <md-filled-button type="submit" class="room-setup__create" data-slot="room-create">申请 4 位房间号</md-filled-button>
              </form>
              <form class="room-setup__join" data-slot="room-join" data-form="join">
                <md-outlined-text-field id="room-join-code" label="已有房间号" inputmode="numeric"
                  placeholder="输入已有房间号" autocomplete="off" required></md-outlined-text-field>
                <md-filled-tonal-button type="submit">加入房间</md-filled-tonal-button>
              </form>
            </div>
            <div data-slot="room-message" role="status"></div>
            <div class="room-summary" data-slot="room-active" hidden inert>
              <div class="room-summary__header">
                <strong class="room-summary__code tabular-nums" data-numeric data-slot="room-code" data-room-code></strong>
                <md-filled-tonal-button type="button" data-action="copy" aria-label="复制房间号" title="复制房间号">
                  ${icon('copy')}<span data-slot="copy-text">复制房间号</span>
                </md-filled-tonal-button>
              </div>
              <div class="room-summary__meta">
                <span class="connection-status" data-slot="room-connection"></span>
                <span class="connection-status__detail room-summary__detail" data-slot="room-heartbeat" data-numeric></span>
              </div>
              <div class="room-summary__meta" data-slot="room-meta">
                <span class="badge" data-slot="room-user"></span><span class="badge" data-slot="quality"></span>
                <span class="room-summary__detail" data-slot="slots"></span>
              </div>
              <div class="room-summary__actions" data-slot="room-actions">
                <md-filled-tonal-button type="button" data-action="bind" aria-expanded="false" aria-controls="room-bind-content">
                  ${icon('users')}<span data-slot="bind-label"></span>
                </md-filled-tonal-button>
                <md-filled-tonal-button type="button" data-action="reopen">重新开放认领</md-filled-tonal-button>
                <md-outlined-button type="button" data-action="switch">换房</md-outlined-button>
                <md-filled-tonal-button type="button" class="button--danger" data-action="close">关闭房间</md-filled-tonal-button>
              </div>
              <div class="room-bind" id="room-bind-content" data-slot="room-bind" data-open="false" hidden inert>
                <form class="room-bind__inner" data-form="bind">
                  <md-outlined-text-field id="room-bind-name" label="要绑定的用户名" maxlength="32" required></md-outlined-text-field>
                  <div class="room-bind__actions">
                    <md-filled-button type="submit">确认绑定</md-filled-button>
                    <md-text-button type="button" data-action="cancel">取消</md-text-button>
                  </div>
                </form>
              </div>
            </div>
            <p class="field__error" data-slot="sync-error" role="alert" hidden></p>
            <md-text-button type="button" data-action="refresh">重试同步</md-text-button>
            <section class="pool-status" data-slot="pool-status" aria-label="资源池统计">
              <dl data-slot="pool-stats" data-numeric hidden>
                <dt>活跃房间</dt><dd data-slot="pool-rooms"></dd>
                <dt>共享音频池</dt><dd data-slot="pool-audio"></dd>
                <dt>封面池</dt><dd data-slot="pool-covers"></dd>
              </dl>
              <p data-slot="pool-message"></p>
              <md-text-button type="button" data-action="pool">重试</md-text-button>
            </section>
          </div>
        </section>`;
        ctx.listen(root, 'click', click);
        ctx.listen(root, 'submit', submit);
        // MD 按钮会自行提交表单，只有单行文本框的回车需要转发。
        for (const form of root.querySelectorAll('form')) {
            const button = form.querySelector('md-filled-button[type="submit"], md-filled-tonal-button[type="submit"]');
            ctx.listen(form, 'keydown', event => {
                if (event.key !== 'Enter' || event.isComposing || event.defaultPrevented ||
                    !event.target.matches('md-outlined-text-field')) return;
                event.preventDefault();
                if (!event.repeat && !event.target.disabled && !button.disabled) form.requestSubmit();
            });
        }
        ctx.listen(find('#room-quality'), 'change', e => service.setAudioLevel(e.target.value));
        ctx.listen(find('#room-name'), 'input', e => store.update('preferences', s => ({ ...s, username: e.target.value })));
        ctx.listen(slot('room-bind'), 'keydown', e => {
            if (e.key === 'Escape' && !e.isComposing) {
                e.preventDefault();
                drawer(false);
            }
        });
        ctx.subscribe('room', s => s, render);
        ctx.subscribe('pool', s => s, renderPool);
        ctx.subscribe('preferences', s => s.audioLevel, render);
        ctx.interval(tick, 1000);
    }
    return { mount, render };
}
