import { createEventBus, reportError } from './core/event-bus.js';
import { createStore } from './core/store.js';
import { createStorage } from './core/storage.js';
import { createPoller } from './core/poller.js';
import { createOverlays } from './core/overlays.js';
import { FeatureBoundary, createFaultInjector } from './core/boundary.js';
import { createApi } from './api/index.js';
import { createSourceRegistry } from './sources/registry.js';
import { createRoomSession } from './services/room-session.js';
import { createQueueCommands } from './services/queue-commands.js';
import { createAdminSession } from './services/admin-session.js';
import { createShell, readAppearance } from './shell.js';

const loaders = {
    'room-stage': () => import('./features/room-stage.js'),
    'queue-panel': () => import('./features/queue-panel.js'),
    'search-hub': () => import('./features/search-hub.js'),
    'auth-admin': () => import('./features/auth-admin.js'),
    'ncm-account': () => import('./features/ncm-account.js'),
    'bili-account': () => import('./features/bili-account.js')
};
const accounts = { 'ncm-account': 'ncmAccount', 'bili-account': 'biliAccount' };
const emptyAccount = () => ({ status: 'checking', user: null, error: null });

function initialState(mode, storage) {
    return {
        shell: {
            mode: mode === 'login' ? 'login' : 'room', ...readAppearance(storage),
            activeSection: 'discover', viewport: 'desktop',
            libraryOpen: false, searchOpen: false, appearanceOpen: false
        },
        preferences: { username: '', audioLevel: 'standard' },
        room: { status: 'none', snapshot: null, connection: 'waiting', sync: 'idle', syncError: null, lastSyncedAt: 0 },
        pool: { status: 'idle', data: null, error: null },
        search: { source: 'ncm', query: '', draft: '', requestId: 0, page: 1, resultType: null, state: 'idle', error: null,
            items: [], total: 0, hasMore: false, playlist: null, biliVideo: null },
        admin: { status: 'checking', error: null, epoch: 0 },
        ncmAccount: emptyAccount(), biliAccount: emptyAccount()
    };
}

function asStorage(value, fallback) {
    return value?.get && value?.set ? value : createStorage(value === undefined ? fallback : value);
}

export function bootstrapApp({
    root = document, transport, coverResolver, enableFaults = false, initialMode = 'room',
    storage, sessionStorage, baseUrl, timeoutMs, onError: diagnostics = console.error
} = {}) {
    const onError = diagnostics;
    const doc = root.ownerDocument || root;
    const find = selector => {
        const node = root.querySelector(selector);
        if (!node) throw new Error('缺少应用插槽 ' + selector);
        return node;
    };
    const content = find('[data-slot="admin-content"]');
    content.hidden = content.inert = true;
    storage = asStorage(storage, 'localStorage');
    sessionStorage = asStorage(sessionStorage, 'sessionStorage');
    const bus = createEventBus({ onError });
    const store = createStore(initialState(initialMode, storage), { onError });
    const poller = createPoller({ document: doc, onError });
    const overlays = createOverlays({ root: find('#overlay-root') });
    const api = createApi({ transport, coverResolver, baseUrl, timeoutMs, bus });
    const sourceRegistry = createSourceRegistry({ api, onError });
    const roomSession = createRoomSession({ api, store, bus, poller, storage, overlays });
    const queueCommands = createQueueCommands({ api, store, bus, roomSession, overlays, sources: sourceRegistry, sourceRegistry });
    const adminSession = createAdminSession({ api, store, bus, overlays });
    const services = { roomSession, queueCommands, adminSession };
    const faults = createFaultInjector({ enabled: enableFaults === true });
    const shell = createShell({ root, store, storage, api, overlays, bus, sourceRegistry, roomSession, queueCommands });
    const boundaries = {};
    const owner = new AbortController();
    const { signal } = owner;
    let grantedEpoch = null;
    let destroyed;
    let accountReady = Promise.resolve();

    // Hide before aborting or touching any feature. Cleanup can itself fail.
    function revoke() {
        content.hidden = content.inert = true;
        grantedEpoch = null;
        accountReady = Promise.allSettled(Object.keys(accounts).map(id => boundaries[id].unmount()));
        for (const slice of Object.values(accounts)) store.update(slice, emptyAccount());
    }

    function authorized() {
        const admin = store.get('admin');
        return !signal.aborted && admin.status === 'unlocked' && grantedEpoch === admin.epoch;
    }

    function gateRendered(epoch) {
        const admin = store.get('admin');
        if (signal.aborted || admin.status !== 'unlocked' || admin.epoch !== epoch ||
            boundaries['auth-admin'].status !== 'mounted' || grantedEpoch === epoch) return;
        grantedEpoch = epoch;
        content.hidden = content.inert = false;
        accountReady = Promise.allSettled(Object.keys(accounts).map(id => boundaries[id].mount()));
    }

    const context = { bus, store, poller, storage, sessionStorage, api, overlays, services, ...services,
        sources: sourceRegistry, sourceRegistry, shell };
    // Also guard retry buttons and late reloads that outlive the authorization epoch.
    class AppBoundary extends FeatureBoundary {
        async mount() {
            if (signal.aborted || (this.id in accounts && !authorized())) return;
            return super.mount();
        }
    }
    for (const [id, load] of Object.entries(loaders)) {
        const gate = id === 'auth-admin';
        boundaries[id] = new AppBoundary({
            id, root: find('#slot-' + id), faults,
            load: id in accounts ? async () => {
                const [feature] = await Promise.all([load(), api[accounts[id]].load()]);
                return feature;
            } : load,
            context: { ...context, requestRender: () => boundaries[id].render(),
                ...(gate ? { gateRendered, revoke } : {}) },
            onFault(error, detail) {
                if (gate) revoke();
                reportError(onError, error, detail);
            }
        });
    }

    // Register before any feature subscription. Only AdminSession consumes session:expired.
    store.subscribe('admin', s => s, (admin, previous) => {
        if (admin.status !== 'unlocked' || admin.epoch !== previous.epoch) {
            if (grantedEpoch !== null) revoke();
            if (admin.status === 'expired' || (previous.status === 'unlocked' && admin.status === 'locked')) {
                sessionStorage.remove('access_token');
            }
        }
    }, { signal });

    shell.mount();
    const gate = boundaries['auth-admin'];
    store.subscribe('shell', s => s.mode, mode => {
        if (mode === 'login' && gate.status === 'idle') return gate.mount();
    }, { signal });
    const tasks = ['room-stage', 'queue-panel', 'search-hub'].map(id => boundaries[id].mount());
    if (store.get('shell').mode === 'login') tasks.push(gate.mount());
    for (const service of [() => roomSession.init(), () => adminSession.check()]) {
        tasks.push(Promise.resolve().then(() => !signal.aborted && service()).catch(error => reportError(onError, error)));
    }
    const ready = Promise.allSettled(tasks).then(async () => {
        if (store.get('admin').status === 'unlocked' && gate.status === 'idle') await gate.mount();
        return accountReady;
    });

    function destroy() {
        if (destroyed) return destroyed;
        owner.abort();
        revoke();
        const cleanups = [
            ...Object.values(boundaries).map(boundary => () => boundary.unmount()),
            () => shell.dispose(), () => queueCommands.dispose(), () => roomSession.dispose(), () => adminSession.dispose(),
            () => poller.dispose(), () => overlays.dispose(), () => faults.clear()
        ];
        destroyed = Promise.allSettled(cleanups.map(async cleanup => cleanup()));
        return destroyed;
    }

    return { store, bus, api, services, boundaries, faults, shell, destroy, ready,
        reloadFeature: id => boundaries[id].reload() };
}
