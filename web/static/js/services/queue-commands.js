import { createSourceRegistry } from '../sources/registry.js';

const LIMIT = 500;
const modes = ['顺序播放', '列表循环', '单曲循环', '随机播放'];

function sameRoom(a, b) {
    return a && b && a.room_id === b.room_id && a.session_id === b.session_id;
}

export function createQueueCommands({ api, store, bus, roomSession, overlays, sources, sourceRegistry }) {
    const registry = sourceRegistry ?? sources ?? createSourceRegistry({ api });
    const owner = new AbortController();
    const current = () => roomSession.getSnapshot();
    let tail = Promise.resolve();

    async function permitted(cmd, room, signal) {
        const confirm = (title, message, accept) =>
            overlays.dialog.confirm({ title, message, accept, signal, tone: 'danger' });
        const { kind, body } = cmd;
        const count = room.queue.length;
        if (kind === 'clear') {
            return count > 0 && confirm('清空队列', `将移除当前队列中的 ${count} 项并停止播放。`, '清空');
        }
        if (kind === 'importPlaylist' && body.replace) {
            const preview = store.get('search')?.playlist;
            const songs = preview && String(preview.id) === String(body.playlist_id)
                ? preview.children : (await api.media.playlistTracks(body.playlist_id, { signal })).songs;
            if (!songs?.length) throw new Error('未获取到歌单曲目，已取消替换');
            return confirm('替换队列并立即播放',
                `将清空当前 ${count} 项，最多导入 500 项。若歌单为空或读取失败，将保留原队列。`,
                '替换播放');
        }
        if (!['add', 'importPlaylist'].includes(kind)) return true;
        if (['play_next', 'play_now'].includes(body.mode)) {
            if (count && room.current_index < 0) {
                return confirm('将替换当前队列',
                    `当前暂无播放。继续操作将替换已有的 ${count} 项，并从新加入的曲目开始播放。`, '替换并播放');
            }
            if (count >= LIMIT) {
                const n = Math.min(body.items?.length ?? 1, LIMIT);
                return confirm('队列已满', `继续将移除队尾 ${n} 项，可能包含当前播放项。`, '继续');
            }
        } else if (count >= LIMIT) {
            throw new Error('队列已满，最多 500 项，本次未加入');
        }
        return true;
    }

    async function send(cmd, room, signal) {
        signal.throwIfAborted();
        const id = room.room_code ?? room.room_id;
        const opts = { signal };
        switch (cmd.kind) {
            case 'add':
                try { return await api.queue.add(id, cmd.body, opts); }
                catch (error) {
                    if (!cmd.fallback || error.status !== 400) throw error;
                    const retry = await cmd.fallback(error, opts);
                    signal.throwIfAborted();
                    return api.queue.add(id, retry.body, opts);
                }
            case 'importPlaylist': return api.queue.importPlaylist(id, cmd.body, opts);
            case 'jump': return api.queue.jump(id, cmd.index, opts);
            case 'remove': return api.queue.remove(id, cmd.index, opts);
            case 'move': return api.queue.move(id, cmd.from, cmd.to, opts);
            case 'mode':
                return api.queue.control(id, { action: 'set_mode', play_mode: (room.play_mode + 1) % 4 }, opts);
            default: return api.queue.control(id, { action: cmd.kind }, opts);
        }
    }

    function notifyResult(data, cmd, autoCreated, signal) {
        // The player bar and queue reflect the confirmed playback state directly.
        if (['pause', 'play', 'toggle_pause'].includes(cmd.kind)) return;
        const { room, feedback } = data;
        if (feedback) {
            const prefix = autoCreated ? '已自动申请房间 ' : '房间 ';
            const title = cmd.displayTitle || data.added?.title;
            const label = title && data.queue_result?.accepted === 1 ? `「${title}」` : '';
            overlays.toast.show(prefix + room.room_code + ' · ' + label + feedback.message, feedback.type, { signal });
            return;
        }
        const text = {
            mode: '播放模式 · ' + modes[room.play_mode],
            clear: '队列已清空', shuffle: '队列已洗牌', remove: '已从队列移除',
            jump: '已切换播放 · ' + (room.queue[room.current_index]?.title || '当前曲目')
        }[cmd.kind];
        if (text) overlays.toast.show(text, 'success', { signal });
    }

    async function execute(build, initial, signal) {
        if (signal.aborted) return null;
        const cmd = await build();
        if (signal.aborted) return null;
        const ordering = ['add', 'importPlaylist'].includes(cmd.kind);
        if (!ordering && !initial) return null;
        if (initial && !sameRoom(initial, current())) throw new Error('房间已切换，请重新操作');
        if (cmd.kind === 'add' && !cmd.body.query && !cmd.body.items?.length) throw new Error('没有可加入的曲目');
        const { room, autoCreated } = await roomSession.ensureRoom({ signal });
        if (initial && !sameRoom(initial, room)) throw new Error('房间已切换，请重新操作');
        if (['jump', 'remove', 'move'].includes(cmd.kind)) {
            if (room.rev !== initial.rev) throw new Error('队列已更新，请重新选择曲目');
            const indices = cmd.kind === 'move' ? [cmd.from, cmd.to] : [cmd.index];
            if (indices.some(i => !Number.isInteger(i) || i < 0 || i >= room.queue.length)) return null;
            if (cmd.kind === 'move' && cmd.from === cmd.to) return null;
        }
        if (signal.aborted || !await permitted(cmd, room, signal) || signal.aborted) return null;
        const before = current();
        if (!sameRoom(before, room) || room.rev !== before.rev || store.get('room').status !== 'active') {
            throw new Error('房间或队列已更新，请重新操作');
        }
        bus.emit('queue:write-start', { before });
        let data;
        let missing = false;
        try {
            data = await send(cmd, before, signal);
            if (signal.aborted) return null;
            bus.emit('queue:identity', { before, after: data.room, cmd, result: data.queue_result });
            notifyResult(data, cmd, autoCreated, signal);
            return data;
        } catch (error) {
            data = error.result;
            missing = error.code === 'room_not_found';
            throw error;
        } finally {
            bus.emit('queue:write-end', { before, room: signal.aborted ? null : data?.room, missing: !signal.aborted && missing });
        }
    }

    function submit(build, { signal: caller } = {}) {
        const signal = caller ? AbortSignal.any([owner.signal, caller]) : owner.signal;
        const initial = current();
        const run = tail.then(() => execute(build, initial, signal)).catch(error => {
            if (signal.aborted || error.kind === 'aborted') return null;
            const uncertain = ['network', 'timeout', 'invalid_response'].includes(error.kind);
            overlays.toast.show(uncertain ? '操作结果待确认，请刷新队列后核对' : error.message || '队列操作失败',
                'error', { signal });
            return null;
        });
        tail = run;
        return run;
    }

    function addItems({ items, mode = 'append', displayTitle = '' }, options) {
        return submit(() => ({ kind: 'add', body: { items, mode }, displayTitle }), options);
    }

    function quickOrder(query, mode = 'append', options) {
        const selected = store.get('search').source;
        return submit(async () => {
            const input = query.trim();
            if (!input) throw new Error('请输入关键词、歌曲 ID 或链接');
            const adapter = await registry.resolve(input, { selected, intent: 'quick' });
            if (!adapter) throw new Error('暂无可用来源');
            const order = await registry.run(adapter.id, 'buildOrder', input, mode);
            if (!order.ok) throw order.error;
            return order.value;
        }, options);
    }

    function importPlaylist({ playlist_id, playlistId, replace = false, play_now, playNow = false }, options) {
        return submit(() => ({
            kind: 'importPlaylist',
            body: { playlist_id: playlist_id ?? playlistId, replace, play_now: play_now ?? playNow }
        }), options);
    }

    const control = (action, options) => submit(() => ({ kind: action === 'set_mode' ? 'mode' : action }), options);
    const move = (from, to, options) => submit(() => ({ kind: 'move', from, to }), options);
    return {
        addItems, quickOrder, importPlaylist, control, move,
        orderFromSource: (id, input, action, page, options) => submit(async () => {
            const result = await registry.run(id, 'buildOrder', input, action, page);
            if (!result.ok) throw result.error;
            return result.value;
        }, options),
        cyclePlayMode: options => control('mode', options),
        jump: (index, options) => submit(() => ({ kind: 'jump', index }), options),
        pinToTop: (index, options) => move(index, 0, options),
        remove: (index, options) => submit(() => ({ kind: 'remove', index }), options),
        clearQueue: options => control('clear', options),
        dispose: () => owner.abort()
    };
}
