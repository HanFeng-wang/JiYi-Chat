//! 用户习惯存储 —— 生病 / 喜好 / 习惯类长期事实，本地 JSON 持久化。
//!
//! 只在上下文轮转时由轮转模型从旧消息中提取（不是每轮生成）。
//!
//! 旧字段（保留落库备查，不进 prompt）：
//!   - `source_time`    源消息是什么时间发的
//!   - `source_message` 支撑这条习惯的**完整**原始消息（不截断）
//!   - `recorded_at`    这条习惯是什么时候被记录的
//!
//! 新字段（时间段式软记忆，方案 3.2，进 prompt）：
//!   - `period`     时间段文本（「上周」「最近三天」）
//!   - `pattern`    用户说了什么/做了什么（概括，非原文）
//!   - `reaction`   对方的反应
//!   - `importance` 1~5 重要性分（prompt 取舍 + 淘汰主依据）
//!   - `topics`     内容标签（内部检索键，不进 prompt）
//!   - `seen_count` 该模式累计出现次数
//!
//! 旧数据一次性迁移：首次加载时补齐新字段（period=自然周、pattern=源消息概括、
//! seen_count=1、importance=规则兜底打分、topics=关键词提取），逐条 try，
//! 失败条目保留旧格式照样能跑，下次轮转被再整理自然收敛。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use super::scoring::{extract_topics, period_text, rule_importance};

/// 一条用户习惯（生病 / 喜好 / 习惯类事实）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserHabit {
    pub id: String,
    /// 会话作用域（conversation_key）。习惯只在同一会话内读取和更新。
    #[serde(default)]
    pub scope: String,
    /// 这条习惯属于谁（联系人 / 群成员）。
    pub target: String,
    /// 类别：生病 | 喜好 | 习惯 | 其他。
    pub category: String,
    /// 习惯内容（一句话）。
    pub content: String,
    /// 源消息时间（对方说这话的时间点）。
    pub source_time: DateTime<Utc>,
    /// 支撑这条习惯的完整原始消息（不截断）。
    pub source_message: String,
    /// 记录时间（轮转时被提取落盘的时间）。
    pub recorded_at: DateTime<Utc>,
    // ---- 时间段式软记忆字段（方案 3.2，进 prompt）----
    /// 时间段文本（「上周」「最近三天」「10月第4周」）。
    #[serde(default)]
    pub period: String,
    /// 用户说了什么/做了什么（概括）。
    #[serde(default)]
    pub pattern: String,
    /// 对方的反应。
    #[serde(default)]
    pub reaction: String,
    /// 重要性 1~5。
    #[serde(default)]
    pub importance: u8,
    /// 内容标签（内部检索键）。
    #[serde(default)]
    pub topics: Vec<String>,
    /// 该模式累计出现次数。
    #[serde(default)]
    pub seen_count: u32,
}

impl UserHabit {
    /// 旧数据一次性迁移：补齐时间段式字段（只补空缺，不动已有值）。
    pub fn migrate(&mut self) {
        let now = Utc::now();
        if self.scope.trim().is_empty() {
            self.scope = if self.target.trim().is_empty() {
                "legacy:unknown".into()
            } else {
                format!("legacy:{}", self.target)
            };
        }
        if self.period.is_empty() {
            self.period = period_text(self.source_time, now);
        }
        if self.pattern.is_empty() {
            let src = if self.source_message.is_empty() {
                self.content.clone()
            } else {
                self.source_message.clone()
            };
            self.pattern = truncate(&src.replace('\n', " "), 40);
        }
        if self.topics.is_empty() {
            self.topics = extract_topics(&format!("{} {}", self.pattern, self.content));
        }
        if self.importance == 0 {
            self.importance = rule_importance(
                &self.category,
                &format!("{} {}", self.content, self.source_message),
            );
        }
        if self.seen_count == 0 {
            self.seen_count = 1;
        }
    }

    /// prompt 里的主体文本：优先 pattern（概括），回退 content。
    pub fn pattern_or_content(&self) -> &str {
        if self.pattern.trim().is_empty() {
            &self.content
        } else {
            &self.pattern
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UserHabitStoreData {
    habits: Vec<UserHabit>,
}

/// 用户习惯存储。
#[derive(Debug, Clone)]
pub struct UserHabitStore {
    path: PathBuf,
    habits: Vec<UserHabit>,
}

impl UserHabitStore {
    /// 轮转后最多保留的条数（全量再整理的目标容量是 15，这里是硬上限）。
    pub const MAX_KEEP: usize = 20;

    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let mut habits = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<UserHabitStoreData>(&raw)
                .map(|d| d.habits)
                .unwrap_or_else(|e| {
                    tracing::warn!("用户习惯文件损坏，重建：{}", e);
                    vec![]
                }),
            Err(_) => vec![],
        };
        // 旧数据一次性迁移（逐条 try，单条失败不影响其他条目）
        let mut migrated = 0;
        for h in habits.iter_mut() {
            let before_period = h.period.clone();
            let before_scope = h.scope.clone();
            h.migrate();
            if before_period.is_empty() || before_scope.is_empty() {
                migrated += 1;
            }
        }
        let mut store = Self { path, habits };
        if migrated > 0 {
            tracing::info!("用户习惯旧格式迁移：{} 条已补齐时间段式字段", migrated);
            store.persist();
        }
        store.share_direct_scopes();
        store
    }

    /// 把旧版按界面会话拆分的直聊习惯归并到统一共享作用域并去重。
    pub fn share_direct_scopes(&mut self) -> usize {
        let mut changed = 0;
        for habit in self.habits.iter_mut() {
            if habit.scope.starts_with("direct:") && habit.scope != super::DIRECT_MEMORY_SCOPE {
                habit.scope = super::DIRECT_MEMORY_SCOPE.to_string();
                changed += 1;
            }
        }
        if changed == 0 {
            return 0;
        }

        let source = std::mem::take(&mut self.habits);
        let mut merged: Vec<UserHabit> = Vec::with_capacity(source.len());
        for habit in source {
            if let Some(existing) = merged.iter_mut().find(|current| {
                current.scope == habit.scope
                    && current.target == habit.target
                    && current.pattern_or_content().trim() == habit.pattern_or_content().trim()
            }) {
                existing.seen_count = existing.seen_count.max(habit.seen_count) + 1;
                existing.importance = existing.importance.max(habit.importance);
                if habit.source_time > existing.source_time {
                    existing.source_time = habit.source_time;
                    existing.source_message = habit.source_message;
                    existing.recorded_at = habit.recorded_at;
                    existing.period = habit.period;
                }
                if existing.reaction.trim().is_empty() && !habit.reaction.trim().is_empty() {
                    existing.reaction = habit.reaction;
                }
                for topic in habit.topics {
                    if !existing.topics.contains(&topic) {
                        existing.topics.push(topic);
                    }
                }
            } else {
                merged.push(habit);
            }
        }
        self.habits = merged;
        self.trim_scope(super::DIRECT_MEMORY_SCOPE);
        self.persist();
        tracing::info!("用户习惯直聊作用域归并：{changed} 条");
        changed
    }

    fn persist(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let d = UserHabitStoreData {
            habits: self.habits.clone(),
        };
        if let Ok(s) = serde_json::to_string_pretty(&d) {
            // 写前留 .bak（方案 3.5 失败兜底：全量再整理论坏可回滚）
            if self.path.exists() {
                let _ = std::fs::copy(&self.path, self.path.with_extension("json.bak"));
            }
            let _ = std::fs::write(&self.path, s);
        }
    }

    /// 追加一批习惯（规则兜底轮转时调用），并裁剪所属会话到最近 MAX_KEEP 条。
    /// 同主体同内容去重：再次出现时 seen_count 累加、importance 取高者。
    pub fn append_batch(&mut self, entries: Vec<UserHabit>) {
        for mut e in entries {
            e.migrate();
            if e.content.trim().is_empty() {
                continue;
            }
            if let Some(existing) = self.habits.iter_mut().find(|h| {
                h.scope == e.scope && h.target == e.target && h.content.trim() == e.content.trim()
            }) {
                // 同一条习惯再次被提及：seen_count 累加，确认信息更新，不新增
                existing.seen_count += 1;
                existing.source_time = e.source_time;
                existing.source_message = e.source_message;
                existing.recorded_at = e.recorded_at;
                if e.pattern.len() > existing.pattern.len() {
                    existing.pattern = e.pattern;
                }
                if e.importance > existing.importance {
                    existing.importance = e.importance;
                }
                for t in e.topics {
                    if !existing.topics.contains(&t) {
                        existing.topics.push(t);
                    }
                }
                continue;
            }
            self.habits.push(e);
        }
        let scopes: Vec<String> = self.habits.iter().map(|h| h.scope.clone()).collect();
        for scope in scopes {
            self.trim_scope(&scope);
        }
        self.persist();
    }

    /// 只覆盖一个会话的习惯，其他会话原样保留。
    pub fn replace_scope(&mut self, scope: &str, habits: Vec<UserHabit>) {
        let mut out: Vec<UserHabit> = vec![];
        for mut e in habits {
            e.scope = scope.to_string();
            e.migrate();
            if e.pattern_or_content().trim().is_empty() {
                continue;
            }
            if let Some(x) = out.iter_mut().find(|h| {
                h.target == e.target
                    && h.pattern_or_content().trim() == e.pattern_or_content().trim()
            }) {
                x.seen_count = x.seen_count.max(e.seen_count) + 1;
                x.importance = x.importance.max(e.importance);
                for t in e.topics {
                    if !x.topics.contains(&t) {
                        x.topics.push(t);
                    }
                }
                continue;
            }
            out.push(e);
        }
        if out.len() > Self::MAX_KEEP {
            out.sort_by(|a, b| b.recorded_at.cmp(&a.recorded_at));
            out.truncate(Self::MAX_KEEP);
            out.sort_by(|a, b| a.recorded_at.cmp(&b.recorded_at));
        }
        self.habits.retain(|h| h.scope != scope);
        self.habits.extend(out);
        self.persist();
    }

    /// 裁剪所有会话到最近 MAX_KEEP 条（按记录时间保留最新）。
    pub fn trim(&mut self) {
        let scopes: Vec<String> = self.habits.iter().map(|h| h.scope.clone()).collect();
        for scope in scopes {
            self.trim_scope(&scope);
        }
    }

    fn trim_scope(&mut self, scope: &str) {
        let mut indices: Vec<usize> = self
            .habits
            .iter()
            .enumerate()
            .filter(|(_, h)| h.scope == scope)
            .map(|(i, _)| i)
            .collect();
        if indices.len() <= Self::MAX_KEEP {
            return;
        }
        indices.sort_by(|a, b| {
            self.habits[*b]
                .recorded_at
                .cmp(&self.habits[*a].recorded_at)
        });
        let drop: std::collections::HashSet<usize> =
            indices.into_iter().skip(Self::MAX_KEEP).collect();
        let mut i = 0usize;
        self.habits.retain(|_| {
            let keep = !drop.contains(&i);
            i += 1;
            keep
        });
    }

    /// 某会话内某对象的习惯列表（按记录时间倒序）。
    pub fn get_for(&self, scope: &str, target: &str) -> Vec<&UserHabit> {
        let mut v: Vec<&UserHabit> = self
            .habits
            .iter()
            .filter(|h| h.scope == scope && h.target == target)
            .collect();
        v.sort_by(|a, b| b.recorded_at.cmp(&a.recorded_at));
        v
    }

    /// 某对象重要性最高的 N 条（快车道 / 一行式注入用）。
    pub fn top_for(&self, scope: &str, target: &str, n: usize) -> Vec<UserHabit> {
        let mut v: Vec<UserHabit> = self.get_for(scope, target).into_iter().cloned().collect();
        v.sort_by(|a, b| {
            b.importance
                .cmp(&a.importance)
                .then(b.recorded_at.cmp(&a.recorded_at))
        });
        v.truncate(n);
        v
    }

    /// 该对象在指定类别下重要性最高的 N 条（按子场景注入用，如「生病」）。
    pub fn top_for_category(
        &self,
        scope: &str,
        target: &str,
        category: &str,
        n: usize,
    ) -> Vec<UserHabit> {
        let mut v: Vec<UserHabit> = self
            .get_for(scope, target)
            .into_iter()
            .filter(|h| h.category == category)
            .cloned()
            .collect();
        v.sort_by(|a, b| {
            b.importance
                .cmp(&a.importance)
                .then(b.recorded_at.cmp(&a.recorded_at))
        });
        v.truncate(n);
        v
    }

    /// 装配进 prompt 的习惯段（时间段式软记忆，方案 3.1/3.2）。
    pub fn prompt_section(&self, scope: &str, target: &str) -> String {
        let list = self.get_for(scope, target);
        if list.is_empty() {
            return String::new();
        }
        let mut out = String::from("【用户习惯】（时间段式软记忆，从历史对话再整理而来）：\n");
        for h in list.iter().take(10) {
            out.push_str(&format!("  {}\n", habit_line(h)));
        }
        out
    }

    /// 一行式习惯段（快车道 / 轻场景注入用）：只带时间段 + 概括。
    pub fn prompt_section_brief(&self, scope: &str, target: &str, n: usize) -> String {
        let top = self.top_for(scope, target, n);
        if top.is_empty() {
            return String::new();
        }
        top.iter()
            .map(|h| format!("· {} {}", h.period, h.pattern_or_content()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 习惯内容占用的估算 token（计入上下文总占用）。
    /// 注意：口径保持与旧版一致（content + source_message/2），前端三层占用显示不受影响。
    pub fn token_estimate(&self) -> usize {
        self.habits
            .iter()
            .map(|h| {
                ContextBufferToken::estimate(&h.content)
                    + ContextBufferToken::estimate(&h.source_message) / 2
            })
            .sum()
    }

    pub fn token_estimate_for(&self, scope: &str) -> usize {
        self.habits
            .iter()
            .filter(|h| h.scope == scope)
            .map(|h| {
                ContextBufferToken::estimate(&h.content)
                    + ContextBufferToken::estimate(&h.source_message) / 2
            })
            .sum()
    }

    pub fn total(&self) -> usize {
        self.habits.len()
    }

    pub fn total_for_scope(&self, scope: &str) -> usize {
        self.habits.iter().filter(|h| h.scope == scope).count()
    }

    /// 全量克隆（后台轮转再整理的输入）。
    pub fn all(&self) -> Vec<UserHabit> {
        self.habits.clone()
    }

    pub fn all_for_scope(&self, scope: &str) -> Vec<UserHabit> {
        self.habits
            .iter()
            .filter(|h| h.scope == scope)
            .cloned()
            .collect()
    }
}

/// 单条习惯的时间段式 prompt 行：
/// 「【时间段】上周 ｜【用户】连续熬夜到两点 ｜【反应】提醒后说改不了 ｜[习惯·重要度4·出现3次]」
pub fn habit_line(h: &UserHabit) -> String {
    let mut line = format!(
        "【时间段】{} ｜【用户】{}",
        h.period,
        h.pattern_or_content()
    );
    if !h.reaction.trim().is_empty() {
        line.push_str(&format!(" ｜【反应】{}", truncate(&h.reaction, 30)));
    }
    line.push_str(&format!(
        " ｜[{}·重要度{}·出现{}次]",
        h.category, h.importance, h.seen_count
    ));
    line
}

/// 复用 ContextBuffer 的 token 估算口径（避免循环依赖，这里复制同一公式）。
struct ContextBufferToken;

impl ContextBufferToken {
    fn estimate(text: &str) -> usize {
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
}

fn truncate(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        chars[..max].iter().collect::<String>() + "…"
    }
}
