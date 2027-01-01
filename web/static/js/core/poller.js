import { reportError } from './event-bus.js';

// A channel owns exactly one request and at most one scheduled wake-up.
// A refresh during a request coalesces into one follow-up read.
export function createPoller({ document: doc = globalThis.document, onError = console.error } = {}) {
    const channels = new Map();

    function register(name, {
        task, intervalMs, enabled = () => true, visibility = true,
        backoff = 8, immediate = true, signal
    }) {
        if (!(intervalMs > 0) || !Number.isFinite(intervalMs) || typeof task !== 'function') {
            throw new TypeError('Invalid poll channel');
        }
        channels.get(name)?.stop();
        if (signal?.aborted) return () => {};
        let timeout;
        let active;
        let pending = false;
        let failures = 0;
        let stopped = false;
        const hidden = () => visibility && doc?.hidden;
        function schedule(delay) {
            clearTimeout(timeout);
            if (!stopped && !hidden()) timeout = setTimeout(tick, delay);
        }
        async function tick() {
            if (stopped || hidden()) return;
            if (active) {
                pending = true;
                return;
            }
            active = new AbortController();
            try {
                if (typeof enabled === 'function' ? enabled() : enabled) {
                    await task({ signal: active.signal, name });
                }
                failures = 0;
            } catch (error) {
                if (!active.signal.aborted) {
                    failures++;
                    reportError(onError, error, { name, failures });
                }
            } finally {
                active = null;
                const multiplier = Math.min(2 ** failures, Math.max(1, backoff));
                schedule(pending ? 0 : intervalMs * multiplier);
                pending = false;
            }
        }
        function refresh() {
            if (active) pending = true;
            else schedule(0);
        }
        function visible() {
            if (hidden()) clearTimeout(timeout);
            else refresh();
        }
        function stop() {
            if (stopped) return;
            stopped = true;
            channels.delete(name);
            clearTimeout(timeout);
            signal?.removeEventListener('abort', stop);
            if (visibility) doc?.removeEventListener('visibilitychange', visible);
            active?.abort();
        }
        channels.set(name, { refresh, stop });
        signal?.addEventListener('abort', stop, { once: true });
        if (visibility) doc?.addEventListener('visibilitychange', visible);
        schedule(immediate ? 0 : intervalMs);
        return stop;
    }

    return {
        register,
        refresh: name => channels.get(name)?.refresh(),
        stop: name => channels.get(name)?.stop(),
        dispose() { for (const channel of channels.values()) channel.stop(); }
    };
}
