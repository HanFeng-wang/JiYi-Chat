#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

// Tauri 主入口 —— LocalChatAgent v3
//
// 新增：active_room 过滤器（只有指定会话的消息才进管线思考）
// 新增：会话列表、选择会话、主动发送

mod wechat_ocr;

use chat_agent::llm::{
    probe_chat, probe_embedding, ModelConfig, DEFAULT_DEEPSEEK_BASE, DEFAULT_QIANWENAI_BASE,
};
use chat_agent::memory::{memory_scope_for_conversation, ConversationMeta};
use chat_agent::{AgentPipeline, ChatMessage, Direction, TurnInput};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{Emitter, Manager};
use tokio::sync::Mutex as AsyncMutex;

/// 极忆系列共用的一把 API Key，按当前 Windows 用户持久化。
const SHARED_API_KEY_ENV: &str = "JIYI_API_KEY";
const DEFAULT_DIRECT_CONVERSATION_NAME: &str = "新会话 1";

/// 一条会话摘要（给前端列表用）。
#[derive(Clone, Debug, serde::Serialize)]
struct ConversationSummary {
    key: String,  // room_id（群）或 speaker_id（单聊）
    name: String, // 显示名（群名 / 联系人备注）
    is_group: bool,
    last_message: String,
    last_time: String,
    /// 排序用的时间戳（毫秒）。OCR 拿到的「19:47 / 昨天」没法直接比较大小。
    last_ms: i64,
    unread: usize,
    channel: String,
    persona_id: String,
    aliases: Vec<String>,
    /// 用户手工命名后，不再被微信 OCR 或默认命名覆盖。
    name_custom: bool,
}

struct AppState {
    pipeline: Arc<AsyncMutex<AgentPipeline>>,
    handle: Arc<Mutex<Option<tauri::AppHandle>>>,

    /// 当前选择的活跃会话 key。只有这个会话的消息才触发 Agent 思考。
    active_room: Arc<Mutex<Option<String>>>,

    /// 所有已知会话 → 最后一条消息时间 + 内容（给列表展示）。
    convos: Arc<Mutex<HashMap<String, ConversationSummary>>>,

    /// 模型配置（「测试连接」按它逐项检查；后续设置面板可改）。
    model_config: Arc<Mutex<ModelConfig>>,

    /// 回复模式："auto"（一直自动回复）/ "single"（选择后只自动回复一次）。
    reply_mode: Arc<Mutex<String>>,

    /// 单次回复模式的「待触发」标志：切到单次时置 true，
    /// 下一批新消息自动回复一次后消耗掉，之后只入库不回复。
    single_armed: Arc<Mutex<bool>>,

    /// 单次回复模式下等待「回复一次」的那条消息。
    pending: Arc<Mutex<Option<ChatMessage>>>,

    /// 上一轮 OCR 识别到的会话列表（用于 diff 出新消息）。
    last_seen: Arc<Mutex<HashMap<String, wechat_ocr::ConvItem>>>,

    /// 每个会话最后一条「我们自己发出去」的内容，防止把自己的回复当成对方新消息。
    last_sent: Arc<Mutex<HashMap<String, String>>>,

    /// 每个会话已经展示过的聊天区消息（去重，避免整屏重复 emit）。
    chat_seen: Arc<Mutex<HashMap<String, wechat_ocr::ChatSeenState>>>,

    /// 当前产品模式：direct（本地直聊）/ wechat（微信好友）。
    chat_channel: Arc<Mutex<String>>,
    /// 模式变化时递增，让轮询循环丢弃旧截图指纹与首帧。
    wechat_epoch: Arc<AtomicU64>,
    /// 本地直聊会话 key 的进程内序号。
    direct_counter: Arc<AtomicU64>,

    /// 自动读取的运行状态：「ok」/「微信已最小化…」等，给状态面板展示。
    auto_health: Arc<Mutex<String>>,
}

fn normalize_shared_api_key(key: String) -> Option<String> {
    let key = key.trim().to_string();
    (!key.is_empty()).then_some(key)
}

/// 自动检测极忆系列共享 Key。进程环境可能早于系统环境变量更新，
/// 因此 Windows 下继续读取当前用户和系统环境变量注册表。
fn resolve_shared_api_key() -> Option<(&'static str, String)> {
    if let Ok(key) = std::env::var(SHARED_API_KEY_ENV) {
        if let Some(key) = normalize_shared_api_key(key) {
            return Some(("process_environment", key));
        }
    }

    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};
        use winreg::RegKey;

        if let Ok(environment) =
            RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags("Environment", KEY_READ)
        {
            if let Ok(key) = environment.get_value::<String, _>(SHARED_API_KEY_ENV) {
                if let Some(key) = normalize_shared_api_key(key) {
                    return Some(("user_environment", key));
                }
            }
        }

        // Windows 的系统环境变量位于 Session Manager 子键，而不是 HKLM\Environment。
        if let Ok(environment) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            KEY_READ,
        ) {
            if let Ok(key) = environment.get_value::<String, _>(SHARED_API_KEY_ENV) {
                if let Some(key) = normalize_shared_api_key(key) {
                    return Some(("system_environment", key));
                }
            }
        }
    }

    None
}

/// 只返回脱敏状态，完整 Key 不经过命令返回值。
fn get_shared_api_key() -> Option<String> {
    resolve_shared_api_key().map(|(_, key)| key)
}

fn mask_api_key(key: &str) -> String {
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("••••••••{tail}")
}

fn shared_api_key_status() -> serde_json::Value {
    match resolve_shared_api_key() {
        Some((source, key)) => serde_json::json!({
            "configured": true,
            "env_var": SHARED_API_KEY_ENV,
            "source": source,
            "masked": mask_api_key(&key),
        }),
        None => serde_json::json!({
            "configured": false,
            "env_var": SHARED_API_KEY_ENV,
            "source": "missing",
            "masked": "",
        }),
    }
}

fn validate_shared_api_key(key: &str) -> Result<String, String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("请先填写 API Key".into());
    }
    if key.chars().count() > 512 {
        return Err("API Key 长度异常，请重新复制".into());
    }
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("API Key 中不应包含空格或换行，请重新复制".into());
    }
    Ok(key.to_string())
}

#[cfg(windows)]
fn notify_windows_environment_changed() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    };

    let environment: Vec<u16> = "Environment\0".encode_utf16().collect();
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            environment.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            5_000,
            std::ptr::null_mut(),
        );
    }
}

/// Key 写入当前 Windows 用户环境变量；不写入 config.json，也不出现在命令行参数里。
fn persist_shared_api_key(key: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
        use winreg::RegKey;

        let environment = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags("Environment", KEY_READ | KEY_WRITE)
            .map_err(|e| format!("无法打开当前用户环境变量：{e}"))?;
        environment
            .set_value(SHARED_API_KEY_ENV, &key)
            .map_err(|e| format!("保存 {SHARED_API_KEY_ENV} 失败：{e}"))?;
        notify_windows_environment_changed();
    }

    #[cfg(not(windows))]
    {
        return Err("当前版本仅支持在 Windows 上持久化极忆 API Key".into());
    }

    std::env::set_var(SHARED_API_KEY_ENV, key);
    Ok(())
}

fn ensure_api_key_configured(state: &AppState) -> Result<(), String> {
    let configured = !state.model_config.lock().main_api_key.trim().is_empty();
    if configured {
        Ok(())
    } else {
        Err(format!(
            "尚未检测到 {SHARED_API_KEY_ENV}，请确认 Windows 用户或系统环境变量"
        ))
    }
}

// ===================== Tauri 命令 =====================

/// 列出所有已知会话（按最后活跃时间倒序）。
#[tauri::command]
fn list_conversations(state: tauri::State<'_, AppState>) -> Vec<ConversationSummary> {
    let mut convos: Vec<_> = state.convos.lock().values().cloned().collect();
    convos.sort_by(|a, b| b.last_ms.cmp(&a.last_ms));
    convos
}

/// 当前聊天渠道，供前端启动时恢复。
#[tauri::command]
fn get_chat_state(state: tauri::State<'_, AppState>) -> serde_json::Value {
    serde_json::json!({
        "channel": state.chat_channel.lock().clone(),
        "active_room": state.active_room.lock().clone(),
    })
}

#[tauri::command]
fn get_api_key_status() -> serde_json::Value {
    shared_api_key_status()
}

/// 重新扫描系统环境变量，并把新检测到的 Key 立即注入当前运行中的 Agent。
#[tauri::command]
async fn refresh_api_key(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    let Some(api_key) = get_shared_api_key() else {
        return Ok(shared_api_key_status());
    };

    let model_cfg = {
        let mut cfg = state.model_config.lock();
        cfg.set_shared_api_key(&api_key);
        cfg.clone()
    };
    state.pipeline.lock().await.apply_model_config(&model_cfg);
    set_health(&state.auto_health, "已自动检测到极忆共享 API Key");
    Ok(shared_api_key_status())
}

#[tauri::command]
async fn save_api_key(
    state: tauri::State<'_, AppState>,
    api_key: String,
) -> Result<serde_json::Value, String> {
    let api_key = validate_shared_api_key(&api_key)?;
    persist_shared_api_key(&api_key)?;

    let model_cfg = {
        let mut cfg = state.model_config.lock();
        cfg.set_shared_api_key(&api_key);
        cfg.clone()
    };
    state.pipeline.lock().await.apply_model_config(&model_cfg);
    state.last_seen.lock().clear();
    state.chat_seen.lock().clear();
    state.wechat_epoch.fetch_add(1, Ordering::SeqCst);
    set_health(&state.auto_health, "API Key 已配置");
    Ok(shared_api_key_status())
}

/// 切换本地直聊 / 微信好友聊天。切换后清掉所有截图增量状态，避免串会话。
#[tauri::command]
async fn set_chat_mode(
    state: tauri::State<'_, AppState>,
    mode: String,
) -> Result<serde_json::Value, String> {
    if mode != "direct" && mode != "wechat" {
        return Err(format!("未知聊天模式：{mode}"));
    }
    *state.chat_channel.lock() = mode.clone();
    *state.pending.lock() = None;
    state.last_seen.lock().clear();
    state.chat_seen.lock().clear();
    state.wechat_epoch.fetch_add(1, Ordering::SeqCst);

    if mode == "direct" {
        let direct = ensure_direct_conversation_inner(&state, None).await?;
        return Ok(serde_json::json!({
            "channel": "direct",
            "active_room": direct.key,
        }));
    }

    let next_active = {
        let convos = state.convos.lock();
        convos
            .values()
            .filter(|c| c.channel == mode)
            .max_by_key(|c| c.last_ms)
            .map(|c| c.key.clone())
    };
    *state.active_room.lock() = next_active.clone();

    {
        let mut pipe = state.pipeline.lock().await;
        if let Some(key) = next_active.as_deref() {
            pipe.memory.load_conversation_context(key);
            if let Ok(Some(meta)) = pipe.memory.log_store.get_conversation(key) {
                pipe.set_persona_by_id(&meta.persona_id);
            }
        } else {
            pipe.memory.set_focus_room(None);
        }
    }

    let mut cfg = load_config();
    cfg.chat_channel = mode.clone();
    cfg.last_active_room = next_active.clone();
    save_config(&cfg);
    Ok(serde_json::json!({
        "channel": mode,
        "active_room": next_active,
    }))
}

fn next_direct_conversation_name(convos: &HashMap<String, ConversationSummary>) -> String {
    let used: std::collections::HashSet<String> = convos
        .values()
        .filter(|c| c.channel == "direct")
        .map(|c| norm_name(&c.name))
        .collect();
    (1..)
        .map(|n| format!("新会话 {n}"))
        .find(|name| !used.contains(&norm_name(name)))
        .unwrap_or_else(|| format!("新会话 {}", used.len() + 1))
}

async fn activate_direct_conversation(
    state: &AppState,
    mut summary: ConversationSummary,
) -> Result<ConversationSummary, String> {
    summary.channel = "direct".into();
    summary.is_group = false;
    if !summary.name_custom && summary.name.trim() == "极忆 Chat" {
        summary.name = next_direct_conversation_name(&state.convos.lock());
    }

    {
        let mut pipe = state.pipeline.lock().await;
        let meta = pipe
            .memory
            .log_store
            .get_conversation(&summary.key)
            .map_err(|e| e.to_string())?;
        let wanted_persona = meta
            .as_ref()
            .map(|m| m.persona_id.clone())
            .unwrap_or_else(|| summary.persona_id.clone());
        if !pipe.set_persona_by_id(&wanted_persona) {
            pipe.set_persona_by_id(chat_agent::personality::DEFAULT_PERSONA_ID);
        }
        summary.persona_id = pipe.persona.id.clone();
        pipe.memory.load_conversation_context(&summary.key);
        pipe.memory
            .log_store
            .upsert_conversation(&summary_to_meta(&summary))
            .map_err(|e| e.to_string())?;
    }

    state
        .convos
        .lock()
        .insert(summary.key.clone(), summary.clone());
    *state.active_room.lock() = Some(summary.key.clone());
    *state.chat_channel.lock() = "direct".into();

    let mut cfg = load_config();
    cfg.chat_channel = "direct".into();
    cfg.last_active_room = Some(summary.key.clone());
    save_config(&cfg);
    Ok(summary)
}

async fn create_direct_conversation_inner(
    state: &AppState,
    persona_id: Option<String>,
) -> Result<ConversationSummary, String> {
    let now = chrono::Utc::now();
    let summary = {
        let convos = state.convos.lock();
        ConversationSummary {
            key: format!(
                "direct:{}-{}",
                now.timestamp_millis(),
                state.direct_counter.fetch_add(1, Ordering::SeqCst)
            ),
            name: next_direct_conversation_name(&convos),
            is_group: false,
            last_message: String::new(),
            last_time: now.format("%H:%M").to_string(),
            last_ms: now.timestamp_millis(),
            unread: 0,
            channel: "direct".into(),
            persona_id: persona_id
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| chat_agent::personality::DEFAULT_PERSONA_ID.into()),
            aliases: Vec::new(),
            name_custom: false,
        }
    };
    activate_direct_conversation(state, summary).await
}

/// 幂等准备本地直聊：优先复用当前/最近的直聊，没有时才创建第一个。
async fn ensure_direct_conversation_inner(
    state: &AppState,
    persona_id: Option<String>,
) -> Result<ConversationSummary, String> {
    let existing = {
        let active = state.active_room.lock().clone();
        let convos = state.convos.lock();
        active
            .as_deref()
            .and_then(|key| convos.get(key))
            .filter(|c| c.channel == "direct")
            .cloned()
            .or_else(|| {
                convos
                    .values()
                    .filter(|c| c.channel == "direct")
                    .max_by_key(|c| c.last_ms)
                    .cloned()
            })
    };
    match existing {
        Some(summary) => activate_direct_conversation(state, summary).await,
        None => create_direct_conversation_inner(state, persona_id).await,
    }
}

/// 前端进入直聊时调用；该命令幂等，不会反复制造重复会话。
#[tauri::command]
async fn ensure_direct_conversation(
    state: tauri::State<'_, AppState>,
    persona_id: Option<String>,
) -> Result<ConversationSummary, String> {
    ensure_direct_conversation_inner(&state, persona_id).await
}

/// 每次点击「新会话」都创建一个独立消息会话；人格记忆仍在 direct:shared 共享。
#[tauri::command]
async fn create_direct_conversation(
    state: tauri::State<'_, AppState>,
    persona_id: Option<String>,
) -> Result<ConversationSummary, String> {
    create_direct_conversation_inner(&state, persona_id).await
}

/// 本地直聊：前端提交输入，后端同步完成一轮思考并返回人格回复。
#[tauri::command]
async fn send_direct_message(
    state: tauri::State<'_, AppState>,
    key: String,
    text: String,
) -> Result<serde_json::Value, String> {
    ensure_api_key_configured(&state)?;
    if !key.starts_with("direct:") {
        return Err("直聊接口只接受 direct: 开头的会话".into());
    }
    let text = text.trim();
    if text.is_empty() {
        return Err("消息不能为空".into());
    }
    let now = chrono::Utc::now();
    let incoming = ChatMessage {
        id: format!(
            "direct-in-{}-{}",
            now.timestamp_millis(),
            state.direct_counter.fetch_add(1, Ordering::SeqCst)
        ),
        direction: Direction::Incoming,
        speaker_id: "user".into(),
        speaker_name: "我".into(),
        content: text.to_string(),
        timestamp: now,
        is_group: false,
        room_id: None,
        conversation_key: Some(key.clone()),
    };
    register_conversation(&state, &incoming);

    let (output, persona_id) = {
        let mut pipe = state.pipeline.lock().await;
        let meta = pipe
            .memory
            .log_store
            .get_conversation(&key)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "会话不存在".to_string())?;
        if meta.channel != "direct" {
            return Err("该会话不是本地直聊".into());
        }
        pipe.memory.load_conversation_context(&key);
        pipe.set_persona_by_id(&meta.persona_id);
        let output = pipe
            .run(TurnInput {
                incoming: incoming.clone(),
                group_context: vec![],
            })
            .await
            .map_err(|e| e.to_string())?;
        let snapshot = {
            let mut convos = state.convos.lock();
            if let Some(c) = convos.get_mut(&key) {
                c.last_message = output.reply.chars().take(60).collect();
                c.last_time = chrono::Local::now().format("%H:%M").to_string();
                c.last_ms = chrono::Utc::now().timestamp_millis();
                c.unread = 0;
                Some(c.clone())
            } else {
                None
            }
        };
        if let Some(c) = snapshot {
            let _ = pipe
                .memory
                .log_store
                .upsert_conversation(&summary_to_meta(&c));
        }
        (output, meta.persona_id)
    };

    Ok(serde_json::json!({
        "reply": output.reply,
        "trace": output.trace,
        "conversation_key": key,
        "persona_id": persona_id,
    }))
}

/// 某一会话独立切换人格，不影响其他联系人。
#[tauri::command]
async fn set_conversation_persona(
    state: tauri::State<'_, AppState>,
    key: String,
    persona_id: String,
) -> Result<String, String> {
    let mut pipe = state.pipeline.lock().await;
    let persona = pipe
        .personas
        .get(&persona_id)
        .ok_or_else(|| format!("人格不存在：{persona_id}"))?;
    let found = pipe
        .memory
        .log_store
        .set_conversation_persona(&key, &persona.id)
        .map_err(|e| e.to_string())?;
    if !found {
        return Err("会话不存在，先重新选择会话".into());
    }
    if let Some(c) = state.convos.lock().get_mut(&key) {
        c.persona_id = persona.id.clone();
    }
    if state.active_room.lock().as_deref() == Some(key.as_str()) {
        pipe.set_persona_by_id(&persona.id);
    }
    Ok(persona.id)
}

#[tauri::command]
async fn list_personas(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<chat_agent::personality::Persona>, String> {
    let pipe = state.pipeline.lock().await;
    Ok(pipe.personas.list_personas())
}

#[tauri::command]
async fn save_custom_persona(
    state: tauri::State<'_, AppState>,
    persona: chat_agent::personality::Persona,
) -> Result<chat_agent::personality::Persona, String> {
    let mut pipe = state.pipeline.lock().await;
    let saved = pipe.personas.save_persona(persona)?;
    if state.active_room.lock().is_some() && pipe.persona.id == saved.id {
        pipe.set_persona_by_id(&saved.id);
    }
    Ok(saved)
}

#[tauri::command]
async fn delete_persona(
    state: tauri::State<'_, AppState>,
    persona_id: String,
) -> Result<serde_json::Value, String> {
    let mut pipe = state.pipeline.lock().await;
    pipe.personas.delete_persona(&persona_id)?;
    let fallback = chat_agent::personality::DEFAULT_PERSONA_ID;
    let mut reassigned = 0usize;
    if let Ok(metas) = pipe.memory.log_store.load_conversations(1000) {
        for meta in metas {
            if meta.persona_id == persona_id
                && pipe
                    .memory
                    .log_store
                    .set_conversation_persona(&meta.key, fallback)
                    .unwrap_or(false)
            {
                if let Some(c) = state.convos.lock().get_mut(&meta.key) {
                    c.persona_id = fallback.into();
                }
                reassigned += 1;
            }
        }
    }
    if pipe.persona.id == persona_id {
        pipe.set_persona_by_id(fallback);
    }
    Ok(serde_json::json!({ "deleted": persona_id, "reassigned": reassigned }))
}

#[tauri::command]
fn store_status(state: tauri::State<'_, AppState>) -> serde_json::Value {
    match state.pipeline.try_lock() {
        Ok(pipe) => pipe.memory.store_status(),
        Err(_) => serde_json::json!({ "status": "pipeline_busy" }),
    }
}

/// 选择活跃会话：只有这个会话的消息进上下文并触发 Agent 思考。
#[tauri::command]
async fn select_conversation(state: tauri::State<'_, AppState>, key: String) -> Result<(), String> {
    *state.active_room.lock() = Some(key.clone());
    let mut pipe = state.pipeline.lock().await;
    let meta = pipe
        .memory
        .log_store
        .get_conversation(&key)
        .map_err(|e| e.to_string())?;
    if let Some(meta) = &meta {
        *state.chat_channel.lock() = meta.channel.clone();
        pipe.set_persona_by_id(&meta.persona_id);
    }
    // 切会话时把该会话的历史回灌进上下文，切过去就能接着聊。
    pipe.memory.load_conversation_context(&key);
    if let Some(c) = state.convos.lock().get_mut(&key) {
        c.unread = 0;
        let _ = pipe
            .memory
            .log_store
            .upsert_conversation(&summary_to_meta(c));
    }
    drop(pipe);

    // 记住活跃会话，重启后自动恢复
    let mut cfg = load_config();
    cfg.chat_channel = meta.map(|m| m.channel).unwrap_or_else(|| "wechat".into());
    cfg.last_active_room = Some(key);
    save_config(&cfg);
    Ok(())
}

/// 重命名界面会话。微信的自定义名称会保留原 OCR 名称作为搜索别名。
#[tauri::command]
async fn rename_conversation(
    state: tauri::State<'_, AppState>,
    key: String,
    name: String,
) -> Result<ConversationSummary, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("会话名称不能为空".into());
    }
    let name: String = name.chars().take(48).collect();
    let snapshot = {
        let mut convos = state.convos.lock();
        let summary = convos
            .get_mut(&key)
            .ok_or_else(|| "会话不存在".to_string())?;
        if summary.channel == "wechat"
            && !summary.name_custom
            && norm_name(&summary.name) != norm_name(&name)
            && !summary
                .aliases
                .iter()
                .any(|alias| norm_name(alias) == norm_name(&summary.name))
        {
            let previous_name = summary.name.clone();
            summary.aliases.push(previous_name);
        }
        summary.name = name;
        summary.name_custom = true;
        if summary.aliases.len() > 32 {
            let cut = summary.aliases.len() - 32;
            summary.aliases.drain(0..cut);
        }
        summary.clone()
    };

    let pipe = state.pipeline.lock().await;
    pipe.memory
        .log_store
        .upsert_conversation(&summary_to_meta(&snapshot))
        .map_err(|e| e.to_string())?;
    Ok(snapshot)
}

/// 删除界面会话。微信清精确作用域；最后一个直聊才会清共享记忆并补一个空会话。
#[tauri::command]
async fn delete_conversation(
    state: tauri::State<'_, AppState>,
    key: String,
) -> Result<serde_json::Value, String> {
    let removed = {
        let mut convos = state.convos.lock();
        convos
            .remove(&key)
            .ok_or_else(|| "会话不存在".to_string())?
    };
    let remaining_direct = state
        .convos
        .lock()
        .values()
        .filter(|c| c.channel == "direct")
        .count();
    let next_active = {
        let convos = state.convos.lock();
        let current = state.active_room.lock().clone();
        current
            .filter(|active| active != &key && convos.contains_key(active))
            .or_else(|| {
                convos
                    .values()
                    .filter(|c| c.channel == removed.channel)
                    .max_by_key(|c| c.last_ms)
                    .map(|c| c.key.clone())
            })
    };
    let clear_memory =
        removed.channel == "wechat" || (removed.channel == "direct" && remaining_direct == 0);

    let (messages_deleted, metadata_deleted) = {
        let mut pipe = state.pipeline.lock().await;
        let result = pipe
            .memory
            .log_store
            .delete_conversation(&key)
            .map_err(|e| e.to_string())?;
        if clear_memory {
            let scope = memory_scope_for_conversation(&key);
            pipe.behavior_store.replace_scope(&scope, Vec::new());
            pipe.memory.habits.replace_scope(&scope, Vec::new());
        }
        pipe.memory.context.clear();
        pipe.memory.set_focus_room(None);
        if let Some(next) = next_active.as_deref() {
            pipe.memory.load_conversation_context(next);
            if let Ok(Some(meta)) = pipe.memory.log_store.get_conversation(next) {
                pipe.set_persona_by_id(&meta.persona_id);
            }
        }
        result
    };

    let created = if removed.channel == "direct" && remaining_direct == 0 {
        Some(create_direct_conversation_inner(&state, None).await?)
    } else {
        None
    };
    let next_active = created.as_ref().map(|c| c.key.clone()).or(next_active);
    *state.active_room.lock() = next_active.clone();
    if created.is_none() {
        let mut cfg = load_config();
        cfg.chat_channel = removed.channel.clone();
        cfg.last_active_room = next_active.clone();
        save_config(&cfg);
    }

    Ok(serde_json::json!({
        "deleted": key,
        "next_active": next_active,
        "cleared_memory": clear_memory,
        "created": created.is_some(),
        "messages_deleted": messages_deleted,
        "metadata_deleted": metadata_deleted,
    }))
}

/// 清空活跃会话 —— 所有会话的消息只落库，不进上下文、不触发思考。
#[tauri::command]
async fn clear_active_conversation(state: tauri::State<'_, AppState>) -> Result<(), String> {
    *state.active_room.lock() = None;
    let mut pipe = state.pipeline.lock().await;
    pipe.memory.set_focus_room(None);
    drop(pipe);

    let mut cfg = load_config();
    cfg.last_active_room = None;
    save_config(&cfg);
    Ok(())
}

/// 主动发送一条消息（模拟 Agent 回复 / 测试管线）。
#[tauri::command]
async fn send_message(
    state: tauri::State<'_, AppState>,
    text: String,
    speaker_id: String,
    speaker_name: String,
    is_group: bool,
    room_id: Option<String>,
    trigger_thinking: Option<bool>,
) -> Result<serde_json::Value, String> {
    let now = chrono::Utc::now();
    let conv_key = if is_group {
        room_id.clone().unwrap_or_else(|| speaker_id.clone())
    } else {
        speaker_id.clone()
    };
    let msg = ChatMessage {
        id: format!("manual-{}-{}", speaker_id, now.timestamp_millis()),
        direction: Direction::Incoming,
        speaker_id,
        speaker_name,
        content: text,
        timestamp: now,
        is_group,
        room_id: room_id.clone(),
        conversation_key: Some(conv_key.clone()),
    };

    // 登记到会话列表
    register_conversation(&state, &msg);

    let do_think = trigger_thinking.unwrap_or_else(|| state.reply_mode.lock().as_str() == "auto");
    if do_think {
        ensure_api_key_configured(&state)?;
        let mut pipe = state.pipeline.lock().await;
        if let Ok(Some(meta)) = pipe.memory.log_store.get_conversation(&conv_key) {
            pipe.set_persona_by_id(&meta.persona_id);
        }
        pipe.memory.load_conversation_context(&conv_key);
        let persona_id = pipe.persona.id.clone();
        let msg_for_pipe = msg.clone();
        let output = pipe
            .run(TurnInput {
                incoming: msg_for_pipe,
                group_context: vec![],
            })
            .await
            .map_err(|e| e.to_string())?;

        // 把 Agent 回复也登记到会话列表
        let reply = ChatMessage {
            id: format!("agent-outgoing-{}", now.timestamp_millis()),
            direction: Direction::Outgoing,
            speaker_id: "self".into(),
            speaker_name: "我".into(),
            content: output.reply.clone(),
            timestamp: now,
            is_group,
            room_id: room_id.clone(),
            conversation_key: msg.conversation_key(),
        };
        // 手动补 push（因为 run() 里已经 push 过了，这里只登记会话列表）
        register_conversation(&state, &reply);

        // emit 给前端
        let handle = state.handle.lock().clone();
        if let Some(h) = handle {
            let _ = h.emit("wechat:incoming", &msg);
            let _ = h.emit(
                "agent:reply",
                &serde_json::json!({
                    "reply": output.reply,
                    "trace": output.trace,
                    "conversation_key": conv_key.clone(),
                    "persona_id": persona_id,
                }),
            );
        }

        Ok(serde_json::json!({
            "reply": output.reply,
            "triggered": true,
            "conversation_key": conv_key.clone(),
        }))
    } else {
        // 单次回复模式：先挂起，等用户点「回复一次」再真正进管线（避免重复入记忆）。
        *state.pending.lock() = Some(msg.clone());

        let handle = state.handle.lock().clone();
        if let Some(h) = handle {
            let _ = h.emit("wechat:incoming", &msg);
        }
        Ok(serde_json::json!({
            "triggered": false,
            "pending": true,
            "conversation_key": conv_key.clone(),
        }))
    }
}

/// 单次回复：对刚才挂起的那条消息跑一次完整管线。
#[tauri::command]
async fn reply_once(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    ensure_api_key_configured(&state)?;
    let pending = state.pending.lock().take();
    let Some(msg) = pending else {
        return Err("没有待回复的消息，先发一条".into());
    };
    let conv_key = msg
        .conversation_key()
        .unwrap_or_else(|| msg.speaker_id.clone());

    let mut pipe = state.pipeline.lock().await;
    if let Ok(Some(meta)) = pipe.memory.log_store.get_conversation(&conv_key) {
        pipe.set_persona_by_id(&meta.persona_id);
    }
    pipe.memory.load_conversation_context(&conv_key);
    let persona_id = pipe.persona.id.clone();
    let output = pipe
        .run(TurnInput {
            incoming: msg,
            group_context: vec![],
        })
        .await
        .map_err(|e| format!("{e}"))?;
    drop(pipe);

    let handle = state.handle.lock().clone();
    if let Some(h) = handle {
        let _ = h.emit(
            "agent:reply",
            &serde_json::json!({
                "reply": output.reply,
                "trace": output.trace,
                "conversation_key": conv_key.clone(),
                "persona_id": persona_id,
            }),
        );
    }
    Ok(serde_json::json!({
        "reply": output.reply,
        "triggered": true,
        "conversation_key": conv_key,
        "persona_id": persona_id,
    }))
}

/// 取某个会话的最近 N 条历史（给前端聊天窗口用）。
///
/// 每个界面会话只显示自己的消息；直聊的长期记忆仍由 `direct:shared` 共享。
/// 用 await 排队而不是 try_lock，避免轮询占用管线时前端只能拿到空历史。
#[tauri::command]
async fn get_room_history(
    state: tauri::State<'_, AppState>,
    key: String,
    limit: Option<usize>,
) -> Result<Vec<ChatMessage>, String> {
    let pipe = state.pipeline.lock().await;
    let limit = limit.unwrap_or(50) as i64;
    let msgs = pipe
        .memory
        .log_store
        .query_range(0, chrono::Utc::now().timestamp_millis(), Some(&key), None)
        .unwrap_or_default();
    Ok(msgs.into_iter().rev().take(limit as usize).rev().collect())
}

/// 读取当前回复模式（"auto" / "single"）。
#[tauri::command]
fn get_reply_mode(state: tauri::State<'_, AppState>) -> String {
    state.reply_mode.lock().clone()
}

/// 切换回复模式并持久化。
#[tauri::command]
fn set_reply_mode(state: tauri::State<'_, AppState>, mode: String) -> Result<String, String> {
    if mode != "auto" && mode != "single" {
        return Err(format!("未知回复模式：{mode}"));
    }
    *state.reply_mode.lock() = mode.clone();
    // 每次切到单次模式都重新装填：选择后对下一批新消息自动回复一次
    if mode == "single" {
        *state.single_armed.lock() = true;
    }
    let mut cfg = load_config();
    if cfg.reply_mode != mode {
        cfg.reply_mode = mode.clone();
        save_config(&cfg);
    }
    Ok(mode)
}

#[tauri::command]
fn pipeline_status(state: tauri::State<'_, AppState>) -> serde_json::Value {
    // 全局真实 token 消耗，两个分支都要带上
    let tokens_used = chat_agent::llm::total_tokens_used();
    match state.pipeline.try_lock() {
        Ok(pipe) => {
            let mut v = pipe.status();
            v["active_room"] = serde_json::json!(state.active_room.lock().clone());
            v["auto_health"] = serde_json::json!(state.auto_health.lock().clone());
            v
        }
        Err(_) => serde_json::json!({
            "status": "pipeline_busy",
            // 即使管线在跑，也把活跃会话带上 —— 前端启动时靠它恢复历史
            "active_room": state.active_room.lock().clone(),
            "auto_health": state.auto_health.lock().clone(),
            "total_tokens_used": tokens_used,
        }),
    }
}

#[tauri::command]
fn ping() -> &'static str {
    "pong"
}

#[tauri::command]
fn window_minimize(window: tauri::WebviewWindow) -> Result<(), String> {
    window.minimize().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_toggle_maximize(window: tauri::WebviewWindow) -> Result<(), String> {
    let maximized = window.is_maximized().map_err(|e| e.to_string())?;
    if maximized {
        window.unmaximize().map_err(|e| e.to_string())
    } else {
        window.maximize().map_err(|e| e.to_string())
    }
}

#[tauri::command]
fn window_is_maximized(window: tauri::WebviewWindow) -> Result<bool, String> {
    window.is_maximized().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_start_drag(window: tauri::WebviewWindow) -> Result<(), String> {
    window.start_dragging().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_close(window: tauri::WebviewWindow) -> Result<(), String> {
    window.close().map_err(|e| e.to_string())
}

// ===================== 测试连接 =====================

/// 统计微信目录下可读的消息库数量（新版是 ChatMsg.db，旧版是 MSG*.db）。
/// 只有能真正打开的文件才算“连得上”，避免只看到文件名却读不了。
fn count_msg_dbs(base: &std::path::Path) -> usize {
    let Ok(accounts) = std::fs::read_dir(base) else {
        return 0;
    };
    let mut n = 0;
    for acc in accounts.flatten() {
        let Ok(files) = std::fs::read_dir(acc.path().join("Msg")) else {
            continue;
        };
        for f in files.flatten() {
            let name = f.file_name().to_string_lossy().to_string();
            if name.ends_with(".db")
                && (name.starts_with("MSG") || name.starts_with("ChatMsg"))
                && std::fs::File::open(f.path()).is_ok()
            {
                n += 1;
            }
        }
    }
    n
}

// ===================== 持久化配置 =====================

/// 配置文件放在 %APPDATA%\LocalChatAgent\config.json，跨次启动保留。
fn config_path() -> std::path::PathBuf {
    let base = dirs::config_dir().unwrap_or_else(pick_data_dir);
    let dir = base.join("LocalChatAgent");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("config.json")
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct AppConfig {
    /// 上次「测试连接」识别成功的微信聊天目录，下次启动直接复用。
    wechat_dir: Option<String>,
    /// 云端模型配置（端点 / 模型名）。Key 由 JIYI_API_KEY 在运行时注入。
    model_config: ModelConfig,
    /// "auto" 自动回复 / "single" 单次回复。
    reply_mode: String,
    /// 上次选中的会话，重启后自动恢复并回灌该会话上下文。
    last_active_room: Option<String>,
    /// "direct" 本地直聊 / "wechat" 微信好友聊天。
    chat_channel: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            wechat_dir: None,
            model_config: ModelConfig::default(),
            reply_mode: "auto".into(),
            last_active_room: None,
            chat_channel: "direct".into(),
        }
    }
}

fn load_config() -> AppConfig {
    let mut cfg: AppConfig = std::fs::read_to_string(config_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    // 旧版本可能把明文 Key 写进 config.json；Key 现在只从 JIYI_API_KEY 注入。
    cfg.model_config.clear_api_keys();
    // 旧默认把 DeepSeek 端点与平台 Key 配在一起会导致 401。只迁移完全匹配的
    // 旧默认项，用户手工配置的其他端点/模型保持不动。
    if cfg.model_config.rotation_base_url.trim_end_matches('/')
        == DEFAULT_DEEPSEEK_BASE.trim_end_matches('/')
        && cfg.model_config.rotation_model == "deepseek-flash"
    {
        cfg.model_config.rotation_base_url = DEFAULT_QIANWENAI_BASE.into();
        cfg.model_config.rotation_model = "tongyi-xiaomi-analysis-flash".into();
    }
    cfg
}

fn save_config(cfg: &AppConfig) {
    let path = config_path();
    match serde_json::to_string_pretty(cfg) {
        Ok(raw) => {
            if let Err(e) = std::fs::write(&path, raw) {
                tracing::warn!("写入配置失败（{e}）：{}", path.display());
            } else {
                tracing::info!("配置已保存：{}", path.display());
            }
        }
        Err(e) => tracing::warn!("序列化配置失败：{e}"),
    }
}

/// 给定微信目录，算出连接状态。
fn wechat_state(path: &std::path::Path, remembered: bool) -> serde_json::Value {
    let n = count_msg_dbs(path);
    let modern = path
        .file_name()
        .map(|s| s.to_string_lossy().starts_with("xwechat_files"))
        .unwrap_or(false);

    let detail = if n > 0 {
        format!(
            "{}，共 {} 个消息库",
            if remembered {
                "已记住上次连接"
            } else {
                "已连接"
            },
            n
        )
    } else if modern {
        "已连接（微信 4.x 目录，读取暂未支持）".to_string()
    } else if remembered {
        "记住的目录还在，但暂时读不到消息库".to_string()
    } else {
        "目录已找到，但暂无聊天记录".to_string()
    };

    serde_json::json!({
        "label": "微信聊天目录",
        "ok": n > 0 || modern,
        "path": path.display().to_string(),
        "detail": detail,
    })
}

/// 检查微信聊天目录是否可读（优先用上次记住的目录，免去重复扫描）。
fn probe_wechat_dir() -> serde_json::Value {
    // 1) 上次连接成功的目录仍然存在 → 直接用
    if let Some(saved) = load_config().wechat_dir {
        let p = std::path::PathBuf::from(saved);
        if p.exists() {
            return wechat_state(&p, true);
        }
    }

    // 2) 没记住或已被删 → 按默认位置探测
    let docs = std::env::var("USERPROFILE")
        .map(|p| std::path::PathBuf::from(p).join("Documents"))
        .unwrap_or_default();

    let legacy = docs.join("WeChat Files");
    if count_msg_dbs(&legacy) > 0 {
        return wechat_state(&legacy, false);
    }

    // 微信 4.x 换了目录结构，能认出来但暂时读不了
    let modern = docs.join("xwechat_files");
    if modern.exists() {
        return wechat_state(&modern, false);
    }

    if legacy.exists() {
        return wechat_state(&legacy, false);
    }

    serde_json::json!({
        "label": "微信聊天目录",
        "ok": false,
        "path": legacy.display().to_string(),
        "detail": "未找到聊天记录目录，请确认微信已登录",
    })
}

/// 64x64 带 "OK" 字样的 PNG —— 只用来验证 OCR 角色「端点 + Key + 模型」可用。
/// 注意不能用 1x1 透明图：qwen-vl-ocr 要求图片宽高都大于 10 像素，否则 HTTP 400。
const PROBE_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAYAAACqaXHeAAAAAXNSR0IArs4c6QAAAARnQU1BAACxjwv8YQUAAAAJcEhZcwAAEnQAABJ0Ad5mH3gAAAHTSURBVHhe7ZeNbYQwDEYZLwMxDruwCpukSfsRHC5/GNNS2U+KPqnijvjVMdzklWMCkGoxAUi1mACkWkwAUi0mAKkWE4BUiwlAqsUEINViApBqMQFItZgApFpMAFItJgApwjpPfpoKyy1+wzV1Nr84XD+v+Fud/F7OL/0bFBERUC38vJoixgVIFR+5KYBs+nvNvrT1sQ2PCdgWN/Bd49wSQAvrd+3q57Txkqi+AOniI3wB65w2M3BkAZHw8aG2gCeKjzAFjJ/XD5K4cxGN7ySyJYuP8ARsi3fY0NX6aRe4rJKKgAeLj7AEHO1YHno90uzIngoFAUT0E8VHWALKBYyTBLYEZMWfu0WOvxWQdRAVMJMnxrGuH7c+7xSQVmj7lXYC78i1eLGA48wf14fFvGeNdw7BwsBLnwlLch6wBAQDaEvOZL74GEzQN0m5ecAT0N1sA86L0E72ZJCZB0wBgV9+Fd6Rngd8AQF6LvsSaAuX/nujXUWuC+vuPLgl4LyZWltSUfW5MSogIjcPbgr4IWvL1mq27BUBgew3An8eiAjYqYoYOqsXBQSyzmLOA1EB/xETgFSLCUCqxQQg1WICkGoxAUi1mACkWkwAUi0mAKkW5QK8/wJ+lQYyIaC66wAAAABJRU5ErkJggg==";

async fn probe_ocr(base: &str, key: &str, model: &str) -> chat_agent::error::AgentResult<String> {
    let client = chat_agent::llm::OpenAiClient::new(base, key, model);
    client.ocr(PROBE_PNG, "只回复 OK").await
}

/// 逐角色真实探测云端模型：发一条最小请求，验证「端点 + Key + 模型」都可用。
async fn probe_model_service(cfg: &ModelConfig) -> serde_json::Value {
    // 按事务重要性排序：核心回复 → 粗检索 → 路由/安全 → 轮转 → 推理 → 向量检索。
    // 最后一项是探测方式：chat / ocr / embed
    let roles: Vec<(&'static str, String, String, String, &'static str)> = vec![
        (
            "主模型 · 意图 / 记忆 / OCR",
            cfg.main_base_url.clone(),
            cfg.main_api_key.clone(),
            cfg.main_model.clone(),
            "chat",
        ),
        (
            "回复 · 消息生成",
            cfg.reply_base_url.clone(),
            cfg.reply_api_key.clone(),
            cfg.reply_model.clone(),
            "chat",
        ),
        (
            "会话识别 · 微信界面读消息",
            cfg.ocr_base_url.clone(),
            cfg.ocr_api_key.clone(),
            cfg.ocr_model.clone(),
            "ocr",
        ),
        (
            "粗检索 · 聊天片段召回",
            cfg.quick_base_url.clone(),
            cfg.quick_api_key.clone(),
            cfg.quick_model.clone(),
            "chat",
        ),
        (
            "快模型 · 路由 / 安全审核",
            cfg.fast_base_url.clone(),
            cfg.fast_api_key.clone(),
            cfg.fast_model.clone(),
            "chat",
        ),
        (
            "轮转 · 长摘要",
            cfg.rotation_base_url.clone(),
            cfg.rotation_api_key.clone(),
            cfg.rotation_model.clone(),
            "chat",
        ),
        (
            "推理 · 复杂 / 冲突",
            cfg.reasoning_base_url.clone(),
            cfg.reasoning_api_key.clone(),
            cfg.reasoning_model.clone(),
            "chat",
        ),
        (
            "向量 · 记忆检索",
            cfg.embedding_base_url.clone(),
            cfg.embedding_api_key.clone(),
            cfg.embedding_model.clone(),
            "embed",
        ),
    ];

    let mut handles = Vec::new();
    for (role, base, key, model, kind) in roles {
        handles.push(tokio::spawn(async move {
            let result = match kind {
                "embed" => probe_embedding(&base, &key, &model, 10_000)
                    .await
                    .map(|_| "已就绪".to_string()),
                "ocr" => probe_ocr(&base, &key, &model)
                    .await
                    .map(|_| "已就绪".to_string()),
                _ => probe_chat(&base, &key, &model, 10_000)
                    .await
                    .map(|_| "已就绪".to_string()),
            };
            let (ok, detail) = match result {
                Ok(d) => (true, d),
                Err(e) => (false, format!("不可用：{e}")),
            };
            serde_json::json!({
                "role": role,
                "label": model,
                "ok": ok,
                "path": base,
                "detail": detail,
            })
        }));
    }

    let mut items = Vec::new();
    for h in handles {
        if let Ok(v) = h.await {
            items.push(v);
        }
    }

    let total = items.len();
    let ready = items
        .iter()
        .filter(|i| i["ok"].as_bool().unwrap_or(false))
        .count();
    let ok = ready == total;

    tracing::info!("模型探测：{ready}/{total} 就绪");
    serde_json::json!({
        "ok": ok,
        "label": "云端模型",
        "path": "千问 DashScope + DeepSeek",
        "detail": format!("{ready}/{total} 个模型已就绪"),
        "items": items,
    })
}

/// 微信目录连上就记住，下次启动直接复用。
fn remember_wechat_dir(wechat: &serde_json::Value) {
    if !wechat["ok"].as_bool().unwrap_or(false) {
        return;
    }
    let Some(path) = wechat["path"].as_str() else {
        return;
    };
    let mut saved = load_config();
    if saved.wechat_dir.as_deref() != Some(path) {
        saved.wechat_dir = Some(path.to_string());
        save_config(&saved);
    }
}

/// 测试连接：微信聊天目录 + 各模型是否可用。
#[tauri::command]
async fn test_connections(state: tauri::State<'_, AppState>) -> Result<serde_json::Value, String> {
    let cfg = state.model_config.lock().clone();
    if cfg.main_api_key.trim().is_empty() {
        return Err(format!(
            "尚未检测到 {SHARED_API_KEY_ENV}，请确认 Windows 用户或系统环境变量"
        ));
    }
    let wechat = probe_wechat_dir();
    remember_wechat_dir(&wechat);

    let models = probe_model_service(&cfg).await;
    tracing::info!("测试连接：微信={} 模型={}", wechat["ok"], models["ok"]);
    Ok(serde_json::json!({ "wechat": wechat, "models": models }))
}

/// 启动时直接返回已记住的微信目录状态（只查本地文件，不碰网络）。
#[tauri::command]
fn wechat_status() -> serde_json::Value {
    let wechat = probe_wechat_dir();
    remember_wechat_dir(&wechat);
    wechat
}

fn register_conversation(state: &AppState, msg: &ChatMessage) {
    let key = msg
        .conversation_key()
        .unwrap_or_else(|| msg.speaker_id.clone());
    let channel = if key.starts_with("direct:") {
        "direct"
    } else {
        "wechat"
    };
    let name = if msg.is_group {
        msg.room_id
            .as_deref()
            .map(|r| r.replace("@chatroom", ""))
            .unwrap_or_else(|| msg.speaker_name.clone())
    } else if channel == "direct" {
        DEFAULT_DIRECT_CONVERSATION_NAME.into()
    } else {
        msg.speaker_name.clone()
    };
    let mut map = state.convos.lock();
    let entry = map
        .entry(key.clone())
        .or_insert_with(|| ConversationSummary {
            key: key.clone(),
            name: name.clone(),
            is_group: msg.is_group,
            last_message: String::new(),
            last_time: String::new(),
            last_ms: 0,
            unread: 0,
            channel: channel.into(),
            persona_id: chat_agent::personality::DEFAULT_PERSONA_ID.into(),
            aliases: Vec::new(),
            name_custom: false,
        });
    if !entry.name_custom && !msg.speaker_name.trim().is_empty() && channel == "wechat" {
        entry.name = msg.speaker_name.clone();
    }
    entry.last_message = msg.content.chars().take(60).collect();
    entry.last_time = msg.timestamp.format("%H:%M:%S").to_string();
    entry.last_ms = msg.timestamp.timestamp_millis();
    if msg.direction == Direction::Incoming {
        entry.unread = entry.unread.saturating_add(1);
    }
}

fn summary_to_meta(c: &ConversationSummary) -> ConversationMeta {
    ConversationMeta {
        key: c.key.clone(),
        name: c.name.clone(),
        is_group: c.is_group,
        last_message: c.last_message.clone(),
        last_time: c.last_time.clone(),
        last_time_ms: c.last_ms,
        unread: c.unread,
        source: if c.name_custom {
            "manual"
        } else if c.channel == "direct" {
            "direct"
        } else {
            "ocr"
        }
        .into(),
        channel: c.channel.clone(),
        persona_id: c.persona_id.clone(),
        aliases: c.aliases.clone(),
    }
}

// ===================== 微信自动读取 =====================

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn set_health(health: &Arc<Mutex<String>>, msg: &str) {
    let mut cur = health.lock();
    if cur.as_str() != msg {
        tracing::info!("自动读取：{msg}");
        *cur = msg.to_string();
    }
}

/// 这些会话不参与自动回复（避免回给系统账号）。
fn is_system_convo(name: &str) -> bool {
    let n = name.trim();
    [
        "文件传输助手",
        "微信团队",
        "微信支付",
        "服务通知",
        "订阅号消息",
    ]
    .iter()
    .any(|s| n.contains(s))
}

/// 判断会话是不是群聊：优先信 OCR 的 group 字段，空/不可信时用名字启发式兜底
/// （微信默认群名是「成员、成员…(人数)」）。
fn detect_group(group_flag: &str, name: &str) -> bool {
    let g = group_flag.trim();
    if g.contains("是")
        || g.contains("群聊")
        || g.eq_ignore_ascii_case("yes")
        || g.eq_ignore_ascii_case("true")
    {
        return true;
    }
    if g.contains("否")
        || g.contains("不是")
        || g.contains("个人")
        || g.eq_ignore_ascii_case("no")
        || g.eq_ignore_ascii_case("false")
    {
        return false;
    }
    // 启发式兜底：名字里有顿号，或以 (数字)/(数字) 结尾 → 大概率是群
    name.contains('、') || ends_with_count(name)
}

/// 名字是否以「(数字)」/「（数字）」结尾（群聊成员数标记）。
fn ends_with_count(name: &str) -> bool {
    let trimmed = name.trim_end_matches('）').trim_end_matches(')');
    trimmed.len() < name.len() && trimmed.ends_with(|c: char| c.is_ascii_digit())
}

fn unread_of(s: &str) -> usize {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(if s.is_empty() { 0 } else { 1 })
}

/// 列表里的预览是不是我们自己刚发出去的那条。
/// OCR 的预览会被截断（「…」），所以除完全相等外再比前 12 个字。
fn own_preview(sent: Option<&str>, preview: &str) -> bool {
    let Some(s) = sent.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let p = preview.trim();
    if p.is_empty() {
        return true;
    }
    if s == p {
        return true;
    }
    let head: String = s.chars().take(12).collect();
    !head.is_empty() && p.starts_with(&head)
}

/// 会话名归一化：转简体 + 去掉空白，用作稳定 key。
/// 云端识别同一行会话可能一会儿给「楓」一会儿给「枫」，直接拿名字当 key 会裂成两条。
fn norm_name(s: &str) -> String {
    zhconv::zhconv(s, zhconv::Variant::ZhCN)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// 一轮微信列表同步的结果。重复项在内存中立即合并，持久化合并由轮询循环择机完成。
struct ConversationSync {
    changed: Vec<(String, wechat_ocr::ConvItem)>,
    merges: Vec<(String, Vec<String>)>,
}

/// 把会话列表 OCR 结果同步进左侧列表。名称/别名归一化后相同的微信会话只保留一个主会话。
fn sync_conversations(
    convos: &Arc<Mutex<HashMap<String, ConversationSummary>>>,
    items: &[wechat_ocr::ConvItem],
    prev: &HashMap<String, wechat_ocr::ConvItem>,
) -> ConversationSync {
    let mut changed = Vec::new();
    let mut merges = Vec::new();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut map = convos.lock();
    for it in items {
        let nk = norm_name(&it.name);
        if nk.is_empty() {
            continue;
        }
        // 只匹配微信会话；名称和已保存别名都参与比较，简繁/空白差异视为同一人。
        let mut matches: Vec<(String, i64)> = map
            .iter()
            .filter(|(_, v)| v.channel == "wechat")
            .filter(|(_, v)| {
                norm_name(&v.name) == nk || v.aliases.iter().any(|a| norm_name(a) == nk)
            })
            .map(|(k, v)| (k.clone(), v.last_ms))
            .collect();
        matches.sort_by(|a, b| b.1.cmp(&a.1));
        let key = matches
            .first()
            .map(|(k, _)| k.clone())
            .unwrap_or_else(|| nk.clone());
        let duplicates: Vec<String> = matches.into_iter().skip(1).map(|(k, _)| k).collect();
        let mut carried_aliases = Vec::new();
        if !duplicates.is_empty() {
            for dup in &duplicates {
                if let Some(old) = map.remove(dup) {
                    carried_aliases.push(old.name);
                    carried_aliases.extend(old.aliases);
                }
            }
            merges.push((key.clone(), duplicates));
        }
        let is_new = match prev.get(&nk) {
            None => false, // 首次识别只登记，不把旧消息当成新消息
            Some(p) => p.preview != it.preview || (p.time != it.time && !it.time.is_empty()),
        };
        let grp = detect_group(&it.group, &it.name);
        let e = map
            .entry(key.clone())
            .or_insert_with(|| ConversationSummary {
                key: key.clone(),
                name: it.name.clone(),
                is_group: grp,
                last_message: it.preview.clone(),
                last_time: it.time.clone(),
                last_ms: now_ms,
                unread: 0,
                channel: "wechat".into(),
                persona_id: chat_agent::personality::DEFAULT_PERSONA_ID.into(),
                aliases: Vec::new(),
                name_custom: false,
            });
        // 未自定义时展示名跟随最新识别结果；自定义后只吸收 OCR 名称作发送别名。
        if e.name_custom {
            let ocr_name = it.name.trim().to_string();
            if !ocr_name.is_empty()
                && norm_name(&ocr_name) != norm_name(&e.name)
                && !e
                    .aliases
                    .iter()
                    .any(|a| norm_name(a) == norm_name(&ocr_name))
            {
                e.aliases.push(ocr_name);
            }
        } else {
            carried_aliases.push(e.name.clone());
            e.name = it.name.clone();
        }
        e.is_group = grp;
        e.last_message = it.preview.clone();
        e.channel = "wechat".into();
        if !it.time.is_empty() {
            e.last_time = it.time.clone();
        }
        e.unread = if it.unread.trim().is_empty() {
            e.unread
        } else {
            unread_of(&it.unread)
        };
        if is_new {
            e.last_ms = now_ms;
            changed.push((key, it.clone()));
        }
        for alias in carried_aliases {
            let alias = alias.trim().to_string();
            if !alias.is_empty()
                && norm_name(&alias) != norm_name(&e.name)
                && !e.aliases.iter().any(|a| norm_name(a) == norm_name(&alias))
            {
                e.aliases.push(alias);
            }
        }
        if e.aliases.len() > 32 {
            let cut = e.aliases.len() - 32;
            e.aliases.drain(0..cut);
        }
    }
    ConversationSync { changed, merges }
}

/// 每 5 秒截一次微信窗口：列表变了就 OCR → diff → 活跃会话进管线。
/// 回复只在本程序内展示，不走操作微信窗口发送那条路。
/// 自动模式：一直自动回复；单次模式：选择后只对下一批新消息自动回复一次，
/// 之后的消息只入库展示，等用户再次切到单次模式才重新装填。
#[allow(clippy::too_many_arguments)]
async fn wechat_poll_loop(
    app: tauri::AppHandle,
    pipeline: Arc<AsyncMutex<AgentPipeline>>,
    convos: Arc<Mutex<HashMap<String, ConversationSummary>>>,
    active_room: Arc<Mutex<Option<String>>>,
    reply_mode: Arc<Mutex<String>>,
    single_armed: Arc<Mutex<bool>>,
    model_config: Arc<Mutex<ModelConfig>>,
    chat_channel: Arc<Mutex<String>>,
    wechat_epoch: Arc<AtomicU64>,
    last_seen: Arc<Mutex<HashMap<String, wechat_ocr::ConvItem>>>,
    last_sent: Arc<Mutex<HashMap<String, String>>>,
    chat_seen: Arc<Mutex<HashMap<String, wechat_ocr::ChatSeenState>>>,
    auto_health: Arc<Mutex<String>>,
    // 新消息广播：轮询检测到新消息时发布，正在跑的记忆层 B 用它做防抖/中途注入。
    new_tx: tokio::sync::broadcast::Sender<ChatMessage>,
) {
    let mut last_hash: u64 = 0;
    let mut first_scan = true;
    let mut seen_epoch = wechat_epoch.load(Ordering::SeqCst);
    let mut pending_merges: Vec<(String, Vec<String>)> = Vec::new();
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

        let epoch = wechat_epoch.load(Ordering::SeqCst);
        if epoch != seen_epoch {
            seen_epoch = epoch;
            last_hash = 0;
            first_scan = true;
            pending_merges.clear();
            continue;
        }
        if chat_channel.lock().as_str() != "wechat" {
            set_health(&auto_health, "切换到微信聊天后自动读取");
            continue;
        }

        // 上一轮若因管线忙没能落库，先重试合并；否则截图哈希不变时会一直跳过。
        if !pending_merges.is_empty() {
            if let Ok(pipe) = pipeline.try_lock() {
                let mut remaining = Vec::new();
                for (primary, duplicates) in pending_merges.drain(..) {
                    match pipe
                        .memory
                        .log_store
                        .merge_conversations(&primary, &duplicates)
                    {
                        Ok(_) => {
                            tracing::info!("已合并重复微信会话：{primary} ← {}", duplicates.len())
                        }
                        Err(e) => {
                            tracing::warn!("合并重复会话失败：{e}");
                            remaining.push((primary, duplicates));
                        }
                    }
                }
                pending_merges = remaining;
            }
        }

        let cfg = model_config.lock().clone();
        if cfg.ocr_api_key.trim().is_empty() {
            set_health(&auto_health, "等待配置 API Key");
            continue;
        }

        // ① 截图左侧会话列表（阻塞 IO 放后台线程）
        let list_png = match tokio::task::spawn_blocking(|| {
            wechat_ocr::capture(wechat_ocr::LIST_CROP)
        })
        .await
        {
            Ok(Ok(png)) => {
                set_health(&auto_health, "ok");
                png
            }
            Ok(Err(e)) => {
                set_health(&auto_health, &e);
                continue;
            }
            Err(_) => continue,
        };

        // ② 像素指纹没变 → 跳过，不花 OCR 调用
        let h = hash_bytes(&list_png);
        if h == last_hash {
            continue;
        }
        last_hash = h;

        // ③ 识别会话列表
        let raw = match wechat_ocr::ocr_png(&cfg, &list_png, wechat_ocr::LIST_PROMPT).await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("会话列表识别失败：{e}");
                continue;
            }
        };
        let items = wechat_ocr::parse_convs(&raw);
        if items.is_empty() {
            tracing::warn!("会话列表识别为空，跳过本轮");
            continue;
        }
        if first_scan {
            first_scan = false;
            tracing::info!(
                "微信会话列表：首批识别 {} 条（{}）",
                items.len(),
                items
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join("、")
            );
        }

        let prev = last_seen.lock().clone();
        let sync = sync_conversations(&convos, &items, &prev);
        pending_merges.extend(sync.merges);
        for (primary, duplicates) in &pending_merges {
            let mut active = active_room.lock();
            let active_was_duplicate = active
                .as_ref()
                .map(|k| duplicates.contains(k))
                .unwrap_or(false);
            if active_was_duplicate {
                *active = Some(primary.clone());
            }
            drop(active);
            for dup in duplicates {
                last_seen.lock().remove(&norm_name(dup));
                chat_seen.lock().remove(dup);
                if let Some(sent) = last_sent.lock().remove(dup) {
                    last_sent.lock().entry(primary.clone()).or_insert(sent);
                }
            }
            if active_was_duplicate {
                if let Ok(mut pipe) = pipeline.try_lock() {
                    pipe.memory.load_conversation_context(primary);
                }
            }
        }
        let changed = sync.changed;
        *last_seen.lock() = items
            .iter()
            .map(|i| (norm_name(&i.name), i.clone()))
            .collect();
        if changed.is_empty() && pending_merges.is_empty() {
            continue;
        }
        tracing::info!(
            "微信会话列表：识别 {} 条，本轮变化 {} 条（{}）",
            items.len(),
            changed.len(),
            changed
                .iter()
                .map(|(_, c)| c.name.as_str())
                .collect::<Vec<_>>()
                .join("、")
        );

        // ④ 会话元数据落库；重复会话先补齐主会话，再迁移历史并删除重复元数据。
        if let Ok(pipe) = pipeline.try_lock() {
            let snapshot: Vec<ConversationMeta> =
                convos.lock().values().map(summary_to_meta).collect();
            for m in snapshot {
                if let Err(e) = pipe.memory.log_store.upsert_conversation(&m) {
                    tracing::warn!("写会话元数据失败：{e}");
                    break;
                }
            }
            let mut remaining = Vec::new();
            for (primary, duplicates) in pending_merges.drain(..) {
                match pipe
                    .memory
                    .log_store
                    .merge_conversations(&primary, &duplicates)
                {
                    Ok(_) => tracing::info!("已合并重复微信会话：{primary} ← {}", duplicates.len()),
                    Err(e) => {
                        tracing::warn!("合并重复会话失败：{e}");
                        remaining.push((primary, duplicates));
                    }
                }
            }
            pending_merges = remaining;
        }

        let active = active_room.lock().clone();

        for (key, item) in changed {
            if is_system_convo(&item.name) {
                continue;
            }
            // 自己刚发出去的回复又出现在列表里 → 跳过，防自回复循环
            {
                let sent = last_sent.lock().get(&key).cloned();
                if sent
                    .as_deref()
                    .map(|s| s.trim() == item.preview.trim())
                    .unwrap_or(false)
                {
                    continue;
                }
            }
            // 只处理当前选定的会话
            if active.as_deref() != Some(key.as_str()) {
                continue;
            }

            // ⑤ 二次 OCR：读右侧聊天区全文（列表预览会被截断）
            let chat_png =
                match tokio::task::spawn_blocking(|| wechat_ocr::capture(wechat_ocr::CHAT_CROP))
                    .await
                {
                    Ok(Ok(p)) => p,
                    Ok(Err(e)) => {
                        set_health(&auto_health, &e);
                        continue;
                    }
                    Err(_) => continue,
                };
            // 群聊用群专用 prompt：强制逐条读气泡上方的成员昵称（按人分开的前提）
            let is_grp = convos.lock().get(&key).map(|c| c.is_group).unwrap_or(false);
            let chat_prompt = if is_grp {
                wechat_ocr::CHAT_PROMPT_GROUP
            } else {
                wechat_ocr::CHAT_PROMPT
            };
            let chat_raw = match wechat_ocr::ocr_png(&cfg, &chat_png, chat_prompt).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("聊天区识别失败：{e}");
                    continue;
                }
            };
            let lines = wechat_ocr::parse_chat(&chat_raw);

            // ⑥ 增量去重：聊天窗口是滚动视口，上一帧尾部与当前帧前缀取最长重叠。
            // 首帧只建 baseline；相同文字连发两条也不会被折叠。
            let incoming_lines: Vec<wechat_ocr::ChatLine> = lines
                .into_iter()
                .filter(|l| l.from.trim() != "我")
                .collect();
            let current_sigs: Vec<String> = incoming_lines
                .iter()
                .map(|l| format!("{}|{}", l.from, l.text))
                .collect();
            let (was_baseline, previous_tail, fresh_sigs) = {
                let mut states = chat_seen.lock();
                let state = states.entry(key.clone()).or_default();
                let was_baseline = !state.baseline_ready;
                let previous_tail = state.lines.back().cloned();
                let fresh = wechat_ocr::advance_chat_seen(state, current_sigs.clone());
                (was_baseline, previous_tail, fresh)
            };
            if was_baseline {
                continue;
            }
            // 大幅滚动/切屏导致重叠为 0 时，advance_chat_seen 会静默重建 baseline。
            // 这一帧不能拿列表 preview 兜底，否则会把整段旧消息重新导入。
            if previous_tail
                .as_ref()
                .map(|tail| !current_sigs.contains(tail))
                .unwrap_or(!current_sigs.is_empty())
            {
                continue;
            }

            let mut fresh: Vec<wechat_ocr::ChatLine> = Vec::new();
            let mut fresh_pos = 0usize;
            for line in incoming_lines {
                if fresh_pos >= fresh_sigs.len() {
                    break;
                }
                let sig = format!("{}|{}", line.from, line.text);
                if sig == fresh_sigs[fresh_pos] {
                    fresh.push(line);
                    fresh_pos += 1;
                }
            }
            if fresh.len() > 5 {
                let cut = fresh.len() - 5;
                fresh.drain(0..cut);
            }

            // 对方可能一口气连发几条：合并成本轮一条输入，
            // 只取最后一句会丢掉前半句的情绪和上下文（哲学/情绪类问题最容易因此判错）。
            let text = if fresh.is_empty() {
                // 聊天区没识别到新的「对方」消息时用列表预览兜底，
                // 但预览如果就是自己刚发的回复（含截断前缀），不能当成对方消息。
                let sent = last_sent.lock().get(&key).cloned();
                if item.preview.is_empty() || own_preview(sent.as_deref(), &item.preview) {
                    continue;
                }
                item.preview.clone()
            } else {
                fresh
                    .iter()
                    .map(|l| l.text.trim())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
            };

            let now = chrono::Utc::now();
            // 群聊判定：会话列表同步时已写入 convos
            let is_grp = convos.lock().get(&key).map(|c| c.is_group).unwrap_or(false);
            // 群聊按人分开：每条气泡的发送者昵称（OCR 识别不到就用会话名兜底）
            let speaker_of = |l: &wechat_ocr::ChatLine| -> String {
                let f = l.from.trim();
                if !f.is_empty() && f != "对方" && f != "我" {
                    f.to_string()
                } else {
                    item.name.clone()
                }
            };

            // 回显到微信消息流（只有活跃会话会显示）；群聊每条带上发送者
            let display: Vec<(String, String)> = if fresh.is_empty() {
                vec![(item.name.clone(), text.clone())]
            } else {
                fresh
                    .iter()
                    .map(|l| (speaker_of(l), l.text.clone()))
                    .collect()
            };
            for (spk, line) in &display {
                let m = ChatMessage {
                    id: format!("ocr-{}-{}", key, now.timestamp_millis()),
                    direction: Direction::Incoming,
                    speaker_id: if is_grp { norm_name(spk) } else { key.clone() },
                    speaker_name: spk.clone(),
                    content: line.clone(),
                    timestamp: now,
                    is_group: is_grp,
                    room_id: if is_grp { Some(key.clone()) } else { None },
                    conversation_key: Some(key.clone()),
                };
                let _ = app.emit("wechat:incoming", &m);
            }

            // 进管线的那条输入：群聊把每行带上发送者前缀，模型才知道谁说了什么；
            // speaker 取最后一条的发送者（我们回应的对象）。
            let (text, spk_name) = if is_grp && !fresh.is_empty() {
                let merged = fresh
                    .iter()
                    .map(|l| format!("{}：{}", speaker_of(l), l.text.trim()))
                    .collect::<Vec<_>>()
                    .join("\n");
                let last_spk = fresh
                    .last()
                    .map(|l| speaker_of(l))
                    .unwrap_or_else(|| item.name.clone());
                (merged, last_spk)
            } else {
                (text.clone(), item.name.clone())
            };

            let msg = ChatMessage {
                id: format!("ocr-main-{}-{}", key, now.timestamp_millis()),
                direction: Direction::Incoming,
                speaker_id: if is_grp {
                    norm_name(&spk_name)
                } else {
                    key.clone()
                },
                speaker_name: spk_name.clone(),
                content: text,
                timestamp: now,
                is_group: is_grp,
                room_id: if is_grp { Some(key.clone()) } else { None },
                conversation_key: Some(key.clone()),
            };

            // ⑦ 思考 + 回复 —— 放后台任务跑，轮询循环不被阻塞：
            // 管线思考期间扫描继续，新消息经 broadcast 广播给正在跑的记忆层 B（防抖/中途注入）。
            // 自动模式：每批新消息都自动回复。
            // 单次模式：选择后只自动回复一次（标志消耗掉），之后只入库展示。
            let should_reply = {
                let mode = reply_mode.lock().clone();
                if mode == "auto" {
                    true
                } else {
                    let mut armed = single_armed.lock();
                    let was_armed = *armed;
                    *armed = false;
                    was_armed
                }
            };
            let pipe_arc = pipeline.clone();
            let task_app = app.clone();
            let task_key = key.clone();
            let task_name = item.name.clone();
            let task_sent = last_sent.clone();
            let task_convos = convos.clone();
            let task_tx = new_tx.clone();
            tauri::async_runtime::spawn(async move {
                if !should_reply {
                    tracing::info!("【{}】单次回复已用完：消息只入库展示，不回复", task_name);
                    let mut pipe = pipe_arc.lock().await;
                    pipe.memory.push(msg);
                    drop(pipe);
                    return;
                }

                // 先广播再订阅：这条触发消息不会被自己的 B 听到，但能送达
                // 「此刻正在跑」的上一轮 B（中途新消息注入）
                let _ = task_tx.send(msg.clone());

                let mut pipe = pipe_arc.lock().await;
                if let Ok(Some(meta)) = pipe.memory.log_store.get_conversation(&task_key) {
                    pipe.set_persona_by_id(&meta.persona_id);
                }
                pipe.memory.load_conversation_context(&task_key);
                let task_persona = pipe.persona.id.clone();
                pipe.set_new_msg_rx(task_tx.subscribe());
                let out = pipe
                    .run(TurnInput {
                        incoming: msg,
                        group_context: vec![],
                    })
                    .await;
                drop(pipe);
                let out = match out {
                    Ok(o) => o,
                    Err(e) => {
                        tracing::warn!("【{}】管线失败：{e}", task_name);
                        return;
                    }
                };

                // ⑧ 实际发送：打开会话 → 逐条输入发送。群发和私聊是同一个流程。
                let parts = chat_agent::models::split_reply(&out.reply);
                if parts.is_empty() {
                    tracing::warn!("【{}】回复为空，跳过", task_name);
                    return;
                }
                tracing::info!(
                    "【{}】生成回复 {} 条，开始发送到微信…",
                    task_name,
                    parts.len()
                );

                // 发送前先登记 last_sent：发送过程会截屏 OCR，防止把自己的回复当成对方新消息
                let last_part = parts.last().cloned().unwrap_or_default();
                task_sent.lock().insert(task_key.clone(), last_part.clone());

                let contact = task_name.clone();
                let send_result = tokio::task::spawn_blocking({
                    let c = contact.clone();
                    let sp = parts.clone();
                    move || -> Result<(), String> {
                        wechat_ocr::open_chat(&c)?;
                        wechat_ocr::type_messages(&sp)
                    }
                })
                .await
                .unwrap_or_else(|e| Err(format!("发送线程异常：{e}")));

                match send_result {
                    Ok(()) => {
                        tracing::info!("【{}】已发送 {} 条到微信", task_name, parts.len());
                    }
                    Err(e) => {
                        // 发送失败：记日志，回复仍在程序内展示，用户能看到模型想说什么
                        tracing::error!("【{}】微信发送失败：{e}（回复仅在程序内展示）", task_name);
                    }
                }

                // 更新会话列表（列表预览显示的是最后一条）
                {
                    let mut c = task_convos.lock();
                    if let Some(e) = c.get_mut(&task_key) {
                        e.last_message = last_part.chars().take(60).collect();
                        e.last_time = chrono::Local::now().format("%H:%M").to_string();
                        e.last_ms = chrono::Utc::now().timestamp_millis();
                        e.unread = 0;
                    }
                }
                let _ = task_app.emit(
                    "agent:reply",
                    &serde_json::json!({
                        "reply": out.reply,
                        "trace": out.trace,
                        "conversation_key": task_key,
                        "persona_id": task_persona,
                    }),
                );
            });
        }
    }
}

// ===================== 入口 =====================

/// 全部运行数据放 %LOCALAPPDATA%\LocalChatAgent\data —— 本地磁盘、跨次启动稳定保留。
///
/// 用 LocalAppData 而不是 Roaming：SQLite 的 WAL 需要本地共享内存文件，
/// Roaming 目录可能被漫游同步，会出现 disk I/O error。
/// 旧版放在系统 Temp（会被清理，不算真正的本地持久化），首次启动时把旧目录里的
/// 数据库等文件复制过来，老历史不丢。只复制不删除。
fn pick_data_dir() -> std::path::PathBuf {
    let base = dirs::data_local_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let dir = base.join("LocalChatAgent").join("data");
    let _ = std::fs::create_dir_all(&dir);

    // 旧数据来源：上一版误放 Roaming 的 data（较新），以及最早的 Temp 目录。
    let mut sources: Vec<std::path::PathBuf> = Vec::new();
    if let Some(cfg) = dirs::config_dir() {
        sources.push(cfg.join("LocalChatAgent").join("data"));
    }
    sources.push(std::env::temp_dir().join("LocalChatAgent"));

    for legacy in sources {
        if legacy == dir || !legacy.is_dir() {
            continue;
        }
        let mut moved = 0usize;
        if let Ok(entries) = std::fs::read_dir(&legacy) {
            for e in entries.flatten() {
                let from = e.path();
                if !from.is_file() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_string();
                // -shm 是进程共享内存文件，不能跨进程/跨目录复制；截图和脚本也不用带过来。
                if name.ends_with("-shm") || name.ends_with(".png") || name.ends_with(".ps1") {
                    continue;
                }
                // 主库已经在本地了，就说明迁移完成；旧 WAL 不能再反复搬（会污染新库）。
                if name.ends_with("-wal") && dir.join("conversation_log.db").exists() {
                    continue;
                }
                let to = dir.join(&name);
                if to.exists() {
                    continue;
                }
                if std::fs::copy(&from, &to).is_ok() {
                    moved += 1;
                }
            }
        }
        if moved > 0 {
            tracing::info!(
                "  已从旧目录搬迁 {} 个数据文件：{}",
                moved,
                legacy.display()
            );
        }
    }
    dir
}

/// 单实例保护：占住一个固定本地端口。已有实例在跑时绑定失败 → 本次启动直接退出，
/// 避免反复启动开出多个窗口。返回值必须存活到进程结束。
fn acquire_single_instance() -> Option<std::net::TcpListener> {
    std::net::TcpListener::bind(("127.0.0.1", 47321)).ok()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("chat_tauri=info,chat_agent=info")
            }),
        )
        .init();

    let data_dir = pick_data_dir();

    // token 累计消耗持久化：启动回灌上次的值，之后每次 API 调用累加都写回
    chat_agent::llm::init_token_persistence(data_dir.join("tokens_used.txt"));

    tracing::info!("━━━━ LocalChatAgent v3 启动 ━━━━");
    tracing::info!("  数据目录: {}", data_dir.display());
    tracing::info!("  管线: AgentPipeline v3");

    // 启动即恢复/登记微信聊天目录，下次打开不用再手动检测
    let wechat = probe_wechat_dir();
    remember_wechat_dir(&wechat);
    tracing::info!("  微信目录: {}（{}）", wechat["path"], wechat["detail"]);

    // 已经有实例在跑就安静退出，不再开第二个窗口
    let _instance_guard = match acquire_single_instance() {
        Some(g) => g,
        None => {
            tracing::info!("  已有实例在运行，本次启动退出");
            return;
        }
    };

    // 云端模型配置：config.json 只保留端点与模型名；Key 统一从 JIYI_API_KEY 注入。
    let app_cfg = load_config();
    let mut model_cfg = app_cfg.model_config.clone();
    if let Some(api_key) = get_shared_api_key() {
        model_cfg.set_shared_api_key(&api_key);
        tracing::info!("  API Key: 已从 {SHARED_API_KEY_ENV} 读取");
    } else {
        tracing::info!("  API Key: 未配置，等待首次启动引导");
    }
    // 回写空 Key，清掉旧版本留在 config.json 中的明文。
    save_config(&app_cfg);
    tracing::info!(
        "  模型: 快={} 粗检索={} 主={} 轮转={} 推理={} embed={}",
        model_cfg.fast_model,
        model_cfg.quick_model,
        model_cfg.main_model,
        model_cfg.rotation_model,
        model_cfg.reasoning_model,
        model_cfg.embedding_model
    );

    let mut pipeline = AgentPipeline::cloud(&data_dir, &model_cfg);

    // 重启后恢复上次选中的会话，并把它的历史回灌进上下文（接着上次聊）。
    // 优先用 config 里记住的；没有就退回记忆层恢复出的最近会话。
    // 启动时把上次的会话列表恢复回来（左侧栏不再是空的）
    let mut initial_convos: HashMap<String, ConversationSummary> = HashMap::new();
    let mut startup_merges: Vec<(String, Vec<String>)> = Vec::new();
    match pipeline.memory.log_store.load_conversations(200) {
        Ok(metas) => {
            for m in metas {
                // 直接会话的 key 是稳定主键，不能再按名称归一化；微信旧数据则按
                // 名称变体折叠，并把重复项交给 SQLite 迁移历史。
                let normalized = norm_name(&m.name);
                let existing_key = initial_convos
                    .iter()
                    .find(|(_, c)| {
                        c.channel == m.channel
                            && match m.channel.as_str() {
                                "wechat" => {
                                    !normalized.is_empty() && norm_name(&c.name) == normalized
                                }
                                _ => c.key == m.key,
                            }
                    })
                    .map(|(k, _)| k.clone());
                let key = existing_key.unwrap_or_else(|| m.key.clone());
                let name_custom = m.source == "manual";
                let restored_name =
                    if m.channel == "direct" && !name_custom && m.name.trim() == "极忆 Chat" {
                        next_direct_conversation_name(&initial_convos)
                    } else {
                        m.name.clone()
                    };
                let entry = ConversationSummary {
                    key: key.clone(),
                    name: restored_name,
                    is_group: m.is_group,
                    last_message: m.last_message.clone(),
                    last_time: m.last_time.clone(),
                    last_ms: m.last_time_ms,
                    unread: m.unread,
                    channel: m.channel.clone(),
                    persona_id: m.persona_id.clone(),
                    aliases: m.aliases.clone(),
                    name_custom,
                };
                if let Some(old) = initial_convos.get_mut(&key) {
                    old.unread = old.unread.saturating_add(entry.unread);
                    if entry.last_ms >= old.last_ms {
                        let aliases = std::mem::take(&mut old.aliases);
                        *old = entry.clone();
                        old.aliases.extend(aliases);
                    }
                    old.aliases.extend(entry.aliases);
                    if m.key != key {
                        startup_merges.push((key.clone(), vec![m.key.clone()]));
                    }
                } else {
                    initial_convos.insert(entry.key.clone(), entry);
                }
            }
            tracing::info!("  已恢复 {} 个会话", initial_convos.len());
        }
        Err(e) => tracing::warn!("  会话列表恢复失败（不阻断）：{e}"),
    }

    for (primary, duplicates) in &startup_merges {
        match pipeline
            .memory
            .log_store
            .merge_conversations(primary, duplicates)
        {
            Ok(Some(meta)) => {
                if let Some(c) = initial_convos.get_mut(primary) {
                    c.unread = meta.unread;
                    c.aliases = meta.aliases;
                }
                tracing::info!("  已合并旧重复会话：{primary} ← {}", duplicates.len());
            }
            Ok(None) => tracing::warn!("  重复会话主键不存在：{primary}"),
            Err(e) => tracing::warn!("  旧重复会话合并失败：{e}"),
        }
    }

    let chat_channel = if app_cfg.chat_channel == "wechat" {
        "wechat"
    } else {
        "direct"
    };
    let mut startup_active = app_cfg.last_active_room.clone().filter(|key| {
        initial_convos
            .get(key)
            .map(|c| c.channel == chat_channel)
            .unwrap_or(false)
    });
    if startup_active.is_none() {
        startup_active = initial_convos
            .values()
            .filter(|c| c.channel == chat_channel)
            .max_by_key(|c| c.last_ms)
            .map(|c| c.key.clone());
    }
    if let Some(key) = startup_active.clone() {
        pipeline.memory.load_conversation_context(&key);
        if let Some(meta) = initial_convos.get(&key) {
            pipeline.set_persona_by_id(&meta.persona_id);
        }
        tracing::info!("  已恢复活跃会话：{}", key);
    } else {
        pipeline.memory.set_focus_room(None);
    }

    let reply_mode = app_cfg.reply_mode.clone();
    let handle_holder: Arc<Mutex<Option<tauri::AppHandle>>> = Arc::new(Mutex::new(None));
    let handle_for_setup = handle_holder.clone();

    let convos: Arc<Mutex<HashMap<String, ConversationSummary>>> =
        Arc::new(Mutex::new(initial_convos));
    let last_seen: Arc<Mutex<HashMap<String, wechat_ocr::ConvItem>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let last_sent: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let chat_seen: Arc<Mutex<HashMap<String, wechat_ocr::ChatSeenState>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let auto_health: Arc<Mutex<String>> = Arc::new(Mutex::new("starting".into()));
    let chat_channel_state = Arc::new(Mutex::new(chat_channel.to_string()));
    let wechat_epoch_state = Arc::new(AtomicU64::new(0));
    let direct_counter_state = Arc::new(AtomicU64::new(0));

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .manage(AppState {
            pipeline: Arc::new(AsyncMutex::new(pipeline)),
            handle: handle_holder,
            active_room: Arc::new(Mutex::new(startup_active)),
            convos: convos.clone(),
            model_config: Arc::new(Mutex::new(model_cfg)),
            reply_mode: Arc::new(Mutex::new(reply_mode.clone())),
            // 启动时若上次就停在单次模式，视为「已选择」状态：下一批新消息回复一次
            single_armed: Arc::new(Mutex::new(reply_mode == "single")),
            pending: Arc::new(Mutex::new(None)),
            last_seen: last_seen.clone(),
            last_sent: last_sent.clone(),
            chat_seen: chat_seen.clone(),
            chat_channel: chat_channel_state.clone(),
            wechat_epoch: wechat_epoch_state.clone(),
            direct_counter: direct_counter_state.clone(),
            auto_health: auto_health.clone(),
        })
        .setup(move |app| {
            *handle_for_setup.lock() = Some(app.handle().clone());
            tracing::info!("  AppHandle 已注入");

            // WebView2 的 data 目录放到系统 Temp（避开 cargo tauri dev 的文件监听）
            let webview_dir = std::env::temp_dir().join("LocalChatAgentWebView");
            std::fs::create_dir_all(&webview_dir)
                .unwrap_or_else(|_| tracing::warn!("WebView dir 创建失败，降级默认"));

            tauri::WebviewWindowBuilder::new(
                app.handle(),
                "main",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title("极忆 Chat")
            .inner_size(1280.0, 800.0)
            .min_inner_size(960.0, 640.0)
            .resizable(true)
            .decorations(false)
            .data_directory(webview_dir.clone())
            .build()
            .map_err(|e| format!("窗口创建失败: {e}"))?;

            // 微信自动读取：每 5 秒截一次窗口，变了就识别 → 思考 → 自动回复
            let st = app.state::<AppState>();
            let poll_app = app.handle().clone();
            let poll_pipeline = st.pipeline.clone();
            let poll_convos = st.convos.clone();
            let poll_active = st.active_room.clone();
            let poll_mode = st.reply_mode.clone();
            let poll_armed = st.single_armed.clone();
            let poll_cfg = st.model_config.clone();
            let poll_seen = st.last_seen.clone();
            let poll_sent = st.last_sent.clone();
            let poll_chat = st.chat_seen.clone();
            let poll_channel = st.chat_channel.clone();
            let poll_epoch = st.wechat_epoch.clone();
            let poll_health = st.auto_health.clone();
            let (new_tx, _) = tokio::sync::broadcast::channel::<ChatMessage>(32);
            tauri::async_runtime::spawn(wechat_poll_loop(
                poll_app,
                poll_pipeline,
                poll_convos,
                poll_active,
                poll_mode,
                poll_armed,
                poll_cfg,
                poll_channel,
                poll_epoch,
                poll_seen,
                poll_sent,
                poll_chat,
                poll_health,
                new_tx,
            ));
            tracing::info!("  微信自动读取已启动（5 秒轮询）");

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_conversations,
            select_conversation,
            clear_active_conversation,
            send_message,
            get_room_history,
            reply_once,
            get_chat_state,
            set_chat_mode,
            ensure_direct_conversation,
            create_direct_conversation,
            rename_conversation,
            delete_conversation,
            send_direct_message,
            set_conversation_persona,
            list_personas,
            save_custom_persona,
            delete_persona,
            get_api_key_status,
            refresh_api_key,
            save_api_key,
            store_status,
            get_reply_mode,
            set_reply_mode,
            pipeline_status,
            test_connections,
            wechat_status,
            ping,
            window_minimize,
            window_toggle_maximize,
            window_is_maximized,
            window_start_drag,
            window_close,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn main() {
    run();
}
