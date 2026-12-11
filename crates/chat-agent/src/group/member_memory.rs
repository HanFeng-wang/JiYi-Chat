//! 群成员独立记忆 —— 每个群内的联系人都有自己的偏好/事实。
//!
//! 设计：不重复造轮子，直接复用上层的 PreferenceStore + FactStore，
//! 只是在 target/subject 字段里带上"群 ID / 群成员 ID"。
//! 例如：`target = "group:abc123/member:zhangsan"`。
//!
//! 本模块只做：
//!   - 把 (room_id, speaker_id) 组合成一个稳定的 key
//!   - 提供"群里谁是我们认识的人"的检索入口（用来决定冲突场景拉偏架的方向）

use std::collections::HashMap;

pub struct GroupMemberMemory {
    /// room_id → 本群已知成员列表（speaker_id → speaker_name）。
    pub members: HashMap<String, HashMap<String, String>>,
}

impl GroupMemberMemory {
    pub fn new() -> Self {
        Self {
            members: HashMap::new(),
        }
    }

    pub fn register(&mut self, room_id: &str, speaker_id: &str, speaker_name: &str) {
        self.members
            .entry(room_id.to_string())
            .or_default()
            .insert(speaker_id.to_string(), speaker_name.to_string());
    }

    pub fn member_key(room_id: &str, speaker_id: &str) -> String {
        format!("group:{}/member:{}", room_id, speaker_id)
    }

    pub fn get_name(&self, room_id: &str, speaker_id: &str) -> Option<&String> {
        self.members.get(room_id)?.get(speaker_id)
    }
}

impl Default for GroupMemberMemory {
    fn default() -> Self {
        Self::new()
    }
}
