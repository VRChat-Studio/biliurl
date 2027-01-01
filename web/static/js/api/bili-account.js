import { expect, required, send, success } from './contracts.js';

export function createBiliAccountApi(http) {
    const call = (suffix, options, spec) => send(http, '/bili/login' + suffix, options,
        { authPolicy: 'protected', ...spec });
    return {
        async info(options) {
            // HTTP 200 with code 401 is a Bilibili guest, not an expired admin.
            const data = await call('/info', options);
            return expect(data, typeof data.logged_in === 'boolean', 'logged_in');
        },
        async qr(options) {
            const data = await call('/qr', options);
            const qr_key = data.qr_key || data.qrcode_key;
            expect(data, typeof qr_key === 'string' && qr_key, 'qr_key');
            return { ...data, qr_key, qr_img: data.qr_img || data.qrcode_image || data.qrimg || '' };
        },
        async poll(key, options) {
            const data = await call('/poll', options, { query: { qr_key: required(key, 'qr_key') } });
            return success({ ...data, code: Number(data.code) }, [86101, 86090, 86038, 0]);
        },
        logout: async options => success(await call('', options, { method: 'DELETE' }))
    };
}
