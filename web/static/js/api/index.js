import { createHttp, ApiError } from '../core/http.js';
import { createRoomsApi } from './rooms.js';
import { createQueueApi } from './queue.js';
import { createMediaApi } from './media.js';
import { createAuthApi } from './auth.js';
import { createNcmAccountApi } from './ncm-account.js';
import { createBiliAccountApi } from './bili-account.js';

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
        ncmAccount: createNcmAccountApi(http, auth),
        biliAccount: createBiliAccountApi(http)
    };
}
