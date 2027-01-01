import { element } from './dom.js';

import { reducedMotion } from './motion.js';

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
                if (event.target === node && event.propertyName === 'opacity') finish(value);
            });
            timer = setTimeout(() => finish(value), 220);
        };
        root.append(node);
        cleanups.add(abort);
        signal?.addEventListener('abort', abort, { once: true });
        return { close, signal: owner.signal };
    }

    function confirm({ title, message, accept = '确认', cancel = '取消', tone, signal }) {
        if (signal?.aborted) return Promise.resolve(false);
        const dialog = make('dialog', 'dialog');
        if (!dialog.showModal) return Promise.resolve(doc.defaultView.confirm(message || title));
        const focus = doc.activeElement;
        return new Promise((resolve, reject) => {
            const no = make('button', 'dialog__cancel', cancel);
            const yes = make('button', 'dialog__accept', accept);
            if (tone === 'danger') {
                yes.classList.add('button--danger');
                dialog.dataset.tone = tone;
            }
            dialog.setAttribute('aria-label', title);
            dialog.append(make('h2', 'dialog__title', title), make('p', 'dialog__desc', message), no, yes);
            const owner = attach(dialog, signal, value => {
                resolve(value === true);
                focus?.focus({ preventScroll: true });
            }, true);
            no.onclick = () => owner.close(false);
            yes.onclick = () => owner.close(true);
            dialog.addEventListener('cancel', event => {
                event.preventDefault();
                owner.close(false);
            }, { signal: owner.signal });
            dialog.addEventListener('close', () => owner.close(false), { signal: owner.signal });
            try {
                dialog.showModal();
                no.focus();
            } catch (error) {
                reject(error);
                owner.close();
            }
        });
    }

    // Resolves to the selected action id, or undefined on dismissal.
    function open(anchor, actions, { signal } = {}) {
        if (signal?.aborted) return Promise.resolve();
        return new Promise(resolve => {
            const menu = make('div', 'popover-menu overflow-menu');
            menu.setAttribute('role', 'menu');
            const owner = attach(menu, signal, value => {
                anchor.setAttribute('aria-expanded', 'false');
                resolve(value);
                anchor.focus({ preventScroll: true });
            }, true);
            const options = { signal: owner.signal };
            anchor.setAttribute('aria-expanded', 'true');
            const buttons = actions.map(action => {
                const button = make('button', 'popover-menu__item', action.label);
                button.dataset.action = action.id;
                if (action.tone) button.dataset.tone = action.tone;
                if (action.icon) {
                    const ns = 'http://www.w3.org/2000/svg';
                    const svg = doc.createElementNS(ns, 'svg');
                    svg.setAttribute('class', 'icon');
                    svg.setAttribute('aria-hidden', 'true');
                    svg.setAttribute('focusable', 'false');
                    const use = doc.createElementNS(ns, 'use');
                    use.setAttribute('href', '#i-' + action.icon);
                    svg.append(use);
                    button.prepend(svg);
                }
                button.type = 'button';
                button.disabled = !!action.disabled;
                button.setAttribute('role', 'menuitem');
                button.addEventListener('click', () => owner.close(action.id), options);
                menu.append(button);
                return button;
            }).filter(button => !button.disabled);
            const view = doc.defaultView;
            menu.style.position = 'fixed';
            function position() {
                const bounds = anchor.getBoundingClientRect();
                if (!anchor.isConnected || bounds.bottom < 0 || bounds.top > view.innerHeight ||
                    bounds.right < 0 || bounds.left > view.innerWidth) return owner.close();
                menu.style.left = Math.max(0, Math.min(bounds.left, view.innerWidth - menu.offsetWidth)) + 'px';
                menu.style.top = Math.max(0, Math.min(bounds.bottom, view.innerHeight - menu.offsetHeight)) + 'px';
            }
            position();
            view.addEventListener('resize', position, options);
            view.addEventListener('scroll', position, { ...options, capture: true, passive: true });
            doc.addEventListener('pointerdown', event => {
                if (!menu.contains(event.target)) owner.close();
            }, options);
            doc.addEventListener('keydown', event => {
                if (event.key === 'Escape' || event.key === 'Tab') return owner.close();
                if (!['ArrowUp', 'ArrowDown'].includes(event.key) || !buttons.length) return;
                event.preventDefault();
                const delta = event.key === 'ArrowDown' ? 1 : -1;
                const index = buttons.indexOf(doc.activeElement);
                buttons[(index + delta + buttons.length) % buttons.length].focus();
            }, options);
            buttons[0]?.focus();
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
        const minimize = make('button', 'toast__minimize', '收起');
        const dismiss = make('button', 'toast__dismiss', '关闭');
        minimize.type = dismiss.type = 'button';
        header.append(minimize, dismiss);
        const body = make('p', 'toast__body');
        const progress = make('progress', 'toast__progress');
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
