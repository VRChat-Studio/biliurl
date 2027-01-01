// A diagnostic hook must never become a second failure path.
export function reportError(handler, error, context) {
    try {
        Promise.resolve(handler?.(error, context)).catch(() => {});
    } catch { /* the observer itself failed */ }
}

export function notify(callback, args, onError, context) {
    try {
        const result = callback(...args);
        if (result?.then) {
            Promise.resolve(result).catch(error => reportError(onError, error, context));
        }
    } catch (error) {
        reportError(onError, error, context);
    }
}

export function createEventBus({ onError = console.error } = {}) {
    const channels = new Map();

    function on(type, handler, { signal } = {}) {
        if (typeof handler !== 'function') throw new TypeError('Expected an event handler');
        if (signal?.aborted) return () => {};
        const listeners = channels.get(type) ?? new Set();
        const entry = { handler };
        listeners.add(entry);
        channels.set(type, listeners);
        function off() {
            if (!listeners.delete(entry)) return;
            if (!listeners.size) channels.delete(type);
            signal?.removeEventListener('abort', off);
        }
        signal?.addEventListener('abort', off, { once: true });
        return off;
    }

    function emit(type, payload) {
        const listeners = channels.get(type);
        if (!listeners) return;
        for (const entry of [...listeners]) {
            if (listeners.has(entry)) notify(entry.handler, [payload], onError, { type });
        }
    }

    return { on, emit };
}
