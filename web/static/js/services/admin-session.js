export function createAdminSession({ api, store, bus, overlays, storage }) {
    const owner = new AbortController();
    const { signal } = owner;
    const admin = () => store.get('admin');
    let generation = 0;
    let checking;
    let writing = false;

    function transition(status, error = null) {
        const next = store.update('admin', prev => ({ status, error, epoch: prev.epoch + 1 }));
        bus.emit('session:changed', next);
    }

    function expire() {
        if (signal.aborted || admin().status === 'expired') return;
        generation++;
        checking = null;
        transition('expired', '管理会话已过期，请重新解锁');
    }
    const unsubscribe = bus.on('session:expired', expire, { signal });

    function check() {
        if (signal.aborted) return Promise.resolve(false);
        if (checking) return checking;
        if (writing) return Promise.resolve(admin().status === 'unlocked');
        const token = ++generation;
        const previous = admin().status;
        checking = (async () => {
            try {
                const { authenticated } = await api.auth.check({ signal });
                if (token !== generation) return false;
                if (authenticated) {
                    if (previous !== 'unlocked') transition('unlocked');
                } else if (previous === 'unlocked') expire();
                else if (previous !== 'expired') {
                    store.update('admin', s => ({ ...s, status: 'locked', error: null }));
                }
                return authenticated;
            } catch (error) {
                if (token === generation) {
                    store.update('admin', s => ({
                        ...s, status: previous === 'checking' ? 'locked' : previous,
                        error: error.message || '无法检查管理会话'
                    }));
                }
                return false;
            } finally {
                if (token === generation) checking = null;
            }
        })();
        return checking;
    }

    function verifyAfter401() {
        return admin().status === 'expired' ? Promise.resolve(false) : check();
    }

    async function write(action, request) {
        if (writing || signal.aborted) return false;
        writing = true;
        checking = null;
        const token = ++generation;
        const unlock = action === 'unlock';
        if (unlock) store.update('admin', s => ({ ...s, status: 'unlocking', error: null }));
        try {
            await request();
            if (token !== generation) return false;
            transition(unlock ? 'unlocked' : 'locked');
            return true;
        } catch (error) {
            if (token !== generation) return false;
            if (action === 'logout') {
                transition('locked', '本地管理面板已锁定，服务端退出尚未确认');
            } else {
                store.update('admin', s => ({
                    ...s, status: unlock ? 'locked' : s.status, error: error.message || '操作失败'
                }));
            }
            return false;
        } finally {
            writing = false;
        }
    }

    function unlock(password) {
        return write('unlock', () => {
            if (!password?.trim()) throw new TypeError('请输入管理密码');
            return api.auth.verify(password.trim(), { signal });
        });
    }

    function logout() {
        return write('logout', () => api.auth.logout({ signal }));
    }

    function changePassword({ currentPassword, oldPassword, newPassword } = {}, { signal: caller } = {}) {
        if (admin().status !== 'unlocked') return Promise.resolve(false);
        return write('change', () => {
            const current = (currentPassword ?? oldPassword ?? '').trim();
            const next = (newPassword ?? '').trim();
            if (!current) throw new TypeError('请输入当前管理密码');
            if (Array.from(next).length < 6) throw new TypeError('新密码长度至少 6 位');
            if (current === next) throw new TypeError('新密码不能与当前密码相同');
            return api.auth.changePassword(current, next, { signal: caller ? AbortSignal.any([signal, caller]) : signal });
        });
    }

    function dispose() {
        generation++;
        owner.abort();
        unsubscribe();
    }

    return { check, unlock, logout, changePassword, verifyAfter401, dispose };
}
