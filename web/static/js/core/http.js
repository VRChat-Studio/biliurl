import { reportError } from './event-bus.js';

export class ApiError extends Error {
    constructor(kind, message, { status = 0, code, cause, result } = {}) {
        super(message, { cause });
        this.name = 'ApiError';
        this.kind = kind;
        this.status = status;
        this.code = code;
        this.result = result;
    }
}

function defaultBaseUrl() {
    const origin = globalThis.location?.origin;
    return origin && origin !== 'null' ? origin : 'http://localhost';
}

/** transport(Request, {signal}) => Promise<Response>. Only same-origin requests are allowed. */
export function createHttp({
    transport = request => fetch(request), baseUrl = defaultBaseUrl(),
    timeoutMs = 15000, onSessionExpired
} = {}) {
    let generation = 0;
    let expired = false;

    function resetSession() {
        generation++;
        expired = false;
    }

    async function request({ method = 'GET', path, query, body, signal,
        authPolicy = 'public', timeoutMs: timeout = timeoutMs }) {
        const session = generation;
        const url = new URL(path, baseUrl);
        if (url.origin !== new URL(baseUrl).origin) throw new TypeError('Cross-origin API request');
        for (const [name, value] of Object.entries(query ?? {})) {
            if (value != null) url.searchParams.set(name, String(value));
        }
        const controller = new AbortController();
        const abort = () => controller.abort(new ApiError('aborted', '请求已取消'));
        if (signal?.aborted) return Promise.reject(new ApiError('aborted', '请求已取消'));
        signal?.addEventListener('abort', abort, { once: true });
        const timer = setTimeout(() => controller.abort(new ApiError('timeout', '请求超时')), timeout);
        const cancelled = new Promise((_, reject) => {
            controller.signal.addEventListener('abort', () => reject(controller.signal.reason), { once: true });
        });

        async function send() {
            const req = new Request(url, {
                method, credentials: 'same-origin', signal: controller.signal,
                headers: body === undefined ? {} : { 'Content-Type': 'application/json' },
                body: body === undefined ? undefined : JSON.stringify(body)
            });
            const response = await transport(req, { signal: controller.signal });
            let data;
            try {
                data = await response.json();
            } catch (cause) {
                if (response.ok) throw new ApiError('invalid_response', '响应不是有效的 JSON', { cause });
            }
            controller.signal.throwIfAborted();
            const status = response.status;
            if (status === 401 && session === generation && !expired) {
                // Some endpoints use HTTP 401 for either of two independent sessions.
                const invalid = authPolicy === 'protected' ||
                    (typeof authPolicy === 'function' && await authPolicy(controller.signal));
                controller.signal.throwIfAborted();
                if (invalid && session === generation && !expired) {
                    expired = true;
                    reportError(onSessionExpired, new ApiError('session_expired', '管理员会话已过期', { status }));
                }
            }
            if (!response.ok || data?.ok === false) {
                const kind = status === 429 ? 'rate_limited'
                    : status === 401 ? 'unauthorized' : response.ok ? 'business' : 'http';
                throw new ApiError(kind, data?.detail || data?.message || '请求失败 (' + status + ')',
                    { status, code: data?.error ?? data?.code });
            }
            if (!data || typeof data !== 'object' || Array.isArray(data)) {
                throw new ApiError('invalid_response', '响应缺少对象数据');
            }
            return data;
        }

        try {
            return await Promise.race([send(), cancelled]);
        } catch (error) {
            if (controller.signal.aborted) throw controller.signal.reason;
            if (error instanceof ApiError) throw error;
            throw new ApiError('network', '网络请求失败', { cause: error });
        } finally {
            clearTimeout(timer);
            signal?.removeEventListener('abort', abort);
        }
    }

    return { request, resetSession };
}
