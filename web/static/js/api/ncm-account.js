import { expect, required, send, success } from './contracts.js';

export function createNcmAccountApi(http, auth) {
    const get = (path, options, query) => send(http, path, options, { query, authPolicy: 'protected' });
    async function post(path, body, options, codes) {
        return success(await send(http, path, options, { method: 'POST', body, authPolicy: 'protected' }), codes);
    }
    return {
        async info(options) {
            // A missing NCM cookie and an expired admin session both use HTTP 401.
            let authenticated;
            try {
                return await send(http, '/user/info', options, {
                    async authPolicy(signal) {
                        authenticated = (await auth.check({ signal })).authenticated;
                        return !authenticated;
                    }
                });
            } catch (error) {
                if (error.status === 401 && authenticated) return { code: 401, profile: null, account: null };
                throw error;
            }
        },
        async qrKey(options) {
            const data = success(await get('/login/qr/key', options));
            return expect(data, typeof data.unikey === 'string' && data.unikey, 'unikey');
        },
        async qrCreate(key, options) {
            const data = success(await get('/login/qr/create', options, { key: required(key, 'key') }));
            return expect(data, typeof data.qrimg === 'string' && data.qrimg, 'qrimg');
        },
        async qrCheck(key, options) {
            return success(await get('/login/qr/check', options, { key: required(key, 'key') }), [800, 801, 802, 803]);
        },
        sendSms(phone, options) {
            if (!/^\d{11}$/.test(phone)) throw new TypeError('请输入 11 位手机号');
            return post('/login/sms/send', { phone }, options);
        },
        verifySms(phone, captcha, options) {
            return post('/login/sms/verify', {
                phone: required(phone, 'phone'), captcha: required(captcha, 'captcha')
            }, options);
        },
        passwordLogin(phone, password, options) {
            return post('/login/password', {
                phone: required(phone, 'phone'), password: required(password, 'password')
            }, options);
        },
        importCookie(value, options) {
            const cookie = required(value, 'cookie');
            if (cookie.length < 10) throw new TypeError('Cookie 格式不正确');
            return post('/cookie/import', { cookie }, options);
        },
        refreshCookie: async options => success(await get('/cookie/refresh', options)),
        logout: options => post('/logout', undefined, options, [200, -1])
    };
}
