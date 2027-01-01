// Property access itself can throw when browser storage is disabled.
export function createStorage(name = 'localStorage') {
    const fallback = new Map();
    let storage;
    try {
        storage = typeof name === 'string' ? globalThis[name] : name;
    } catch { /* in-memory only */ }

    function get(key, defaultValue = null) {
        if (fallback.has(key)) return fallback.get(key) ?? defaultValue;
        try {
            return storage?.getItem(key) ?? defaultValue;
        } catch {
            return defaultValue;
        }
    }

    function write(key, value) {
        if (storage) {
            try {
                if (value === null) storage.removeItem(key);
                else storage.setItem(key, value);
                fallback.delete(key);
                return;
            } catch { /* keep the latest write, including a deletion */ }
        }
        fallback.set(key, value);
    }

    return { get, set: (key, value) => write(key, String(value)), remove: key => write(key, null) };
}
