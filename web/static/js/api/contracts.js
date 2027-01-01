import { ApiError } from '../core/http.js';

export function expect(value, condition, field) {
    if (!condition) throw new ApiError('invalid_response', '响应字段无效 ' + field);
    return value;
}

export function success(data, codes = [200]) {
    if (!codes.includes(data.code)) {
        throw new ApiError('business', data.message || data.detail || '操作未成功', { code: data.code });
    }
    return data;
}

export function integer(value, min = 0, max = Number.MAX_SAFE_INTEGER) {
    if (!Number.isSafeInteger(value) || value < min || value > max) {
        throw new RangeError('Expected integer in range ' + min + '..' + max);
    }
    return value;
}

export function required(value, field) {
    if (typeof value !== 'string' || !value.trim()) throw new TypeError('Missing ' + field);
    return value.trim();
}

export function roomPath(id) {
    if (typeof id === 'number') integer(id, 0, 9999);
    else if (typeof id !== 'string' || !/^\d{1,4}$/.test(id)) throw new TypeError('Invalid room id');
    return '/api/vrc/rooms/' + id;
}

/** @typedef {{room_id:number, room_code:string, session_id:string, rev:number,
 * current_index:number, prefetch_index:number, play_mode:number, queue:object[]}} RoomSnapshot */
export function roomResponse(data) {
    const { room } = data;
    expect(data, data.ok === true && Array.isArray(room?.queue), 'room.queue');
    expect(room, Number.isInteger(room.room_id) && room.room_id >= 0 && room.room_id < 10000, 'room_id');
    expect(room, typeof room.room_code === 'string' && /^\d{4}$/.test(room.room_code), 'room_code');
    for (const key of ['current_index', 'prefetch_index']) {
        expect(room, Number.isInteger(room[key]) && room[key] >= -1 && room[key] < room.queue.length, key);
    }
    expect(room, Number.isSafeInteger(room.rev) && room.rev >= 0, 'rev');
    expect(room, Number.isInteger(room.play_mode) && room.play_mode >= 0 && room.play_mode <= 3, 'play_mode');
    expect(room, room.queue.every((item, index) => item?.index === index), 'queue.index');
    return data;
}

// Limit caller options to cancellation and deadlines. Endpoints own their
// verb, body, path and session policy even when a transport is injected.
export function send(http, path, { signal, timeoutMs } = {}, spec = {}) {
    return http.request({ path, signal, timeoutMs, ...spec });
}
