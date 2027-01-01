import { createSourceRegistry } from '../sources/registry.js';

const LIMIT = 500;
const modes = ['顺序播放', '列表循环', '单曲循环', '随机播放'];

function sameRoom(a, b) {
    return a && b && a.room_id === b.room_id && a.session_id === b.session_id;
}

export function createQueueCommands({ api, store, bus, roomSession, overlays, sources, sourceRegistry }) {
    const registry = sourceRegistry ?? sources ?? createSourceRegistry({ api });
    const owner = new AbortController();
    const { signal } = owner;
    const current = () => roomSession.getSnapshot();
    const confirm = (title, message, accept) => overlays.dialog.confirm({ title, message, accept, signal });
    let tail = Promise.resolve();

    async function permitted(cmd, room) {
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
                `将清空当前 ${count} 项，最多导入 500 项。若服务器重新读取时歌单为空，原队列也会被清空。`,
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

    async function send(cmd, room) {
        const id = room.room_code ?? room.room_id;
        const opts = { signal };
        switch (cmd.kind) {
            case 'add':
                try { return await api.queue.add(id, cmd.body, opts); }
                catch (error) {
                    if (!cmd.fallback || error.status !== 400) throw error;
                    const retry = await cmd.fallback(error, opts);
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

    function notifyResult(data, cmd, autoCreated) {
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

    async function execute(build, initial) {
        if (signal.aborted) return null;
        const cmd = await build();
        if (signal.aborted) return null;
        const ordering = ['add', 'importPlaylist'].includes(cmd.kind);
        if (!ordering && !initial) return null;
        if (initial && !sameRoom(initial, current())) throw new Error('房间已切换，请重新操作');
        if (cmd.kind === 'add' && !cmd.body.query && !cmd.body.items?.length) throw new Error('没有可加入的曲目');
        const { room, autoCreated } = await roomSession.ensureRoom();
        if (initial && !sameRoom(initial, room)) throw new Error('房间已切换，请重新操作');
        if (['jump', 'remove', 'move'].includes(cmd.kind)) {
            if (room.rev !== initial.rev) throw new Error('队列已更新，请重新选择曲目');
            const indices = cmd.kind === 'move' ? [cmd.from, cmd.to] : [cmd.index];
            if (indices.some(i => !Number.isInteger(i) || i < 0 || i >= room.queue.length)) return null;
            if (cmd.kind === 'move' && cmd.from === cmd.to) return null;
        }
        if (signal.aborted || !await permitted(cmd, room) || signal.aborted) return null;
        const before = current();
        if (!sameRoom(before, room) || room.rev !== before.rev || store.get('room').status !== 'active') {
            throw new Error('房间或队列已更新，请重新操作');
        }
        bus.emit('queue:write-start', { before });
        let data;
        let missing = false;
        try {
            data = await send(cmd, before);
            if (signal.aborted) return null;
            bus.emit('queue:identity', { before, after: data.room, cmd, result: data.queue_result });
            notifyResult(data, cmd, autoCreated);
            return data;
        } catch (error) {
            data = error.result;
            missing = error.code === 'room_not_found';
            throw error;
        } finally {
            bus.emit('queue:write-end', { before, room: data?.room, missing });
        }
    }

    function submit(build) {
        const initial = current();
        const run = tail.then(() => execute(build, initial)).catch(error => {
            if (signal.aborted || error.kind === 'aborted') return null;
            const uncertain = ['network', 'timeout', 'invalid_response'].includes(error.kind);
            overlays.toast.show(uncertain ? '操作结果待确认，请刷新队列后核对' : error.message || '队列操作失败',
                'error', { signal });
            return null;
        });
        tail = run;
        return run;
    }

    function addItems({ items, mode = 'append', displayTitle = '' }) {
        return submit(() => ({ kind: 'add', body: { items, mode }, displayTitle }));
    }

    function quickOrder(query, mode = 'append') {
        const selected = store.get('search').source;
        return submit(async () => {
            const input = query.trim();
            if (!input) throw new Error('请输入关键词、歌曲 ID 或链接');
            const adapter = await registry.resolve(input, { selected, intent: 'quick' });
            if (!adapter) throw new Error('暂无可用来源');
            const order = await registry.run(adapter.id, 'buildOrder', input, mode);
            if (!order.ok) throw order.error;
            return order.value;
        });
    }

    function importPlaylist({ playlist_id, playlistId, replace = false, play_now, playNow = false }) {
        return submit(() => ({
            kind: 'importPlaylist',
            body: { playlist_id: playlist_id ?? playlistId, replace, play_now: play_now ?? playNow }
        }));
    }

    const control = action => submit(() => ({ kind: action === 'set_mode' ? 'mode' : action }));
    const move = (from, to) => submit(() => ({ kind: 'move', from, to }));
    return {
        addItems, quickOrder, importPlaylist, control, move,
        cyclePlayMode: () => control('mode'),
        jump: index => submit(() => ({ kind: 'jump', index })),
        pinToTop: index => move(index, 0),
        remove: index => submit(() => ({ kind: 'remove', index })),
        clearQueue: () => control('clear'),
        dispose: () => owner.abort()
    };
}
