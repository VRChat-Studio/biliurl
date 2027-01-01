import { element } from './dom.js';
import { reducedMotion } from './motion.js';

// Animate the whole dialog around its center. Slotted content moves with it.
function dialogOpenAnimation() {
    return {
        dialog: [
            [[{ transform: 'scale(0.88)' }, { transform: 'scale(1)' }],
                { duration: 400, easing: 'cubic-bezier(0.05, 0.7, 0.1, 1)' }],
            [[{ opacity: 0 }, { opacity: 1 }], { duration: 75, easing: 'linear' }]
        ],
        scrim: [
            [[{ opacity: 0 }, { opacity: 0.32 }], { duration: 250, easing: 'linear' }]
        ],
        container: [], headline: [], content: [], actions: []
    };
}

function dialogCloseAnimation() {
    return {
        dialog: [
            [[{ transform: 'scale(1)' }, { transform: 'scale(0.92)' }],
                { duration: 200, easing: 'cubic-bezier(0.3, 0, 0.8, 0.15)' }],
            [[{ opacity: 1 }, { opacity: 0 }], { duration: 150, easing: 'linear', fill: 'forwards' }]
        ],
        scrim: [
            [[{ opacity: 0.32 }, { opacity: 0 }], { duration: 150, easing: 'linear', fill: 'forwards' }]
        ],
        container: [], headline: [], content: [], actions: []
    };
}

// Overlay primitives. Supplying a feature signal also closes its
// overlays when the feature is unmounted, without touching other owners.
export function createOverlays({ root = document.body } = {}) {
    const doc = root.ownerDocument;
    const make = (tag, className, text) => element(tag, { document: doc, className, text });
    const toasts = new Map();
    const cleanups = new Set();

    function attach(node, signal, onClose, animated = false) {
        const owner = new AbortController();
        let timer;
        const finish = value => {
            if (!cleanups.delete(abort)) return;
            clearTimeout(timer);
            signal?.removeEventListener('abort', abort);
            owner.abort();
            // An owning feature can be disposed while a Material surface is open.
            if (node.open) {
                node.quick = true;
                node.close();
            }
            node.remove();
            onClose(value);
        };
        const abort = () => finish();
        const close = value => {
            if (owner.signal.aborted) return;
            if (!animated || reducedMotion()) return finish(value);
            owner.abort();
            node.dataset.state = 'closing';
            node.inert = true;
            // Keep the caller's abort handler live throughout the exit transition.
            node.addEventListener('transitionend', event => {
                if (event.target === node && event.propertyName === 'transform') finish(value);
            });
            timer = setTimeout(() => finish(value), 220);
        };
        root.append(node);
        cleanups.add(abort);
        signal?.addEventListener('abort', abort, { once: true });
        return { close, signal: owner.signal };
    }

    async function showSurface(surface, owner, reject) {
        try {
            surface.quick = reducedMotion();
            await surface.show();
        } catch (error) {
            reject(error);
            owner.close();
        }
    }

    function confirm({ title, message, accept = '确认', cancel = '取消', tone, signal }) {
        if (signal?.aborted) return Promise.resolve(false);
        const dialog = make('md-dialog', 'dialog');
        dialog.getOpenAnimation = dialogOpenAnimation;
        dialog.getCloseAnimation = dialogCloseAnimation;
        const focus = doc.activeElement;
        return new Promise((resolve, reject) => {
            const heading = make('h2', 'dialog__title', title);
            const content = make('p', 'dialog__desc', message);
            heading.slot = 'headline';
            content.slot = 'content';
            const no = make('md-text-button', 'dialog__cancel', cancel);
            const yes = make('md-filled-button', 'dialog__accept', accept);
            no.type = yes.type = 'button';
            if (tone === 'danger') {
                yes.classList.add('button--danger');
                dialog.dataset.tone = tone;
            }
            const actions = make('div', 'dialog__actions');
            actions.slot = 'actions';
            actions.append(no, yes);
            dialog.setAttribute('aria-label', title);
            dialog.append(heading, content, actions);
            const owner = attach(dialog, signal, value => {
                resolve(value === true);
                if (focus?.isConnected) focus.focus({ preventScroll: true });
            });
            const options = { signal: owner.signal };
            no.addEventListener('click', () => dialog.close('cancel'), options);
            yes.addEventListener('click', () => dialog.close('accept'), options);
            dialog.addEventListener('closed', () => owner.close(dialog.returnValue === 'accept'), options);
            showSurface(dialog, owner, reject);
        });
    }

    // Resolves to the selected action id, or undefined on dismissal.
    function open(anchor, actions, { signal } = {}) {
        if (signal?.aborted) return Promise.resolve();
        return new Promise((resolve, reject) => {
            const menu = make('md-menu', 'popover-menu overflow-menu');
            menu.setAttribute('positioning', 'fixed');
            menu.anchorElement = anchor;
            let selected;
            const owner = attach(menu, signal, value => {
                anchor.setAttribute('aria-expanded', 'false');
                resolve(value);
                if (anchor.isConnected) anchor.focus({ preventScroll: true });
            });
            const options = { signal: owner.signal };
            anchor.setAttribute('aria-expanded', 'true');
            for (const action of actions) {
                const item = make('md-menu-item', 'popover-menu__item');
                item.dataset.action = action.id;
                item.disabled = !!action.disabled;
                if (action.tone) item.dataset.tone = action.tone;
                if (action.icon) {
                    const ns = 'http://www.w3.org/2000/svg';
                    const svg = doc.createElementNS(ns, 'svg');
                    svg.setAttribute('slot', 'start');
                    svg.setAttribute('class', 'icon');
                    svg.setAttribute('aria-hidden', 'true');
                    svg.setAttribute('focusable', 'false');
                    const use = doc.createElementNS(ns, 'use');
                    use.setAttribute('href', '#i-' + action.icon);
                    svg.append(use);
                    item.append(svg);
                }
                const label = make('span', null, action.label);
                label.slot = 'headline';
                item.append(label);
                // In quick mode the menu can finish closing before click bubbles.
                item.addEventListener('close-menu', event => {
                    const { kind, key } = event.detail.reason;
                    if (!item.disabled && (kind === 'click-selection' ||
                        (kind === 'keydown' && (key === 'Enter' || key === 'Space')))) {
                        selected = action.id;
                    }
                }, options);
                // A direct host click bypasses the menu item's internal control.
                item.addEventListener('click', event => {
                    if (item.disabled || event.composedPath()[0] !== item) return;
                    selected = action.id;
                    menu.close();
                }, options);
                menu.append(item);
            }
            menu.addEventListener('closed', () => owner.close(selected), options);
            showSurface(menu, owner, reject);
        });
    }

    function update(id, message, type = 'loading') {
        const item = toasts.get(id);
        if (!item) return;
        clearTimeout(item.timer);
        item.node.dataset.state = type;
        item.body.textContent = message;
        item.progress.hidden = type !== 'loading';
        if (type !== 'loading') item.timer = setTimeout(item.close, type === 'success' ? 2800 : 4500);
    }

    function show(message, type = 'loading', { signal } = {}) {
        if (signal?.aborted) return;
        const id = Symbol('toast');
        const node = make('section', 'toast');
        node.setAttribute('role', 'status');
        const header = make('header', 'toast__header', '状态通知');
        const minimize = make('md-text-button', 'toast__minimize', '收起');
        const dismiss = make('md-text-button', 'toast__dismiss', '关闭');
        minimize.type = dismiss.type = 'button';
        header.append(minimize, dismiss);
        const body = make('p', 'toast__body');
        const progress = make('md-linear-progress', 'toast__progress');
        progress.setAttribute('indeterminate', '');
        progress.setAttribute('aria-label', '加载中');
        node.append(header, body, progress);
        const owner = attach(node, signal, () => {
            clearTimeout(toasts.get(id)?.timer);
            toasts.delete(id);
        }, true);
        toasts.set(id, { node, body, progress, close: owner.close });
        dismiss.addEventListener('click', owner.close);
        minimize.addEventListener('click', () => {
            const collapsed = node.classList.toggle('is-minimized');
            minimize.textContent = collapsed ? '展开' : '收起';
            body.hidden = collapsed;
        });
        let offset;
        header.addEventListener('pointerdown', event => {
            if (event.target !== header) return;
            const rect = node.getBoundingClientRect();
            offset = [event.clientX - rect.left, event.clientY - rect.top];
            header.setPointerCapture(event.pointerId);
        });
        header.addEventListener('pointermove', event => {
            if (!offset || !header.hasPointerCapture(event.pointerId)) return;
            const view = doc.defaultView;
            node.style.position = 'fixed';
            node.style.bottom = 'auto';
            node.style.right = 'auto';
            node.style.left = Math.max(0, Math.min(event.clientX - offset[0], view.innerWidth - node.offsetWidth)) + 'px';
            node.style.top = Math.max(0, Math.min(event.clientY - offset[1], view.innerHeight - node.offsetHeight)) + 'px';
        });
        update(id, message, type);
        return id;
    }

    return {
        dialog: { confirm }, popover: { open },
        toast: { show, update, dismiss: id => toasts.get(id)?.close() },
        dispose() { for (const close of cleanups) close(); }
    };
}
