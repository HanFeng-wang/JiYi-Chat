//! 近期上下文缓冲 + 轮转 —— 32k 窗口模型的核心。
//!
//! 工作方式：
//!   - 每条 ChatMessage 入队，记录估算 token。
//!   - 累计 token 超 `compress_ratio` 时触发摘要压缩（见 summarizer）。
//!   - 累计 token 超 `rotate_ratio`（默认 85%）时触发一次轮转：旧消息整体移出，
//!     生成一份 rolling_summary 作为上下文头，窗口恢复干净。
//!   - 轮转不是每轮任务结束都做，只有真的占到 85% 才做一次。
//!   - 类似 LocalDevAgent 的 Session Rotation 机制，但简化为文件级压缩，
//!     不再有五分区/任务树等概念。

use crate::types::ChatMessage;
use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use std::collections::VecDeque;
use std::sync::Arc;

/// 轮转策略。
#[derive(Debug, Clone)]
pub struct RotationPolicy {
    /// 压缩触发阈值（token 占 context_window 的比例，默认 0.75）。
    pub compress_ratio: f32,
    /// 强制轮转阈值（默认 0.85，即占用超过 85% 才轮转一次）。
    pub rotate_ratio: f32,
    /// 轮转完成后至少保留的最近消息条数（原文不压缩）。
    pub keep_recent_messages: usize,
}

impl Default for RotationPolicy {
    fn default() -> Self {
        Self {
            compress_ratio: 0.75,
            rotate_ratio: 0.85,
            keep_recent_messages: 20,
        }
    }
}

/// 近期上下文缓冲。
#[derive(Clone)]
pub struct ContextBuffer {
    inner: Arc<RwLock<BufferInner>>,
    pub context_window: u32,
    pub max_chars_per_msg: usize,
    pub policy: RotationPolicy,
}

#[derive(Default)]
struct BufferInner {
    queue: VecDeque<ChatMessage>,
    token_estimate: usize,
    rolling_summary: Option<String>,
}

impl ContextBuffer {
    pub fn new(context_window: u32, max_chars_per_msg: usize, policy: RotationPolicy) -> Self {
        Self {
            inner: Arc::new(RwLock::new(BufferInner::default())),
            context_window,
            max_chars_per_msg,
            policy,
        }
    }

    /// 粗略 token 估算：中文每字 ≈ 1.5 token，英文每 4 字符 ≈ 1 token。
    pub fn estimate_tokens(text: &str) -> usize {
        let mut cn = 0usize;
        let mut other = 0usize;
        for ch in text.chars() {
            if (ch as u32) > 0x7F {
                cn += 1;
            } else {
                other += 1;
            }
        }
        ((cn as f64 * 1.5) + (other as f64 / 4.0)) as usize
    }

    /// 入队一条消息。自动截断超长内容。
    pub fn push(&self, mut msg: ChatMessage) {
        if msg.content.chars().count() > self.max_chars_per_msg {
            let clipped: String = msg.content.chars().take(self.max_chars_per_msg).collect();
            msg.content = clipped + "…";
        }
        let tokens = Self::estimate_tokens(&msg.content);
        let mut inner = self.inner.write();
        inner.token_estimate += tokens;
        inner.queue.push_back(msg);

        // 软上限保护：单条消息超过窗口 50% 直接丢弃最早的用户消息，避免一进来就占满。
        let window_half = (self.context_window as usize) / 2;
        while inner.token_estimate > window_half * 2 {
            if let Some(old) = inner.queue.pop_front() {
                inner.token_estimate = inner
                    .token_estimate
                    .saturating_sub(Self::estimate_tokens(&old.content));
            } else {
                break;
            }
        }
    }

    /// 按会话范围入队：`room` 为 None 时全收；否则只有属于该会话的消息才进上下文。
    /// 返回是否真的进了上下文（false 表示只该落 SQLite）。
    pub fn push_scoped(&self, msg: ChatMessage, room: Option<&str>) -> bool {
        let belongs = match room {
            None => true,
            Some(want) => msg.conversation_key().as_deref() == Some(want),
        };
        if belongs {
            self.push(msg);
        }
        belongs
    }

    /// 当前估算 token。
    pub fn current_tokens(&self) -> usize {
        self.inner.read().token_estimate
    }

    /// 是否需要触发轮转（token 达到轮转阈值，默认 85%）。
    pub fn needs_rotation(&self) -> bool {
        let inner = self.inner.read();
        let threshold = (self.context_window as f32 * self.policy.rotate_ratio) as usize;
        inner.token_estimate >= threshold
    }

    /// 当前上下文占用（0.0 ~ 1.0），用于状态展示与轮转判断说明。
    pub fn usage_ratio(&self) -> f32 {
        if self.context_window == 0 {
            return 0.0;
        }
        self.current_tokens() as f32 / self.context_window as f32
    }

    /// 是否需要触发压缩（token 达到压缩阈值但还没到轮转）。
    pub fn needs_compression(&self) -> bool {
        let inner = self.inner.read();
        let threshold = (self.context_window as f32 * self.policy.compress_ratio) as usize;
        inner.token_estimate >= threshold
            && inner.token_estimate
                < (self.context_window as f32 * self.policy.rotate_ratio) as usize
    }

    /// 执行轮转：把超出 keep_recent 的旧消息整体移出，返回它们供上层摘要。
    pub fn rotate_out(&self) -> Vec<ChatMessage> {
        let mut inner = self.inner.write();
        let keep = self.policy.keep_recent_messages;
        if inner.queue.len() <= keep {
            return vec![];
        }
        let drain_count = inner.queue.len() - keep;
        let drained: Vec<ChatMessage> = inner.queue.drain(..drain_count).collect();
        inner.token_estimate = inner
            .queue
            .iter()
            .map(|m| Self::estimate_tokens(&m.content))
            .sum();
        drained
    }

    pub fn set_rolling_summary(&self, summary: String) {
        self.inner.write().rolling_summary = Some(summary);
    }

    /// 清空上下文（切换会话时重新回灌用）。
    pub fn clear(&self) {
        let mut inner = self.inner.write();
        inner.queue.clear();
        inner.token_estimate = 0;
        inner.rolling_summary = None;
    }

    pub fn rolling_summary(&self) -> Option<String> {
        self.inner.read().rolling_summary.clone()
    }

    /// 装配进 prompt 的近期消息视图（只读）。
    pub fn recent(&self) -> Vec<ChatMessage> {
        self.inner.read().queue.iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.inner.read().queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.read().queue.is_empty()
    }

    pub fn last_timestamp(&self) -> Option<DateTime<Utc>> {
        self.inner.read().queue.back().map(|m| m.timestamp)
    }
}
