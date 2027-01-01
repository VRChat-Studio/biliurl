const entities = { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' };
export const escapeHtml = value => String(value ?? '').replace(/[&<>"']/g, c => entities[c]);

export function safeImageUrl(value, size = '') {
    if (typeof value !== 'string' || !value.trim()) return '';
    try {
        const origin = globalThis.location?.origin;
        const url = new URL(value.trim(), origin && origin !== 'null' ? origin : 'https://localhost');
        if (!['http:', 'https:'].includes(url.protocol)) return '';
        if (/(^|\.)(hdslb\.com|126\.net)$/i.test(url.hostname)) url.protocol = 'https:';
        url.search = '';
        if (size && /(^|\.)126\.net$/i.test(url.hostname)) url.searchParams.set('param', size);
        return url.href;
    } catch {
        return '';
    }
}

export function element(tag, { text, className, document: doc = document } = {}) {
    const node = doc.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = text;
    return node;
}

export function delegate(root, type, selector, handler, options) {
    const listener = event => {
        const target = event.target.closest?.(selector);
        if (target && root.contains(target)) return handler(event, target);
    };
    root.addEventListener(type, listener, options);
    return () => root.removeEventListener(type, listener, options);
}

// Use a media identifier as key. Repeated occurrences consume the prior nodes
// in order. update() patches fields and action indices, never the whole row.
const keys = new WeakMap();
export function patchKeyedList(root, items, { key, create, update }) {
    const groups = new Map();
    const active = root.ownerDocument.activeElement;
    const focused = active && root.contains(active);
    const top = root.scrollTop;
    const left = root.scrollLeft;
    const selection = focused && typeof active.selectionStart === 'number'
        ? [active.selectionStart, active.selectionEnd, active.selectionDirection] : null;
    for (const node of [...root.children].reverse()) {
        const id = keys.get(node);
        if (!groups.has(id)) groups.set(id, []);
        groups.get(id).push(node);
    }
    let cursor = root.firstElementChild;
    items.forEach((item, index) => {
        const id = key(item, index);
        if (id == null) throw new TypeError('Missing row key');
        const node = groups.get(id)?.pop() ?? create(item, index);
        keys.set(node, id);
        update(node, item, index);
        if (node !== cursor) root.insertBefore(node, cursor);
        cursor = node.nextElementSibling;
    });
    for (const group of groups.values()) {
        for (const node of group) node.remove();
    }
    if (focused && root.contains(active) && active !== root.ownerDocument.activeElement) {
        active.focus({ preventScroll: true });
        if (selection) active.setSelectionRange(...selection);
    }
    root.scrollTop = top;
    root.scrollLeft = left;
}
