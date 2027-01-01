const running = new WeakMap();
// CSS preferences do not stop Web Animations which are already in flight.
const active = new Set();
let stopWatching;

function watchMotion(animation) {
    active.add(animation);
    if (stopWatching) return;
    const media = globalThis.matchMedia?.('(prefers-reduced-motion: reduce)');
    const cancel = () => {
        if (reducedMotion()) for (const item of active) item.cancel();
    };
    const observer = new MutationObserver(cancel);
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ['data-reduced-motion'] });
    media?.addEventListener('change', cancel);
    stopWatching = () => {
        observer.disconnect();
        media?.removeEventListener('change', cancel);
        stopWatching = undefined;
    };
}

export function reducedMotion() {
    return globalThis.document?.documentElement?.dataset.reducedMotion === 'true' ||
        !!globalThis.matchMedia?.('(prefers-reduced-motion: reduce)').matches;
}

export function cancelMotion(node) {
    running.get(node)?.cancel();
    running.delete(node);
}

async function animate(node, frames, { duration = 260, easing = 'cubic-bezier(.22,1.18,.36,1)', signal } = {}) {
    cancelMotion(node);
    if (signal?.aborted || reducedMotion() || !node.animate) return;
    const animation = node.animate(frames, { duration, easing });
    running.set(node, animation);
    watchMotion(animation);
    const stop = () => animation.cancel();
    signal?.addEventListener('abort', stop, { once: true });
    try {
        await animation.finished;
    } catch (error) {
        if (error.name !== 'AbortError') throw error;
    } finally {
        active.delete(animation);
        if (!active.size) stopWatching?.();
        signal?.removeEventListener('abort', stop);
        if (running.get(node) === animation) running.delete(node);
    }
}

export function replayMotion(node, name) {
    if (!node || reducedMotion()) return;
    delete node.dataset.motion;
    // Force style invalidation so repeated clicks replay the keyframe cleanly.
    void node.offsetWidth;
    node.dataset.motion = name;
}

export function flip(root, patch, options = {}) {
    if (reducedMotion() || options.signal?.aborted) {
        patch();
        return Promise.resolve();
    }
    const before = new Map([...root.children].map(node => [node, node.getBoundingClientRect()]));
    patch();
    return Promise.all([...root.children].map(node => {
        const start = before.get(node);
        if (!start) return;
        cancelMotion(node);
        const end = node.getBoundingClientRect();
        const dx = start.left - end.left;
        const dy = start.top - end.top;
        if (!dx && !dy) return;
        return animate(node, [
            { transform: 'translate3d(' + dx + 'px,' + dy + 'px,0)' },
            { transform: 'translate3d(0,0,0)' }
        ], { duration: 380, easing: 'cubic-bezier(.22,1.18,.36,1)', ...options });
    }));
}

export function transitionHeight(node, patch, options) {
    const start = node.getBoundingClientRect().height;
    cancelMotion(node);
    patch();
    const end = node.getBoundingClientRect().height;
    return animate(node, [
        { height: start + 'px', overflow: 'hidden' },
        { height: end + 'px', overflow: 'hidden' }
    ], { duration: 320, easing: 'cubic-bezier(.05,.7,.1,1)', ...options });
}

export function attachSlidingPill(container, itemSelector, isActive, { signal } = {}) {
    if (!container) return () => {};
    const doc = container.ownerDocument;
    const view = doc.defaultView;
    const pill = doc.createElement('span');
    pill.className = 'nav-indicator';
    pill.setAttribute('aria-hidden', 'true');
    container.prepend(pill);
    let initialized = false;

    const sync = (instant = false) => {
        if (signal?.aborted) return;
        const items = [...container.querySelectorAll(itemSelector)];
        const active = items.find(isActive);
        if (!active || active.offsetWidth === 0 || container.offsetWidth === 0) {
            pill.style.opacity = '0';
            return;
        }
        const skip = instant || !initialized || reducedMotion();
        if (skip) pill.dataset.instant = 'true';
        pill.style.opacity = '1';
        pill.style.width = active.offsetWidth + 'px';
        pill.style.height = active.offsetHeight + 'px';
        pill.style.transform = `translate3d(${active.offsetLeft}px, ${active.offsetTop}px, 0)`;
        if (skip) {
            void pill.offsetWidth;
            delete pill.dataset.instant;
        }
        initialized = true;
    };

    const mo = new MutationObserver(() => sync(false));
    mo.observe(container, { subtree: true, attributes: true, attributeFilter: ['aria-current', 'aria-selected', 'aria-pressed', 'class'] });
    const ro = typeof ResizeObserver === 'function' ? new ResizeObserver(() => sync(true)) : null;
    ro?.observe(container);
    for (const item of container.querySelectorAll(itemSelector)) ro?.observe(item);
    const resize = () => sync(true);
    view.addEventListener('resize', resize, { signal, passive: true });
    const frame = view.requestAnimationFrame(resize);

    const dispose = () => {
        view.cancelAnimationFrame(frame);
        view.removeEventListener('resize', resize);
        mo.disconnect();
        ro?.disconnect();
        pill.remove();
    };
    signal?.addEventListener('abort', dispose, { once: true });
    return dispose;
}

