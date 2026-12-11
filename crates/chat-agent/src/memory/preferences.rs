//! 用户偏好 / 习惯 —— 跨会话持久化，JSON 文件存储。
//!
//! 简化设计（对比 LocalDevAgent 的 HabitLedger + 五类分区）：
//!   - 每条偏好 = `主体(谁) + 偏好内容 + 最近确认时间`
//!   - 单聊：主体 = 联系人 ID；群聊：主体 = 群内某成员 ID
//!   - 写入 fail-open（JSON 损坏自动备份 + 重建）

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreferenceEntry {
    pub id: String,
    /// 这条偏好属于谁（联系人 / 群成员 ID）。
    pub target: String,
    pub content: String,
    pub created_at: DateTime<Utc>,
    pub last_confirmed_at: DateTime<Utc>,
}

impl PreferenceEntry {
    pub fn new(target: impl Into<String>, content: impl Into<String>) -> Self {
        let target = target.into();
        let now = Utc::now();
        Self {
            id: format!("{}-{}", target, now.timestamp_millis()),
            target,
            content: content.into(),
            created_at: now,
            last_confirmed_at: now,
        }
    }
}

/// 偏好存储。
#[derive(Debug, Clone)]
pub struct PreferenceStore {
    path: PathBuf,
    data: HashMap<String, Vec<PreferenceEntry>>,
}

impl PreferenceStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let data = Self::load_or_init(&path);
        Self { path, data }
    }

    fn load_or_init(path: &Path) -> HashMap<String, Vec<PreferenceEntry>> {
        match std::fs::read_to_string(path) {
            Ok(raw) => match serde_json::from_str::<HashMap<String, Vec<PreferenceEntry>>>(&raw) {
                Ok(map) => map,
                Err(e) => {
                    tracing::warn!("偏好文件损坏，重建：{}", e);
                    Self::backup_then_recreate(path, &raw);
                    HashMap::new()
                }
            },
            Err(_) => HashMap::new(),
        }
    }

    fn backup_then_recreate(path: &Path, raw: &str) {
        let backup = path.with_extension("bak");
        let _ = std::fs::write(&backup, raw);
    }

    fn persist(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let s = serde_json::to_string_pretty(&self.data).unwrap_or_default();
        let _ = std::fs::write(&self.path, s);
    }

    /// 为某主体获取偏好列表（按确认时间倒序，最多 10 条）。
    pub fn get_for(&self, target: &str) -> Vec<String> {
        self.data
            .get(target)
            .map(|v| {
                let mut cloned = v.clone();
                cloned.sort_by(|a, b| b.last_confirmed_at.cmp(&a.last_confirmed_at));
                cloned.iter().take(10).map(|e| e.content.clone()).collect()
            })
            .unwrap_or_default()
    }

    /// 追加一条偏好；同主体同内容以最新为准（去重）。
    pub fn upsert(&mut self, entry: PreferenceEntry) {
        let list = self.data.entry(entry.target.clone()).or_default();
        if let Some(existing) = list
            .iter_mut()
            .find(|e| e.content.trim() == entry.content.trim())
        {
            existing.last_confirmed_at = entry.last_confirmed_at;
            return;
        }
        list.push(entry);
        // 每主体最多保留 50 条
        if list.len() > 50 {
            list.sort_by(|a, b| b.last_confirmed_at.cmp(&a.last_confirmed_at));
            list.truncate(50);
        }
        self.persist();
    }

    /// 批量 upsert。
    pub fn upsert_many(&mut self, entries: impl IntoIterator<Item = PreferenceEntry>) {
        for e in entries {
            self.upsert(e);
        }
    }
}
