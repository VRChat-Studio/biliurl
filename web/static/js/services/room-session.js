import { AUDIO_LEVELS } from '../api/index.js';

const ROOM = 'active_vrc_room_id';
const USER = 'vrc_room_username';
const LEVEL = 'vrc_room_audio_level';
const roomChannel = 'vrc-room';
const poolChannel = 'vrc-pool';

function connection(room) {
    if (room.vrc_connected) return 'connected';
    if (room.claimed) return 'offline';
    return room.claim_open_seconds > 0 ? 'waiting' : 'claim-expired';
}

export function createRoomSession({ api, store, bus, poller, storage, overlays }) {
    const owner = new AbortController();
    const { signal } = owner;
    const scoped = caller => caller ? AbortSignal.any([signal, caller]) : signal;
    const state = () => store.get('room');
    const getSnapshot = () => state().snapshot;
    const preferences = () => store.get('preferences');
    const update = patch => store.update('room', prev => ({ ...prev, ...patch }));
    const toast = (message, type = 'error') => overlays.toast.show(message, type, { signal });
    const refreshRoom = () => poller.refresh(roomChannel);
    const refreshPool = () => poller.refresh(poolChannel);
    let generation = 0;
    let saved = null;
    let initializing;
    let operation;
    let queueWriting = false;
    let failures = 0;

    function accept(room) {
        if (signal.aborted) return;
        const latest = getSnapshot();
        if (latest && latest.room_id === room.room_id && latest.session_id === room.session_id &&
            room.rev < latest.rev) return;
        failures = 0;
        saved = null;
        if (getSnapshot()?.room_code !== room.room_code) storage.set(ROOM, room.room_code);
        if (room.username && room.username !== preferences().username) {
            storage.set(USER, room.username);
            store.update('preferences', s => ({ ...s, username: room.username }));
        }
        update({
            status: 'active', snapshot: room, connection: connection(room),
            sync: 'synced', syncError: null, lastSyncedAt: Date.now()
        });
    }

    function forget(expired) {
        generation++;
        saved = null;
        failures = 0;
        storage.remove(ROOM);
        update({
            status: expired ? 'expired' : 'none', snapshot: null, connection: 'waiting',
            sync: 'idle', syncError: null, lastSyncedAt: 0
        });
        refreshPool();
    }

    // A GET started before a write must not undo the write, even at equal rev.
    bus.on('queue:write-start', () => {
        generation++;
        queueWriting = true;
    }, { signal });
    bus.on('queue:write-end', ({ before, room, missing }) => {
        queueWriting = false;
        if (getSnapshot() !== before) return;
        if (missing) forget(true);
        else if (room && room.room_id === before.room_id &&
            room.session_id === before.session_id && room.rev >= before.rev) accept(room);
        else refreshRoom();
    }, { signal });

    async function readRoom({ signal: requestSignal }) {
        const before = getSnapshot();
        const id = before?.room_code ?? saved;
        if (id == null || operation || queueWriting) return;
        // Restore and polling may overlap. Supersede old errors (including 404)
        // as well as old successes, even before the first snapshot exists.
        const token = ++generation;
        if (failures) update({ sync: 'retrying' });
        try {
            const { room } = await api.rooms.get(id, { signal: requestSignal });
            if (token !== generation || requestSignal.aborted) return;
            if (before && (before.room_id !== room.room_id || before.session_id !== room.session_id)) {
                forget(true);
                return;
            }
            accept(room);
        } catch (error) {
            if (token !== generation || requestSignal.aborted) return;
            if (error.status === 404) {
                forget(true);
                toast('VR 房间已过期或已关闭');
                return;
            }
            failures++;
            update({
                sync: !before || failures >= 3 ? 'error' : 'stale',
                syncError: error.message || '无法同步房间'
            });
            throw error;
        }
    }

    async function readPool({ signal: requestSignal }) {
        if (!store.get('pool').data) store.update('pool', { status: 'loading', data: null, error: null });
        try {
            const data = await api.rooms.pool({ signal: requestSignal });
            if (!requestSignal.aborted) store.update('pool', { status: 'ready', data, error: null });
        } catch (error) {
            if (requestSignal.aborted) return;
            store.update('pool', s => ({ ...s, status: 'error', error: error.message }));
            throw error;
        }
    }

    function init() {
        if (initializing || signal.aborted) return initializing;
        const level = storage.get(LEVEL);
        store.update('preferences', s => ({
            ...s, username: storage.get(USER, s.username).trim(),
            audioLevel: AUDIO_LEVELS.includes(level) ? level : s.audioLevel
        }));
        const id = storage.get(ROOM);
        if (/^\d{1,4}$/.test(id ?? '') && !getSnapshot()) {
            saved = id;
            update({ status: 'restoring', sync: 'syncing' });
        }
        initializing = saved == null ? Promise.resolve() : readRoom({ signal }).catch(() => {});
        poller.register(roomChannel, {
            task: readRoom, intervalMs: 2500, immediate: false, signal,
            enabled: () => !!getSnapshot() || saved != null
        });
        poller.register(poolChannel, {
            task: readPool, intervalMs: 10000, signal,
            enabled: () => store.get('shell').mode === 'room'
        });
        store.subscribe('shell', s => s.mode, mode => {
            if (mode === 'room') { refreshRoom(); refreshPool(); }
        }, { signal });
        return initializing;
    }

    async function setAudioLevel(audioLevel, options = {}) {
        const room = getSnapshot();
        const request = scoped(options.signal);
        if (!room || request.aborted) return null;
        if (!AUDIO_LEVELS.includes(audioLevel)) {
            toast('无效的音质设置');
            return null;
        }
        if (audioLevel === room.audio_level) return room;

        // The stage supplies the localized success toast after the snapshot is accepted.
        const updated = await mutate(null, async signal => {
            const data = await api.rooms.setAudioLevel(room.room_code, audioLevel, { signal });
            if (data.room.room_id !== room.room_id || data.room.session_id !== room.session_id) {
                throw new Error('房间已变更，请重新同步');
            }
            return data;
        }, null, false, request);
        if (!updated || request.aborted || getSnapshot() !== updated) return null;
        storage.set(LEVEL, updated.audio_level);
        store.update('preferences', s => ({ ...s, audioLevel: updated.audio_level }));
        return updated;
    }

    function mutate(status, task, message, auto = false, request = signal) {
        if (request.aborted) return Promise.resolve(null);
        if (queueWriting || operation) {
            toast('房间正在更新，请稍后再试', 'warning');
            return Promise.resolve(null);
        }
        const token = ++generation;
        const previous = state();
        const before = previous.snapshot;
        if (status) update({ status, sync: 'syncing', syncError: null });
        operation = Promise.resolve().then(() => {
            request.throwIfAborted();
            return task(request);
        }).then(data => {
            request.throwIfAborted();
            if (signal.aborted || token !== generation) return null;
            if (data.room) accept(data.room);
            else forget(false);
            refreshPool();
            if (!auto && message) toast(message(data.room ?? before), 'success');
            return data.room ?? true;
        }).catch(error => {
            if (signal.aborted || token !== generation) return null;
            if (before && error.code === 'room_not_found' && !status) forget(true);
            else {
                store.update('room', previous);
                if (before || saved != null) refreshRoom();
            }
            if (request.aborted) return null;
            if (auto) throw error;
            toast(error.message || '房间操作失败');
            return null;
        }).finally(() => { operation = null; });
        return operation;
    }

    function create(opts = {}, auto = false, request = signal) {
        if (request.aborted) return Promise.resolve(null);
        const username = (opts.username ?? preferences().username).trim();
        const audio_level = opts.audioLevel ?? opts.audio_level;
        const force_new = opts.forceNew ?? opts.force_new ?? false;
        if (!username) storage.remove(USER);
        else storage.set(USER, username);
        store.update('preferences', s => ({ ...s, username }));
        return mutate('creating', signal => api.rooms.create({ username, audio_level, force_new }, { signal }),
            room => '房间 ' + room.room_code + ' 已就绪', auto, request);
    }

    function createRoom(opts = {}, options = {}) {
        if ((opts.forceNew || opts.force_new) && getSnapshot()) return switchRoom(options);
        return create(opts, false, scoped(options.signal));
    }

    async function joinRoom(roomCode, options = {}) {
        const code = String(roomCode ?? '').replace(/\s+/g, '');
        if (!/^\d{1,4}$/.test(code)) {
            toast('请输入 1 至 4 位数字房间号');
            return null;
        }
        return mutate('joining', signal => api.rooms.get(code, { signal }),
            room => '已加入房间 ' + room.room_code, false, scoped(options.signal));
    }

    async function ensureRoom(options = {}) {
        const request = scoped(options.signal);
        if (initializing) await initializing;
        if (operation) {
            const result = await operation;
            if (!result || !getSnapshot()) throw new Error('房间已变更，请重新点歌');
        }
        request.throwIfAborted();
        const current = getSnapshot();
        if (current) return { room: current, autoCreated: false };
        if (saved != null) throw new Error('尚未恢复原房间，请先重试同步或手动建房');
        const room = await create({}, true, request);
        if (!room) throw new Error('无法创建房间');
        return { room, autoCreated: true };
    }

    function reopenRoom(options = {}) {
        const room = getSnapshot();
        if (!room) return Promise.resolve(null);
        return mutate(null, signal => api.rooms.reopen(room.room_code, { signal }),
            r => '房间 ' + r.room_code + ' 已重新开放认领', false, scoped(options.signal));
    }

    async function confirmRoom(room, title, message, accept, signal) {
        const ok = await overlays.dialog.confirm({ title, message, accept, signal, tone: 'danger' });
        const current = getSnapshot();
        return ok && !signal.aborted && current && current.session_id === room.session_id &&
            current.room_id === room.room_id && current.username === room.username;
    }

    async function bindUser(username, options = {}) {
        const request = scoped(options.signal);
        const room = getSnapshot();
        const name = username.trim();
        if (!room || !name) return null;
        if (room.username === name) return room;
        if (!await confirmRoom(room, '绑定用户 ' + name,
            '该用户的其他活动房间会被释放。若有已保存的非空队列，将替换当前队列。', '确认绑定', request)) return null;
        return mutate(null, signal => api.rooms.bindUser(room.room_code, name, { signal }),
            r => '已绑定用户 ' + r.username, false, request);
    }

    async function switchRoom(options = {}) {
        const request = scoped(options.signal);
        const room = getSnapshot();
        if (!room || !await confirmRoom(room, '更换房间号',
            room.username ? '原房间 ' + room.room_code + ' 将被释放，新房间会读取该用户保存的队列。'
                : '新房间不会继承匿名房间 ' + room.room_code + ' 的队列。', '换房', request)) return null;
        return create({ forceNew: true, username: room.username ?? '', audioLevel: room.audio_level }, false, request);
    }

    async function closeRoom(options = {}) {
        const request = scoped(options.signal);
        const room = getSnapshot();
        if (!room || !await confirmRoom(room, '关闭房间 ' + room.room_code,
            '关闭后，VRChat 将无法继续使用这个房间号。', '关闭房间', request)) return false;
        return !!await mutate(null, async signal => {
            try { return await api.rooms.close(room.room_code, { signal }); }
            catch (error) {
                if (error.status === 404) return { ok: true };
                throw error;
            }
        }, r => '房间 ' + r.room_code + ' 已关闭', false, request);
    }

    async function copyRoomCode() {
        const code = getSnapshot()?.room_code;
        if (!code || signal.aborted) return false;
        try {
            if (globalThis.isSecureContext && navigator.clipboard?.writeText) {
                await navigator.clipboard.writeText(code);
            } else {
                const input = document.createElement('textarea');
                const focus = document.activeElement;
                input.className = 'sr-only';
                input.value = code;
                document.body.append(input);
                try {
                    input.select();
                    if (!document.execCommand('copy')) throw new Error();
                } finally {
                    input.remove();
                    focus?.focus({ preventScroll: true });
                }
            }
            toast('已复制房间号 ' + code, 'success');
            return true;
        } catch {
            toast('复制失败，请手动输入 ' + code);
            return false;
        }
    }

    function dispose() {
        generation++;
        owner.abort();
    }

    return { init, createRoom, joinRoom, reopenRoom, bindUser, switchRoom, closeRoom,
        refreshRoom, refreshPool, ensureRoom, setAudioLevel, copyRoomCode, getSnapshot, dispose };
}
