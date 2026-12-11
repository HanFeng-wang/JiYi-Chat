//! 核心数据类型。

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// 消息发送方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    /// 对方（微信里的联系人/群）发给我们。
    Incoming,
    /// Agent 发出的回复。
    Outgoing,
    /// 系统事件（压缩通知、轮转等）。
    System,
}

/// 聊天中的一条消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub direction: Direction,
    /// 说话人 ID。群聊里每个人都不同；单聊中对方和自己各一个。
    pub speaker_id: String,
    /// 说话人显示名（备注/昵称）。
    pub speaker_name: String,
    pub content: String,
    pub timestamp: DateTime<Utc>,
    /// 是否为群聊消息。
    pub is_group: bool,
    /// 群聊时的房间 id（单聊为 None）。
    pub room_id: Option<String>,
    /// 会话键：群聊用 room_id，单聊用对方 speaker_id。
    /// 发送方（Agent 自己）的消息没有对方 id，只能靠这个字段归属会话。
    #[serde(default)]
    pub conversation_key: Option<String>,
}

impl ChatMessage {
    /// 归属的会话键（新字段优先，旧数据回退到 room_id / speaker_id）。
    pub fn conversation_key(&self) -> Option<String> {
        if let Some(k) = &self.conversation_key {
            return Some(k.clone());
        }
        if let Some(r) = &self.room_id {
            return Some(r.clone());
        }
        if self.direction == Direction::Outgoing {
            None
        } else {
            Some(self.speaker_id.clone())
        }
    }
}

/// 上下文轮转后的**行为记录** —— 5 字段固定结构。
///
/// 格式：时间 + 对象 + 对方身边发生了什么 + Agent 回复行为类型 + 反应结果
/// 例如：
///   "2026-10-28 15:30  张三  被客户骂了心情不好  安慰(共情+实际建议)  他说好多了谢谢"
///   "2026-10-30 20:15  李四  方案被驳回在群里吵架  劝架(拉偏架站李四)  李四没再说话但王五还在杠"
///   "2026-11-01 12:00  张三  提到上周生病  关心(问好了没)  他说早好了现在活蹦乱跳"
///
/// 这就是轮转后"记忆保留的格式"——不是一段摘要，而是一条条可检索的行为条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BehaviorEntry {
    /// ① 时间（消息真实发生的时间）。
    pub time: DateTime<Utc>,
    /// 会话作用域（conversation_key）。行为记忆只在同一会话内检索，
    /// 避免不同联系人之间因为昵称包含关系而串记忆。
    #[serde(default)]
    pub scope: String,
    /// ② 对象（对方姓名 / speaker_name）。
    pub target: String,
    /// ③ 对方身边发生了什么（简短一句话，抓核心事件）。
    ///   即时间段式软记忆里的 pattern（用户说了什么/做了什么，概括非原文）。
    pub trigger: String,
    /// ④ Agent 回复行为类型（安慰/关心/劝架/提议/分析/怼/跳过…）。
    pub action_type: ActionType,
    /// ⑤ 反应结果（对方对我方行为的反应 / 事态走向，不是 AI 自己的回复内容）。
    ///   即时间段式软记忆里的 reaction。
    pub outcome: String,
    // ---- 以下为方案 3.2 新增字段（旧数据 serde default 迁移，缺省自动补全）----
    /// 时间段文本（「上周」「最近三天」「10月第4周」），进 prompt；精确时间戳只在落库备查。
    #[serde(default)]
    pub period: String,
    /// 重要性 1~5（轮转 LLM 打分初值 + 规则兜底校正；prompt 取舍与淘汰的依据）。
    #[serde(default)]
    pub importance: u8,
    /// 内容标签（内部检索键：按「当前话题 ≈ 记忆标签」本地匹配召回，不进 prompt）。
    #[serde(default)]
    pub topics: Vec<String>,
    /// 该模式累计出现次数（轮转合并去重时累加）。
    #[serde(default)]
    pub seen_count: u32,
}

/// Agent 回复行为类型 —— 有限枚举，可用于后续检索/统计。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionType {
    /// 情感类：安慰 / 共情对方低落情绪
    Comfort,
    /// 关心：主动问对方近况、健康、生活
    CheckIn,
    /// 劝架：群里吵架时拉架
    Mediate,
    /// 提议：给选项、给时间、给方案
    Propose,
    /// 分析：讨论类话题里给出看法
    Analyze,
    /// 怼：外冷内热里的"外冷"部分，吐槽/损/简短回
    Tease,
    /// 跳过：群公告/无关话题不回复
    Skip,
    /// 其他（兜底）
    Other,
}

impl ActionType {
    pub fn display(&self) -> &'static str {
        match self {
            ActionType::Comfort => "安慰",
            ActionType::CheckIn => "关心",
            ActionType::Mediate => "劝架",
            ActionType::Propose => "提议",
            ActionType::Analyze => "分析",
            ActionType::Tease => "怼",
            ActionType::Skip => "跳过",
            ActionType::Other => "其他",
        }
    }
}

impl BehaviorEntry {
    pub fn to_line(&self) -> String {
        let t = self.time.format("%Y-%m-%d %H:%M").to_string();
        format!(
            "{:<16}  {:<6}  {:<30}  {:<10}  {}",
            t,
            self.target,
            truncate(&self.trigger, 30),
            self.action_type.display(),
            truncate(&self.outcome, 40),
        )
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

/// Agent 处理一轮的完整输入。
#[derive(Debug, Clone)]
pub struct TurnInput {
    pub incoming: ChatMessage,
    /// 同一条消息在群聊场景下需要结合的最近群消息（最近 N 条）。
    pub group_context: Vec<ChatMessage>,
}

/// Agent 一轮推理的完整产物（供 UI 展示思考过程）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnTrace {
    pub intent: IntentResult,
    pub scene: SceneResult,
    pub memory_recall: MemoryRecall,
    pub reply: String,
    pub thinking_steps: Vec<ThinkingStep>,
    /// 如果这轮触发了轮转，附加新写入的 BehaviorEntry。
    pub rotation_entries: Vec<BehaviorEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ThinkingStep {
    pub tag: String, // "意图" / "场景" / "记忆" / "生成" / "发送"
    pub detail: String,
    pub done: bool,
}

/// 意图 + 心理分析结果（主模型输出）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IntentResult {
    /// 核心意图分类（问句 / 邀约 / 倾诉 / 吐槽 / 吵架 / 闲聊 …）。
    pub intent: String,
    /// 意图置信度 0..1。
    pub confidence: f32,
    /// 对方潜在情绪：积极 / 消极 / 中性 / 激动 / 低落 / 焦虑 …
    pub emotion: String,
    /// 潜在心理（供人格层"外冷内热"拿捏语气用）。
    pub subtext: String,
    /// 是否需要立即回复（吵架/情绪激动优先级高）。
    pub urgency: f32,
    // ---- 路由层新输出（方案第四章，同一次意图分析一次产出）----
    /// 二级子场景：chat → 吐槽|分享|玩梗|寒暄|碎碎念；emotional → 求安慰|求建议|深夜emo|报忧；其余 intent 为空。
    #[serde(default)]
    pub sub_scene: String,
    /// 自由话题标签，1~3 个，口语粒度（「生病」「考研」「加班」）。
    #[serde(default)]
    pub topic: Vec<String>,
    /// 事件好坏：good | bad | neutral。
    #[serde(default)]
    pub valence: String,
    /// 思考权重 0~1（该花多少算力；子场景基线 + 模型微调 + valence 偏移）。
    #[serde(default)]
    pub depth: f32,
}

impl IntentResult {
    /// valence 缺省值兜底（旧数据 / 模型漏字段时视为 neutral）。
    pub fn valence_or_neutral(&self) -> &str {
        match self.valence.as_str() {
            "good" | "bad" => &self.valence,
            _ => "neutral",
        }
    }
}

/// 路由层一次产出的下游决策（意图分析 JSON 的结构化投影，方案 4.4 输出契约）。
/// 消费方：depth 路由（管线）、记忆注入（管线）、回复策略块（生成层）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoutingHint {
    pub sub_scene: String,
    #[serde(default)]
    pub topic: Vec<String>,
    #[serde(default)]
    pub valence: String,
    #[serde(default)]
    pub depth: f32,
}

/// 场景分类结果（路由层）。
///
/// 真实聊天里很少只有一种场景：对方可能一边吐槽工作一边问你吃没吃饭。
/// 所以这里不追求"唯一正确分类"，而是给出各场景的权重，`scene` 只是权重最高的那个。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SceneResult {
    /// 权重最高的场景（仅作主基调，不代表排他）。
    pub scene: Scene,
    /// 场景混合描述，如「闲聊 48% + 深度讨论 27% + 情感倾诉 12%」。
    pub description: String,
    /// 是否在群聊中。
    pub group_mode: bool,
    /// 全部场景的归一化权重（降序，和为 1）。
    #[serde(default)]
    pub weights: Vec<SceneWeight>,
}

/// 单个场景的权重（多场景共存）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneWeight {
    pub scene: Scene,
    /// 0~1，所有场景权重相加为 1。
    pub weight: f32,
    /// 原始规则得分（调试用）。
    pub score: i32,
}

/// 记忆召回结果（装配进生成 prompt 的片段）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryRecall {
    /// 【模型 A 精准慢】带时间的结构化行为记录条目（关键！这是 recall_model 输出）。
    pub behavior_records: Vec<BehaviorEntry>,
    /// 【模型 B 粗快】直接的聊天片段（速度优先）。
    pub quick_context: Vec<ChatMessage>,
    /// 长期事实（偏好/习惯/生日等）。
    pub long_term_facts: Vec<String>,
    /// 历史轮转后的 BehaviorEntry 列表（作为 prompt 头部"已知事实"注入）。
    pub rolling_entries: Vec<BehaviorEntry>,
    /// 命中群聊去重的"谁说过什么"（群聊专用）。
    pub group_dedup_hints: Vec<String>,
}

/// 场景枚举。路由层把每条消息打到其中一类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Scene {
    #[default]
    Chat, // 日常闲聊
    Work,         // 工作/正事
    DeepTopic,    // 深度话题（讨论/辩论）
    Conflict,     // 吵架/冲突
    Emotional,    // 情感倾诉/安慰
    Plan,         // 计划/邀约
    Announcement, // 通知/公告（群）
}

impl Scene {
    pub fn display(&self) -> &'static str {
        match self {
            Scene::Chat => "闲聊",
            Scene::Work => "工作",
            Scene::DeepTopic => "深度讨论",
            Scene::Conflict => "冲突",
            Scene::Emotional => "情感倾诉",
            Scene::Plan => "计划邀约",
            Scene::Announcement => "群公告",
        }
    }
}
