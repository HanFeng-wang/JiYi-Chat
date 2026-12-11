//! 长期事实记忆 —— 跨联系人/跨会话的全局事实。
//!
//! 典型内容：
//!   - "张三 生日 6月15日"
//!   - "李四 在 XX 公司做前端"
//!   - "王五 养了一只猫叫 团子"
//!
//! 简化自 LocalDevAgent 的 LongTermMemoryStore（砍掉 project 标签、四类分档、指针行注入，
//! 保留"按主体检索 + 上限截断 + fail-open"）。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FactEntry {
    pub id: String,
    pub subject: String,   // "张三" / "李四" / 群名
    pub predicate: String, // "生日" / "公司" / "爱好"
    pub value: String,
    pub confidence: f32, // 0..1
    pub created_at: DateTime<Utc>,
}

impl FactEntry {
    pub fn new(
        subject: impl Into<String>,
        predicate: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        let subject = subject.into();
        let now = Utc::now();
        Self {
            id: format!("{}-{}", subject, now.timestamp_millis()),
            subject,
            predicate: predicate.into(),
            value: value.into(),
            confidence: 0.8,
            created_at: now,
        }
    }

    pub fn display(&self) -> String {
        format!("「{}」的{}：{}", self.subject, self.predicate, self.value)
    }
}

pub struct FactStore {
    path: PathBuf,
    by_subject: HashMap<String, Vec<FactEntry>>,
    max_per_subject: usize,
}

impl FactStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let max_per_subject = 30;
        let by_subject = Self::load_or_init(&path);
        Self {
            path,
            by_subject,
            max_per_subject,
        }
    }

    fn load_or_init(path: &Path) -> HashMap<String, Vec<FactEntry>> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                serde_json::from_str::<HashMap<String, Vec<FactEntry>>>(&raw).unwrap_or_default()
            }
            Err(_) => HashMap::new(),
        }
    }

    fn persist(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let s = serde_json::to_string_pretty(&self.by_subject).unwrap_or_default();
        let _ = std::fs::write(&self.path, s);
    }

    /// 搜索：按主体返回事实列表。支持模糊匹配（主体名包含或被包含）。
    pub fn search(&self, subject: &str, limit: usize) -> Vec<String> {
        let mut results: Vec<&FactEntry> = vec![];

        // 精确命中优先
        if let Some(exact) = self.by_subject.get(subject) {
            results.extend(exact.iter());
        }
        // 模糊匹配
        for (k, v) in &self.by_subject {
            if k == subject {
                continue;
            }
            if k.contains(subject) || subject.contains(k) {
                results.extend(v.iter());
            }
        }

        results.sort_by(|a, b| b.confidence.partial_cmp(&a.confidence).unwrap());
        results.iter().take(limit).map(|e| e.display()).collect()
    }

    /// 插入一条事实。同主体同谓词以置信度高者覆盖。
    pub fn insert(&mut self, entry: FactEntry) {
        let list = self.by_subject.entry(entry.subject.clone()).or_default();
        if let Some(existing) = list.iter_mut().find(|e| e.predicate == entry.predicate) {
            if entry.confidence > existing.confidence {
                *existing = entry.clone();
            }
            return;
        }
        list.push(entry);
        if list.len() > self.max_per_subject {
            list.sort_by(|a, b| b.confidence.partial_cmp(&a.confidence).unwrap());
            list.truncate(self.max_per_subject);
        }
        self.persist();
    }
}
