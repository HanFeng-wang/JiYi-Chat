//! BehaviorStore —— 行为记录持久化（JSON 文件）。
//!
//! 存储 BehaviorEntry（5 字段）的全局历史。
//! 模型 A（RecallModel）从这里取历史行为做精准召回。
//! 每次轮转时，新压出来的条目也追加到这里。

use crate::types::BehaviorEntry;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use super::scoring::{extract_topics, period_text, rule_importance};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BehaviorStoreData {
    entries: Vec<BehaviorEntry>,
}

#[derive(Debug, Clone)]
pub struct BehaviorStore {
    path: PathBuf,
    data: VecDeque<BehaviorEntry>,
    /// 单会话上限（超过则丢弃该会话最早的）。
    max_per_scope: usize,
}

/// 旧数据一次性迁移：补齐时间段式新字段（period/importance/topics/seen_count）。
/// 只补空缺不动已有值；失败条目保留旧格式照样能跑，下次轮转再整理自然收敛。
fn migrate_entry(e: &mut BehaviorEntry) {
    let now = chrono::Utc::now();
    if e.scope.trim().is_empty() {
        e.scope = if e.target.trim().is_empty() {
            "legacy:unknown".into()
        } else {
            format!("legacy:{}", e.target)
        };
    }
    if e.period.is_empty() {
        e.period = period_text(e.time, now);
    }
    if e.importance == 0 {
        e.importance = rule_importance("", &format!("{} {}", e.trigger, e.outcome));
    }
    if e.topics.is_empty() {
        e.topics = extract_topics(&e.trigger);
    }
    if e.seen_count == 0 {
        e.seen_count = 1;
    }
}

impl BehaviorStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let mut data = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<BehaviorStoreData>(&raw)
                .map(|d| d.entries.into_iter().collect())
                .unwrap_or_else(|_| VecDeque::new()),
            Err(_) => VecDeque::new(),
        };
        // 旧数据一次性迁移
        let before: Vec<(String, String)> = data
            .iter()
            .map(|e| (e.scope.clone(), e.period.clone()))
            .collect();
        for e in data.iter_mut() {
            migrate_entry(e);
        }
        let migrated = before
            .iter()
            .filter(|(scope, period)| scope.is_empty() || period.is_empty())
            .count();
        let mut store = Self {
            path,
            data,
            max_per_scope: 500,
        };
        if migrated > 0 {
            tracing::info!("行为记忆旧格式迁移：{} 条已补齐时间段式字段", migrated);
            store.persist();
        }
        store.share_direct_scopes();
        store
    }

    /// 把旧版按界面会话拆分的直聊记忆归并到统一共享作用域。
    pub fn share_direct_scopes(&mut self) -> usize {
        let mut changed = 0;
        for entry in self.data.iter_mut() {
            if entry.scope.starts_with("direct:") && entry.scope != super::DIRECT_MEMORY_SCOPE {
                entry.scope = super::DIRECT_MEMORY_SCOPE.to_string();
                changed += 1;
            }
        }
        if changed > 0 {
            self.trim_scope(super::DIRECT_MEMORY_SCOPE);
            self.persist();
            tracing::info!("行为记忆直聊作用域归并：{changed} 条");
        }
        changed
    }

    fn persist(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let d = BehaviorStoreData {
            entries: self.data.iter().cloned().collect(),
        };
        if let Ok(s) = serde_json::to_string_pretty(&d) {
            // 写前留 .bak（方案 3.5 失败兜底：全量再整理论坏可回滚）
            if self.path.exists() {
                let _ = std::fs::copy(&self.path, self.path.with_extension("json.bak"));
            }
            let _ = std::fs::write(&self.path, s);
        }
    }

    /// 追加一条。自动按会话作用域裁剪上限。
    pub fn append(&mut self, mut entry: BehaviorEntry) {
        migrate_entry(&mut entry);
        let scope = entry.scope.clone();
        self.data.push_back(entry);
        self.trim_scope(&scope);
        self.persist();
    }

    /// 全量（按时间排序，升序）。
    pub fn all(&self) -> Vec<BehaviorEntry> {
        let mut v: Vec<_> = self.data.iter().cloned().collect();
        v.sort_by(|a, b| a.time.cmp(&b.time));
        v
    }

    /// 某会话的全部行为记忆。
    pub fn all_for_scope(&self, scope: &str) -> Vec<BehaviorEntry> {
        let mut v: Vec<_> = self
            .data
            .iter()
            .filter(|e| e.scope == scope)
            .cloned()
            .collect();
        v.sort_by(|a, b| a.time.cmp(&b.time));
        v
    }

    /// 只替换一个会话的记忆，其他会话原样保留（后台轮转的落盘出口）。
    pub fn replace_scope(&mut self, scope: &str, entries: Vec<BehaviorEntry>) {
        self.data.retain(|e| e.scope != scope);
        for mut entry in entries {
            entry.scope = scope.to_string();
            migrate_entry(&mut entry);
            self.data.push_back(entry);
        }
        self.trim_scope(scope);
        self.persist();
    }

    /// 按会话作用域 + 对象精确取最近 N 条。
    pub fn get_recent(&self, scope: &str, target: &str, limit: usize) -> Vec<BehaviorEntry> {
        let mut v: Vec<&BehaviorEntry> = self
            .data
            .iter()
            .filter(|e| e.scope == scope && e.target == target)
            .collect();
        v.sort_by(|a, b| b.time.cmp(&a.time));
        v.into_iter().take(limit).cloned().collect()
    }

    /// 裁剪某个会话，只保留最近 `keep` 条（按时间）。
    pub fn retain_recent(&mut self, scope: &str, keep: usize) {
        let mut indices: Vec<(usize, chrono::DateTime<chrono::Utc>)> = self
            .data
            .iter()
            .enumerate()
            .filter(|(_, e)| e.scope == scope)
            .map(|(i, e)| (i, e.time))
            .collect();
        if indices.len() <= keep {
            return;
        }
        indices.sort_by(|a, b| b.1.cmp(&a.1));
        let drop_indices: std::collections::HashSet<usize> =
            indices.into_iter().skip(keep).map(|(i, _)| i).collect();
        let mut i = 0usize;
        self.data.retain(|_| {
            let keep = !drop_indices.contains(&i);
            i += 1;
            keep
        });
        self.persist();
    }

    fn trim_scope(&mut self, scope: &str) {
        self.retain_recent(scope, self.max_per_scope);
    }

    /// 行为记忆占用的估算 token（计入上下文三层总占用）。
    pub fn token_estimate(&self) -> usize {
        self.data
            .iter()
            .map(|e| {
                crate::memory::context::ContextBuffer::estimate_tokens(&format!(
                    "{} {} {}",
                    e.target, e.trigger, e.outcome
                ))
            })
            .sum()
    }

    pub fn token_estimate_for(&self, scope: &str) -> usize {
        self.data
            .iter()
            .filter(|e| e.scope == scope)
            .map(|e| {
                crate::memory::context::ContextBuffer::estimate_tokens(&format!(
                    "{} {} {}",
                    e.target, e.trigger, e.outcome
                ))
            })
            .sum()
    }

    pub fn total_for_scope(&self, scope: &str) -> usize {
        self.data.iter().filter(|e| e.scope == scope).count()
    }

    pub fn total(&self) -> usize {
        self.data.len()
    }
}
