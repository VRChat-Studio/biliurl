import { ApiError } from '../core/http.js';
import { expect, integer, required, roomPath, roomResponse, send } from './contracts.js';

const modes = ['append', 'play_next', 'play_now'];
const sources = ['ncm', 'ncm_mv', 'bili'];
const controls = ['prev', 'next', 'pause', 'play', 'toggle_pause', 'mode', 'set_mode', 'shuffle', 'clear'];

function validateItem(item) {
    const source = item.source ?? (item.bvid ? 'bili' : 'ncm');
    if (!sources.includes(source)) throw new TypeError('Invalid queue item source');
    if (source === 'bili') {
        required(item.bvid, 'bvid');
        if (item.bili_page != null) integer(item.bili_page, 1);
        if (item.bili_cid != null) integer(item.bili_cid);
    } else if (source === 'ncm_mv' && item.mv_id) {
        integer(Number(item.mv_id), 1);
    } else {
        integer(Number(item.song_id), 1);
    }
}

/** A full queue is HTTP 200. Preserve the authoritative snapshot on error.result. */
export function queueFeedback(data) {
    const result = data.queue_result;
    if (!result) {
        // Legacy servers cannot distinguish a full append from a successful one.
        if (data.imported === 0) return { type: 'error', message: '本次未导入曲目' };
        return { type: 'info', message: '已获取最新队列' };
    }
    const { limit, requested, accepted, skipped, evicted, outcome } = result;
    expect(result, [limit, requested, accepted, skipped, evicted].every(n => Number.isSafeInteger(n) && n >= 0)
        && accepted + skipped === requested && accepted <= limit && evicted <= accepted
        && ['added', 'partial', 'empty', 'queue_full', 'evicted'].includes(outcome), 'queue_result');
    if (outcome === 'queue_full') return { type: 'error', message: '队列已满，最多 ' + limit + ' 项，本次未加入' };
    if (!accepted) return { type: 'error', message: '没有可导入的曲目' };
    let message = '已加入 ' + accepted + ' 项';
    if (skipped) message += '，容量不足，跳过 ' + skipped + ' 项';
    if (evicted) message += '，队列已满，移除末尾 ' + evicted + ' 项';
    return { type: skipped || evicted ? 'warning' : 'success', message };
}

export function createQueueApi(http) {
    async function command(id, action, body, options) {
        const data = roomResponse(await send(http, roomPath(id) + '/queue/' + action, options,
            { method: 'POST', body }));
        if (action !== 'add' && action !== 'import_playlist') return data;
        const feedback = queueFeedback(data);
        if (feedback.type === 'error') {
            throw new ApiError(data.queue_result?.outcome ?? 'empty', feedback.message, { status: 200, result: data });
        }
        return { ...data, feedback };
    }

    return {
        add(id, { mode = 'append', source = 'auto', query, items, import_all_pages }, options) {
            if (!modes.includes(mode) || !(source === 'auto' || sources.includes(source))) {
                throw new TypeError('Invalid queue mode or source');
            }
            if (items != null) {
                if (!Array.isArray(items) || !items.length || query != null) throw new TypeError('Expected items or query');
                items.forEach(validateItem);
            } else {
                query = required(query, 'query');
            }
            if (import_all_pages != null && typeof import_all_pages !== 'boolean') throw new TypeError('Invalid import_all_pages');
            return command(id, 'add', { mode, source, query, items, import_all_pages }, options);
        },
        importPlaylist(id, { playlist_id, replace = false, play_now = false }, options) {
            if (typeof replace !== 'boolean' || typeof play_now !== 'boolean') throw new TypeError('Invalid import flags');
            const value = required(String(playlist_id ?? ''), 'playlist_id');
            return command(id, 'import_playlist', { playlist_id: value, replace, play_now }, options);
        },
        remove: (id, index, options) => command(id, 'remove', { index: integer(index) }, options),
        jump: (id, index, options) => command(id, 'jump', { index: integer(index) }, options),
        move: (id, from, to, options) => command(id, 'move', { from: integer(from), to: integer(to) }, options),
        control(id, { action, play_mode }, options) {
            if (!controls.includes(action)) throw new TypeError('Invalid action');
            if (action === 'set_mode') integer(play_mode, 0, 3);
            return command(id, 'control', { action, play_mode }, options);
        }
    };
}
