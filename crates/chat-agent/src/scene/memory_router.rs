//! 场景驱动的记忆召回策略 —— 不同场景调不同层的记忆。
//!
//! 对比 LocalDevAgent 的三档 MemoryRoute（RecentShortTerm / Habits / FullCognitive），
//! 这里换成**场景→召回策略**映射：
//!   - 闲聊 Chat:      只召回近期上下文 + 偏好（不召长期事实）
//!   - 工作 Work:       近期上下文 + 偏好 + 部分长期事实（项目/同事）
//!   - 深度讨论 Deep:   全量召回（上下文 + 偏好 + 长期事实 + rolling summary）
//!   - 冲突 Conflict:   近期上下文（聚焦冲突前因后果）+ 群聊去重
//!   - 情感 Emotional:  全量召回（安抚需要全方位了解对方）
//!   - 计划 Plan:       近期上下文 + 偏好（对方的时间习惯、喜好）
//!   - 公告 Announce:   最小召回（公告不需要了解太多个人背景）

use crate::types::Scene;

#[derive(Debug, Clone)]
pub struct MemoryRecallPolicy {
    pub include_recent: bool,
    pub include_preferences: bool,
    pub include_facts: bool,
    pub include_rolling_summary: bool,
    pub fact_limit: usize,
}

impl Default for MemoryRecallPolicy {
    fn default() -> Self {
        Self {
            include_recent: true,
            include_preferences: true,
            include_facts: true,
            include_rolling_summary: true,
            fact_limit: 5,
        }
    }
}

impl MemoryRecallPolicy {
    pub fn for_scene(scene: Scene) -> Self {
        match scene {
            Scene::Chat => Self {
                include_recent: true,
                include_preferences: true,
                include_facts: false,
                include_rolling_summary: false,
                fact_limit: 0,
            },
            Scene::Work => Self {
                include_recent: true,
                include_preferences: true,
                include_facts: true,
                include_rolling_summary: false,
                fact_limit: 5,
            },
            Scene::DeepTopic => Self::default(),
            Scene::Conflict => Self {
                include_recent: true,
                include_preferences: true,
                include_facts: true,
                include_rolling_summary: true,
                fact_limit: 10,
            },
            Scene::Emotional => Self::default(),
            Scene::Plan => Self {
                include_recent: true,
                include_preferences: true,
                include_facts: false,
                include_rolling_summary: false,
                fact_limit: 0,
            },
            Scene::Announcement => Self {
                include_recent: true,
                include_preferences: false,
                include_facts: false,
                include_rolling_summary: false,
                fact_limit: 0,
            },
        }
    }
}
