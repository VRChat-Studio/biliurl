import { expect, required, roomPath, roomResponse, send } from './contracts.js';

export const AUDIO_LEVELS = Object.freeze([
    'standard', 'higher', 'exhigh', 'lossless', 'hires', 'jyeffect', 'sky', 'jymaster'
]);

export function createRoomsApi(http) {
    return {
        async create({ username = '', force_new = false, audio_level } = {}, options) {
            if (audio_level != null && !AUDIO_LEVELS.includes(audio_level)) throw new TypeError('Invalid audio level');
            if (typeof force_new !== 'boolean') throw new TypeError('Invalid force_new');
            return roomResponse(await send(http, '/api/vrc/rooms', options, {
                method: 'POST', body: { username: username.trim(), force_new, audio_level }
            }));
        },
        async get(id, options) {
            return roomResponse(await send(http, roomPath(id), options));
        },
        async close(id, options) {
            const data = await send(http, roomPath(id), options, { method: 'DELETE' });
            return expect(data, data.ok === true, 'ok');
        },
        async reopen(id, options) {
            return roomResponse(await send(http, roomPath(id) + '/reopen', options, { method: 'POST' }));
        },
        async bindUser(id, username, options) {
            return roomResponse(await send(http, roomPath(id) + '/bind_user', options, {
                method: 'POST', body: { username: required(username, 'username') }
            }));
        },
        async setAudioLevel(roomId, audioLevel, options) {
            if (!AUDIO_LEVELS.includes(audioLevel)) throw new TypeError('Invalid audio level');
            const data = roomResponse(await send(http, roomPath(roomId) + '/audio_level', options, {
                method: 'POST', body: { audio_level: audioLevel }
            }));
            return expect(data, data.room.audio_level === audioLevel, 'room.audio_level');
        },
        async pool(options) {
            const data = await send(http, '/api/vrc/pool/status', options);
            return expect(data, data.ok === true && Number.isInteger(data.comm_slots_total), 'pool');
        }
    };
}
