const running = new WeakMap();
export function reducedMotion() {
    return globalThis.document?.documentElement?.dataset.reducedMotion === 'true' ||
        !!globalThis.matchMedia?.('(prefers-reduced-motion: reduce)').matches;
}

export function cancelMotion(node) {
    running.get(node)?.cancel();
    running.delete(node);
}

async function animate(node, frames, { duration = 220, signal } = {}) {
    cancelMotion(node);
    if (signal?.aborted || reducedMotion() || !node.animate) return;
    const animation = node.animate(frames, { duration, easing: 'cubic-bezier(.2,0,0,1)' });
    running.set(node, animation);
    const stop = () => animation.cancel();
    signal?.addEventListener('abort', stop, { once: true });
    try {
        await animation.finished;
    } catch (error) {
        if (error.name !== 'AbortError') throw error;
    } finally {
        signal?.removeEventListener('abort', stop);
        if (running.get(node) === animation) running.delete(node);
    }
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
            { transform: 'translate(' + dx + 'px,' + dy + 'px)' },
            { transform: 'none' }
        ], options);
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
    ], options);
}
