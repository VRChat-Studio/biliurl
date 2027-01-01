import { createHttp, ApiError } from '../core/http.js';
import { createRoomsApi } from './rooms.js';
import { createQueueApi } from './queue.js';
import { createMediaApi } from './media.js';
import { createAuthApi } from './auth.js';

function lazyAccount(path, create, methods) {
    let pending, retry = 0;
    function load() {
        // A failed module URL can stay cached by the browser until navigation.
        pending ??= import(retry ? path + '?retry=' + retry : path).then(create).catch(error => {
            pending = null;
            retry++;
            throw error;
        });
        return pending;
    }
    const account = { load };
    for (const name of methods) account[name] = async (...args) => (await load())[name](...args);
    return account;
}

export { ApiError };
export { queueFeedback } from './queue.js';
export { AUDIO_LEVELS } from './rooms.js';

/** Create one client per app, with a shared admin session generation. */
export function createApi({ transport, baseUrl, timeoutMs, coverResolver, bus, onSessionExpired } = {}) {
    const http = createHttp({
        transport, baseUrl, timeoutMs,
        onSessionExpired(error) {
            bus?.emit('session:expired', error);
            return onSessionExpired?.(error);
        }
    });
    const auth = createAuthApi(http);
    return {
        auth,
        rooms: createRoomsApi(http),
        queue: createQueueApi(http),
        media: createMediaApi(http, coverResolver),
        ncmAccount: lazyAccount('./ncm-account.js', m => m.createNcmAccountApi(http, auth),
            ['info', 'qrKey', 'qrCreate', 'qrCheck', 'sendSms', 'verifySms', 'passwordLogin',
                'importCookie', 'refreshCookie', 'logout']),
        biliAccount: lazyAccount('./bili-account.js', m => m.createBiliAccountApi(http),
            ['info', 'qr', 'poll', 'logout'])
    };
}
