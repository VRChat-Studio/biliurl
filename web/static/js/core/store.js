import { createEventBus, notify } from './event-bus.js';

// Slices contain plain immutable data. Callers replace only the changed branches.
function immutable(value) {
    if (value && typeof value === 'object' && !Object.isFrozen(value)) {
        Object.freeze(value);
        for (const child of Object.values(value)) immutable(child);
    }
    return value;
}

export function createStore(initial = {}, { onError = console.error } = {}) {
    const state = new Map(Object.entries(initial).map(([key, value]) => [key, immutable(value)]));
    const changes = createEventBus({ onError });
    const get = slice => state.get(slice);

    function update(slice, updater) {
        const before = get(slice);
        const after = typeof updater === 'function' ? updater(before) : updater;
        if (!Object.is(before, after)) {
            state.set(slice, immutable(after));
            changes.emit(slice);
        }
        return after;
    }

    function subscribe(slice, selector, listener, { signal, immediate = false, equals = Object.is } = {}) {
        if (signal?.aborted) return () => {};
        let initialized = false;
        let previous;
        function read() {
            const value = selector(get(slice));
            if (initialized && equals(value, previous)) return;
            const old = previous;
            const publish = initialized || immediate;
            previous = value;
            initialized = true;
            if (publish) return listener(value, old);
        }
        const off = changes.on(slice, read, { signal });
        notify(read, [], onError, { type: slice });
        return off;
    }

    return { get, update, subscribe };
}
