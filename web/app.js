// 极忆 Chat —— 四栏前端：会话 / 聊天 / 思考 / 人格与状态

const invoke = window.__TAURI__?.core?.invoke;
const listen = window.__TAURI__?.event?.listen;

const $ = s => document.querySelector(s);
const nowTime = () => new Date().toLocaleTimeString('zh-CN', { hour12: false });
const fmtTime = iso => {
    const d = new Date(iso);
    return isNaN(d.getTime()) ? '' : d.toLocaleTimeString('zh-CN', { hour12: false });
};

async function cmd(name, args) {
    if (!invoke) return null;
    try {
        return await invoke(name, args || {});
    } catch (e) {
        console.error(`[tauri] ${name}:`, e);
        return null;
    }
}

function escapeHtml(s) {
    return String(s ?? '').replace(/[&<>"']/g, c => ({
        '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
    }[c]));
}

function toast(text, bad = false) {
    const el = $('#footStatus');
    if (!el) return;
    el.textContent = `${bad ? '⚠' : '✓'} ${text}`;
    clearTimeout(toast._timer);
    toast._timer = setTimeout(() => {
        el.textContent = invoke ? 'API 就绪' : '纯浏览器模式';
    }, 3200);
}

async function syncWindowMaximizeState() {
    const button = $('#btnWindowMaximize');
    const icon = $('#windowMaxIcon');
    if (!button || !icon || !invoke) return;
    const maximized = await cmd('window_is_maximized');
    button.title = maximized ? '还原' : '最大化';
    button.setAttribute('aria-label', button.title);
    icon.textContent = maximized ? '❐' : '□';
}

async function toggleWindowMaximize() {
    if (!invoke) return;
    await cmd('window_toggle_maximize');
    await syncWindowMaximizeState();
}

function bindWindowControls() {
    $('#btnWindowMinimize')?.addEventListener('click', () => cmd('window_minimize'));
    $('#btnWindowMaximize')?.addEventListener('click', toggleWindowMaximize);
    $('#btnWindowClose')?.addEventListener('click', () => cmd('window_close'));
    window.addEventListener('resize', syncWindowMaximizeState);
    syncWindowMaximizeState();
}

const state = {
    convos: [],
    personas: [],
    activeKey: null,
    channel: 'direct',
    replyMode: 'auto',
    preferredPersonaId: 'big_brother',
    editingPersonaId: null,
    editingBuiltin: false,
    menuKey: null,
    renamingKey: null,
    directBusy: false,
    apiKeyConfigured: !invoke,
    initialized: false,
};

const API_KEY_URL = 'https://platform.qianwenai.com/home/api-keys';
const LICENSE_STORAGE_KEY = 'jiyi-chat.eula.v1';
const API_KEY_SOURCE_LABELS = {
    process_environment: '当前进程环境',
    user_environment: 'Windows 用户环境',
    system_environment: 'Windows 系统环境',
};

function errorText(error) {
    if (typeof error === 'string') return error;
    return error?.message || error?.toString?.() || '发生未知错误';
}

function hasAcceptedLicense() {
    try {
        return localStorage.getItem(LICENSE_STORAGE_KEY) === 'accepted';
    } catch {
        return false;
    }
}

function showLicenseOnboarding() {
    const overlay = $('#licenseOnboarding');
    if (!overlay) return;
    overlay.hidden = false;
    $('#footStatus').textContent = '请先阅读并同意使用协议';
    const checkbox = $('#licenseConsentCheck');
    const button = $('#btnAcceptLicense');
    if (button) button.disabled = !checkbox?.checked;
    checkbox?.focus();
}

function hideLicenseOnboarding() {
    const overlay = $('#licenseOnboarding');
    if (overlay) overlay.hidden = true;
}

function bindLicenseOnboarding() {
    const checkbox = $('#licenseConsentCheck');
    const button = $('#btnAcceptLicense');
    checkbox?.addEventListener('change', () => {
        if (button) button.disabled = !checkbox.checked;
    });
    button?.addEventListener('click', async () => {
        if (!checkbox?.checked) return;
        try {
            localStorage.setItem(LICENSE_STORAGE_KEY, 'accepted');
        } catch (error) {
            console.warn('[license] 保存协议确认状态失败：', error);
        }
        hideLicenseOnboarding();
        await detectSharedApiKey(false);
    });
}

function setApiKeyError(message = '') {
    const box = $('#apiKeyError');
    if (!box) return;
    box.textContent = message;
    box.hidden = !message;
}

function showApiKeyOnboarding(message = '') {
    const overlay = $('#apiKeyOnboarding');
    if (!overlay) return;
    overlay.hidden = false;
    $('#footStatus').textContent = '正在检测极忆共享 API Key';
    setApiKeyError(message);
}

function hideApiKeyOnboarding() {
    const overlay = $('#apiKeyOnboarding');
    if (overlay) overlay.hidden = true;
    setApiKeyError('');
}

function setApiKeyChecking(checking) {
    const card = $('#apiKeyDetection');
    const button = $('#btnRefreshApiKey');
    const label = button?.querySelector('.submit-label');
    card?.classList.toggle('is-checking', checking);
    if (checking) {
        card?.classList.remove('is-ready', 'is-missing');
        const heading = $('#apiKeyOnboardingTitle');
        const title = $('#apiKeyDetectionTitle');
        const detail = $('#apiKeyDetectionDetail');
        const source = $('#apiKeySource');
        const platform = $('#btnOpenApiPlatform');
        if (heading) heading.textContent = '正在自动连接极忆共享 API Key';
        if (title) title.textContent = '正在检测极忆共享 API Key…';
        if (detail) detail.textContent = '正在读取 JIYI_API_KEY，请稍候。';
        if (source) source.hidden = true;
        if (platform) platform.hidden = true;
    }
    if (button) button.disabled = checking;
    if (label) label.textContent = checking ? '正在检测…' : '重新检测并进入';
}

function renderApiKeyStatus(status) {
    const configured = Boolean(status?.configured);
    const card = $('#apiKeyDetection');
    const title = $('#apiKeyDetectionTitle');
    const detail = $('#apiKeyDetectionDetail');
    const source = $('#apiKeySource');
    const platform = $('#btnOpenApiPlatform');
    const sourceLabel = API_KEY_SOURCE_LABELS[status?.source] || '';

    card?.classList.remove('is-checking');
    card?.classList.toggle('is-ready', configured);
    card?.classList.toggle('is-missing', !configured);
    if (source) {
        source.textContent = configured ? '已连接' : '未配置';
        source.hidden = false;
    }
    if (platform) platform.hidden = configured;

    if (configured) {
        if (title) title.textContent = '已检测到极忆共享 API Key';
        if (detail) {
            detail.textContent = `${sourceLabel ? `来源：${sourceLabel}` : '已读取共享变量'}${status?.masked ? ` · ${status.masked}` : ''}`;
        }
        $('#apiKeyOnboardingTitle').textContent = '极忆品牌 Key 已就绪';
        return;
    }

    if (title) title.textContent = '未检测到极忆共享 API Key';
    if (detail) {
        detail.textContent = '请确认 Windows 用户变量或系统变量中存在 JIYI_API_KEY，然后重新检测。';
    }
    $('#apiKeyOnboardingTitle').textContent = '需要连接极忆共享 API Key';
}

async function openApiKeyPlatform(event) {
    event?.preventDefault();
    const openExternal = window.__TAURI__?.shell?.open;
    if (openExternal) {
        try {
            await openExternal(API_KEY_URL);
            return;
        } catch (error) {
            console.error('[shell] 打开 API Key 平台失败：', error);
        }
    }
    window.open(API_KEY_URL, '_blank', 'noopener,noreferrer');
}

function bindApiKeyOnboarding() {
    $('#btnOpenApiPlatform')?.addEventListener('click', openApiKeyPlatform);
    $('#btnRefreshApiKey')?.addEventListener('click', () => detectSharedApiKey(true));
}

async function detectSharedApiKey(userInitiated = false) {
    showApiKeyOnboarding();
    setApiKeyChecking(true);
    try {
        const status = await invoke('refresh_api_key');
        renderApiKeyStatus(status);
        state.apiKeyConfigured = Boolean(status?.configured);
        if (!state.apiKeyConfigured) {
            if (userInitiated) setApiKeyError('仍未检测到 JIYI_API_KEY，请检查变量是否保存成功。');
            $('#footStatus').textContent = '等待极忆共享 API Key';
            return false;
        }

        hideApiKeyOnboarding();
        await initializeApp();
        if (userInitiated) toast('已连接极忆共享 API Key');
        return true;
    } catch (error) {
        console.error('[tauri] refresh_api_key:', error);
        state.apiKeyConfigured = false;
        setApiKeyChecking(false);
        setApiKeyError(`无法自动检测 API Key：${errorText(error)}`);
        $('#footStatus').textContent = 'API Key 检测失败';
        return false;
    } finally {
        setApiKeyChecking(false);
    }
}

const currentConvo = () => state.convos.find(c => c.key === state.activeKey) || null;
const personaById = id => state.personas.find(p => p.id === id) || null;
function visibleConvos() {
    return state.convos.filter(c => c.channel === state.channel);
}

function currentPersonaId() {
    return currentConvo()?.persona_id || state.preferredPersonaId || 'big_brother';
}

function currentPersona() {
    return personaById(currentPersonaId()) || state.personas[0] || {
        id: 'big_brother', name: '冷面大哥', tagline: '话不多，但真出事时会站你这边。', source: 'builtin'
    };
}

async function refreshConversations() {
    const list = await cmd('list_conversations');
    if (Array.isArray(list)) state.convos = list;
    if (state.activeKey && !state.convos.some(c => c.key === state.activeKey)) {
        state.activeKey = null;
    }
    renderConvoList();
}

async function refreshPersonas() {
    const list = await cmd('list_personas');
    if (Array.isArray(list)) state.personas = list;
    if (!personaById(state.preferredPersonaId)) {
        state.preferredPersonaId = state.personas[0]?.id || 'big_brother';
    }
    renderPersonaCard();
    renderPersonaLibrary();
}

async function selectConversation(key) {
    state.activeKey = key;
    await cmd('select_conversation', { key });
    const c = currentConvo();
    if (c) c.unread = 0;
    renderConvoList();
    applyActiveUI();
    await renderHistory(key);
}

function applyActiveUI() {
    const c = currentConvo();
    const title = c?.name || (state.channel === 'direct' ? '新会话' : '微信聊天');
    $('#stActiveRoom').textContent = c?.name || '未选择';
    $('#chatTitle').textContent = title;
    $('#chatSubtitle').textContent = state.channel === 'direct'
        ? '本地直聊 · 全部直聊共享人格记忆'
        : '微信好友读取 · 自动或单次回复';
    renderPersonaCard();
}

function renderConvoList() {
    const list = $('#convoList');
    const convos = visibleConvos();
    $('#convoCount').textContent = `${convos.length} 个会话`;
    list.innerHTML = '';
    if (convos.length === 0) {
        list.innerHTML = state.channel === 'direct'
            ? '<div class="empty-tip">正在准备极忆 Chat…</div>'
            : '<div class="empty-tip">暂无微信会话<br>开启微信读取后会同步到这里</div>';
        return;
    }
    for (const c of convos) {
        const persona = personaById(c.persona_id);
        const displayName = c.name;
        const item = document.createElement('div');
        item.className = 'convo-item'
            + (c.is_group ? ' is-group' : '')
            + (c.key === state.activeKey ? ' active' : '');
        item.innerHTML = `
            <div class="avatar">${escapeHtml(c.is_group ? '群' : (displayName || '?').slice(0, 1))}</div>
            <div class="convo-body">
                <div class="convo-top">
                    <span class="convo-name">${escapeHtml(displayName)}</span>
                    <span class="convo-time">${escapeHtml(c.last_time || '')}</span>
                </div>
                <div class="convo-bottom">
                    <span class="convo-preview">${escapeHtml(c.last_message || '')}</span>
                    ${c.unread > 0 ? `<span class="unread-dot">${c.unread > 99 ? '99+' : c.unread}</span>` : ''}
                </div>
                <div class="convo-persona">${escapeHtml(persona?.name || '默认人格')}</div>
            </div>
            <button class="convo-more" type="button" title="会话操作" aria-label="会话操作">⋯</button>
        `;
        item.onclick = () => selectConversation(c.key);
        item.oncontextmenu = event => {
            event.preventDefault();
            openConvoMenu(c.key, event.clientX, event.clientY);
        };
        item.querySelector('.convo-more')?.addEventListener('click', event => {
            event.stopPropagation();
            const rect = event.currentTarget.getBoundingClientRect();
            openConvoMenu(c.key, rect.right, rect.bottom + 2);
        });
        list.appendChild(item);
    }
}

function appendBubble(side, text, who, timeStr, tag) {
    const list = $('#chatList');
    list.querySelector('.empty-tip')?.remove();
    const msg = document.createElement('div');
    msg.className = `msg ${side === 'right' ? 'right' : 'left'}`;
    const av = document.createElement('div');
    av.className = 'avatar';
    av.textContent = (who || '?').slice(0, 1);
    const body = document.createElement('div');
    body.className = 'msg-body';
    const meta = document.createElement('div');
    meta.className = 'msg-meta';
    meta.textContent = `${who || '未知'} · ${timeStr || nowTime()}`;
    if (tag) {
        const t = document.createElement('span');
        t.className = 'msg-tag';
        t.textContent = tag;
        meta.appendChild(t);
    }
    const bubble = document.createElement('div');
    bubble.className = 'bubble';
    bubble.textContent = text;
    body.append(meta, bubble);
    msg.append(av, body);
    list.appendChild(msg);
    list.scrollTop = list.scrollHeight;
}

async function renderHistory(key) {
    const list = $('#chatList');
    list.innerHTML = '<div class="empty-tip">加载历史…</div>';
    const msgs = await cmd('get_room_history', { key, limit: 100 });
    list.innerHTML = '';
    if (!Array.isArray(msgs) || msgs.length === 0) {
        list.innerHTML = '<div class="empty-tip">暂无消息</div>';
        return;
    }
    const persona = personaById(currentConvo()?.persona_id) || currentPersona();
    for (const m of msgs) {
        const dir = String(m.direction || '').toLowerCase();
        const speaker = String(m.speaker_name || '');
        if (dir === 'system' || speaker.startsWith('[Agent')) continue;
        const content = String(m.content || '');
        const time = fmtTime(m.timestamp);
        if (state.channel === 'direct') {
            if (dir === 'outgoing') {
                const parts = content.split('\n').map(s => s.trim()).filter(Boolean);
                parts.forEach(p => appendBubble('left', p, speaker || persona.name, time, '人格'));
            } else {
                appendBubble('right', content, speaker || '我', time);
            }
            continue;
        }
        if (dir === 'outgoing') {
            const parts = content.split('\n').map(s => s.trim()).filter(Boolean);
            parts.forEach(p => appendBubble('right', p, '我', time, 'AI'));
        } else {
            appendBubble('left', content, speaker || m.speaker_id || '对方', time);
        }
    }
    list.scrollTop = list.scrollHeight;
}

function applyChannelUI() {
    const direct = state.channel === 'direct';
    document.querySelectorAll('#channelSwitch .channel-opt').forEach(el => {
        el.classList.toggle('active', el.dataset.channel === state.channel);
    });
    $('#wechatChatControls').hidden = direct;
    $('#directComposer').hidden = !direct;
    $('#btnNewDirect').hidden = !direct;
    $('#stChannel').textContent = direct ? '直接聊天' : '微信聊天';
    $('#stWechatEnabled').textContent = '自动';
    $('#convoFooter').textContent = direct ? '直聊自动就绪，记忆全局共享' : '微信好友模式，会话自动读取';
    $('#chatState').textContent = direct ? '直接聊天' : '微信读取中';
    $('#chatState').className = 'badge done';
    renderConvoList();
    applyActiveUI();
}

async function setChannel(channel, persist = true) {
    if (channel !== 'direct' && channel !== 'wechat') return;
    state.channel = channel;
    state.activeKey = null;
    if (persist) {
        const r = await cmd('set_chat_mode', { mode: channel });
        if (r?.active_room) state.activeKey = r.active_room;
    }
    applyChannelUI();
    await refreshConversations();
    if (channel === 'direct' && !state.activeKey) {
        await ensureDirectConversation();
        return;
    }
    if (state.activeKey) {
        await renderHistory(state.activeKey);
    } else {
        $('#chatList').innerHTML = '<div class="empty-tip">暂无消息</div>';
    }
}

async function ensureDirectConversation() {
    if (!invoke) return null;
    const direct = await cmd('ensure_direct_conversation', { persona_id: currentPersonaId() });
    if (!direct?.key) return null;
    state.channel = 'direct';
    state.activeKey = direct.key;
    await refreshConversations();
    applyChannelUI();
    await selectConversation(direct.key);
    $('#directInput')?.focus();
    return direct;
}

async function createDirectConversation() {
    if (!invoke) return;
    const direct = await cmd('create_direct_conversation', { persona_id: currentPersonaId() });
    if (!direct?.key) {
        toast('新会话创建失败', true);
        return;
    }
    state.channel = 'direct';
    state.activeKey = direct.key;
    await refreshConversations();
    applyChannelUI();
    await selectConversation(direct.key);
    $('#directInput')?.focus();
}

function closeConvoMenu() {
    const menu = $('#convoMenu');
    if (menu) menu.hidden = true;
    state.menuKey = null;
}

function openConvoMenu(key, x, y) {
    const menu = $('#convoMenu');
    if (!menu) return;
    state.menuKey = key;
    menu.hidden = false;
    const pad = 8;
    const left = Math.max(pad, Math.min(x, window.innerWidth - menu.offsetWidth - pad));
    const top = Math.max(pad, Math.min(y, window.innerHeight - menu.offsetHeight - pad));
    menu.style.left = `${left}px`;
    menu.style.top = `${top}px`;
}

function openRenameConversation(key) {
    const convo = state.convos.find(c => c.key === key);
    if (!convo) return;
    state.renamingKey = key;
    closeConvoMenu();
    const modal = $('#conversationRenameModal');
    const input = $('#conversationNameInput');
    if (!modal || !input) return;
    input.value = convo.name || '';
    modal.hidden = false;
    setTimeout(() => {
        input.focus();
        input.select();
    }, 50);
}

function closeRenameConversation() {
    const modal = $('#conversationRenameModal');
    if (modal) modal.hidden = true;
    state.renamingKey = null;
}

async function saveConversationName(event) {
    event?.preventDefault();
    const key = state.renamingKey;
    const input = $('#conversationNameInput');
    const name = input?.value.trim() || '';
    if (!key || !name) {
        input?.focus();
        return;
    }
    const button = $('#btnSaveRename');
    if (button) button.disabled = true;
    const saved = await cmd('rename_conversation', { key, name });
    if (button) button.disabled = false;
    if (!saved) {
        toast('会话重命名失败', true);
        return;
    }
    const convo = state.convos.find(c => c.key === key);
    if (convo) convo.name = saved.name;
    closeRenameConversation();
    renderConvoList();
    applyActiveUI();
    toast('会话已重命名');
}

async function deleteConversation(key) {
    const convo = state.convos.find(c => c.key === key);
    if (!convo) return;
    closeConvoMenu();
    if (!window.confirm(`删除会话「${convo.name}」？聊天消息会一并删除。`)) return;
    const result = await cmd('delete_conversation', { key });
    if (!result) {
        toast('会话删除失败', true);
        return;
    }
    await refreshConversations();
    const next = result.next_active || visibleConvos()[0]?.key || null;
    if (next) {
        await selectConversation(next);
    } else {
        state.activeKey = null;
        applyActiveUI();
        $('#chatList').innerHTML = '<div class="empty-tip">暂无消息</div>';
    }
    toast(result.cleared_memory ? '会话及对应记忆已删除' : '会话已删除');
}

function applyReplyMode(mode, persist = false) {
    state.replyMode = mode === 'single' ? 'single' : 'auto';
    document.querySelectorAll('#modeSwitch .mode-opt').forEach(el => {
        el.classList.toggle('active', el.dataset.mode === state.replyMode);
    });
    $('#composerBadge').textContent = state.replyMode === 'auto' ? '自动回复' : '单次回复';
    if (persist) cmd('set_reply_mode', { mode: state.replyMode });
}

const TAG_MAP = {
    '①意图': '意图分析', '②场景': '场景分类', '③记忆': '记忆召回',
    '④生成': '回复生成', '⑤收尾': '收尾写回', '⑤轮转': '上下文轮转', '系统': '系统',
};
const friendlyTag = t => TAG_MAP[t] || t;
function tagColor(t) {
    if (t.includes('意图')) return 'purple';
    if (t.includes('场景')) return 'blue';
    if (t.includes('记忆')) return 'cyan';
    if (t.includes('生成')) return 'green';
    return 'gray';
}

function appendStep(tag, text, done = false) {
    const list = $('#thinkList');
    list.querySelector('.empty-tip')?.remove();
    const item = document.createElement('div');
    item.className = 'think-item';
    item.innerHTML = `
        <div class="think-head">
            <span class="think-dot ${done ? 'done' : 'running'}"></span>
            <span class="tag tag-${tagColor(tag)}">${escapeHtml(friendlyTag(tag))}</span>
            <span>${nowTime()}</span>
        </div>
        <div class="think-text"></div>
    `;
    item.querySelector('.think-text').textContent = text;
    list.appendChild(item);
    list.scrollTop = list.scrollHeight;
}

function renderTrace(trace) {
    for (const s of trace?.thinking_steps || []) appendStep(s.tag, s.detail, s.done);
}

function showReplyPreview(reply) {
    const parts = String(reply || '').split('\n').map(s => s.trim()).filter(Boolean);
    $('#preview').textContent = parts.join(' / ') || '模型没有生成有效回复。';
    $('#previewChar').textContent = `${parts.join('').length} 字`;
}

async function sendDirectMessage() {
    if (state.directBusy) return;
    if (!state.activeKey) {
        await ensureDirectConversation();
        if (!state.activeKey) return;
    }
    const input = $('#directInput');
    const text = input.value.trim();
    if (!text) return;
    const key = state.activeKey;
    const persona = currentPersona();
    state.directBusy = true;
    $('#btnSendDirect').disabled = true;
    $('#chatState').textContent = '思考中';
    $('#chatState').className = 'badge running';
    input.value = '';
    resizeComposer();
    appendBubble('right', text, '我', nowTime());
    appendStep('系统', `直聊输入已提交给「${persona.name}」`, true);

    const r = await cmd('send_direct_message', { key, text });
    state.directBusy = false;
    $('#btnSendDirect').disabled = false;
    if (!r) {
        $('#chatState').textContent = '发送失败';
        $('#chatState').className = 'badge';
        appendStep('④生成', '本轮请求失败：请检查模型配置与网络', true);
        toast('消息发送失败', true);
        return;
    }
    renderTrace(r.trace);
    const parts = String(r.reply || '').split('\n').map(s => s.trim()).filter(Boolean);
    parts.forEach((p, i) => setTimeout(() => {
        appendBubble('left', p, persona.name, nowTime(), '人格');
    }, i * 240));
    showReplyPreview(r.reply);
    $('#chatState').textContent = '完成';
    $('#chatState').className = 'badge done';
    await refreshConversations();
    applyActiveUI();
}

function resizeComposer() {
    const input = $('#directInput');
    if (!input) return;
    input.style.height = 'auto';
    input.style.height = `${Math.min(input.scrollHeight, 132)}px`;
}

function renderPersonaCard() {
    const p = currentPersona();
    const select = $('#personaSelect');
    if (state.personas.length) {
        select.innerHTML = state.personas.map(item =>
            `<option value="${escapeHtml(item.id)}">${escapeHtml(item.name)}${item.source === 'custom' ? ' · 自定义' : ''}</option>`
        ).join('');
    }
    select.value = p.id;
    $('#personaAvatar').textContent = (p.name || '人').slice(0, 1);
    $('#personaName').textContent = p.name || '未命名人格';
    $('#personaTagline').textContent = p.tagline || '还没有填写气质描述。';
    $('#personaSource').textContent = p.source === 'custom' ? '自定义' : '内置';
    $('#personaSource').classList.toggle('custom', p.source === 'custom');
    $('#personaMetrics').innerHTML = [
        ['句长', p.sentence_length ?? 50], ['分条', p.message_count ?? 50],
        ['温暖', p.warmth_level ?? 50], ['角色感', p.roleplay_level ?? 50],
    ].map(([label, value]) => `<span>${label} ${Number(value)}</span>`).join('');
}

async function chooseConversationPersona(personaId) {
    state.preferredPersonaId = personaId;
    if (state.activeKey) {
        const saved = await cmd('set_conversation_persona', { key: state.activeKey, persona_id: personaId });
        if (!saved) {
            toast('切换人格失败', true);
            return;
        }
        const c = currentConvo();
        if (c) c.persona_id = saved;
        renderConvoList();
        toast(`当前会话已切换到「${personaById(saved)?.name || saved}」`);
    }
    renderPersonaCard();
}

function renderPersonaLibrary() {
    const box = $('#personaLibraryList');
    if (!box) return;
    if (state.personas.length === 0) {
        box.innerHTML = '<div class="empty-tip small">暂无可用人格</div>';
        return;
    }
    box.innerHTML = '';
    for (const p of state.personas) {
        const item = document.createElement('button');
        item.type = 'button';
        item.className = 'persona-library-item' + (p.id === state.editingPersonaId ? ' active' : '');
        item.innerHTML = `
            <span class="library-avatar">${escapeHtml((p.name || '人').slice(0, 1))}</span>
            <span class="library-copy">
                <strong>${escapeHtml(p.name)}</strong>
                <small>${escapeHtml(p.tagline || '')}</small>
            </span>
            <span class="source-mini ${p.source === 'custom' ? 'custom' : ''}">${p.source === 'custom' ? '自定' : '内置'}</span>
        `;
        item.onclick = () => fillPersonaForm(p, false);
        box.appendChild(item);
    }
}

const defaultNewPersona = () => ({
    id: `persona_${Date.now().toString(36)}`,
    name: '新人格',
    source: 'custom',
    tagline: '先写一句最直观的气质。',
    identity_prompt: '一个自然、有边界感的聊天对象。',
    voice_prompt: '用自然口语回应，先接住对方真正说的内容，再决定是否追问。',
    boundaries: '不冒充真人，不编造共同经历，不操控或施压对方。',
    sentence_length: 45,
    message_count: 35,
    emoji_level: 15,
    initiative: 45,
    humor_level: 50,
    warmth_level: 65,
    roleplay_level: 45,
    examples: [],
    version: 1,
});

function fillPersonaForm(p, isNew) {
    state.editingPersonaId = isNew ? null : p.id;
    state.editingBuiltin = !isNew && p.source === 'builtin';
    $('#pId').value = isNew ? '' : p.id;
    $('#pName').value = isNew ? '' : p.name;
    $('#pTagline').value = isNew ? '' : (p.tagline || '');
    $('#pIdentity').value = isNew ? '' : (p.identity_prompt || '');
    $('#pVoice').value = isNew ? '' : (p.voice_prompt || '');
    $('#pBoundaries').value = isNew ? '' : (p.boundaries || '');
    $('#pSentence').value = p.sentence_length ?? 50;
    $('#pMessageCount').value = p.message_count ?? 50;
    $('#pEmoji').value = p.emoji_level ?? 20;
    $('#pInitiative').value = p.initiative ?? 50;
    $('#pHumor').value = p.humor_level ?? 50;
    $('#pWarmth').value = p.warmth_level ?? 50;
    $('#pRoleplay').value = p.roleplay_level ?? 50;
    $('#pExamples').value = (p.examples || []).join('\n');
    updateSliderLabels();
    setPersonaFormReadonly(state.editingBuiltin);
    renderPersonaLibrary();
}

function setPersonaFormReadonly(readonly) {
    const fields = ['#pId', '#pName', '#pTagline', '#pIdentity', '#pVoice', '#pBoundaries', '#pExamples',
        '#pSentence', '#pMessageCount', '#pEmoji', '#pInitiative', '#pHumor', '#pWarmth', '#pRoleplay'];
    fields.forEach(sel => { $(sel).disabled = readonly; });
    $('#btnSavePersona').disabled = readonly;
    $('#btnSavePersona').textContent = readonly ? '内置人格只读' : (state.editingPersonaId ? '保存修改' : '保存人格');
    $('#btnCopyPersona').hidden = !readonly;
    $('#btnDeletePersona').hidden = readonly || !state.editingPersonaId;
    $('#personaFormNote').textContent = readonly
        ? '内置人格不可直接修改。可点「复制为自定义」后编辑。'
        : '人格只影响表达方式；安全边界和回复格式仍受公共规则约束。';
}

function updateSliderLabels() {
    const pairs = [
        ['#pSentence', '#vSentence'], ['#pMessageCount', '#vMessageCount'],
        ['#pEmoji', '#vEmoji'], ['#pInitiative', '#vInitiative'],
        ['#pHumor', '#vHumor'], ['#pWarmth', '#vWarmth'], ['#pRoleplay', '#vRoleplay'],
    ];
    pairs.forEach(([input, label]) => { $(label).textContent = $(input).value; });
}

function openPersonaModal(personaId, isNew = false) {
    $('#personaModal').hidden = false;
    const p = isNew ? defaultNewPersona() : (personaById(personaId) || currentPersona());
    fillPersonaForm(p, isNew);
}

function closePersonaModal() {
    $('#personaModal').hidden = true;
}

function copyCurrentPersona() {
    const base = personaById(state.editingPersonaId) || currentPersona();
    const copy = {
        ...base,
        id: `${base.id}_copy_${Date.now().toString(36)}`,
        name: `${base.name} 副本`.slice(0, 24),
        source: 'custom',
    };
    fillPersonaForm(copy, true);
    $('#pId').value = copy.id;
    $('#pName').value = copy.name;
    $('#personaFormNote').textContent = '已复制为可编辑人格，保存后会加入人格库。';
}

function readPersonaForm() {
    return {
        id: $('#pId').value.trim(),
        name: $('#pName').value.trim(),
        source: 'custom',
        tagline: $('#pTagline').value.trim(),
        identity_prompt: $('#pIdentity').value.trim(),
        voice_prompt: $('#pVoice').value.trim(),
        boundaries: $('#pBoundaries').value.trim(),
        sentence_length: Number($('#pSentence').value),
        message_count: Number($('#pMessageCount').value),
        emoji_level: Number($('#pEmoji').value),
        initiative: Number($('#pInitiative').value),
        humor_level: Number($('#pHumor').value),
        warmth_level: Number($('#pWarmth').value),
        roleplay_level: Number($('#pRoleplay').value),
        examples: $('#pExamples').value.split('\n').map(s => s.trim()).filter(Boolean).slice(0, 8),
        version: 1,
    };
}

async function savePersonaFromForm() {
    const persona = readPersonaForm();
    if (!persona.id || !persona.name || !persona.identity_prompt || !persona.voice_prompt) {
        toast('人格 ID、名称、身份设定和说话方式不能为空', true);
        return;
    }
    const saved = await cmd('save_custom_persona', { persona });
    if (!saved) {
        toast('保存人格失败：请检查 ID 是否与内置人格冲突', true);
        return;
    }
    await refreshPersonas();
    fillPersonaForm(saved, false);
    toast(`人格「${saved.name}」已保存`);
}

async function deleteCurrentPersona() {
    const p = personaById(state.editingPersonaId);
    if (!p || p.source === 'builtin') return;
    if (!window.confirm(`删除自定义人格「${p.name}」？使用它的会话会回退到默认人格。`)) return;
    const r = await cmd('delete_persona', { persona_id: p.id });
    if (!r) {
        toast('删除人格失败', true);
        return;
    }
    await refreshPersonas();
    await refreshConversations();
    fillPersonaForm(state.personas[0] || defaultNewPersona(), false);
    applyActiveUI();
    toast('人格已删除，相关会话已回退');
}

async function replyOnce() {
    const btn = $('#btnReplyOnce');
    if (btn) {
        btn.disabled = true;
        btn.textContent = '回复中…';
    }
    appendStep('系统', '正在处理待回复的微信消息…', false);
    const r = await cmd('reply_once');
    if (btn) {
        btn.disabled = false;
        btn.textContent = '回复一次';
    }
    if (!r) {
        appendStep('系统', '没有可回复的消息，或本轮处理失败。', true);
        toast('没有可回复的消息', true);
        return;
    }
    await refreshConversations();
    if (r.conversation_key && r.conversation_key !== state.activeKey) {
        toast('已在对应微信会话中生成回复');
    }
}

function handleWechatIncoming(evt) {
    const m = evt?.payload;
    if (!m || state.channel !== 'wechat') return;
    const key = m.conversation_key || m.room_id || m.speaker_id;
    if (!key) return;
    const speaker = m.speaker_name || (m.is_group ? '群成员' : '对方');
    appendStep('系统', `${speaker} 发来消息`, true);
    if (key === state.activeKey) {
        appendBubble('left', String(m.content || ''), speaker, fmtTime(m.timestamp) || nowTime());
    }
    refreshConversations();
}

function handleAgentReply(evt) {
    const payload = evt?.payload;
    if (!payload || !payload.conversation_key || state.channel !== 'wechat') return;
    if (payload.conversation_key !== state.activeKey) {
        refreshConversations();
        return;
    }
    renderTrace(payload.trace);
    const persona = personaById(payload.persona_id) || currentPersona();
    const parts = String(payload.reply || '').split('\n').map(s => s.trim()).filter(Boolean);
    showReplyPreview(payload.reply);
    parts.forEach((part, i) => setTimeout(() => {
        appendBubble('right', part, '我', nowTime(), 'AI');
    }, i * 240));
    $('#chatState').textContent = '完成';
    $('#chatState').className = 'badge done';
    appendStep('系统', `「${persona.name}」已完成本轮回复`, true);
    refreshConversations();
}

async function setupEventListeners() {
    document.querySelectorAll('#channelSwitch .channel-opt').forEach(el => {
        el.addEventListener('click', () => setChannel(el.dataset.channel));
    });
    document.querySelectorAll('#modeSwitch .mode-opt').forEach(el => {
        el.addEventListener('click', () => applyReplyMode(el.dataset.mode, true));
    });

    $('#btnReplyOnce')?.addEventListener('click', replyOnce);
    $('#btnNewDirect')?.addEventListener('click', createDirectConversation);
    $('#directComposer')?.addEventListener('submit', e => {
        e.preventDefault();
        sendDirectMessage();
    });
    $('#directInput')?.addEventListener('input', resizeComposer);
    $('#directInput')?.addEventListener('keydown', e => {
        if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
            e.preventDefault();
            sendDirectMessage();
        }
    });

    $('#btnClearChat')?.addEventListener('click', () => {
        $('#chatList').innerHTML = '<div class="empty-tip">暂无消息</div>';
    });
    $('#btnClearThink')?.addEventListener('click', () => {
        $('#thinkList').innerHTML = '<div class="empty-tip">等待触发…</div>';
        $('#preview').textContent = '模型生成的回复会显示在这里…';
        $('#previewChar').textContent = '0 字';
    });
    $('#btnTestConn')?.addEventListener('click', testConnections);

    $('#convoMenu')?.addEventListener('click', event => {
        const action = event.target.closest('[data-convo-action]')?.dataset.convoAction;
        const key = state.menuKey;
        if (!action || !key) return;
        if (action === 'rename') openRenameConversation(key);
        if (action === 'delete') deleteConversation(key);
    });
    $('#conversationRenameForm')?.addEventListener('submit', saveConversationName);
    $('#btnCloseRenameModal')?.addEventListener('click', closeRenameConversation);
    $('#btnCancelRename')?.addEventListener('click', closeRenameConversation);
    $('#conversationRenameModal')?.addEventListener('click', event => {
        if (event.target === $('#conversationRenameModal')) closeRenameConversation();
    });
    document.addEventListener('pointerdown', event => {
        const menu = $('#convoMenu');
        if (menu && !menu.hidden && !event.target.closest('#convoMenu')
            && !event.target.closest('.convo-more')) {
            closeConvoMenu();
        }
    });
    document.addEventListener('scroll', closeConvoMenu, true);
    window.addEventListener('resize', closeConvoMenu);

    $('#personaSelect')?.addEventListener('change', e => chooseConversationPersona(e.target.value));
    $('#btnEditPersona')?.addEventListener('click', () => openPersonaModal(currentPersonaId()));
    $('#btnPersonaLibrary')?.addEventListener('click', () => openPersonaModal(currentPersonaId()));
    $('#btnNewPersona')?.addEventListener('click', () => openPersonaModal(null, true));
    $('#btnLibraryNew')?.addEventListener('click', () => openPersonaModal(null, true));
    $('#btnClosePersonaModal')?.addEventListener('click', closePersonaModal);
    $('#btnCopyPersona')?.addEventListener('click', copyCurrentPersona);
    $('#btnSavePersona')?.addEventListener('click', savePersonaFromForm);
    $('#btnDeletePersona')?.addEventListener('click', deleteCurrentPersona);
    document.querySelectorAll('.slider-grid input[type="range"]').forEach(input => {
        input.addEventListener('input', updateSliderLabels);
    });
    $('#personaModal')?.addEventListener('click', e => {
        if (e.target === $('#personaModal')) closePersonaModal();
    });
    document.addEventListener('keydown', e => {
        if (e.key !== 'Escape') return;
        if (!$('#convoMenu')?.hidden) {
            closeConvoMenu();
        } else if (!$('#conversationRenameModal')?.hidden) {
            closeRenameConversation();
        } else if (!$('#personaModal')?.hidden) {
            closePersonaModal();
        }
    });

    if (listen) {
        await listen('wechat:incoming', handleWechatIncoming);
        await listen('agent:reply', handleAgentReply);
    }
}

async function refreshRuntimeStatus() {
    const ps = await cmd('pipeline_status');
    if (ps) {
        $('#stCtxLen').textContent = ps.context_len ?? '-';
        $('#stUsage').textContent = Number.isFinite(Number(ps.memory_tokens))
            ? `${Number(ps.memory_tokens).toLocaleString()} tok` : '-';
        $('#stTokens').textContent = Number.isFinite(Number(ps.total_tokens_used))
            ? Number(ps.total_tokens_used).toLocaleString() : '0';
        $('#stWindow').textContent = ps.context_window
            ? `${Math.round(Number(ps.context_window) / 1000)}K` : '16K';
        $('#stSummary').textContent = ps.rolling_summary_chars
            ? `${ps.rolling_summary_chars} 字`
            : (ps.status === 'pipeline_busy' ? '处理中' : '无');
        if (state.channel === 'wechat' && ps.auto_health
            && ps.auto_health !== 'ok' && ps.auto_health !== 'starting') {
            $('#chatState').textContent = ps.auto_health;
            $('#chatState').className = 'badge running';
        }
    }

    const ss = await cmd('store_status');
    if (ss?.conversation_log_total !== undefined) {
        $('#stTotal').textContent = ss.conversation_log_total.toLocaleString();
        const rangeParts = String(ss.time_range || '-')
            .split(/\s*~\s*/)
            .map(part => part.trim())
            .filter(Boolean);
        $('#stTimeRange').innerHTML = (rangeParts.length ? rangeParts : ['-'])
            .map(escapeHtml)
            .join('<br>');
        $('#stRoomList').innerHTML = Array.isArray(ss.by_room) && ss.by_room.length
            ? ss.by_room.map(([room, count]) =>
                `<div class="room-row"><span>${escapeHtml(room)}</span><span>${escapeHtml(String(count))} 条</span></div>`
            ).join('')
            : '<div class="empty-tip small">暂无数据</div>';
    }
}

async function loadWechatStatus() {
    const list = $('#checkList');
    const r = await cmd('wechat_status');
    if (!list || !r) return;
    const title = r.path ? ` title="${escapeHtml(r.path)}"` : '';
    list.innerHTML = `
        <div class="check-row ${r.ok ? 'good' : 'bad'}">
            <span class="lbl"${title}>${escapeHtml(r.label || '微信聊天目录')}</span>
            <span class="val">${escapeHtml(r.detail || '')}</span>
        </div>
        <div class="hint">模型连接需要点「测试连接」实时检测。</div>`;
}

async function testConnections() {
    if (!state.apiKeyConfigured) {
        showApiKeyOnboarding('请先配置 API Key，再测试模型连接。');
        return;
    }
    const btn = $('#btnTestConn');
    const list = $('#checkList');
    if (btn) {
        btn.disabled = true;
        btn.textContent = '检测中…';
    }
    if (list) list.innerHTML = '<div class="hint">正在检测微信目录和模型服务…</div>';
    const r = await cmd('test_connections');
    renderChecks(r);
    if (btn) {
        btn.disabled = false;
        btn.textContent = '测试连接';
    }
}

function renderChecks(r) {
    const list = $('#checkList');
    if (!list) return;
    if (!r) {
        list.innerHTML = '<div class="check-row bad"><span class="lbl">检测失败</span><span class="val">请检查 Tauri 后端</span></div>';
        return;
    }
    const row = item => `<div class="check-row ${item.ok ? 'good' : 'bad'}">
        <span class="lbl">${escapeHtml(item.label || '')}</span>
        <span class="val">${escapeHtml(item.detail || '')}</span>
    </div>`;
    const modelRow = item => `<div class="check-row model ${item.ok ? 'good' : 'bad'}">
        <span class="role">${escapeHtml(item.role || item.label || '')}</span>
        <div class="model-line">
            <span class="lbl">${escapeHtml(item.label || '')}</span>
            <span class="val">${escapeHtml(item.detail || '')}</span>
        </div>
    </div>`;
    let html = '';
    if (r.wechat) html += row(r.wechat);
    if (r.models) {
        html += row(r.models);
        (r.models.items || []).forEach(item => { html += modelRow(item); });
    }
    list.innerHTML = html || '<div class="hint">没有返回检测结果。</div>';
}

async function initializeApp() {
    if (state.initialized) return;
    state.initialized = true;
    await setupEventListeners();
    applyReplyMode('auto', false);
    appendStep('系统', '极忆 Chat 已就绪', true);

    const [savedMode] = await Promise.all([
        cmd('get_reply_mode'),
        refreshPersonas(),
    ]);
    applyReplyMode(typeof savedMode === 'string' ? savedMode : 'auto', false);

    const chat = await cmd('get_chat_state');
    if (chat?.channel === 'direct' || chat?.channel === 'wechat') {
        state.channel = chat.channel;
    }
    applyChannelUI();
    await refreshConversations();

    if (state.channel === 'direct') {
        await ensureDirectConversation();
    } else {
        const ps = await cmd('pipeline_status');
        let active = chat?.active_room || ps?.active_room || null;
        const activeMeta = state.convos.find(c => c.key === active);
        if (!active || (activeMeta && activeMeta.channel !== state.channel)) active = null;
        if (!active) active = visibleConvos()[0]?.key || null;

        if (active) {
            await selectConversation(active);
        } else {
            state.activeKey = null;
            applyActiveUI();
            $('#chatList').innerHTML = '<div class="empty-tip">微信会话会自动同步到这里</div>';
        }
    }

    fillPersonaForm(currentPersona(), false);
    await loadWechatStatus();
    await refreshRuntimeStatus();
    $('#footStatus').textContent = invoke ? 'API 就绪' : '纯浏览器模式';

    let refreshing = false;
    setInterval(async () => {
        if (refreshing) return;
        refreshing = true;
        try {
            await refreshConversations();
            await refreshRuntimeStatus();
        } finally {
            refreshing = false;
        }
    }, 3000);
}

async function bootstrapApp() {
    bindWindowControls();
    bindApiKeyOnboarding();
    bindLicenseOnboarding();
    if (!invoke) {
        state.apiKeyConfigured = true;
        await initializeApp();
        return;
    }

    if (!hasAcceptedLicense()) {
        showLicenseOnboarding();
        return;
    }
    await detectSharedApiKey(false);
}

document.addEventListener('DOMContentLoaded', bootstrapApp);
