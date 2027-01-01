import { reportError } from './event-bus.js';

const phases = ['import', 'mount', 'render', 'event', 'timer', 'subscription', 'unmount'];

// Explicitly opt in from a demo/test host. No URL flags or window globals.
export function createFaultInjector({ enabled = false } = {}) {
    const pending = new Map();
    return {
        failNext(id, phase, error = new Error('Injected fault in ' + id + '/' + phase)) {
            if (!enabled) return false;
            if (!phases.includes(phase)) throw new RangeError('Unknown lifecycle phase');
            pending.set(id + ':' + phase, error);
            return true;
        },
        check(id, phase) {
            const key = id + ':' + phase;
            if (!pending.has(key)) return;
            const error = pending.get(key);
            pending.delete(key);
            throw error;
        },
        clear() { pending.clear(); }
    };
}

export class FeatureBoundary {
    #run = null;
    #generation = 0;
    #cleanup = Promise.resolve();

    constructor({ id, root, load, context = {}, faults, onFault = console.error,
        title = '此模块暂时无法显示', description = '其他模块仍可使用。' }) {
        Object.assign(this, { id, root, load, context, faults, onFault, title, description });
        this.status = 'idle';
    }

    #card() {
        const doc = this.root.ownerDocument;
        const card = doc.createElement('section');
        card.className = 'module-error-card';
        card.setAttribute('role', 'alert');
        const element = (tag, part, text) => {
            const node = doc.createElement(tag);
            node.className = 'module-error-card__' + part;
            node.textContent = text;
            card.append(node);
            return node;
        };
        element('h3', 'title', this.title);
        element('p', 'desc', this.description);
        const retry = element('md-filled-tonal-button', 'btn', '重新加载模块');
        retry.type = 'button';
        retry.addEventListener('click', () => this.reload(), { once: true });
        this.root.replaceChildren(card);
    }

    #report(phase, error) {
        reportError(this.onFault, error, { id: this.id, phase });
    }

    #fail(run, phase, error) {
        if (run !== this.#run) return;
        this.status = 'failed';
        this.#stop(run);
        this.#report(phase, error);
        if (this.#generation === run.generation) this.#showError();
    }

    #showError() {
        try {
            this.#card();
        } catch (error) {
            this.#report('render', error);
        }
    }

    // Detach synchronously so a stale callback cannot fault a later mount.
    // Run every cleanup, even when the previous one throws or rejects.
    #stop(run) {
        this.#run = null;
        const tasks = [];
        const failure = error => {
            this.#report('unmount', error);
            if (this.#generation === run.generation && this.status !== 'failed') {
                this.status = 'failed';
                this.#showError();
            }
        };
        const dispose = fn => {
            try {
                tasks.push(Promise.resolve(fn()).catch(failure));
            } catch (error) {
                failure(error);
            }
        };
        dispose(() => run.controller.abort());
        dispose(() => this.faults?.check(this.id, 'unmount'));
        dispose(() => run.feature?.unmount?.());
        for (const fn of [...run.cleanups].reverse()) dispose(fn);
        run.cleanups.clear();
        this.#cleanup = Promise.all(tasks);
    }

    #guard(run, phase, handler) {
        return (...args) => {
            if (run !== this.#run) return;
            try {
                this.faults?.check(this.id, phase);
                const value = handler(...args);
                if (value?.then) {
                    return Promise.resolve(value).catch(error => this.#fail(run, phase, error));
                }
                return value;
            } catch (error) {
                this.#fail(run, phase, error);
            }
        };
    }

    #context(run) {
        const { store, bus } = this.context;
        const signal = run.controller.signal;
        const guard = (phase, handler) => this.#guard(run, phase, handler);
        const onDispose = fn => {
            const off = () => {
                if (!run.cleanups.delete(off)) return;
                return fn();
            };
            run.cleanups.add(off);
            if (signal.aborted) {
                try {
                    Promise.resolve(off()).catch(error => this.#report('unmount', error));
                } catch (error) {
                    this.#report('unmount', error);
                }
            }
            return off;
        };
        const timer = (handler, ms, repeat) => {
            const tick = guard('timer', handler);
            const handle = repeat ? setInterval(tick, ms) : setTimeout(() => {
                cancel();
                tick();
            }, ms);
            const cancel = onDispose(() => repeat ? clearInterval(handle) : clearTimeout(handle));
            return cancel;
        };
        return {
            ...this.context, id: this.id, root: this.root, signal, guard, onDispose,
            listen(target, type, handler, options) {
                const fn = guard('event', handler);
                target.addEventListener(type, fn, options);
                return onDispose(() => target.removeEventListener(type, fn, options));
            },
            on(type, handler) {
                return onDispose(bus.on(type, guard('subscription', handler), { signal }));
            },
            subscribe(slice, selector, listener, options = {}) {
                const config = { ...options, signal };
                if (options.equals) config.equals = guard('subscription', options.equals);
                return onDispose(store.subscribe(slice, guard('subscription', selector),
                    guard('subscription', listener), config));
            },
            timeout: (fn, ms) => timer(fn, ms, false),
            interval: (fn, ms) => timer(fn, ms, true)
        };
    }

    async mount() {
        if (this.#run) return this.#run.ready;
        const run = {
            controller: new AbortController(), cleanups: new Set(),
            generation: ++this.#generation
        };
        this.#run = run;
        this.status = 'loading';
        run.ready = this.#start(run);
        return run.ready;
    }

    async #start(run) {
        await this.#cleanup;
        if (run !== this.#run) return;
        let phase = 'import';
        try {
            this.faults?.check(this.id, phase);
            const module = await this.load();
            if (run !== this.#run) return;
            phase = 'mount';
            this.faults?.check(this.id, phase);
            this.root.replaceChildren();
            run.feature = module.createFeature(this.#context(run));
            if (run !== this.#run) {
                await run.feature?.unmount?.();
                return;
            }
            await run.feature.mount();
            if (run !== this.#run) return;
            this.status = 'mounted';
            await this.render();
        } catch (error) {
            this.#fail(run, phase, error);
        }
    }

    render(...args) {
        const run = this.#run;
        if (this.status !== 'mounted' || !run) return;
        return this.#guard(run, 'render', () => run.feature.render?.(...args))();
    }

    async unmount() {
        const generation = this.#generation;
        this.status = 'idle';
        if (this.#run) this.#stop(this.#run);
        await this.#cleanup;
        if (generation === this.#generation && this.status === 'idle') {
            try { this.root.replaceChildren(); } catch (error) { this.#report('unmount', error); }
        }
    }

    async reload() {
        await this.unmount();
        if (this.status === 'idle') return this.mount();
    }
}
