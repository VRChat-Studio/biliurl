import { createStorage } from './core/storage.js';
import { createApi } from './api/index.js';
import { bindAppearance } from './shell.js';

const local = createStorage();
const session = createStorage('sessionStorage');
const { auth } = createApi();
const form = document.getElementById('loginForm');
const input = document.getElementById('password');
const button = document.getElementById('submitBtn');
const text = document.getElementById('btnText');
const icon = button.querySelector('svg');
const message = document.getElementById('errorMessage');

bindAppearance(document, local);
input.focus();

function showError(value) {
    message.textContent = value;
    input.setAttribute('aria-invalid', 'true');
    input.focus();
}

form.addEventListener('submit', async event => {
    event.preventDefault();
    if (button.disabled) return;
    const password = input.value.trim();
    if (!password) return showError('请输入访问密码');
    message.textContent = '';
    input.removeAttribute('aria-invalid');
    button.disabled = input.disabled = true;
    button.setAttribute('aria-busy', 'true');
    text.textContent = '验证中…';
    icon.removeAttribute('hidden');
    icon.classList.add('loader');
    try {
        const data = await auth.verify(password);
        local.remove('access_hash');
        if (data.token) session.set('access_token', data.token);
        else session.remove('access_token');
        input.value = '';
        text.textContent = '验证成功';
        icon.querySelector('use').setAttribute('href', '/static/icons/sprite.svg#i-check');
        setTimeout(() => location.assign('/'), 400);
    } catch (error) {
        button.disabled = input.disabled = false;
        icon.setAttribute('hidden', '');
        text.textContent = '进入系统';
        if (error.status === 401) input.value = '';
        showError(error.status === 429 ? '尝试过于频繁，请稍后再试' : error.message || '验证失败，请重试');
    } finally {
        button.removeAttribute('aria-busy');
        icon.classList.remove('loader');
    }
});
