import { expect, required, send, success } from './contracts.js';

export function createAuthApi(http) {
    async function check(options) {
        try {
            const data = await send(http, '/auth/check', options);
            return expect(data, typeof data.authenticated === 'boolean', 'authenticated');
        } catch (error) {
            if (error.status === 401) return { code: 401, authorized: false, authenticated: false };
            throw error;
        }
    }

    async function changeSession(path, body, options, authPolicy) {
        const data = success(await send(http, '/auth/' + path, options, { method: 'POST', body, authPolicy }));
        http.resetSession();
        return data;
    }

    return {
        check,
        verify(password, options) {
            return changeSession('verify', { password: required(password, 'password') }, options, 'public');
        },
        logout: options => changeSession('logout', undefined, options, 'public'),
        changePassword(current, next, options) {
            const current_password = required(current, 'current_password');
            const new_password = required(next, 'new_password');
            if (Array.from(new_password).length < 6 || current_password === new_password) {
                throw new TypeError('新密码至少 6 位且不能与当前密码相同');
            }
            return changeSession('change-password', { current_password, new_password }, options, 'protected');
        }
    };
}
