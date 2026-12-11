//! 场景分类路由 —— 每轮消息先打场景标签，再决定记忆召回 + 人格语气。
//!
//! 纯规则（零模型调用、离线可测），用关键词 + 启发式权重打分。
//! 模型后续可以覆盖（在 IntentAnalyzer 里补充更精细的心理分析）。
//!
//! 对比 LocalDevAgent 的 MemoryRouter：
//!   - LD 是按任务清晰度/复杂度分 3 档，记忆是唯一路由目标；
//!   - 这里是按场景分 7 类，路由驱动记忆召回策略 + 人格语气切换。

pub mod classifier;
pub mod memory_router;

pub use classifier::{SceneClassifier, SceneRule};
pub use memory_router::MemoryRecallPolicy;

use crate::types::{ChatMessage, Scene, SceneResult};

/// 场景路由统一入口 —— AgentPipeline 每轮调用。
pub struct SceneRouter {
    pub classifier: SceneClassifier,
    pub memory_policy: MemoryRecallPolicy,
}

impl SceneRouter {
    pub fn new() -> Self {
        Self {
            classifier: SceneClassifier::default_rules(),
            memory_policy: MemoryRecallPolicy::default(),
        }
    }

    pub fn route(&self, message: &ChatMessage, group_context: &[ChatMessage]) -> SceneResult {
        let is_group = message.is_group || !group_context.is_empty();
        let weights = self.classifier.weights(message, group_context);
        let scene = weights.first().map(|w| w.scene).unwrap_or(Scene::Chat);
        SceneResult {
            scene,
            description: describe_weights(&weights),
            group_mode: is_group,
            weights,
        }
    }
}

/// 把权重拼成「闲聊 48% + 深度讨论 27% + 情感倾诉 12%」这种混合描述。
fn describe_weights(weights: &[crate::types::SceneWeight]) -> String {
    let parts: Vec<String> = weights
        .iter()
        .filter(|w| w.weight >= 0.06)
        .take(4)
        .map(|w| format!("{} {:.0}%", w.scene.display(), w.weight * 100.0))
        .collect();
    if parts.is_empty() {
        "闲聊".to_string()
    } else {
        parts.join(" + ")
    }
}

impl Default for SceneRouter {
    fn default() -> Self {
        Self::new()
    }
}
