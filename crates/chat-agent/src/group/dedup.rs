//! 群聊去重 —— "谁在群里说过什么"的短期记录。
//!
//! 核心问题：群聊里多人一起聊，Agent 接收到某条消息准备回复时，
//! 可能上一句已经有人说过一模一样的内容了。必须避免重复。
//!
//! 方案：维护一个 (speaker_id, content_hash) 的滑动窗口，
//! 装配进 prompt 时告诉模型"哪些点已经被哪些人说过"。

use crate::types::ChatMessage;
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};

const DEDUP_WINDOW: usize = 50; // 每个群保留最近 50 条做去重参考

#[derive(Debug, Clone)]
pub struct DedupHint {
    /// 已经被某人说过的内容（简短摘要）。
    pub topic: String,
    pub said_by: String, // speaker_name
    pub speaker_id: String,
}

/// 群聊去重器（每个群一个实例）。
#[derive(Debug)]
pub struct GroupDedup {
    /// room_id → 滑动窗口。
    windows: std::collections::HashMap<String, VecDeque<(u64, String, String)>>,
}

impl GroupDedup {
    pub fn new() -> Self {
        Self {
            windows: std::collections::HashMap::new(),
        }
    }

    fn hash(text: &str) -> u64 {
        // 简单规范化 + hash：去空格/标点/降大小写
        let norm: String = text
            .chars()
            .filter(|c| {
                !c.is_whitespace()
                    && !matches!(
                        c,
                        '，' | ',' | '。' | '.' | '！' | '!' | '？' | '?' | '~' | '～'
                    )
            })
            .collect::<String>()
            .to_lowercase();
        let mut hasher = DefaultHasher::new();
        norm.hash(&mut hasher);
        hasher.finish()
    }

    /// 记录一条消息进窗口。
    pub fn observe(&mut self, msg: &ChatMessage) {
        if msg.room_id.is_none() {
            return;
        }
        let room = msg.room_id.clone().unwrap();
        let h = Self::hash(&msg.content);
        let entry = (h, msg.speaker_name.clone(), msg.speaker_id.clone());
        let window = self.windows.entry(room).or_default();
        window.push_back(entry);
        while window.len() > DEDUP_WINDOW {
            window.pop_front();
        }
    }

    /// 检查当前内容是否已经在本群最近窗口中出现过。
    /// 返回已经说过的人（用于 dedup_hints 注入 prompt）。
    pub fn check(&self, room_id: &str, content: &str) -> Option<DedupHint> {
        let h = Self::hash(content);
        let window = self.windows.get(room_id)?;
        let (_, name, sid) = window.iter().find(|(hh, _, _)| *hh == h)?;
        Some(DedupHint {
            topic: content.chars().take(30).collect(),
            said_by: name.clone(),
            speaker_id: sid.clone(),
        })
    }

    /// 生成本轮 prompt 的 dedup hints（"本群最近说过的话题：…"）。
    pub fn build_hints(&self, room_id: &str, limit: usize) -> Vec<DedupHint> {
        let Some(window) = self.windows.get(room_id) else {
            return vec![];
        };
        // 取最近 N 条，按 hash 去重
        let mut seen = std::collections::HashSet::new();
        let mut hints = vec![];
        for (h, name, sid) in window.iter().rev() {
            if seen.insert(h) {
                hints.push(DedupHint {
                    topic: String::new(), // 简化：不存原文
                    said_by: name.clone(),
                    speaker_id: sid.clone(),
                });
            }
            if hints.len() >= limit {
                break;
            }
        }
        hints
    }
}

impl Default for GroupDedup {
    fn default() -> Self {
        Self::new()
    }
}
