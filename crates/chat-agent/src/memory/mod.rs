//! 记忆层 —— 聊天场景下的简化版分层记忆。
//!
//! 五层（从轻到重）：
//!   1. [`ContextBuffer`]      —— 近期上下文（环形缓冲 + 轮转）
//!   2. [`ConversationLogStore`] —— SQLite 持久化追加（独立写事务 + timestamp）
//!   3. [`SessionSummarizer`]   —— 上下文超限时自动摘要压缩
//!   4. [`PreferenceStore`]     —— 用户偏好/习惯（跨会话持久化，JSON 文件）
//!   5. [`FactStore`]           —— 长期事实记忆（全局持久化，JSON 文件）
//!
//! 与 LocalDevAgent 的关系：
//!   - 借鉴 AuditRepository 的 "独立写事务 + created_at" 追加模式 → ConversationLogStore
//!   - 借鉴 Context 直接 append 并带 timestamp → MemoryLayer::push 自动补 timestamp
//!   - 砍掉 Qdrant 向量库 / 五分区 / 任务树 —— 聊天场景不需要
//!   - 砍掉哈希链审计（聊天场景不需要 trace_id）

pub mod behavior_store;
pub mod context;
pub mod conversation_log;
pub mod facts;
pub mod habits;
pub mod preferences;
pub mod scoring;
pub mod summarizer;

pub use behavior_store::BehaviorStore;
pub use context::{ContextBuffer, RotationPolicy};
pub use conversation_log::{ConversationLogStore, ConversationMeta};
pub use facts::FactStore;
pub use habits::{habit_line, UserHabit, UserHabitStore};
pub use preferences::PreferenceStore;
pub use scoring::{extract_topics, merge_topics, period_text, rule_importance, topics_hit};
pub use summarizer::SessionSummarizer;

use crate::types::{ChatMessage, MemoryRecall, Scene};
use chrono::Utc;

/// 所有本地直聊共用同一个记忆作用域；界面会话 key 仍保留在消息日志中。
pub const DIRECT_MEMORY_SCOPE: &str = "direct:shared";

/// 把界面会话 key 映射为记忆作用域。微信会话保持精确隔离。
pub fn memory_scope_for_conversation(key: &str) -> String {
    if key.starts_with("direct:") {
        DIRECT_MEMORY_SCOPE.to_string()
    } else {
        key.to_string()
    }
}

/// 一条消息所属的记忆作用域。
pub fn memory_scope_for_message(msg: &ChatMessage) -> String {
    msg.conversation_key()
        .map(|key| memory_scope_for_conversation(&key))
        .unwrap_or_else(|| format!("legacy:{}", msg.speaker_id))
}

/// 记忆层统一入口 —— 供 Pipeline 每轮 push / assemble。
pub struct MemoryLayer {
    pub context: ContextBuffer,
    pub log_store: ConversationLogStore,
    pub preferences: PreferenceStore,
    pub facts: FactStore,
    /// 用户习惯（生病/喜好/习惯），轮转时提取，user_habits.json 持久化。
    pub habits: UserHabitStore,
    pub summarizer: SessionSummarizer,
    /// 当前记忆作用域。直聊统一为 `direct:shared`，微信保持会话精确隔离。
    pub focus_room: Option<String>,
    /// 最近已落库的消息 id（容量 256），用于防止「思考期间实时记录 + 该消息自己那轮 run」重复落库。
    recorded_ids: std::collections::VecDeque<String>,
}

impl MemoryLayer {
    pub fn new(data_dir: impl AsRef<std::path::Path>) -> Self {
        let dir = data_dir.as_ref().to_path_buf();
        let log_store =
            ConversationLogStore::new(dir.join("conversation_log.db")).unwrap_or_else(|e| {
                tracing::error!("ConversationLogStore 初始化失败：{}。降级为内存数据库。", e);
                // 上面 ConversationLogStore 已经带 fallback 了，这里实际上不会走到
                panic!("ConversationLogStore 初始化失败: {}", e);
            });

        let mut this = Self {
            context: ContextBuffer::new(32_768, 256, RotationPolicy::default()),
            log_store,
            preferences: PreferenceStore::new(dir.join("preferences.json")),
            facts: FactStore::new(dir.join("facts.json")),
            habits: UserHabitStore::new(dir.join("user_habits.json")),
            summarizer: SessionSummarizer::new(),
            focus_room: None,
            recorded_ids: std::collections::VecDeque::new(),
        };
        let _ = this.recover();
        this
    }

    /// 切换记忆作用域；直接传入直聊界面 key 时也会自动归一到共享作用域。
    pub fn set_focus_room(&mut self, key: Option<String>) {
        self.focus_room = key.map(|key| memory_scope_for_conversation(&key));
    }

    /// 切到某个会话并从 SQLite 回灌它的最近历史（切换会话 / 重启后用）。
    ///
    /// 只重灌内存上下文，不重复写库；这样切过去就能接着聊，不会串到别的会话。
    pub fn load_conversation_context(&mut self, key: &str) {
        let scope = memory_scope_for_conversation(key);
        if self.focus_room.as_deref() == Some(scope.as_str()) && !self.context.is_empty() {
            return;
        }
        self.focus_room = Some(scope.clone());
        self.context.clear();
        match self.log_store.recent_for_memory_scope(&scope, 60) {
            Ok(msgs) => {
                for m in &msgs {
                    self.context.push(m.clone());
                }
                tracing::info!("会话上下文回灌：{} 条（会话={}）", msgs.len(), scope);
            }
            Err(e) => tracing::warn!("会话上下文回灌失败（{scope}）：{e}"),
        }
    }

    fn in_focus(&self, msg: &ChatMessage) -> bool {
        match &self.focus_room {
            None => true,
            Some(want) => memory_scope_for_message(msg) == want.as_str(),
        }
    }

    /// 进程重启恢复：从 SQLite 拉最近 N 条回灌 ContextBuffer。
    /// 只回灌当前活跃会话（focus 未设置时取最近一条消息所属会话）。
    fn recover(&mut self) {
        // ContextBuffer 32k ≈ 约 150-200 条中文消息
        match self.log_store.recover_recent(300) {
            Ok(messages) => {
                if self.focus_room.is_none() {
                    self.focus_room = messages.last().map(memory_scope_for_message);
                }
                let mut count = 0;
                for msg in messages {
                    if self.in_focus(&msg) {
                        self.context.push(msg);
                        count += 1;
                    }
                }
                if count > 0 {
                    tracing::info!(
                        "记忆层恢复：从 conversation_log.db 回灌 {} 条消息（会话={:?}）",
                        count,
                        self.focus_room
                    );
                }
            }
            Err(e) => {
                tracing::warn!("记忆层恢复失败（不阻断）：{}", e);
            }
        }
    }

    /// 写入一条新消息 —— 同时写 ContextBuffer（内存）+ ConversationLogStore（SQLite）。
    /// 自动补齐 timestamp（Utc::now()）。
    /// 只有活跃会话的消息进上下文，其他会话只落库（source 标记来源）。
    pub fn push(&mut self, msg: ChatMessage) {
        self.push_external(msg, "agent");
    }

    /// 按来源写入（ocr / manual / agent）。非活跃会话只写 SQLite。
    pub fn push_external(&mut self, mut msg: ChatMessage, source: &str) {
        // 1. 补齐 timestamp
        if msg.timestamp.timestamp() == 0 {
            msg.timestamp = Utc::now();
        }
        // 2. 活跃会话才进内存（快速，永远成功）
        if self.in_focus(&msg) {
            self.context.push(msg.clone());
        }
        // 3. 再写 SQLite（独立事务，失败不阻断）
        if let Err(e) = self.log_store.append_with_source(&mut msg, source, None) {
            tracing::warn!("ConversationLog append 失败（fail-open）：{}", e);
        }
        // 4. 登记已落库 id（防重复：思考期间实时记录过的消息，自己那轮 run 不再重复写）
        self.recorded_ids.push_back(msg.id.clone());
        while self.recorded_ids.len() > 256 {
            self.recorded_ids.pop_front();
        }
    }

    /// 这条消息是否已经落库过（实时记录去重用）。
    pub fn already_recorded(&self, id: &str) -> bool {
        self.recorded_ids.iter().any(|x| x == id)
    }

    /// 批量 push —— SQLite 层一次事务。
    pub fn push_batch(&mut self, mut messages: Vec<ChatMessage>) {
        for msg in &mut messages {
            if msg.timestamp.timestamp() == 0 {
                msg.timestamp = Utc::now();
            }
            if self.in_focus(msg) {
                self.context.push(msg.clone());
            }
        }
        if let Err(e) = self.log_store.append_batch(&mut messages) {
            tracing::warn!("ConversationLog append_batch 失败（fail-open）：{}", e);
        }
    }

    /// 触发上下文轮转（窗口超限时调用）—— 返回 BehaviorEntry 列表（新格式）。
    pub fn maybe_rotate(&mut self) -> Option<Vec<crate::types::BehaviorEntry>> {
        if self.context.needs_rotation() {
            let old = self.context.rotate_out();
            let entries = SessionSummarizer::roll_to_entries(&old);
            let formatted = SessionSummarizer::entries_to_prompt(&entries, 50);
            self.context.set_rolling_summary(formatted);
            Some(entries)
        } else {
            None
        }
    }

    /// 按路由指令装配本轮 prompt 的记忆片段（旧接口，v3 不再用）。
    pub fn assemble(&self, target_speaker: &str, scene: Scene) -> MemoryRecall {
        let ctx = self.context.recent();
        let facts = match scene {
            Scene::DeepTopic | Scene::Emotional | Scene::Conflict => {
                self.facts.search(target_speaker, 8)
            }
            _ => self.facts.search(target_speaker, 3),
        };
        let entries: Vec<crate::types::BehaviorEntry> = vec![];

        MemoryRecall {
            behavior_records: entries.clone(),
            quick_context: ctx,
            long_term_facts: facts,
            rolling_entries: entries,
            group_dedup_hints: vec![],
        }
    }

    /// 调试接口：返回 SQLite 层状态。
    pub fn store_status(&self) -> serde_json::Value {
        let total = self.log_store.total_count().unwrap_or(0);
        let ranges = self.log_store.room_counts().unwrap_or_default();
        let tr = self.log_store.time_range().unwrap_or(None);
        serde_json::json!({
            "conversation_log_total": total,
            "by_room": ranges,
            "time_range": tr.map(|(a, b)| format!("{} ~ {}", a, b)),
            "context_len": self.context.len(),
            "current_tokens": self.context.current_tokens(),
            "focus_room": self.focus_room,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::memory_scope_for_conversation;

    #[test]
    fn direct_conversations_share_one_memory_scope() {
        assert_eq!(
            memory_scope_for_conversation("direct:main"),
            "direct:shared"
        );
        assert_eq!(
            memory_scope_for_conversation("direct:old-42"),
            "direct:shared"
        );
    }

    #[test]
    fn wechat_conversations_keep_their_exact_scope() {
        assert_eq!(memory_scope_for_conversation("wxid_alice"), "wxid_alice");
        assert_eq!(
            memory_scope_for_conversation("group@chatroom"),
            "group@chatroom"
        );
    }
}
