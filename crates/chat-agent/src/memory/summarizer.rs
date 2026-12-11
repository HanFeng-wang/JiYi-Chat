//! 轮转压缩 —— 输出 BehaviorEntry 列表（5 字段固定格式）。
//!
//! 之前版本：压缩成一段文字摘要 → 丢进 rolling_summary
//! 现在：   压缩成一条条 BehaviorEntry（时间 + 对象 + 事件 + 行为类型 + 反应结果）
//!         → 丢进 rolling_entries，作为 prompt 头部"已知事实"注入
//!
//! 对模型 A（RecallModel）来说：
//!   输入：当前消息 + 意图 + 行为记录列表
//!   任务：从行为记录里找相关条目 → 输出带状态的 recall
//!
//! 这里的 summarizer 也换成两层：
//!   - roll_to_entries()  → 轮转时把旧消息压成 BehaviorEntry 列表
//!   - entries_to_prompt()→ 把 BehaviorEntry 列表格式化成 prompt 头部文本
//!   - 模型未配置时走 fallback（规则式启发式识别行为类型）

use crate::types::{ActionType, BehaviorEntry, ChatMessage, Direction};
use chrono::{DateTime, Duration, Utc};

pub struct SessionSummarizer;

impl SessionSummarizer {
    pub fn new() -> Self {
        Self
    }

    /// 把一组连续的对话压成 BehaviorEntry 列表。
    /// 每条 BehaviorEntry 覆盖"对方说什么 + Agent 怎么回 + 后续反应"。
    ///
    /// 简化启发式 fallback（模型未配置时用）：
    ///   - 遍历 incoming/outgoing 对
    ///   - 找最后一个 incoming 作为 outcome（对方后续说了什么）
    ///   - 根据 incoming 的情绪和 outgoing 的语气推断 action_type
    pub fn roll_to_entries(messages: &[ChatMessage]) -> Vec<BehaviorEntry> {
        if messages.is_empty() {
            return vec![];
        }

        let mut out = vec![];
        let mut i = 0;
        while i < messages.len() {
            let msg = &messages[i];
            if msg.direction != Direction::Incoming {
                i += 1;
                continue;
            }

            // 找下一条 outgoing（Agent 的回复）
            let agent_reply = messages
                .iter()
                .skip(i + 1)
                .find(|m| m.direction == Direction::Outgoing);

            let incoming = msg.clone();
            let outgoing = agent_reply.cloned();

            // outcome = incoming 之后、outgoing 之后、对方说的第一条消息（对方反馈）
            let outcome_text = Self::find_outcome(messages, i);

            let action_type = Self::infer_action_type(&incoming, outgoing.as_ref());

            let entry = BehaviorEntry {
                time: incoming.timestamp,
                scope: incoming.conversation_key().unwrap_or_default(),
                // 按「人」存（speaker_id），不挂群名/会话名，群改名不丢记忆
                target: incoming.speaker_id.clone(),
                trigger: Self::extract_trigger(&incoming.content),
                action_type,
                outcome: outcome_text,
                // 时间段式新字段（方案 3.2）：规则版给初值，轮转全量再整理时由 LLM 重写
                period: crate::memory::period_text(incoming.timestamp, Utc::now()),
                importance: crate::memory::rule_importance("", &incoming.content),
                topics: crate::memory::extract_topics(&incoming.content),
                seen_count: 1,
            };
            out.push(entry);

            // 跳到下一条 incoming 之前
            if let Some(reply) = agent_reply {
                // 找到 reply 之后的下一个 incoming（如果有的话）
                let reply_idx = messages.iter().position(|m| m.id == reply.id).unwrap_or(i);
                i = reply_idx + 1;
            } else {
                i += 1;
            }
        }

        // 按时间排序（理论上已经是，但稳妥一下）
        out.sort_by(|a, b| a.time.cmp(&b.time));
        out
    }

    fn find_outcome(messages: &[ChatMessage], incoming_idx: usize) -> String {
        // 找 incoming_idx 之后的第一条 outgoing，再找 outgoing 之后的第一条 incoming
        if let Some(reply_idx) = messages
            .iter()
            .skip(incoming_idx + 1)
            .position(|m| m.direction == Direction::Outgoing)
        {
            let absolute_reply_idx = incoming_idx + 1 + reply_idx;
            let after_reply = messages
                .iter()
                .skip(absolute_reply_idx + 1)
                .find(|m| m.direction == Direction::Incoming);
            match after_reply {
                Some(m) => truncate(&m.content, 80),
                None => "(对方无后续，Agent 回复后对话停止)".into(),
            }
        } else {
            "(Agent 未回复，跳过)".into()
        }
    }

    fn extract_trigger(content: &str) -> String {
        // 抓对方说话里的核心事件：第一句 / 关键短语
        let first_sentence = content
            .split(['。', '！', '？', '.', '!', '?', '\n'])
            .next()
            .unwrap_or(content);
        truncate(first_sentence, 40)
    }

    /// 根据 incoming 情绪 + outgoing 语气推断 Agent 行为类型。
    /// 纯规则，模型 A 未配置时用。
    fn infer_action_type(incoming: &ChatMessage, outgoing: Option<&ChatMessage>) -> ActionType {
        // 群公告直接 Skip
        if incoming.is_group {
            let t = incoming.content.to_lowercase();
            if t.contains("@所有人")
                || t.contains("通知")
                || t.contains("公告")
                || t.contains("大家")
            {
                return ActionType::Skip;
            }
        }

        // incoming 情绪分析（规则）
        let low = incoming.content.to_lowercase();
        let is_sad = low.contains("累")
            || low.contains("烦")
            || low.contains("难过")
            || low.contains("emo")
            || low.contains("压力")
            || low.contains("崩");
        let is_conflict = low.contains("烦不烦")
            || low.contains("闭嘴")
            || low.contains("有病")
            || low.contains("算了")
            || low.contains("随便你");
        let is_plan = low.contains("有空")
            || low.contains("约")
            || low.contains("一起")
            || low.contains("去不");
        let is_deep = low.contains("为什么") || low.contains("你觉得") || low.contains("本质");

        let outgoing_text = outgoing.map(|m| m.content.as_str()).unwrap_or("");
        let outgoing_low = outgoing_text.to_lowercase();
        let outgoing_short = outgoing_text.chars().count() <= 10;
        let outgoing_tease = outgoing_low.contains("啧")
            || outgoing_low.contains("又")
            || outgoing_low.contains("不是吧")
            || outgoing_short;

        // 冲突场景优先：Outgoing 如果长且有劝架词 → Mediate
        if is_conflict {
            if outgoing_low.contains("别吵")
                || outgoing_low.contains("行了")
                || outgoing_low.contains("冷静")
            {
                return ActionType::Mediate;
            }
        }

        if is_sad {
            if outgoing_text.is_empty() {
                return ActionType::Other;
            }
            // 关心 = 主动问近况；安慰 = 共情+建议
            if outgoing_low.contains("怎么样")
                || outgoing_low.contains("好点没")
                || outgoing_low.contains("好了吗")
            {
                return ActionType::CheckIn;
            }
            return ActionType::Comfort;
        }

        if is_plan {
            return ActionType::Propose;
        }
        if is_deep {
            return ActionType::Analyze;
        }

        if outgoing_tease || outgoing_short {
            return ActionType::Tease;
        }

        if outgoing_text.is_empty() {
            return ActionType::Skip;
        }
        ActionType::Other
    }

    /// 把 BehaviorEntry 列表格式化成 prompt 头部文本（时间段式软记忆，方案 3.1）。
    /// 「【时间段】上周 ｜{对象}【做过】连续熬夜 ｜【反应】提醒后说改不了 ｜[重要度4·出现2次]」
    pub fn entries_to_prompt(entries: &[BehaviorEntry], recent_n: usize) -> String {
        if entries.is_empty() {
            return String::new();
        }
        let recent: Vec<_> = entries.iter().rev().take(recent_n).collect();
        let mut out = String::from("【历史行为记忆】（时间段式软记忆，按时间正序）：\n");
        for e in recent.into_iter().rev() {
            let period = if e.period.is_empty() {
                e.time.format("%m-%d").to_string()
            } else {
                e.period.clone()
            };
            out.push_str(&format!(
                "  · 【时间段】{} ｜{}【做过】{} ｜【我方】{} ｜【反应】{} ｜[重要度{}·出现{}次]\n",
                period,
                e.target,
                truncate(&e.trigger, 40),
                e.action_type.display(),
                truncate(&e.outcome, 30),
                e.importance,
                e.seen_count,
            ));
        }
        out
    }
}

fn truncate(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        chars[..max].iter().collect::<String>() + "…"
    }
}

// 避免 unused
fn _keep(_: &DateTime<Utc>, _: &Duration) {}
