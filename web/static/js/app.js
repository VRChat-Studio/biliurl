// VR 点歌台 · NCM & Bilibili Station
// Passwordless VR Music & Video Station with admin-gated Login Management

// ============ Global State ============
let currentMode = 'room';
let currentSearchSource = 'ncm'; // 'ncm' | 'bili'
let currentSearchResultType = 'ncm'; // 'ncm' | 'bili_search' | 'bili_info'
let currentResults = [];
let currentBiliResults = [];
let currentBiliVideoInfo = null;
let currentPage = 1;
let currentKeywords = '';
const pageSize = 10;
let isSearching = false;

let currentPlaylistSongs = [];
let currentPlaylistId = '';

// Admin Login Management State
let isAdminUnlocked = false;
let qrCheckInterval = null;
let biliQrCheckInterval = null;
let smsSendCountdown = 0;
let smsCountdownInterval = null;

// VR Room State
const VRC_STORAGE_ROOM_ID = 'active_vrc_room_id';
const VRC_STORAGE_USERNAME = 'vrc_room_username';
const VRC_POLL_INTERVAL_MS = 2500;

const VRC_PLAY_MODES = {
    0: { label: '顺序播放', icon: '➡️' },
    1: { label: '列表循环', icon: '🔁' },
    2: { label: '单曲循环', icon: '🔂' },
    3: { label: '随机播放', icon: '🔀' }
};

const VRC_QUALITY_LABELS = {
    standard: '标准音质',
    higher: '较高音质',
    exhigh: '极高音质',
    lossless: '无损音质',
    hires: 'Hi-Res 音质'
};

let activeVrcRoom = null;
let vrcPollTimer = null;
let vrcPollTicks = 0;
let isPollingVrcRoom = false;
let vrcSyncEpoch = 0;
let lastRenderedQueueKey = '';
let vrcPoolStatusCache = null;

// ============ Utilities ============
function escapeHtml(text) {
    if (text === null || text === undefined) return '';
    return String(text)
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;')
        .replace(/'/g, '&#39;');
}

function safeImageUrl(url) {
    if (!url || typeof url !== 'string') return '';
    try {
        const trimmed = url.trim();
        if (!trimmed) return '';
        const parsed = new URL(trimmed, window.location.origin);
        if (parsed.protocol === 'http:' || parsed.protocol === 'https:') {
            let href = parsed.href.split('?')[0];
            if (parsed.protocol === 'http:' && (parsed.hostname.endsWith('.hdslb.com') || parsed.hostname === 'hdslb.com')) {
                href = 'https://' + href.slice('http://'.length);
            }
            return href;
        }
    } catch (e) {
        return '';
    }
    return '';
}

function formatCoverUrl(url, ncmParam = '60y60') {
    const clean = safeImageUrl(url);
    if (!clean) return '';
    try {
        const parsed = new URL(clean);
        if (ncmParam && (parsed.hostname.endsWith('.126.net') || parsed.hostname === '126.net')) {
            return `${clean}?param=${ncmParam}`;
        }
    } catch (e) {
        return clean;
    }
    return clean;
}

function stripBiliHighlightTags(text) {
    if (text === null || text === undefined) return '';
    return String(text).replace(/<\/?em[^>]*>/gi, '');
}

function formatPlayCount(play) {
    const n = Number(play);
    if (!Number.isFinite(n) || n <= 0) return '';
    if (n >= 100000000) return `${(n / 100000000).toFixed(1)}亿播放`;
    if (n >= 10000) return `${(n / 10000).toFixed(1)}万播放`;
    return `${n} 播放`;
}

function isNcmPlaylistQuery(raw) {
    const text = String(raw || '').trim();
    if (!text) return false;
    if (/music\.163\.com\/(?:#\/)?playlist\b/i.test(text)) return true;
    if (/(?:^|\/)playlist\/\d+/i.test(text)) return true;
    if (/playlist\?[^#\s]*id=\d+/i.test(text)) return true;
    return false;
}

function isBiliQuery(raw) {
    const text = String(raw || '').trim();
    if (!text) return false;
    if (/(?:^|[^0-9A-Za-z])BV[0-9A-Za-z]{10}(?:[^0-9A-Za-z]|$)/i.test(text)) return true;
    if (/(?:^|[^0-9A-Za-z])av\d{1,12}(?:[^0-9A-Za-z]|$)/i.test(text)) return true;
    if (/(?:https?:\/\/)?(?:www\.|m\.)?bilibili\.com\/video\//i.test(text)) return true;
    if (/(?:https?:\/\/)?(?:www\.)?b23\.tv\/[0-9A-Za-z]+/i.test(text)) return true;
    return false;
}

function isBiliTrack(item) {
    if (!item) return false;
    if (item.source === 'bili') return true;
    if (item.bvid && !item.song_id) return true;
    return false;
}

function isMvTrack(item) {
    return !!(item && item.source === 'ncm_mv');
}

function renderSourceBadgeHtml(item) {
    if (!item) return '';
    if (isBiliTrack(item)) {
        const pageNum = Number(item.bili_page || 1);
        const pageBadge = pageNum > 1
            ? `<span class="source-badge source-badge-page">P${pageNum}</span>`
            : '';
        return `<span class="source-badge source-badge-bili">B站</span>${pageBadge}`;
    }
    if (isMvTrack(item)) {
        return '<span class="source-badge source-badge-mv">网易云 MV</span>';
    }
    return '<span class="source-badge source-badge-ncm">网易云</span>';
}

function getTrackDisplayTitle(item) {
    if (!item) return '';
    if (item.title) return item.title;
    if (isBiliTrack(item)) return item.bvid || 'B站视频';
    if (isMvTrack(item) && item.mv_id && !item.song_id) return `MV ID: ${item.mv_id}`;
    return item.song_id ? `Song ID: ${item.song_id}` : '未知曲目';
}

async function copyTextToClipboard(text) {
    if (navigator.clipboard && window.isSecureContext) {
        await navigator.clipboard.writeText(text);
        return;
    }
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    document.execCommand('copy');
    document.body.removeChild(ta);
}

function vrcFormatDuration(ms) {
    const totalSec = Math.floor((Number(ms) || 0) / 1000);
    if (totalSec <= 0) return '';
    const mins = Math.floor(totalSec / 60);
    const secs = totalSec % 60;
    return `${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
}

function vrcFormatSpacedCode(code) {
    const raw = String(code || '').trim();
    if (!raw) return '- - - -';
    return raw.split('').join(' ');
}

function vrcParseSongId(input) {
    const text = String(input || '').trim();
    if (!text) return null;
    const patterns = [
        /[?&]id=(\d+)/,
        /song\/(\d+)/,
        /^(\d+)$/
    ];
    for (const pattern of patterns) {
        const match = text.match(pattern);
        if (match && match[1]) {
            const parsed = parseInt(match[1], 10);
            if (!isNaN(parsed) && parsed > 0) return parsed;
        }
    }
    return null;
}

function vrcExtractPlaylistId(rawInput, playlistInfo) {
    if (playlistInfo && playlistInfo.id) {
        return String(playlistInfo.id);
    }
    const text = String(rawInput || '').trim();
    const patterns = [
        /[?&]id=(\d+)/,
        /playlist\/(\d+)/,
        /^(\d+)$/
    ];
    for (const pattern of patterns) {
        const match = text.match(pattern);
        if (match && match[1]) return match[1];
    }
    return text;
}

// ============ Theme Management ============
function toggleTheme() {
    const currentTheme = document.documentElement.getAttribute('data-theme');
    const newTheme = currentTheme === 'dark' ? 'light' : 'dark';

    document.documentElement.setAttribute('data-theme', newTheme);
    localStorage.setItem('theme', newTheme);

    const sunIcon = document.querySelector('.sun-icon');
    const moonIcon = document.querySelector('.moon-icon');
    if (sunIcon && moonIcon) {
        sunIcon.style.display = newTheme === 'dark' ? 'none' : 'block';
        moonIcon.style.display = newTheme === 'dark' ? 'block' : 'none';
    }
}

function initTheme() {
    const savedTheme = localStorage.getItem('theme') || 'light';
    document.documentElement.setAttribute('data-theme', savedTheme);

    const sunIcon = document.querySelector('.sun-icon');
    const moonIcon = document.querySelector('.moon-icon');
    if (sunIcon && moonIcon) {
        sunIcon.style.display = savedTheme === 'dark' ? 'none' : 'block';
        moonIcon.style.display = savedTheme === 'dark' ? 'block' : 'none';
    }
}

document.addEventListener('mousemove', (e) => {
    const mouseX = (e.clientX / window.innerWidth) * 100;
    const mouseY = (e.clientY / window.innerHeight) * 100;
    document.documentElement.style.setProperty('--mouse-x', mouseX + '%');
    document.documentElement.style.setProperty('--mouse-y', mouseY + '%');
});

// ============ Mode Switching (2 Tabs: room / login) ============
function switchMode(mode) {
    if (mode !== 'room' && mode !== 'login') {
        mode = 'room';
    }
    currentMode = mode;

    const btnRoom = document.getElementById('btnRoom');
    const btnLogin = document.getElementById('btnLogin');
    const roomCard = document.getElementById('roomCard');
    const loginCard = document.getElementById('loginCard');
    const tabs = document.querySelector('.tabs');

    if (mode !== 'login') {
        stopQRPolling();
        stopBiliQRPolling();
    }

    [btnRoom, btnLogin].forEach((b) => b && b.classList.remove('active'));
    if (roomCard) roomCard.style.display = 'none';
    if (loginCard) loginCard.style.display = 'none';

    if (tabs) {
        tabs.setAttribute('data-active', mode);
    }

    if (mode === 'room') {
        if (btnRoom) btnRoom.classList.add('active');
        if (roomCard) roomCard.style.display = 'block';
        vrcOnEnterRoomTab();
    } else if (mode === 'login') {
        if (btnLogin) btnLogin.classList.add('active');
        if (loginCard) loginCard.style.display = 'block';
        renderAdminGate();
        if (isAdminUnlocked) {
            checkLoginStatus();
            checkBiliLoginStatus();
        } else {
            const pwInput = document.getElementById('adminPasswordInput');
            if (pwInput) pwInput.focus();
        }
    }

    vrcUpdateMiniBarJumpBtn();
}

function focusSearchInput() {
    const input = document.getElementById('searchInput');
    if (input) {
        input.scrollIntoView({ behavior: 'smooth', block: 'center' });
        input.focus();
    }
}

function focusSearchWithSource(source) {
    selectSearchSource(source);
    focusSearchInput();
}

// ============ Source Selector & Unified Search / Playlist / Bilibili Parse ============
function selectSearchSource(source) {
    if (source !== 'ncm' && source !== 'playlist' && source !== 'bili') source = 'ncm';
    currentSearchSource = source;

    const pillNcm = document.getElementById('sourcePillNcm');
    const pillPlaylist = document.getElementById('sourcePillPlaylist');
    const pillBili = document.getElementById('sourcePillBili');
    const inputEl = document.getElementById('searchInput');
    const descEl = document.getElementById('vrcSearchDesc');
    const btnAppend = document.getElementById('btnDirectAppend');
    const btnPlayNow = document.getElementById('btnDirectPlayNow');

    if (pillNcm) {
        pillNcm.classList.toggle('active', source === 'ncm');
        pillNcm.setAttribute('aria-selected', source === 'ncm' ? 'true' : 'false');
    }
    if (pillPlaylist) {
        pillPlaylist.classList.toggle('active', source === 'playlist');
        pillPlaylist.setAttribute('aria-selected', source === 'playlist' ? 'true' : 'false');
    }
    if (pillBili) {
        pillBili.classList.toggle('active', source === 'bili');
        pillBili.setAttribute('aria-selected', source === 'bili' ? 'true' : 'false');
    }

    if (inputEl) {
        if (source === 'playlist') {
            inputEl.placeholder = '输入网易云歌单链接或歌单 ID，例如: https://music.163.com/#/playlist?id=123456 或 123456';
        } else if (source === 'bili') {
            inputEl.placeholder = '输入 B站视频关键词 / UP主，或粘贴 BV / av / bilibili.com / b23.tv 链接...';
        } else {
            inputEl.placeholder = '输入歌名 / 歌手关键词，或粘贴网易云单曲 / 歌单 / B站 BV / av / b23.tv 链接...';
        }
    }
    if (descEl) {
        if (source === 'playlist') {
            descEl.textContent = '粘贴网易云歌单链接或歌单 ID，点「搜索/解析」可预览曲目，或直接点「整单加入 / 替换播放」一键导入 VR 房间';
        } else if (source === 'bili') {
            descEl.textContent = '搜索 B站视频或直接粘贴 BV / av / bilibili.com / b23.tv 链接（支持多P分集解析），一键加入 VR 房间';
        } else {
            descEl.textContent = '支持网易云搜歌 / 歌曲 ID / 歌单链接，或直接粘贴 B站 BV / av / b23.tv 链接一键加入 VR 房间';
        }
    }
    if (btnAppend) {
        btnAppend.textContent = source === 'playlist' ? '整单加入' : '直接加入';
    }
    if (btnPlayNow) {
        btnPlayNow.textContent = source === 'playlist' ? '替换播放' : '直接播放';
    }
}

async function searchSongs(page = 1) {
    const inputEl = document.getElementById('searchInput');
    const raw = inputEl ? inputEl.value.trim() : '';
    if (!raw) {
        showStatusToast('请输入关键词，或粘贴网易云单曲 / 歌单 / B站链接', 'error');
        if (inputEl) inputEl.focus();
        return;
    }

    if (isSearching) return;
    isSearching = true;
    currentKeywords = raw;
    currentPage = page;

    const resultsDiv = document.getElementById('results');
    const resultsTitle = document.getElementById('resultsTitle');
    const songListDiv = document.getElementById('songList');
    const paginationDiv = document.getElementById('pagination');

    if (resultsDiv) resultsDiv.style.display = 'block';
    if (songListDiv) {
        songListDiv.innerHTML = '<div class="loading-state"><div class="spinner"></div><p>正在搜索 / 解析...</p></div>';
    }
    if (paginationDiv) paginationDiv.style.display = 'none';

    try {
        // 1. Auto-detect Bilibili links / BV / av / b23.tv regardless of active source pill
        if (isBiliQuery(raw)) {
            const infoResp = await fetch(`/api/bili/info?q=${encodeURIComponent(raw)}`);
            let infoData = null;
            try {
                infoData = await infoResp.json();
            } catch (e) {
                infoData = null;
            }
            if (!infoResp.ok || !infoData || infoData.ok === false || !infoData.video) {
                throw new Error((infoData && (infoData.detail || infoData.message)) || `B站视频解析失败 (${infoResp.status})`);
            }
            currentSearchResultType = 'bili_info';
            currentResults = [];
            currentBiliResults = [];
            currentBiliVideoInfo = infoData.video;
            if (resultsTitle) resultsTitle.textContent = `B站视频解析 · ${infoData.video.bvid || ''}`;
            displayBiliVideoInfo(infoData.video);
            return;
        }

        // 2. Auto-detect NetEase Playlist URL, OR explicit Playlist source pill
        if (isNcmPlaylistQuery(raw) || currentSearchSource === 'playlist') {
            const plResp = await fetch(`/playlist/tracks?id=${encodeURIComponent(raw)}`);
            let plData = null;
            try {
                plData = await plResp.json();
            } catch (e) {
                plData = null;
            }
            if (!plResp.ok || !plData || plData.code !== 200) {
                throw new Error((plData && (plData.message || plData.detail)) || `歌单解析失败 (${plResp.status})`);
            }
            currentSearchResultType = 'ncm_playlist';
            currentResults = [];
            currentBiliResults = [];
            currentBiliVideoInfo = null;
            currentPlaylistSongs = plData.songs || [];
            currentPlaylistId = vrcExtractPlaylistId(raw, plData.playlist_info);
            const plInfo = plData.playlist_info || {};
            if (resultsTitle) resultsTitle.textContent = `网易云歌单 · ${plInfo.name || currentPlaylistId}`;
            displayInlinePlaylistResults(plInfo, currentPlaylistSongs);
            return;
        }

        // 2. Bilibili keyword search when Bilibili pill is selected
        if (currentSearchSource === 'bili') {
            const resp = await fetch(`/api/bili/search?keywords=${encodeURIComponent(raw)}&page=${page}&limit=${pageSize}`);
            let data = null;
            try {
                data = await resp.json();
            } catch (e) {
                data = null;
            }
            if (!resp.ok || !data || data.ok === false) {
                throw new Error((data && (data.detail || data.message)) || `B站搜索失败 (${resp.status})`);
            }
            const videos = Array.isArray(data.videos) ? data.videos : [];
            currentSearchResultType = 'bili_search';
            currentResults = [];
            currentBiliVideoInfo = null;
            currentBiliResults = videos;

            if (resultsTitle) resultsTitle.textContent = `B站搜索结果 · “${raw}”`;
            if (videos.length > 0) {
                displayBiliSearchResults(videos);
                if (paginationDiv) paginationDiv.style.display = 'flex';
                updatePagination(videos.length);
            } else {
                if (songListDiv) {
                    songListDiv.innerHTML = '<div class="loading-state"><p>未找到相关 B站视频，请尝试其他关键词或粘贴 BV 号。</p></div>';
                }
                const countEl = document.getElementById('resultCount');
                if (countEl) countEl.textContent = '0 个';
            }
            return;
        }

        // 3. NetEase Cloud Music direct Song ID / URL or keyword search
        currentSearchResultType = 'ncm';
        currentBiliResults = [];
        currentBiliVideoInfo = null;

        const directSongId = vrcParseSongId(raw);
        if (directSongId && page === 1) {
            const detailResp = await fetch(`/song/detail?id=${encodeURIComponent(directSongId)}`);
            if (detailResp.ok) {
                const detailData = await detailResp.json();
                const song = detailData && detailData.songs && detailData.songs[0];
                if (song) {
                    const artists = (song.ar || []).map((a) => a.name).filter(Boolean).join(', ') || '未知歌手';
                    const privSt = detailData && Array.isArray(detailData.privileges) && detailData.privileges[0]
                        ? Number(detailData.privileges[0].st)
                        : Number(song.st || 0);
                    const isGrey = (Number.isFinite(privSt) && privSt < 0) || Boolean(song.noCopyrightRcmd);
                    currentResults = [{
                        id: song.id,
                        name: song.name || `Song ${directSongId}`,
                        artist: artists,
                        album: (song.al && song.al.name) || '',
                        duration: Number(song.dt || 0),
                        picUrl: (song.al && song.al.picUrl) || '',
                        fee: song.fee || 0,
                        mvId: Number(song.mv || 0),
                        st: Number.isFinite(privSt) ? privSt : 0,
                        isGrey
                    }];
                    if (resultsTitle) resultsTitle.textContent = `歌曲解析结果 (ID: ${directSongId})`;
                    displayResults(currentResults);
                    return;
                }
            }
            // Fallback to a direct ID card even if detail lookup failed
            currentResults = [{
                id: directSongId,
                name: `歌曲 ID: ${directSongId}`,
                artist: '点击右侧按钮直接点歌',
                album: '',
                duration: 0,
                picUrl: '',
                fee: 0,
                mvId: 0
            }];
            if (resultsTitle) resultsTitle.textContent = `歌曲 ID: ${directSongId}`;
            displayResults(currentResults);
            return;
        }

        const offset = (page - 1) * pageSize;
        const response = await fetch(`/search?keywords=${encodeURIComponent(raw)}&limit=${pageSize}&offset=${offset}`);
        if (!response.ok) {
            throw new Error(`搜索接口返回异常 (${response.status})`);
        }
        const data = await response.json();

        if (resultsTitle) resultsTitle.textContent = `网易云搜索结果 · “${raw}”`;

        if (data.code === 200 && data.songs && data.songs.length > 0) {
            currentResults = data.songs;
            displayResults(currentResults);
            if (paginationDiv) paginationDiv.style.display = 'flex';
            updatePagination(data.songs.length);
        } else {
            currentResults = [];
            if (songListDiv) {
                songListDiv.innerHTML = '<div class="loading-state"><p>未找到相关歌曲，请尝试其他关键词或歌曲 ID。</p></div>';
            }
            const countEl = document.getElementById('resultCount');
            if (countEl) countEl.textContent = '0 首';
        }
    } catch (error) {
        if (songListDiv) {
            const errBox = document.createElement('div');
            errBox.className = 'loading-state';
            errBox.style.color = '#ef4444';
            errBox.textContent = `搜索/解析失败: ${error.message || '网络错误'}`;
            songListDiv.innerHTML = '';
            songListDiv.appendChild(errBox);
        }
    } finally {
        isSearching = false;
    }
}

function clearSearchResults() {
    currentResults = [];
    currentBiliResults = [];
    currentBiliVideoInfo = null;
    currentPage = 1;
    currentKeywords = '';
    const resultsDiv = document.getElementById('results');
    const songListDiv = document.getElementById('songList');
    const paginationDiv = document.getElementById('pagination');
    if (songListDiv) songListDiv.innerHTML = '';
    if (paginationDiv) paginationDiv.style.display = 'none';
    if (resultsDiv) resultsDiv.style.display = 'none';
}

function updatePagination(resultCount) {
    const btnPrev = document.getElementById('btnPrev');
    const btnNext = document.getElementById('btnNext');
    const pageInfo = document.getElementById('pageInfo');

    if (pageInfo) pageInfo.textContent = `第 ${currentPage} 页`;
    if (btnPrev) btnPrev.disabled = currentPage <= 1;
    if (btnNext) btnNext.disabled = resultCount < pageSize;
}

async function prevPage() {
    if (currentPage > 1) {
        await searchSongs(currentPage - 1);
    }
}

async function nextPage() {
    await searchSongs(currentPage + 1);
}

function displayResults(songs) {
    const songListDiv = document.getElementById('songList');
    const resultCountSpan = document.getElementById('resultCount');
    if (!songListDiv) return;

    if (resultCountSpan) resultCountSpan.textContent = `${songs.length} 首`;

    const html = songs.map((song, index) => {
        const fee = song.fee || 0;
        const mvId = Number(song.mvId || song.mv || 0);
        const isGrey = Boolean(song.isGrey || (typeof song.st === 'number' && song.st < 0));
        const coverSrc = formatCoverUrl(song.picUrl, '60y60');
        const safeName = escapeHtml(song.name || '未知歌曲');
        const safeArtist = escapeHtml(song.artist || '未知歌手');
        const safeAlbum = escapeHtml(song.album || '');
        const metaText = safeAlbum ? `${safeArtist} · ${safeAlbum}` : safeArtist;
        const dur = vrcFormatDuration(song.duration || song.dt || 0);

        return `
            <div class="song-item" onclick="vrcAddSearchSong(${index}, 'append', event)" title="点击加入 VR 房间队列">
                ${coverSrc ? `<img src="${escapeHtml(coverSrc)}" class="song-cover" alt="cover" loading="lazy" referrerpolicy="no-referrer" onerror="this.style.display='none'">` : ''}
                <div class="song-info">
                    <div class="song-name">
                        <span class="source-badge source-badge-ncm">网易云</span>
                        <span class="song-name-text">${safeName}</span>
                        ${isGrey ? '<span class="badge badge-unblock" title="网易云无版权原唱，播放时自动尝试解灰">解灰</span>' : ''}
                        ${fee === 1 ? '<span class="badge badge-vip">VIP</span>' : ''}
                        ${mvId > 0 ? '<span class="badge badge-mv">MV</span>' : ''}
                    </div>
                    <div class="song-meta">${metaText}</div>
                </div>
                ${dur ? `<span class="song-duration">${escapeHtml(dur)}</span>` : ''}
                <div class="vrc-song-actions">
                    <button type="button" class="vrc-song-btn" onclick="vrcAddSearchSong(${index}, 'append', event)" title="添加到 VR 房间队列末尾">加入队列</button>
                    <button type="button" class="vrc-song-btn vrc-song-btn-next" onclick="vrcAddSearchSong(${index}, 'play_next', event)" title="插入到当前歌曲下一首">插播</button>
                    <button type="button" class="vrc-song-btn vrc-song-btn-now" onclick="vrcAddSearchSong(${index}, 'play_now', event)" title="在 VR 房间立即播放">立即播放</button>
                    ${mvId > 0 ? `<button type="button" class="vrc-song-btn vrc-song-btn-mv" onclick="vrcAddSearchSongMv(${index}, 'append', event)" title="将歌曲 MV 添加到 VR 房间队列">MV 入队</button><button type="button" class="vrc-song-btn vrc-song-btn-mv-now" onclick="vrcAddSearchSongMv(${index}, 'play_now', event)" title="在 VR 房间立即全屏播放 MV">播 MV</button>` : ''}
                </div>
            </div>
        `;
    }).join('');

    songListDiv.innerHTML = html;
}

function displayBiliSearchResults(videos) {
    const songListDiv = document.getElementById('songList');
    const resultCountSpan = document.getElementById('resultCount');
    if (!songListDiv) return;

    if (resultCountSpan) resultCountSpan.textContent = `${videos.length} 个视频`;

    const html = videos.map((video, index) => {
        const coverSrc = formatCoverUrl(video.pic_url || '', '');
        const cleanTitle = stripBiliHighlightTags(video.title || video.bvid || 'B站视频');
        const safeTitle = escapeHtml(cleanTitle);
        const safeArtist = escapeHtml(video.artist || '未知 UP主');
        const playText = formatPlayCount(video.play);
        const bvidText = video.bvid ? escapeHtml(video.bvid) : '';
        const metaParts = [`UP: ${safeArtist}`, playText ? escapeHtml(playText) : '', bvidText].filter(Boolean);
        const dur = vrcFormatDuration(video.duration_ms || 0);

        return `
            <div class="song-item" onclick="vrcAddBiliSearchVideo(${index}, 'append', event)" title="点击加入 VR 房间队列">
                ${coverSrc ? `<img src="${escapeHtml(coverSrc)}" class="bili-thumb" alt="cover" loading="lazy" referrerpolicy="no-referrer" onerror="this.style.display='none'">` : ''}
                <div class="song-info">
                    <div class="song-name">
                        <span class="source-badge source-badge-bili">B站</span>
                        <span class="song-name-text">${safeTitle}</span>
                    </div>
                    <div class="song-meta">${metaParts.join(' · ')}</div>
                </div>
                ${dur ? `<span class="song-duration">${escapeHtml(dur)}</span>` : ''}
                <div class="vrc-song-actions">
                    <button type="button" class="vrc-song-btn" onclick="vrcAddBiliSearchVideo(${index}, 'append', event)" title="添加到 VR 房间队列末尾">加入队列</button>
                    <button type="button" class="vrc-song-btn vrc-song-btn-next" onclick="vrcAddBiliSearchVideo(${index}, 'play_next', event)" title="插入到当前曲目下一首">插播</button>
                    <button type="button" class="vrc-song-btn vrc-song-btn-now" onclick="vrcAddBiliSearchVideo(${index}, 'play_now', event)" title="在 VR 房间立即播放">立即播放</button>
                </div>
            </div>
        `;
    }).join('');

    songListDiv.innerHTML = html;
}

function displayBiliVideoInfo(video) {
    const songListDiv = document.getElementById('songList');
    const resultCountSpan = document.getElementById('resultCount');
    if (!songListDiv || !video) return;

    const pages = Array.isArray(video.pages) && video.pages.length > 0
        ? video.pages
        : [{ page: Number(video.default_page || 1), cid: video.cid || 0, part: '', duration_ms: video.duration_ms || 0 }];
    const isMultiPage = pages.length > 1;
    const defaultPage = Number(video.default_page || 1);

    if (resultCountSpan) {
        resultCountSpan.textContent = isMultiPage ? `共 ${pages.length}P` : '1 个视频';
    }

    const coverSrc = formatCoverUrl(video.pic_url || '', '');
    const safeTitle = escapeHtml(stripBiliHighlightTags(video.title || video.bvid || 'B站视频'));
    const safeArtist = escapeHtml(video.artist || '未知 UP主');
    const safeBvid = escapeHtml(video.bvid || '');
    const dur = vrcFormatDuration(video.duration_ms || 0);

    const headerActionHtml = isMultiPage
        ? `
            <button type="button" class="btn btn-bili-primary" onclick="vrcAddAllBiliPages(event)">
                导入全部分P (${pages.length}集) 到队列
            </button>
        `
        : `
            <div class="vrc-song-actions">
                <button type="button" class="vrc-song-btn" onclick="vrcAddBiliVideoPage(0, 'append', event)" title="添加到 VR 房间队列末尾">加入队列</button>
                <button type="button" class="vrc-song-btn vrc-song-btn-next" onclick="vrcAddBiliVideoPage(0, 'play_next', event)" title="插入到当前曲目下一首">插播</button>
                <button type="button" class="vrc-song-btn vrc-song-btn-now" onclick="vrcAddBiliVideoPage(0, 'play_now', event)" title="在 VR 房间立即播放">立即播放</button>
            </div>
        `;

    const pagesHtml = isMultiPage
        ? `
            <div class="bili-pages-wrap">
                <div class="bili-pages-header">
                    <span class="bili-pages-title">分P 选集（共 ${pages.length} 集）</span>
                    <span class="vrc-field-hint">点击任意分P即可加入 VR 房间队列</span>
                </div>
                <div class="bili-pages-list">
                    ${pages.map((p, idx) => {
                        const pNum = Number(p.page || idx + 1);
                        const partTitle = escapeHtml(p.part || `第 ${pNum} 集`);
                        const pDur = vrcFormatDuration(p.duration_ms || 0);
                        const isDef = pNum === defaultPage;
                        return `
                            <div class="bili-page-row${isDef ? ' is-default-page' : ''}" onclick="vrcAddBiliVideoPage(${idx}, 'append', event)" title="点击将 P${pNum} 加入 VR 房间队列">
                                <span class="bili-page-num">P${pNum}</span>
                                <span class="bili-page-part">${partTitle}</span>
                                ${pDur ? `<span class="song-duration">${escapeHtml(pDur)}</span>` : ''}
                                <div class="vrc-song-actions">
                                    <button type="button" class="vrc-song-btn" onclick="vrcAddBiliVideoPage(${idx}, 'append', event)">加入队列</button>
                                    <button type="button" class="vrc-song-btn vrc-song-btn-next" onclick="vrcAddBiliVideoPage(${idx}, 'play_next', event)">插播</button>
                                    <button type="button" class="vrc-song-btn vrc-song-btn-now" onclick="vrcAddBiliVideoPage(${idx}, 'play_now', event)">立即播放</button>
                                </div>
                            </div>
                        `;
                    }).join('')}
                </div>
            </div>
        `
        : '';

    songListDiv.innerHTML = `
        <div class="bili-info-card">
            <div class="bili-info-top">
                ${coverSrc ? `<img src="${escapeHtml(coverSrc)}" class="bili-info-cover" alt="cover" referrerpolicy="no-referrer" onerror="this.style.display='none'">` : ''}
                <div class="bili-info-meta">
                    <div class="bili-info-badges">
                        <span class="source-badge source-badge-bili">B站</span>
                        ${safeBvid ? `<span class="bili-bvid-tag">${safeBvid}</span>` : ''}
                        ${isMultiPage ? `<span class="source-badge source-badge-page">多P · ${pages.length}集</span>` : ''}
                    </div>
                    <div class="bili-info-title">${safeTitle}</div>
                    <div class="bili-info-sub">
                        <span>UP主：${safeArtist}</span>
                        ${dur ? `<span>时长：${escapeHtml(dur)}</span>` : ''}
                    </div>
                </div>
                <div class="bili-info-actions">
                    ${headerActionHtml}
                </div>
            </div>
            ${pagesHtml}
        </div>
    `;
}

// Direct Add / Direct Play from search input (auto-resolves keyword / Song ID / NCM URL / Playlist URL / Bilibili URL)
async function vrcQuickQueryAdd(mode = 'append') {
    const inputEl = document.getElementById('searchInput');
    const query = inputEl ? inputEl.value.trim() : '';
    if (!query) {
        showStatusToast('请输入关键词，或粘贴网易云单曲 / 歌单 / B站链接', 'error');
        if (inputEl) inputEl.focus();
        return;
    }

    // Auto-handle NetEase Playlist direct import when pasting a playlist URL or when Playlist pill is active
    if (isNcmPlaylistQuery(query) || currentSearchSource === 'playlist') {
        const playlistId = vrcExtractPlaylistId(query, null);
        if (!playlistId || !/^\d+$/.test(playlistId)) {
            showStatusToast('请输入有效的网易云歌单链接或纯数字歌单 ID', 'error');
            return;
        }
        currentPlaylistId = playlistId;
        const replaceAndPlay = mode === 'play_now';
        await vrcImportCurrentPlaylist(replaceAndPlay, replaceAndPlay);
        if (inputEl) inputEl.value = '';
        return;
    }

    const modeLabels = {
        append: '加入队列',
        play_next: '插播到下一首',
        play_now: '立即播放'
    };

    const isBiliLink = isBiliQuery(query);
    const sourceParam = isBiliLink
        ? 'auto'
        : (currentSearchSource === 'bili' ? 'bili' : 'auto');

    try {
        showStatusToast(`正在解析并${modeLabels[mode] || '添加'}...`);
        const { room, autoCreated } = await vrcEnsureRoom();
        const epoch = ++vrcSyncEpoch;

        // Send `{ query, mode, source }` to backend
        let data;
        try {
            data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(room.room_id)}/queue/add`, {
                method: 'POST',
                body: { query, mode, source: sourceParam }
            });
        } catch (primaryErr) {
            if (primaryErr && primaryErr.status === 400 && !isBiliLink && sourceParam !== 'bili') {
                const parsedId = vrcParseSongId(query);
                let item = null;
                if (parsedId) {
                    item = {
                        source: 'ncm',
                        song_id: parsedId,
                        title: '',
                        artist: '',
                        album: '',
                        duration_ms: 0,
                        pic_url: ''
                    };
                } else {
                    const searchResp = await fetch(`/search?keywords=${encodeURIComponent(query)}&limit=1&offset=0`);
                    const searchData = searchResp.ok ? await searchResp.json() : null;
                    const first = searchData && searchData.songs && searchData.songs[0];
                    if (!first) {
                        throw new Error(`未找到与 “${query}” 匹配的歌曲`);
                    }
                    item = {
                        source: 'ncm',
                        song_id: Number(first.id),
                        title: first.name || '',
                        artist: first.artist || '',
                        album: first.album || '',
                        duration_ms: Number(first.duration || first.dt || 0),
                        pic_url: safeImageUrl(first.picUrl || '')
                    };
                }
                data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(room.room_id)}/queue/add`, {
                    method: 'POST',
                    body: { mode, items: [item] }
                });
            } else {
                throw primaryErr;
            }
        }

        if (epoch !== vrcSyncEpoch) return;
        vrcSetActiveRoom(data.room);
        if (inputEl) inputEl.value = '';

        const queue = (data.room && data.room.queue) || [];
        let addedTrack = null;
        if (mode === 'play_now' && typeof data.room.current_index === 'number') {
            addedTrack = queue[data.room.current_index];
        } else if (queue.length > 0) {
            addedTrack = queue[queue.length - 1];
        }
        const trackTitle = addedTrack ? getTrackDisplayTitle(addedTrack) : query;
        const songLabel = trackTitle ? `「${trackTitle}」` : `「${query}」`;
        const prefix = autoCreated ? `已自动创建房间 ${data.room.room_code}，` : `房间 ${data.room.room_code}：`;
        showStatusToast(`${prefix}${songLabel}${modeLabels[mode] || '已加入队列'}`, 'success');
    } catch (err) {
        showStatusToast(`点歌失败: ${err.message}`, 'error');
    }
}

// ============ Inline Playlist Results inside VR 点歌 ============
function displayInlinePlaylistResults(info, songs) {
    const listDiv = document.getElementById('songList');
    const countEl = document.getElementById('resultCount');
    if (countEl) countEl.textContent = `${songs.length} 首`;
    if (!listDiv) return;

    const safeCover = safeImageUrl(info.coverImgUrl || '');
    const safeName = escapeHtml(info.name || `歌单 ${currentPlaylistId}`);
    const safeCreator = escapeHtml(info.creator || '网易云歌单');
    const trackCount = info.trackCount ?? songs.length;
    const playCount = info.playCount ? ` · 播放 ${Number(info.playCount).toLocaleString()}` : '';

    const bannerHtml = `
        <div class="playlist-inline-banner">
            ${safeCover ? `<img src="${escapeHtml(safeCover)}?param=160y160" alt="歌单封面" class="playlist-cover" onerror="this.style.display='none'">` : ''}
            <div class="playlist-info-meta">
                <h3 class="playlist-name">${safeName}</h3>
                <p class="playlist-sub">${safeCreator} · 共 ${escapeHtml(trackCount)} 首${escapeHtml(playCount)}</p>
            </div>
            <div class="playlist-inline-actions">
                <button type="button" class="btn btn-vrc-accent" onclick="vrcImportCurrentPlaylist(false, false)">整单加入 VR 房间</button>
                <button type="button" class="btn btn-vrc-play" onclick="vrcImportCurrentPlaylist(true, true)">替换队列并立即播放</button>
            </div>
        </div>
    `;

    const rowsHtml = songs.map((song, index) => {
        const artists = (song.ar || []).map((ar) => ar.name).filter(Boolean).join(', ') || '未知歌手';
        const album = (song.al && song.al.name) || '';
        const picUrl = safeImageUrl((song.al && song.al.picUrl) || '');
        const isVip = (song.fee || 0) === 1;
        const songSt = Number((song.privilege && song.privilege.st) ?? song.st ?? 0);
        const isGrey = (Number.isFinite(songSt) && songSt < 0) || Boolean(song.noCopyrightRcmd);
        const mvId = Number(song.mv || song.mvId || 0);
        const safeSongName = escapeHtml(song.name || '未知歌曲');
        const safeArtists = escapeHtml(artists);
        const safeAlbum = escapeHtml(album);
        const metaText = safeAlbum ? `${safeArtists} · ${safeAlbum}` : safeArtists;
        const dur = vrcFormatDuration(song.dt || 0);

        return `
            <div class="song-item" onclick="vrcAddPlaylistSong(${index}, 'append', event)" title="点击加入 VR 房间队列">
                <div class="song-number">${index + 1}</div>
                ${picUrl ? `<img src="${escapeHtml(picUrl)}?param=60y60" class="song-cover" alt="cover" loading="lazy" onerror="this.style.display='none'">` : ''}
                <div class="song-info">
                    <div class="song-name">
                        <span class="song-name-text">${safeSongName}</span>
                        ${isGrey ? '<span class="badge badge-unblock" title="网易云无版权原唱，播放时自动尝试解灰">解灰</span>' : ''}
                        ${isVip ? '<span class="badge badge-vip">VIP</span>' : ''}
                        ${mvId > 0 ? '<span class="badge badge-mv">MV</span>' : ''}
                    </div>
                    <div class="song-meta">${metaText}</div>
                </div>
                ${dur ? `<span class="song-duration">${escapeHtml(dur)}</span>` : ''}
                <div class="vrc-song-actions">
                    <button type="button" class="vrc-song-btn" onclick="vrcAddPlaylistSong(${index}, 'append', event)" title="添加到 VR 房间队列末尾">加入队列</button>
                    <button type="button" class="vrc-song-btn vrc-song-btn-next" onclick="vrcAddPlaylistSong(${index}, 'play_next', event)" title="插入到当前歌曲下一首">插播</button>
                    <button type="button" class="vrc-song-btn vrc-song-btn-now" onclick="vrcAddPlaylistSong(${index}, 'play_now', event)" title="在 VR 房间立即播放">立即播放</button>
                    ${mvId > 0 ? `<button type="button" class="vrc-song-btn vrc-song-btn-mv" onclick="vrcAddPlaylistSongMv(${index}, 'append', event)" title="将歌曲 MV 添加到 VR 房间队列">MV 入队</button><button type="button" class="vrc-song-btn vrc-song-btn-mv-now" onclick="vrcAddPlaylistSongMv(${index}, 'play_now', event)" title="在 VR 房间立即全屏播放 MV">播 MV</button>` : ''}
                </div>
            </div>
        `;
    }).join('');

    listDiv.innerHTML = bannerHtml + rowsHtml;
}

// ============ Admin Auth Gate & NCM Login Management ============
async function checkAdminAuthStatus(renderNow = true) {
    try {
        const resp = await fetch('/auth/check', { credentials: 'same-origin' });
        isAdminUnlocked = resp.ok;
    } catch (e) {
        isAdminUnlocked = false;
    }
    if (renderNow) {
        renderAdminGate();
    }
    return isAdminUnlocked;
}

function renderAdminGate() {
    const lockPanel = document.getElementById('adminLockPanel');
    const contentPanel = document.getElementById('adminContentPanel');
    const tabLockIcon = document.getElementById('tabLoginLockIcon');

    if (lockPanel) lockPanel.style.display = isAdminUnlocked ? 'none' : 'block';
    if (contentPanel) contentPanel.style.display = isAdminUnlocked ? 'block' : 'none';

    if (tabLockIcon) {
        tabLockIcon.innerHTML = isAdminUnlocked
            ? `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="11" width="18" height="11" rx="2" ry="2"></rect><path d="M7 11V7a5 5 0 0 1 9.9-1"></path></svg>`
            : `<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="11" width="18" height="11" rx="2" ry="2"></rect><path d="M7 11V7a5 5 0 0 1 10 0v4"></path></svg>`;
    }
}

function handleAdminSessionExpired() {
    stopQRPolling();
    stopBiliQRPolling();
    isAdminUnlocked = false;
    renderAdminGate();
    showStatusToast('管理员会话已过期，请重新输入管理密码', 'error');
}

async function adminFetch(url, options = {}) {
    const fetchOptions = {
        credentials: 'same-origin',
        ...options
    };
    const response = await fetch(url, fetchOptions);
    if (response.status === 401) {
        handleAdminSessionExpired();
        const err = new Error('管理员会话已过期');
        err.isAuthExpired = true;
        throw err;
    }
    return response;
}

async function unlockAdminPanel() {
    const input = document.getElementById('adminPasswordInput');
    const errorEl = document.getElementById('adminUnlockError');
    const btn = document.getElementById('adminUnlockBtn');
    const password = input ? input.value.trim() : '';

    if (errorEl) {
        errorEl.style.display = 'none';
        errorEl.textContent = '';
    }

    if (!password) {
        if (errorEl) {
            errorEl.textContent = '请输入管理密码';
            errorEl.style.display = 'block';
        }
        if (input) input.focus();
        return;
    }

    if (btn) btn.disabled = true;
    try {
        const resp = await fetch('/auth/verify', {
            method: 'POST',
            credentials: 'same-origin',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ password })
        });
        let data = {};
        try {
            data = await resp.json();
        } catch (e) {}

        if (resp.ok) {
            isAdminUnlocked = true;
            if (input) input.value = '';
            renderAdminGate();
            showStatusToast('登录管理已解锁', 'success');
            await Promise.all([checkLoginStatus(), checkBiliLoginStatus()]);
        } else {
            const msg = data.message || data.detail || '管理密码错误';
            if (errorEl) {
                errorEl.textContent = msg;
                errorEl.style.display = 'block';
            }
            if (input) input.select();
        }
    } catch (err) {
        if (errorEl) {
            errorEl.textContent = '验证失败：网络异常';
            errorEl.style.display = 'block';
        }
    } finally {
        if (btn) btn.disabled = false;
    }
}

async function adminLogout() {
    stopQRPolling();
    stopBiliQRPolling();
    try {
        await fetch('/auth/logout', { method: 'POST', credentials: 'same-origin' });
    } catch (e) {}
    isAdminUnlocked = false;
    renderAdminGate();
    showStatusToast('已退出登录管理', 'success');
}

function stopQRPolling() {
    if (qrCheckInterval) {
        clearInterval(qrCheckInterval);
        qrCheckInterval = null;
    }
}

function stopBiliQRPolling() {
    if (biliQrCheckInterval) {
        clearInterval(biliQrCheckInterval);
        biliQrCheckInterval = null;
    }
}

// ============ Admin Bilibili Account Login Management ============
async function checkBiliLoginStatus() {
    if (!isAdminUnlocked) return false;
    const statusDiv = document.getElementById('biliLoginStatus');
    const contentDiv = document.getElementById('biliLoginStatusContent');
    const logoutBtn = document.getElementById('biliLogoutBtn');

    try {
        const response = await adminFetch('/bili/login/info');
        const data = await response.json();

        if (data && data.logged_in) {
            const uname = escapeHtml(data.uname || 'B站用户');
            const mid = data.mid ? `UID: ${escapeHtml(data.mid)}` : '';
            const level = Number(data.level || 0);
            const isVip = Number(data.vip_status || 0) > 0;
            const faceUrl = formatCoverUrl(data.face || '', '');

            if (statusDiv) statusDiv.className = 'login-status admin-bili-status success';
            if (contentDiv) {
                contentDiv.innerHTML = `
                    ${faceUrl ? `<img src="${escapeHtml(faceUrl)}" class="bili-user-avatar" alt="avatar" referrerpolicy="no-referrer" onerror="this.style.display='none'">` : ''}
                    <div>
                        <p id="biliLoginStatusText">✅ 已登录：<strong>${uname}</strong>${mid ? ` (${mid})` : ''}</p>
                    </div>
                    <span class="bili-user-badges">
                        ${level > 0 ? `<span class="bili-lv-badge">LV${level}</span>` : ''}
                        ${isVip ? '<span class="bili-vip-badge">大会员</span>' : ''}
                    </span>
                `;
            }
            if (logoutBtn) logoutBtn.style.display = '';
            return true;
        } else {
            if (statusDiv) statusDiv.className = 'login-status admin-bili-status';
            if (contentDiv) {
                contentDiv.innerHTML = '<p id="biliLoginStatusText">未登录哔哩哔哩账号（游客模式仍可点播，登录可解锁 1080P / 高码率）</p>';
            }
            if (logoutBtn) logoutBtn.style.display = 'none';
            return false;
        }
    } catch (error) {
        if (error && error.isAuthExpired) return false;
        if (statusDiv) statusDiv.className = 'login-status admin-bili-status';
        if (contentDiv) {
            contentDiv.innerHTML = '<p id="biliLoginStatusText">未登录哔哩哔哩账号（检查状态失败，可点击刷新重试）</p>';
        }
        if (logoutBtn) logoutBtn.style.display = 'none';
        return false;
    }
}

async function startBiliQRLogin() {
    if (!isAdminUnlocked) return;
    const qrSection = document.getElementById('biliQrSection');
    const qrImage = document.getElementById('biliQrCodeImage');
    const qrTip = document.getElementById('biliQrTip');
    const startBtn = document.getElementById('biliQrStartBtn');

    stopBiliQRPolling();
    if (qrSection) qrSection.style.display = 'block';
    if (qrTip) {
        qrTip.textContent = '正在生成 B站登录二维码...';
        qrTip.style.color = 'var(--text-secondary)';
    }
    if (startBtn) startBtn.disabled = true;

    try {
        const resp = await adminFetch('/bili/login/qr');
        const data = await resp.json();
        const qrImg = data.qr_img || data.qrcode_image || data.qrimg || '';
        const qrKey = data.qr_key || data.qrcode_key || '';

        if (!resp.ok || !qrKey) {
            throw new Error(data.detail || data.message || '获取 B站二维码失败');
        }

        if (qrImage) {
            if (qrImg) {
                qrImage.src = qrImg;
                qrImage.style.display = '';
            } else {
                qrImage.style.display = 'none';
            }
        }
        if (qrTip) {
            qrTip.textContent = '请使用哔哩哔哩 APP 扫码登录';
            qrTip.style.color = 'var(--text-secondary)';
        }

        let checkCount = 0;
        const maxChecks = 90;

        biliQrCheckInterval = setInterval(async () => {
            if (!isAdminUnlocked || currentMode !== 'login') {
                stopBiliQRPolling();
                return;
            }
            checkCount++;
            if (checkCount > maxChecks) {
                stopBiliQRPolling();
                if (qrTip) {
                    qrTip.textContent = '⏱️ 二维码已超时，请重新生成';
                    qrTip.style.color = '#ef4444';
                }
                return;
            }

            try {
                const pollResp = await adminFetch(`/bili/login/poll?qr_key=${encodeURIComponent(qrKey)}`);
                const pollData = await pollResp.json();
                const code = Number(pollData.code);

                if (code === 0) {
                    stopBiliQRPolling();
                    if (qrTip) {
                        qrTip.textContent = '✅ 哔哩哔哩登录成功！';
                        qrTip.style.color = '#10b981';
                    }
                    await checkBiliLoginStatus();
                    showStatusToast('哔哩哔哩账号登录成功', 'success');
                } else if (code === 86101) {
                    const remaining = (maxChecks - checkCount) * 2;
                    if (qrTip) {
                        qrTip.textContent = `⌛ 等待哔哩哔哩 APP 扫码... (${remaining} 秒后超时)`;
                        qrTip.style.color = 'var(--text-secondary)';
                    }
                } else if (code === 86090) {
                    if (qrTip) {
                        qrTip.textContent = '📱 已扫码，请在哔哩哔哩 APP 中确认登录...';
                        qrTip.style.color = '#fb7299';
                    }
                } else if (code === 86038) {
                    stopBiliQRPolling();
                    if (qrTip) {
                        qrTip.textContent = '❌ 二维码已失效，请重新生成';
                        qrTip.style.color = '#ef4444';
                    }
                } else if (pollData.message) {
                    if (qrTip) {
                        qrTip.textContent = pollData.message;
                        qrTip.style.color = 'var(--text-secondary)';
                    }
                }
            } catch (err) {
                if (err && err.isAuthExpired) {
                    stopBiliQRPolling();
                }
            }
        }, 2000);
    } catch (error) {
        if (error && error.isAuthExpired) return;
        if (qrTip) {
            qrTip.textContent = '❌ ' + (error.message || 'B站二维码获取失败');
            qrTip.style.color = '#ef4444';
        }
    } finally {
        if (startBtn) startBtn.disabled = false;
    }
}

async function biliLogout() {
    if (!isAdminUnlocked) return;
    if (!confirm('确定要退出服务端的哔哩哔哩账号吗？')) {
        return;
    }

    stopBiliQRPolling();
    try {
        showStatusToast('正在退出哔哩哔哩账号...');
        const response = await adminFetch('/bili/login', { method: 'DELETE' });
        const data = await response.json();
        if (response.ok) {
            const qrSection = document.getElementById('biliQrSection');
            if (qrSection) qrSection.style.display = 'none';
            await checkBiliLoginStatus();
            showStatusToast(data.message || '已退出哔哩哔哩账号', 'success');
        } else {
            showStatusToast('退出失败：' + (data.message || data.detail || '未知错误'), 'error');
        }
    } catch (error) {
        if (!error.isAuthExpired) {
            showStatusToast('退出失败：' + error.message, 'error');
        }
    }
}

async function checkLoginStatus() {
    if (!isAdminUnlocked) return false;
    const statusDiv = document.getElementById('loginStatus');
    const statusText = document.getElementById('loginStatusText');
    const logoutBtn = document.getElementById('logoutSection');

    try {
        const response = await fetch('/user/info', { credentials: 'same-origin' });
        if (response.status === 401) {
            // /user/info returns 401 both for expired admin session AND for missing NCM cookie;
            // verify with /auth/check before locking the admin panel.
            const stillAuthed = await checkAdminAuthStatus(false);
            if (!stillAuthed) {
                handleAdminSessionExpired();
                return false;
            }
            if (statusDiv) statusDiv.className = 'login-status';
            if (statusText) statusText.textContent = '未登录网易云账号，请选择下方方式登录';
            if (logoutBtn) logoutBtn.style.display = 'none';
            return false;
        }

        const data = await response.json();
        if (data.code === 200 && data.profile) {
            const uid = data.account ? data.account.id : '';
            if (statusDiv) statusDiv.className = 'login-status success';
            if (statusText) statusText.textContent = `✅ 已登录：${data.profile.nickname}${uid ? ` (UID: ${uid})` : ''}`;
            if (logoutBtn) logoutBtn.style.display = '';
            return true;
        } else {
            if (statusDiv) statusDiv.className = 'login-status';
            if (statusText) statusText.textContent = '未登录网易云账号，请选择下方方式登录';
            if (logoutBtn) logoutBtn.style.display = 'none';
            return false;
        }
    } catch (error) {
        if (statusDiv) statusDiv.className = 'login-status';
        if (statusText) statusText.textContent = '未登录网易云账号，请选择下方方式登录';
        if (logoutBtn) logoutBtn.style.display = 'none';
        return false;
    }
}

function selectLoginMethod(method, event) {
    stopQRPolling();

    const sections = ['qrLoginSection', 'smsLoginSection', 'passwordLoginSection', 'cookieLoginSection'];
    sections.forEach((id) => {
        const el = document.getElementById(id);
        if (el) el.style.display = 'none';
    });

    document.querySelectorAll('.login-method-btn').forEach((btn) => {
        btn.classList.remove('active');
    });

    if (event && event.currentTarget) {
        event.currentTarget.classList.add('active');
    } else if (event && event.target) {
        event.target.classList.add('active');
    }

    if (method === 'qr') {
        const el = document.getElementById('qrLoginSection');
        if (el) el.style.display = 'block';
        startQRLogin();
    } else if (method === 'sms') {
        const el = document.getElementById('smsLoginSection');
        if (el) el.style.display = 'block';
    } else if (method === 'password') {
        const el = document.getElementById('passwordLoginSection');
        if (el) el.style.display = 'block';
    } else if (method === 'cookie') {
        const el = document.getElementById('cookieLoginSection');
        if (el) el.style.display = 'block';
    }
}

async function startQRLogin() {
    if (!isAdminUnlocked) return;
    const qrImage = document.getElementById('qrCodeImage');
    const qrTip = document.getElementById('qrTip');

    try {
        if (qrTip) {
            qrTip.textContent = '正在生成二维码...';
            qrTip.style.color = 'var(--text-secondary)';
        }
        stopQRPolling();

        const keyResponse = await adminFetch('/login/qr/key');
        const keyData = await keyResponse.json();
        if (keyData.code !== 200 || !keyData.unikey) {
            throw new Error(keyData.detail || '获取二维码 Key 失败');
        }

        const qrKey = keyData.unikey;
        const qrResponse = await adminFetch(`/login/qr/create?key=${encodeURIComponent(qrKey)}`);
        const qrData = await qrResponse.json();
        if (qrData.code !== 200 || !qrData.qrimg) {
            throw new Error(qrData.detail || '生成二维码失败');
        }

        if (qrImage) qrImage.src = qrData.qrimg;
        if (qrTip) qrTip.textContent = '请使用网易云音乐 APP 扫码登录';

        let checkCount = 0;
        const maxChecks = 60;

        qrCheckInterval = setInterval(async () => {
            if (!isAdminUnlocked || currentMode !== 'login') {
                stopQRPolling();
                return;
            }
            checkCount++;
            if (checkCount > maxChecks) {
                stopQRPolling();
                if (qrTip) {
                    qrTip.textContent = '⏱️ 登录超时，请刷新二维码重试';
                    qrTip.style.color = '#ef4444';
                }
                return;
            }

            try {
                const checkResponse = await adminFetch(`/login/qr/check?key=${encodeURIComponent(qrKey)}`);
                const checkData = await checkResponse.json();

                if (checkData.code === 800) {
                    stopQRPolling();
                    if (qrTip) {
                        qrTip.textContent = '❌ 二维码已过期，请刷新';
                        qrTip.style.color = '#ef4444';
                    }
                } else if (checkData.code === 801) {
                    const remaining = maxChecks - checkCount;
                    if (qrTip) {
                        qrTip.textContent = `⌛ 等待扫码中... (${remaining * 2} 秒后超时)`;
                        qrTip.style.color = 'var(--text-secondary)';
                    }
                } else if (checkData.code === 802) {
                    if (qrTip) {
                        qrTip.textContent = '📱 已扫码，请在手机上确认...';
                        qrTip.style.color = '#0070f3';
                    }
                } else if (checkData.code === 803) {
                    stopQRPolling();
                    if (qrTip) {
                        qrTip.textContent = '✅ 登录成功！';
                        qrTip.style.color = '#10b981';
                    }
                    await checkLoginStatus();
                    showStatusToast('网易云账号登录成功', 'success');
                }
            } catch (err) {
                if (err && err.isAuthExpired) {
                    stopQRPolling();
                }
            }
        }, 2000);
    } catch (error) {
        if (error && error.isAuthExpired) return;
        if (qrTip) {
            qrTip.textContent = '❌ ' + (error.message || '二维码获取失败');
            qrTip.style.color = '#ef4444';
        }
    }
}

async function sendSMSCode() {
    if (!isAdminUnlocked) return;
    const phone = (document.getElementById('smsPhone')?.value || '').trim();
    const sendBtn = document.getElementById('smsSendBtn');

    if (!phone || phone.length !== 11) {
        showStatusToast('请输入有效的 11 位手机号', 'error');
        return;
    }
    if (smsSendCountdown > 0) return;

    try {
        if (sendBtn) sendBtn.disabled = true;
        const response = await adminFetch('/login/sms/send', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ phone })
        });
        const data = await response.json();

        if (data.code === 200) {
            showStatusToast('验证码已发送，请查收短信', 'success');
            smsSendCountdown = 60;
            if (smsCountdownInterval) clearInterval(smsCountdownInterval);
            smsCountdownInterval = setInterval(() => {
                smsSendCountdown--;
                if (sendBtn) sendBtn.textContent = `${smsSendCountdown}秒后重试`;
                if (smsSendCountdown <= 0) {
                    clearInterval(smsCountdownInterval);
                    smsCountdownInterval = null;
                    if (sendBtn) {
                        sendBtn.textContent = '发送验证码';
                        sendBtn.disabled = false;
                    }
                }
            }, 1000);
        } else {
            showStatusToast('发送失败：' + (data.message || data.detail || '未知错误'), 'error');
            if (sendBtn) sendBtn.disabled = false;
        }
    } catch (error) {
        if (!error.isAuthExpired) {
            showStatusToast('发送失败：' + error.message, 'error');
        }
        if (sendBtn) sendBtn.disabled = false;
    }
}

async function verifySMSLogin() {
    if (!isAdminUnlocked) return;
    const phone = (document.getElementById('smsPhone')?.value || '').trim();
    const captcha = (document.getElementById('smsCaptcha')?.value || '').trim();

    if (!phone || !captcha) {
        showStatusToast('请输入手机号和验证码', 'error');
        return;
    }

    try {
        showStatusToast('正在验证短信登录...');
        const response = await adminFetch('/login/sms/verify', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ phone, captcha })
        });
        const data = await response.json();

        if (data.code === 200) {
            await checkLoginStatus();
            showStatusToast('网易云账号登录成功', 'success');
        } else {
            showStatusToast('登录失败：' + (data.message || data.detail || '验证码错误'), 'error');
        }
    } catch (error) {
        if (!error.isAuthExpired) {
            showStatusToast('登录失败：' + error.message, 'error');
        }
    }
}

async function passwordLogin() {
    if (!isAdminUnlocked) return;
    const phone = (document.getElementById('pwdPhone')?.value || '').trim();
    const password = (document.getElementById('pwdPassword')?.value || '').trim();

    if (!phone || !password) {
        showStatusToast('请输入手机号和密码', 'error');
        return;
    }

    try {
        showStatusToast('正在登录网易云账号...');
        const response = await adminFetch('/login/password', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ phone, password })
        });
        const data = await response.json();

        if (data.code === 200) {
            const pwdEl = document.getElementById('pwdPassword');
            if (pwdEl) pwdEl.value = '';
            await checkLoginStatus();
            showStatusToast('网易云账号登录成功', 'success');
        } else {
            showStatusToast('登录失败：' + (data.message || data.detail || '账号或密码错误'), 'error');
        }
    } catch (error) {
        if (!error.isAuthExpired) {
            showStatusToast('登录失败：' + error.message, 'error');
        }
    }
}

async function importCookie() {
    if (!isAdminUnlocked) return;
    const cookieEl = document.getElementById('cookieInput');
    const cookie = (cookieEl ? cookieEl.value : '').trim();

    if (!cookie || cookie.length < 10) {
        showStatusToast('请输入有效的 Cookie 字符串', 'error');
        return;
    }

    try {
        showStatusToast('正在导入 Cookie...');
        const response = await adminFetch('/cookie/import', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ cookie })
        });
        const data = await response.json();

        if (data.code === 200) {
            if (cookieEl) cookieEl.value = '';
            await checkLoginStatus();
            showStatusToast('Cookie 导入成功并已同步', 'success');
        } else {
            showStatusToast('导入失败：' + (data.message || data.detail || '未知错误'), 'error');
        }
    } catch (error) {
        if (!error.isAuthExpired) {
            showStatusToast('导入失败：' + error.message, 'error');
        }
    }
}

async function refreshCookie() {
    if (!isAdminUnlocked) return;
    try {
        showStatusToast('正在刷新网易云 Cookie 缓存...');
        const response = await adminFetch('/cookie/refresh');
        const data = await response.json();
        if (response.ok && data.code === 200) {
            await checkLoginStatus();
            showStatusToast('Cookie 缓存刷新成功', 'success');
        } else {
            showStatusToast(data.message || data.detail || '未找到可刷新的 Cookie', 'error');
        }
    } catch (error) {
        if (!error.isAuthExpired) {
            showStatusToast('刷新失败：' + error.message, 'error');
        }
    }
}

async function logout() {
    if (!isAdminUnlocked) return;
    if (!confirm('确定要退出服务端的网易云音乐账号吗？')) {
        return;
    }

    try {
        showStatusToast('正在退出网易云账号...');
        const response = await adminFetch('/logout', { method: 'POST' });
        const data = await response.json();
        if (data.code === 200 || data.code === -1) {
            await checkLoginStatus();
            showStatusToast('已退出网易云账号', 'success');
        } else {
            showStatusToast('退出失败：' + (data.message || data.detail || '未知错误'), 'error');
        }
    } catch (error) {
        if (!error.isAuthExpired) {
            showStatusToast('退出失败：' + error.message, 'error');
        }
    }
}

async function changeAccessPassword() {
    if (!isAdminUnlocked) return;
    const oldPassword = (document.getElementById('oldPasswordInput')?.value || '').trim();
    const newPassword = (document.getElementById('newPasswordInput')?.value || '').trim();
    const confirmPassword = (document.getElementById('confirmPasswordInput')?.value || '').trim();
    const resultDiv = document.getElementById('passwordChangeResult');
    const messageP = document.getElementById('passwordChangeMessage');

    const showResult = (ok, text) => {
        if (!resultDiv || !messageP) return;
        messageP.textContent = text;
        messageP.style.color = ok ? '#059669' : '#dc2626';
        resultDiv.style.background = ok ? 'rgba(16, 185, 129, 0.12)' : 'rgba(239, 68, 68, 0.12)';
        resultDiv.style.border = ok ? '1px solid rgba(16, 185, 129, 0.35)' : '1px solid rgba(239, 68, 68, 0.35)';
        resultDiv.style.display = 'block';
    };

    if (!oldPassword) {
        showResult(false, '请输入当前管理密码');
        return;
    }
    if (!newPassword || newPassword.length < 6) {
        showResult(false, '新密码长度至少 6 位');
        return;
    }
    if (newPassword !== confirmPassword) {
        showResult(false, '两次输入的新密码不一致');
        return;
    }
    if (oldPassword === newPassword) {
        showResult(false, '新密码不能与当前密码相同');
        return;
    }
    if (!confirm('确定要修改管理密码吗？修改后需使用新密码重新解锁「登录管理」。')) {
        return;
    }

    try {
        showStatusToast('正在修改管理密码...');
        const response = await fetch('/auth/change-password', {
            method: 'POST',
            credentials: 'same-origin',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({
                old_password: oldPassword,
                current_password: oldPassword,
                new_password: newPassword
            })
        });
        const data = await response.json();

        if (response.ok && data.code === 200) {
            document.getElementById('oldPasswordInput').value = '';
            document.getElementById('newPasswordInput').value = '';
            document.getElementById('confirmPasswordInput').value = '';
            if (resultDiv) resultDiv.style.display = 'none';
            stopQRPolling();
            stopBiliQRPolling();
            isAdminUnlocked = false;
            renderAdminGate();
            showStatusToast('管理密码修改成功，请使用新密码重新解锁', 'success');
        } else {
            showResult(false, data.message || data.detail || '修改失败');
            showStatusToast(data.message || data.detail || '修改失败', 'error');
        }
    } catch (error) {
        showResult(false, '修改失败：' + error.message);
        showStatusToast('修改失败：' + error.message, 'error');
    }
}

// ============ VRChat Companion Room & Queue API ============
async function vrcApiRequest(path, options = {}) {
    const fetchOptions = {
        method: options.method || 'GET',
        credentials: 'same-origin',
        headers: { ...(options.headers || {}) }
    };
    if (options.body !== undefined) {
        fetchOptions.headers['Content-Type'] = 'application/json';
        fetchOptions.body = JSON.stringify(options.body);
    }

    const response = await fetch(path, fetchOptions);
    let data = null;
    try {
        data = await response.json();
    } catch (e) {
        data = null;
    }

    if (!response.ok || (data && data.ok === false)) {
        const message = (data && (data.detail || data.message)) || `请求失败 (${response.status})`;
        const err = new Error(message);
        err.status = response.status;
        throw err;
    }
    return data || { ok: true };
}

function vrcGetPreferredUsername() {
    const inputEl = document.getElementById('ncmUsername');
    if (inputEl && inputEl.value.trim()) {
        return inputEl.value.trim();
    }
    return (localStorage.getItem(VRC_STORAGE_USERNAME) || '').trim();
}

function vrcGetPreferredAudioLevel() {
    const vrcSelect = document.getElementById('vrcAudioLevel');
    if (vrcSelect && vrcSelect.value) return vrcSelect.value;
    return 'standard';
}

function vrcSyncUsernameInputs(username) {
    const clean = String(username || '').trim();
    if (clean) {
        localStorage.setItem(VRC_STORAGE_USERNAME, clean);
        const ncmUserInput = document.getElementById('ncmUsername');
        if (ncmUserInput) ncmUserInput.value = clean;
    }
}

async function vrcInitRoomState() {
    const savedUser = (localStorage.getItem(VRC_STORAGE_USERNAME) || '').trim();
    const ncmUserInput = document.getElementById('ncmUsername');
    if (ncmUserInput && savedUser) {
        ncmUserInput.value = savedUser;
    }

    document.addEventListener('visibilitychange', vrcHandleVisibilityChange);

    const savedRoomId = localStorage.getItem(VRC_STORAGE_ROOM_ID);
    if (savedRoomId) {
        await vrcReconnectSavedRoom(savedRoomId);
    } else {
        vrcRenderAll();
    }
    vrcFetchPoolStatus();
}

async function vrcReconnectSavedRoom(roomId) {
    const epoch = ++vrcSyncEpoch;
    try {
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(roomId)}`);
        if (epoch !== vrcSyncEpoch) return;
        if (data && data.room) {
            vrcSetActiveRoom(data.room);
            return;
        }
    } catch (err) {
        if (err && err.status === 404) {
            localStorage.removeItem(VRC_STORAGE_ROOM_ID);
        }
    }
    vrcSetActiveRoom(null);
}

function vrcSetActiveRoom(room) {
    activeVrcRoom = room || null;
    if (activeVrcRoom) {
        localStorage.setItem(VRC_STORAGE_ROOM_ID, String(activeVrcRoom.room_id));
        if (activeVrcRoom.username) {
            vrcSyncUsernameInputs(activeVrcRoom.username);
        }
        vrcStartPolling();
    } else {
        localStorage.removeItem(VRC_STORAGE_ROOM_ID);
        lastRenderedQueueKey = '';
        vrcStopPolling();
    }
    vrcRenderAll();
}

function vrcStartPolling() {
    if (vrcPollTimer) return;
    vrcPollTicks = 0;
    vrcPollTimer = setInterval(() => {
        if (document.hidden || !activeVrcRoom) return;
        vrcPollTicks++;
        vrcPollRoomOnce();
        if (currentMode === 'room' && vrcPollTicks % 4 === 0) {
            vrcFetchPoolStatus();
        }
    }, VRC_POLL_INTERVAL_MS);
}

function vrcStopPolling() {
    if (vrcPollTimer) {
        clearInterval(vrcPollTimer);
        vrcPollTimer = null;
    }
}

function vrcHandleVisibilityChange() {
    if (!document.hidden && activeVrcRoom) {
        vrcPollRoomOnce();
        if (currentMode === 'room') {
            vrcFetchPoolStatus();
        }
    }
}

async function vrcPollRoomOnce() {
    if (!activeVrcRoom || isPollingVrcRoom) return;
    isPollingVrcRoom = true;
    const roomId = activeVrcRoom.room_id;
    const epoch = vrcSyncEpoch;
    try {
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(roomId)}`);
        if (epoch !== vrcSyncEpoch) return;
        if (data && data.room) {
            activeVrcRoom = data.room;
            vrcRenderAll();
        }
    } catch (err) {
        if (epoch !== vrcSyncEpoch) return;
        if (err && err.status === 404) {
            vrcSetActiveRoom(null);
            showStatusToast('VR 房间已过期或已关闭', 'error');
        }
    } finally {
        isPollingVrcRoom = false;
    }
}

function vrcOnEnterRoomTab() {
    vrcFetchPoolStatus();
    if (activeVrcRoom) {
        vrcPollRoomOnce();
    }
    vrcRenderAll();
}

async function vrcFetchPoolStatus() {
    try {
        const data = await vrcApiRequest('/api/vrc/pool/status');
        vrcPoolStatusCache = data;
        vrcRenderPoolStatus();
    } catch (err) {
        // Non-blocking background readout
    }
}

function vrcRenderPoolStatus() {
    const setupEl = document.getElementById('vrcPoolStatusSetup');
    const activeEl = document.getElementById('vrcPoolStatus');
    if (!vrcPoolStatusCache) return;

    const p = vrcPoolStatusCache;
    const activeRooms = p.active_rooms ?? p.comm_slots_used ?? 0;
    const commTotal = p.comm_slots_total ?? 256;
    const audioPinned = p.audio_pool_pinned ?? 0;
    const audioTotal = p.audio_pool_total ?? 4096;
    const coverPinned = p.cover_pool_pinned ?? 0;
    const coverTotal = p.cover_pool_total ?? 4096;

    const leftText = `活跃房间 ${activeRooms} / ${commTotal} 槽 · 共享音频池 ${audioPinned} / ${audioTotal} · 封面池 ${coverPinned} / ${coverTotal}`;
    const cacheMB = p.cover_cache_bytes ? `${(p.cover_cache_bytes / (1024 * 1024)).toFixed(1)} MB` : '';
    const rightText = p.cover_cache_entries != null
        ? `封面缓存 ${p.cover_cache_entries} 张${cacheMB ? ` (${cacheMB})` : ''}`
        : '';

    const html = `<span>${escapeHtml(leftText)}</span>${rightText ? `<span>${escapeHtml(rightText)}</span>` : ''}`;
    if (setupEl) setupEl.innerHTML = html;
    if (activeEl) activeEl.innerHTML = html;
}

async function vrcCreateRoom(forceNew = false) {
    const username = forceNew
        ? (activeVrcRoom?.username || vrcGetPreferredUsername())
        : vrcGetPreferredUsername();
    const audioLevel = forceNew
        ? (activeVrcRoom?.audio_level || vrcGetPreferredAudioLevel())
        : vrcGetPreferredAudioLevel();

    if (forceNew && activeVrcRoom) {
        if (!confirm(`确定要更换新的 4 位房间号吗？\n当前房间 ${activeVrcRoom.room_code} 将切换为新房间号。`)) {
            return;
        }
    }

    const createBtn = document.getElementById('vrcCreateBtn');
    if (createBtn) createBtn.disabled = true;

    const epoch = ++vrcSyncEpoch;
    try {
        showStatusToast(forceNew ? '正在申请新房间号...' : '正在创建 VR 房间...');
        const data = await vrcApiRequest('/api/vrc/rooms', {
            method: 'POST',
            body: {
                username: username || '',
                force_new: !!forceNew,
                audio_level: audioLevel
            }
        });
        if (epoch !== vrcSyncEpoch) return;
        if (username) {
            vrcSyncUsernameInputs(username);
        }
        vrcSetActiveRoom(data.room);
        vrcFetchPoolStatus();
        showStatusToast(`房间 ${data.room.room_code} 已就绪！`, 'success');
    } catch (err) {
        showStatusToast(`创建房间失败: ${err.message}`, 'error');
    } finally {
        if (createBtn) createBtn.disabled = false;
    }
}

async function vrcConnectExistingRoom() {
    const inputEl = document.getElementById('vrcJoinRoomInput');
    const raw = (inputEl ? inputEl.value : '').replace(/\s+/g, '');
    if (!raw || !/^\d+$/.test(raw)) {
        showStatusToast('请输入有效的数字房间号', 'error');
        return;
    }

    const epoch = ++vrcSyncEpoch;
    try {
        showStatusToast(`正在加入房间 ${raw}...`);
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(raw)}`);
        if (epoch !== vrcSyncEpoch) return;
        if (inputEl) inputEl.value = '';
        vrcSetActiveRoom(data.room);
        vrcFetchPoolStatus();
        showStatusToast(`已加入房间 ${data.room.room_code}`, 'success');
    } catch (err) {
        showStatusToast(`加入房间失败: ${err.message}`, 'error');
    }
}

async function vrcEnsureRoom() {
    if (activeVrcRoom) {
        return { room: activeVrcRoom, autoCreated: false };
    }
    const username = vrcGetPreferredUsername();
    const audioLevel = vrcGetPreferredAudioLevel();
    const epoch = ++vrcSyncEpoch;
    const data = await vrcApiRequest('/api/vrc/rooms', {
        method: 'POST',
        body: {
            username: username || '',
            force_new: false,
            audio_level: audioLevel
        }
    });
    if (epoch === vrcSyncEpoch && data && data.room) {
        if (username) vrcSyncUsernameInputs(username);
        vrcSetActiveRoom(data.room);
    }
    return { room: data.room, autoCreated: true };
}

async function vrcReopenRoom() {
    if (!activeVrcRoom) return;
    const epoch = ++vrcSyncEpoch;
    try {
        showStatusToast('正在重新开放 VRChat 连接...');
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(activeVrcRoom.room_id)}/reopen`, {
            method: 'POST'
        });
        if (epoch !== vrcSyncEpoch) return;
        vrcSetActiveRoom(data.room);
        showStatusToast(`房间 ${data.room.room_code} 已重新开放连接`, 'success');
    } catch (err) {
        showStatusToast(`重新开放失败: ${err.message}`, 'error');
    }
}

function vrcToggleBindUserDrawer(forceOpen) {
    const drawer = document.getElementById('vrcBindUserDrawer');
    const input = document.getElementById('vrcBindUserInput');
    if (!drawer) return;
    const shouldOpen = typeof forceOpen === 'boolean'
        ? forceOpen
        : (drawer.style.display === 'none' || !drawer.style.display);
    drawer.style.display = shouldOpen ? 'block' : 'none';
    if (shouldOpen && input) {
        input.value = (activeVrcRoom && activeVrcRoom.username) || vrcGetPreferredUsername() || '';
        input.focus();
    }
}

async function vrcSubmitBindUser() {
    if (!activeVrcRoom) return;
    const input = document.getElementById('vrcBindUserInput');
    const username = (input ? input.value : '').trim();
    if (!username) {
        showStatusToast('请输入要绑定的用户名', 'error');
        return;
    }

    const epoch = ++vrcSyncEpoch;
    try {
        showStatusToast(`正在绑定用户 ${username}...`);
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(activeVrcRoom.room_id)}/bind_user`, {
            method: 'POST',
            body: { username }
        });
        if (epoch !== vrcSyncEpoch) return;
        vrcSyncUsernameInputs(username);
        vrcToggleBindUserDrawer(false);
        vrcSetActiveRoom(data.room);
        showStatusToast(`已绑定用户名：${username}`, 'success');
    } catch (err) {
        showStatusToast(`绑定用户名失败: ${err.message}`, 'error');
    }
}

async function vrcCloseRoom() {
    if (!activeVrcRoom) return;
    const roomId = activeVrcRoom.room_id;
    const roomCode = activeVrcRoom.room_code;
    if (!confirm(`确定要关闭 VR 房间 ${roomCode} 吗？`)) {
        return;
    }

    const epoch = ++vrcSyncEpoch;
    try {
        showStatusToast(`正在关闭房间 ${roomCode}...`);
        await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(roomId)}`, {
            method: 'DELETE'
        });
        if (epoch !== vrcSyncEpoch) return;
        vrcToggleBindUserDrawer(false);
        vrcSetActiveRoom(null);
        vrcFetchPoolStatus();
        showStatusToast(`房间 ${roomCode} 已关闭`, 'success');
    } catch (err) {
        if (err && err.status === 404) {
            vrcSetActiveRoom(null);
            showStatusToast(`房间 ${roomCode} 已关闭`, 'success');
            return;
        }
        showStatusToast(`关闭房间失败: ${err.message}`, 'error');
    }
}

async function vrcCopyRoomCode(ev) {
    if (!activeVrcRoom) return;
    const code = String(activeVrcRoom.room_code || activeVrcRoom.room_id);
    try {
        await copyTextToClipboard(code);
        showStatusToast(`已复制 4 位房间号：${code}`, 'success');
        const btn = ev && (ev.currentTarget || ev.target);
        if (btn && btn.tagName === 'BUTTON') {
            const orig = btn.textContent;
            btn.textContent = '已复制 ✓';
            setTimeout(() => { btn.textContent = orig; }, 1600);
        }
    } catch (err) {
        showStatusToast(`复制失败，请手动输入：${code}`, 'error');
    }
}

async function vrcAddItemsToQueue(items, mode = 'append', displayTitle = '') {
    if (!items || !items.length) return;
    const modeLabels = {
        append: '加入队列',
        play_next: '插播到下一首',
        play_now: '立即播放'
    };

    try {
        showStatusToast(`正在${modeLabels[mode] || '添加'}...`);
        const { room, autoCreated } = await vrcEnsureRoom();
        const epoch = ++vrcSyncEpoch;
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(room.room_id)}/queue/add`, {
            method: 'POST',
            body: { mode, items }
        });
        if (epoch !== vrcSyncEpoch) return;
        vrcSetActiveRoom(data.room);

        const songLabel = displayTitle ? `「${displayTitle}」` : '';
        const prefix = autoCreated ? `已自动创建房间 ${data.room.room_code}，` : `房间 ${data.room.room_code}：`;
        showStatusToast(`${prefix}${songLabel}${modeLabels[mode] || '已加入队列'}`, 'success');
    } catch (err) {
        showStatusToast(`操作失败: ${err.message}`, 'error');
    }
}

async function vrcAddSearchSong(index, mode, ev) {
    if (ev) ev.stopPropagation();
    const song = currentResults[index];
    if (!song) return;
    const item = {
        source: 'ncm',
        song_id: Number(song.id),
        title: song.name || '',
        artist: song.artist || '',
        album: song.album || '',
        duration_ms: Number(song.duration || song.dt || 0),
        pic_url: safeImageUrl(song.picUrl || '')
    };
    await vrcAddItemsToQueue([item], mode, song.name || `Song ${song.id}`);
}

async function vrcAddSearchSongMv(index, mode, ev) {
    if (ev) ev.stopPropagation();
    const song = currentResults[index];
    if (!song) return;
    const mvId = Number(song.mvId || song.mv || 0);
    if (mvId <= 0) {
        showStatusToast('该歌曲暂无可用 MV', 'error');
        return;
    }
    const item = {
        source: 'ncm_mv',
        song_id: Number(song.id || 0),
        mv_id: mvId,
        title: song.name || '',
        artist: song.artist || '',
        album: song.album || '',
        duration_ms: Number(song.duration || song.dt || 0),
        pic_url: safeImageUrl(song.picUrl || '')
    };
    await vrcAddItemsToQueue([item], mode, `${song.name || `Song ${song.id}`} (MV)`);
}

async function vrcAddBiliSearchVideo(index, mode, ev) {
    if (ev) ev.stopPropagation();
    const video = currentBiliResults[index];
    if (!video || !video.bvid) return;
    const cleanTitle = stripBiliHighlightTags(video.title || video.bvid);
    const item = {
        source: 'bili',
        song_id: 0,
        bvid: video.bvid,
        bili_cid: Number(video.cid || 0),
        bili_page: 1,
        title: cleanTitle,
        artist: video.artist || '',
        album: '',
        duration_ms: Number(video.duration_ms || 0),
        pic_url: safeImageUrl(video.pic_url || '')
    };
    await vrcAddItemsToQueue([item], mode, cleanTitle);
}

function buildBiliPageQueueItem(video, pageObj, idx) {
    const pages = Array.isArray(video.pages) ? video.pages : [];
    const pNum = Number((pageObj && pageObj.page) || (idx + 1));
    const baseTitle = stripBiliHighlightTags(video.title || video.bvid || 'B站视频');
    const partName = pageObj && pageObj.part ? String(pageObj.part).trim() : '';
    const isMulti = pages.length > 1;
    const displayTitle = isMulti
        ? (partName && partName !== baseTitle ? `${baseTitle} - P${pNum} ${partName}` : `${baseTitle} (P${pNum})`)
        : baseTitle;

    return {
        source: 'bili',
        song_id: 0,
        bvid: video.bvid || '',
        bili_cid: Number((pageObj && pageObj.cid) || video.cid || 0),
        bili_page: pNum,
        title: displayTitle,
        artist: video.artist || '',
        album: isMulti ? baseTitle : '',
        duration_ms: Number((pageObj && pageObj.duration_ms) || video.duration_ms || 0),
        pic_url: safeImageUrl(video.pic_url || '')
    };
}

async function vrcAddBiliVideoPage(pageIdx, mode, ev) {
    if (ev) ev.stopPropagation();
    const video = currentBiliVideoInfo;
    if (!video || !video.bvid) return;
    const pages = Array.isArray(video.pages) && video.pages.length > 0
        ? video.pages
        : [{ page: Number(video.default_page || 1), cid: video.cid || 0, part: '', duration_ms: video.duration_ms || 0 }];
    const pageObj = pages[pageIdx] || pages[0];
    const item = buildBiliPageQueueItem(video, pageObj, pageIdx);
    await vrcAddItemsToQueue([item], mode, item.title);
}

async function vrcAddAllBiliPages(ev) {
    if (ev) ev.stopPropagation();
    const video = currentBiliVideoInfo;
    if (!video || !video.bvid) return;
    const pages = Array.isArray(video.pages) && video.pages.length > 0
        ? video.pages
        : [{ page: 1, cid: video.cid || 0, part: '', duration_ms: video.duration_ms || 0 }];
    const items = pages.map((p, idx) => buildBiliPageQueueItem(video, p, idx));
    const baseTitle = stripBiliHighlightTags(video.title || video.bvid);
    await vrcAddItemsToQueue(items, 'append', `${baseTitle} (全部 ${items.length}P)`);
}

async function vrcAddPlaylistSong(index, mode, ev) {
    if (ev) ev.stopPropagation();
    const song = currentPlaylistSongs[index];
    if (!song) return;
    const artists = (song.ar || []).map((ar) => ar.name).filter(Boolean).join(', ');
    const item = {
        source: 'ncm',
        song_id: Number(song.id),
        title: song.name || '',
        artist: artists,
        album: (song.al && song.al.name) || '',
        duration_ms: Number(song.dt || 0),
        pic_url: safeImageUrl((song.al && song.al.picUrl) || '')
    };
    await vrcAddItemsToQueue([item], mode, song.name || `Song ${song.id}`);
}

async function vrcAddPlaylistSongMv(index, mode, ev) {
    if (ev) ev.stopPropagation();
    const song = currentPlaylistSongs[index];
    if (!song) return;
    const mvId = Number(song.mv || song.mvId || 0);
    if (mvId <= 0) {
        showStatusToast('该歌曲暂无可用 MV', 'error');
        return;
    }
    const artists = (song.ar || []).map((ar) => ar.name).filter(Boolean).join(', ');
    const item = {
        source: 'ncm_mv',
        song_id: Number(song.id || 0),
        mv_id: mvId,
        title: song.name || '',
        artist: artists,
        album: (song.al && song.al.name) || '',
        duration_ms: Number(song.dt || 0),
        pic_url: safeImageUrl((song.al && song.al.picUrl) || '')
    };
    await vrcAddItemsToQueue([item], mode, `${song.name || `Song ${song.id}`} (MV)`);
}

async function vrcImportCurrentPlaylist(replace = false, playNow = false) {
    const inputEl = document.getElementById('searchInput');
    const playlistId = currentPlaylistId || vrcExtractPlaylistId(inputEl ? inputEl.value : '', null);
    if (!playlistId) {
        showStatusToast('请先解析一个歌单', 'error');
        return;
    }

    try {
        showStatusToast(replace ? '正在替换队列并导入歌单...' : '正在整单加入 VR 房间队列...');
        const { room, autoCreated } = await vrcEnsureRoom();
        const epoch = ++vrcSyncEpoch;
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(room.room_id)}/queue/import_playlist`, {
            method: 'POST',
            body: {
                playlist_id: playlistId,
                replace: !!replace,
                play_now: !!playNow
            }
        });
        if (epoch !== vrcSyncEpoch) return;
        vrcSetActiveRoom(data.room);
        const imported = data.imported ?? (data.room?.queue?.length || 0);
        const prefix = autoCreated ? `已自动创建房间 ${data.room.room_code}，` : `房间 ${data.room.room_code}：`;
        const suffix = playNow ? '并开始播放' : '已加入队列';
        showStatusToast(`${prefix}已导入 ${imported} 首歌曲${suffix}`, 'success');
    } catch (err) {
        showStatusToast(`导入歌单失败: ${err.message}`, 'error');
    }
}

async function vrcQueueJump(index) {
    if (!activeVrcRoom) return;
    const epoch = ++vrcSyncEpoch;
    try {
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(activeVrcRoom.room_id)}/queue/jump`, {
            method: 'POST',
            body: { index }
        });
        if (epoch !== vrcSyncEpoch) return;
        vrcSetActiveRoom(data.room);
        const cur = data.room.queue && data.room.queue[data.room.current_index];
        showStatusToast(cur ? `已切换播放：${getTrackDisplayTitle(cur)}` : '已切换曲目', 'success');
    } catch (err) {
        showStatusToast(`跳播失败: ${err.message}`, 'error');
    }
}

async function vrcQueueMove(fromIndex, toIndex, ev) {
    if (ev) ev.stopPropagation();
    if (!activeVrcRoom) return;
    const queue = activeVrcRoom.queue || [];
    if (toIndex < 0 || toIndex >= queue.length || fromIndex === toIndex) return;

    const epoch = ++vrcSyncEpoch;
    try {
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(activeVrcRoom.room_id)}/queue/move`, {
            method: 'POST',
            body: { from: fromIndex, to: toIndex }
        });
        if (epoch !== vrcSyncEpoch) return;
        vrcSetActiveRoom(data.room);
    } catch (err) {
        showStatusToast(`调整顺序失败: ${err.message}`, 'error');
    }
}

async function vrcQueueRemove(index, ev) {
    if (ev) ev.stopPropagation();
    if (!activeVrcRoom) return;
    const epoch = ++vrcSyncEpoch;
    try {
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(activeVrcRoom.room_id)}/queue/remove`, {
            method: 'POST',
            body: { index }
        });
        if (epoch !== vrcSyncEpoch) return;
        vrcSetActiveRoom(data.room);
        showStatusToast('已从队列移除', 'success');
    } catch (err) {
        showStatusToast(`移除失败: ${err.message}`, 'error');
    }
}

async function vrcQueueControl(action, extra = {}) {
    if (!activeVrcRoom) return;
    const epoch = ++vrcSyncEpoch;
    try {
        const data = await vrcApiRequest(`/api/vrc/rooms/${encodeURIComponent(activeVrcRoom.room_id)}/queue/control`, {
            method: 'POST',
            body: { action, ...extra }
        });
        if (epoch !== vrcSyncEpoch) return;
        vrcSetActiveRoom(data.room);

        if (action === 'shuffle') {
            showStatusToast('队列已随机洗牌', 'success');
        } else if (action === 'clear') {
            showStatusToast('队列已清空', 'success');
        } else if (action === 'set_mode') {
            const info = VRC_PLAY_MODES[data.room.play_mode] || VRC_PLAY_MODES[0];
            showStatusToast(`播放模式：${info.label}`, 'success');
        }
    } catch (err) {
        showStatusToast(`控制操作失败: ${err.message}`, 'error');
    }
}

async function vrcCyclePlayMode() {
    if (!activeVrcRoom) return;
    const current = Number(activeVrcRoom.play_mode ?? 0);
    const nextMode = (current + 1) % 4;
    await vrcQueueControl('set_mode', { play_mode: nextMode });
}

async function vrcClearQueue() {
    if (!activeVrcRoom) return;
    const queue = activeVrcRoom.queue || [];
    if (queue.length === 0) return;
    if (!confirm(`确定要清空当前队列中的 ${queue.length} 首歌曲吗？`)) {
        return;
    }
    await vrcQueueControl('clear');
}

// ============ VR Room UI Rendering ============
function vrcRenderAll() {
    vrcRenderMiniBar();
    vrcRenderTabDot();
    vrcRenderRoomPanel();
    vrcRenderPoolStatus();
}

function vrcRenderTabDot() {
    const dot = document.getElementById('tabRoomDot');
    if (!dot) return;
    if (!activeVrcRoom) {
        dot.style.display = 'none';
        return;
    }
    dot.style.display = 'inline-block';
    dot.className = activeVrcRoom.vrc_connected ? 'tab-room-dot connected' : 'tab-room-dot';
}

function vrcUpdateMiniBarJumpBtn() {
    const jumpBtn = document.getElementById('vrcMiniJumpBtn');
    if (!jumpBtn) return;
    jumpBtn.style.display = currentMode === 'room' ? 'none' : '';
}

function vrcRenderMiniBar() {
    const bar = document.getElementById('vrcMiniBar');
    if (!bar) return;

    if (!activeVrcRoom) {
        bar.style.display = 'none';
        return;
    }

    bar.style.display = 'flex';
    const room = activeVrcRoom;
    const queue = room.queue || [];
    const curIndex = typeof room.current_index === 'number' ? room.current_index : -1;
    const currentSong = curIndex >= 0 && curIndex < queue.length ? queue[curIndex] : null;

    const dotEl = document.getElementById('vrcMiniDot');
    const codeEl = document.getElementById('vrcMiniCode');
    const statusEl = document.getElementById('vrcMiniStatus');
    const userEl = document.getElementById('vrcMiniUser');
    const sourceBadgeEl = document.getElementById('vrcMiniSourceBadge');
    const trackEl = document.getElementById('vrcMiniTrack');
    const countEl = document.getElementById('vrcMiniCount');

    if (dotEl) {
        dotEl.className = `vrc-status-dot ${room.vrc_connected ? 'connected' : 'waiting'}`;
    }
    if (codeEl) {
        codeEl.textContent = room.room_code || String(room.room_id);
    }
    if (statusEl) {
        if (room.vrc_connected) {
            statusEl.textContent = 'VRChat 已连接';
        } else if (!room.claimed && room.claim_open_seconds > 0) {
            statusEl.textContent = `等待连接 (${room.claim_open_seconds}s)`;
        } else {
            statusEl.textContent = '等待 VRChat 连接';
        }
    }
    if (userEl) {
        if (room.username) {
            userEl.textContent = `@${room.username}`;
            userEl.style.display = '';
        } else {
            userEl.style.display = 'none';
        }
    }
    if (sourceBadgeEl) {
        sourceBadgeEl.innerHTML = currentSong ? renderSourceBadgeHtml(currentSong) : '';
    }
    if (trackEl) {
        if (currentSong) {
            const artistPart = currentSong.artist ? ` - ${currentSong.artist}` : '';
            const prefixIcon = room.current_media_type === 'video' ? '▶ ' : '♪ ';
            trackEl.textContent = `${prefixIcon}${getTrackDisplayTitle(currentSong)}${artistPart}`;
        } else {
            trackEl.textContent = '队列为空 · 搜歌或粘贴 B站链接点歌';
        }
    }
    if (countEl) {
        countEl.textContent = queue.length > 0 && currentSong
            ? `${curIndex + 1} / ${queue.length}`
            : `${queue.length} 首`;
    }

    vrcUpdateMiniBarJumpBtn();
}

function vrcRenderRoomPanel() {
    const setupView = document.getElementById('vrcSetupView');
    const activeCard = document.getElementById('vrcActiveRoomCard');
    const queueCard = document.getElementById('vrcQueueCard');
    if (!setupView || !activeCard || !queueCard) return;

    if (!activeVrcRoom) {
        setupView.style.display = 'block';
        activeCard.style.display = 'none';
        queueCard.style.display = 'none';
        return;
    }

    setupView.style.display = 'none';
    activeCard.style.display = 'block';
    queueCard.style.display = 'block';

    const room = activeVrcRoom;
    const queue = room.queue || [];
    const curIndex = typeof room.current_index === 'number' ? room.current_index : -1;
    const currentSong = curIndex >= 0 && curIndex < queue.length ? queue[curIndex] : null;

    // Hero code & status
    const heroCode = document.getElementById('vrcHeroCode');
    const heroDot = document.getElementById('vrcHeroDot');
    const heroStatus = document.getElementById('vrcHeroStatus');
    const heroSub = document.getElementById('vrcHeroSubStatus');

    if (heroCode) heroCode.textContent = vrcFormatSpacedCode(room.room_code || room.room_id);
    if (heroDot) heroDot.className = `vrc-status-dot ${room.vrc_connected ? 'connected' : 'waiting'}`;
    if (heroStatus) heroStatus.textContent = room.vrc_connected ? 'VRChat 已连接' : '等待 VRChat 连接';
    if (heroSub) {
        if (room.vrc_connected && room.last_heartbeat_ago_sec != null) {
            heroSub.textContent = `· ${room.last_heartbeat_ago_sec}s 前心跳`;
        } else if (!room.claimed && room.claim_open_seconds > 0) {
            heroSub.textContent = `· 认领窗口剩余 ${room.claim_open_seconds}s`;
        } else if (room.claimed) {
            heroSub.textContent = '· 已被客户端认领，如断开可点击「重新开放连接」';
        } else {
            heroSub.textContent = '';
        }
    }

    // Meta chips
    const chipUser = document.getElementById('vrcChipUser');
    const chipQuality = document.getElementById('vrcChipQuality');
    const chipSlots = document.getElementById('vrcChipSlots');
    if (chipUser) {
        if (room.username) {
            chipUser.textContent = `用户：${room.username}`;
            chipUser.className = 'vrc-chip is-bound';
        } else {
            chipUser.textContent = '匿名临时房间';
            chipUser.className = 'vrc-chip';
        }
    }
    if (chipQuality) {
        chipQuality.textContent = VRC_QUALITY_LABELS[room.audio_level] || room.audio_level || '标准音质';
    }
    if (chipSlots) {
        const parts = [];
        if (room.comm_slot != null) parts.push(`通信 #${room.comm_slot}`);
        if (room.audio_slot != null) parts.push(`音频 #${room.audio_slot}`);
        if (room.cover_slot != null) parts.push(`封面 #${room.cover_slot}`);
        chipSlots.textContent = parts.length ? parts.join(' · ') : '槽位已分配';
    }

    // Now Playing Card
    const npCover = document.getElementById('vrcNpCover');
    const npPlaceholder = document.getElementById('vrcNpPlaceholder');
    const npSourceBadges = document.getElementById('vrcNpSourceBadges');
    const npVideoHint = document.getElementById('vrcNpVideoHint');
    const npPos = document.getElementById('vrcNpPosition');
    const npDur = document.getElementById('vrcNpDuration');
    const npTitle = document.getElementById('vrcNpTitle');
    const npArtist = document.getElementById('vrcNpArtist');

    if (currentSong) {
        const isBili = isBiliTrack(currentSong);
        const isMv = isMvTrack(currentSong);
        const formattedCover = formatCoverUrl(currentSong.pic_url || '', '160y160');
        const resolvedCover = formattedCover || (!isBili && currentSong.song_id ? `/play/vrc/cover?id=${encodeURIComponent(currentSong.song_id)}` : '');
        const trackKey = `${currentSong.source || 'ncm'}:${currentSong.bvid || currentSong.song_id || ''}:${currentSong.mv_id || ''}:${currentSong.bili_page || 1}`;

        if (npCover && npPlaceholder) {
            if (!resolvedCover) {
                npCover.style.display = 'none';
                npCover.dataset.trackKey = '';
                npCover.dataset.coverSrc = '';
                npPlaceholder.style.display = 'flex';
            } else if (npCover.dataset.trackKey !== trackKey || npCover.dataset.coverSrc !== resolvedCover) {
                npCover.dataset.trackKey = trackKey;
                npCover.dataset.coverSrc = resolvedCover;
                npCover.src = resolvedCover;
                npCover.style.display = 'block';
                npPlaceholder.style.display = 'none';
                npCover.onerror = () => {
                    npCover.style.display = 'none';
                    npPlaceholder.style.display = 'flex';
                };
            }
        }
        if (npSourceBadges) npSourceBadges.innerHTML = renderSourceBadgeHtml(currentSong);
        if (npVideoHint) {
            const isVideo = room.current_media_type === 'video';
            npVideoHint.textContent = isMv ? '网易云 MV · 全屏播放' : 'B站视频 · 全屏播放';
            npVideoHint.classList.toggle('is-mv', isVideo && isMv);
            npVideoHint.style.display = isVideo ? 'inline-flex' : 'none';
        }
        if (npPos) npPos.textContent = `${curIndex + 1} / ${queue.length}`;
        if (npDur) npDur.textContent = vrcFormatDuration(currentSong.duration_ms);
        if (npTitle) npTitle.textContent = getTrackDisplayTitle(currentSong);
        if (npArtist) {
            if (isBili) {
                const biliMeta = [
                    currentSong.artist ? `UP: ${currentSong.artist}` : '',
                    currentSong.bvid || '',
                    Number(currentSong.bili_page || 1) > 1 ? `P${currentSong.bili_page}` : ''
                ].filter(Boolean).join(' · ');
                npArtist.textContent = biliMeta || 'B站视频';
            } else {
                const meta = [currentSong.artist, currentSong.album].filter(Boolean).join(' · ');
                npArtist.textContent = meta || `ID: ${currentSong.song_id}`;
            }
        }
    } else {
        if (npCover && npPlaceholder) {
            npCover.style.display = 'none';
            npCover.dataset.trackKey = '';
            npCover.dataset.coverSrc = '';
            npPlaceholder.style.display = 'flex';
        }
        if (npSourceBadges) npSourceBadges.innerHTML = '';
        if (npVideoHint) {
            npVideoHint.classList.remove('is-mv');
            npVideoHint.style.display = 'none';
        }
        if (npPos) npPos.textContent = `0 / ${queue.length}`;
        if (npDur) npDur.textContent = '';
        if (npTitle) npTitle.textContent = '队列暂无歌曲';
        if (npArtist) npArtist.textContent = '可在上方搜歌 / 粘贴 B站 BV 链接点歌，或前往「歌单导入」批量添加';
    }

    // Play Mode Button
    const modeInfo = VRC_PLAY_MODES[room.play_mode] || VRC_PLAY_MODES[0];
    const modeIcon = document.getElementById('vrcPlayModeIcon');
    const modeLabel = document.getElementById('vrcPlayModeLabel');
    if (modeIcon) modeIcon.textContent = modeInfo.icon;
    if (modeLabel) modeLabel.textContent = modeInfo.label;

    // Queue Header badges
    const countBadge = document.getElementById('vrcQueueCountBadge');
    const revBadge = document.getElementById('vrcQueueSyncRev');
    if (countBadge) countBadge.textContent = `${queue.length} 首`;
    if (revBadge) revBadge.textContent = `rev ${room.rev ?? 0}`;

    vrcRenderQueueList(room);
}

function vrcRenderQueueList(room) {
    const listEl = document.getElementById('vrcQueueList');
    if (!listEl) return;

    const queue = room.queue || [];
    const curIndex = typeof room.current_index === 'number' ? room.current_index : -1;
    const prefetchIndex = typeof room.prefetch_index === 'number' ? room.prefetch_index : -1;

    const queueSig = queue
        .map((q) => `${q.source || 'ncm'}:${q.bvid || q.song_id || ''}:${q.mv_id || ''}:${q.bili_page || 1}:${q.title || ''}`)
        .join(',');
    const renderKey = `${room.room_id}|${room.rev}|${curIndex}|${prefetchIndex}|${room.current_media_type || ''}|${queue.length}|${queueSig}`;
    if (renderKey === lastRenderedQueueKey) {
        return;
    }
    lastRenderedQueueKey = renderKey;

    const prevScrollTop = listEl.scrollTop;

    if (queue.length === 0) {
        listEl.innerHTML = `
            <div class="vrc-queue-empty">
                <p>队列还是空的</p>
                <p class="vrc-queue-empty-sub">在上方搜歌、粘贴 B站 BV / b23.tv 链接，或前往「歌单导入」点击「整单加入 VR 房间」</p>
            </div>
        `;
        return;
    }

    const html = queue.map((item, idx) => {
        const qIndex = typeof item.index === 'number' ? item.index : idx;
        const isPlaying = qIndex === curIndex;
        const isPrefetch = !isPlaying && qIndex === prefetchIndex;
        const isBili = isBiliTrack(item);
        const cover = formatCoverUrl(item.pic_url || '', '60y60');
        const title = escapeHtml(getTrackDisplayTitle(item));
        const subParts = isBili
            ? [item.artist ? `UP: ${item.artist}` : '', item.bvid || ''].filter(Boolean)
            : [item.artist, item.album].filter(Boolean);
        const sub = escapeHtml(subParts.length ? subParts.join(' · ') : (isBili ? 'B站视频' : `ID: ${item.song_id}`));
        const dur = vrcFormatDuration(item.duration_ms);
        const sourceBadges = renderSourceBadgeHtml(item);

        return `
            <div class="vrc-queue-item${isPlaying ? ' is-playing' : ''}" onclick="vrcQueueJump(${qIndex})" title="点击跳播到此曲目">
                <div class="vrc-q-index">
                    ${isPlaying
                        ? '<span class="vrc-eq-bars" aria-label="播放中"><span></span><span></span><span></span></span>'
                        : `${idx + 1}`}
                </div>
                ${cover ? `<img src="${escapeHtml(cover)}" class="vrc-q-cover${isBili ? ' is-bili-cover' : ''}" alt="cover" loading="lazy" referrerpolicy="no-referrer" onerror="this.style.display='none'">` : ''}
                <div class="vrc-q-info">
                    <div class="vrc-q-title">
                        ${sourceBadges}
                        <span class="vrc-q-title-text">${title}</span>
                        ${isPlaying ? '<span class="vrc-q-badge vrc-q-badge-now">播放中</span>' : ''}
                        ${isPrefetch ? '<span class="vrc-q-badge vrc-q-badge-prefetch">预加载</span>' : ''}
                    </div>
                    <div class="vrc-q-sub">${sub}</div>
                </div>
                ${dur ? `<span class="vrc-q-dur">${escapeHtml(dur)}</span>` : ''}
                <div class="vrc-q-actions">
                    <button type="button" class="vrc-q-btn" onclick="vrcQueueMove(${qIndex}, ${qIndex - 1}, event)" ${idx === 0 ? 'disabled' : ''} title="上移">↑</button>
                    <button type="button" class="vrc-q-btn" onclick="vrcQueueMove(${qIndex}, ${qIndex + 1}, event)" ${idx === queue.length - 1 ? 'disabled' : ''} title="下移">↓</button>
                    <button type="button" class="vrc-q-btn vrc-q-btn-del" onclick="vrcQueueRemove(${qIndex}, event)" title="从队列移除">×</button>
                </div>
            </div>
        `;
    }).join('');

    listEl.innerHTML = html;
    listEl.scrollTop = prevScrollTop;
}

// ============ Status Toast ============
let statusToastTimeout = null;
let progressInterval = null;
let currentProgress = 0;
let isStatusDragging = false;
let statusDragOffsetX = 0;
let statusDragOffsetY = 0;

function showStatusToast(message, type = 'loading') {
    const toast = document.getElementById('statusToast');
    const text = document.getElementById('statusText');
    const spinner = document.getElementById('statusIcon');
    const bar = document.getElementById('statusProgressBar');

    if (!toast || !text) return;

    clearTimeout(statusToastTimeout);
    text.textContent = message;
    text.title = message;
    toast.classList.add('show');

    if (spinner) {
        spinner.className = 'status-spinner';
        if (type === 'success') spinner.classList.add('success');
        else if (type === 'error') spinner.classList.add('error');
    }

    if (type === 'loading') {
        startProgressSimulation();
    } else if (type === 'success') {
        finishProgress(message);
    } else if (type === 'error') {
        clearInterval(progressInterval);
        if (bar) {
            bar.style.width = '100%';
            bar.style.background = '#ef4444';
        }
        statusToastTimeout = setTimeout(() => {
            closeStatusToast();
        }, 4500);
    }
}

function closeStatusToast() {
    const toast = document.getElementById('statusToast');
    if (toast) toast.classList.remove('show');
    clearTimeout(statusToastTimeout);
    clearInterval(progressInterval);
}

function toggleStatusToast() {
    const toast = document.getElementById('statusToast');
    if (toast) toast.classList.toggle('minimized');
}

function startProgressSimulation() {
    clearInterval(progressInterval);
    currentProgress = 12;
    const bar = document.getElementById('statusProgressBar');
    if (bar) {
        bar.style.width = '12%';
        bar.style.background = 'var(--blue)';
    }
    progressInterval = setInterval(() => {
        if (currentProgress < 92) {
            currentProgress += (92 - currentProgress) * 0.12;
            if (bar) bar.style.width = `${Math.min(currentProgress, 92)}%`;
        }
    }, 180);
}

function finishProgress(message) {
    clearInterval(progressInterval);
    const bar = document.getElementById('statusProgressBar');
    if (bar) {
        bar.style.width = '100%';
        bar.style.background = '#10b981';
    }
    const text = document.getElementById('statusText');
    if (text && message) text.textContent = message;

    statusToastTimeout = setTimeout(() => {
        closeStatusToast();
    }, 2800);
}

function initStatusToastDrag() {
    const statusToast = document.getElementById('statusToast');
    if (!statusToast) return;
    const statusHeader = statusToast.querySelector('.status-toast-header');
    if (!statusHeader) return;

    statusHeader.addEventListener('mousedown', (e) => {
        if (e.target.classList.contains('status-control-btn')) return;
        isStatusDragging = true;
        const rect = statusToast.getBoundingClientRect();
        statusDragOffsetX = e.clientX - rect.left;
        statusDragOffsetY = e.clientY - rect.top;
        document.body.style.userSelect = 'none';
        e.preventDefault();
    });

    document.addEventListener('mousemove', (e) => {
        if (!isStatusDragging) return;
        const newX = e.clientX - statusDragOffsetX;
        const newY = e.clientY - statusDragOffsetY;
        const maxX = window.innerWidth - statusToast.offsetWidth;
        const maxY = window.innerHeight - statusToast.offsetHeight;
        statusToast.style.left = Math.max(0, Math.min(newX, maxX)) + 'px';
        statusToast.style.bottom = 'auto';
        statusToast.style.top = Math.max(0, Math.min(newY, maxY)) + 'px';
    });

    document.addEventListener('mouseup', () => {
        if (isStatusDragging) {
            isStatusDragging = false;
            document.body.style.userSelect = '';
        }
    });
}

// ============ Initialization ============
window.addEventListener('DOMContentLoaded', () => {
    initTheme();
    initStatusToastDrag();
    switchMode('room');
    checkAdminAuthStatus(true); // Silent check; NEVER redirects on 401
    vrcInitRoomState();
});
