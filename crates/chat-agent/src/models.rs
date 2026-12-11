//! Agent 模型接口层 —— v3 版本。
//!
//! 4 个 trait：
//!   - IntentAnalyzer      —— 主模型：意图+情绪+subtext+urgency
//!   - RecallModel         —— 模型 A 精准慢：找相关行为记录 + 带时间 + 状态
//!   - QuickContextModel   —— 模型 B 粗快：快速找聊天片段（可被新消息打断重跑）
//!   - ReplyGenerator      —— 人格+场景+记忆 → 聊天式回复
//!
//! 云端实现（Cloud*）按角色走不同模型：
//!   ① 意图 / ③A         → 主模型 qwen3.8-omni-flash（多模态）
//!   ④ 回复               → 回复模型 qwen-flash-character（角色扮演）
//!   ③B 粗检索            → 伶鹊-对话分析-pro
//!   冲突 / 高紧迫度回复   → 推理模型 tongyi-xiaomi-analysis-flash

use crate::error::{AgentError, AgentResult};
use crate::llm::{LlmMessage, ModelConfig, OpenAiClient};
use crate::types::{ActionType, BehaviorEntry, ChatMessage, IntentResult};
use async_trait::async_trait;

/// 意图 + 心理分析。
#[async_trait]
pub trait IntentAnalyzer: Send + Sync {
    async fn analyze(
        &self,
        message: &ChatMessage,
        group_context: &[ChatMessage],
    ) -> AgentResult<IntentResult>;
}

/// 【模型 A 精准慢】从 BehaviorStore + 当前上下文里找相关记忆。
/// 输出带时间、明确触发事件、对方的状态（关心/吵架/emo 等）。
#[async_trait]
pub trait RecallModel: Send + Sync {
    async fn find_related(
        &self,
        current_msg: &ChatMessage,
        context: &[ChatMessage],
        intent: &IntentResult,
        stored_behaviors: &[BehaviorEntry],
    ) -> AgentResult<Vec<BehaviorEntry>>;
}

/// 【模型 B 粗快】快速返回直接相关的聊天片段。
/// 设计：会被新消息打断重跑，速度优先。
#[async_trait]
pub trait QuickContextModel: Send + Sync {
    async fn find_quick(
        &self,
        current_msg: &ChatMessage,
        context: &[ChatMessage],
    ) -> AgentResult<Vec<ChatMessage>>;
}

/// 聊天回复生成。注入：人格 prompt + 场景 + 意图 + 路由决策 + 记忆召回 + 历史行为条目 prompt。
#[async_trait]
pub trait ReplyGenerator: Send + Sync {
    async fn generate(
        &self,
        scene: &crate::types::SceneResult,
        intent: &IntentResult,
        routing: &crate::types::RoutingHint,
        memory: &crate::types::MemoryRecall,
        persona_prompt: &str,
        memory_prompt: &str,
        current: &ChatMessage,
        context: &[ChatMessage],
    ) -> AgentResult<String>;
}

// ===================== Null 占位 =====================

pub struct NullIntentAnalyzer;
pub struct NullRecallModel;
pub struct NullQuickContextModel;
pub struct NullReplyGenerator;

#[async_trait]
impl IntentAnalyzer for NullIntentAnalyzer {
    async fn analyze(&self, _: &ChatMessage, _: &[ChatMessage]) -> AgentResult<IntentResult> {
        Ok(IntentResult::default())
    }
}
#[async_trait]
impl RecallModel for NullRecallModel {
    async fn find_related(
        &self,
        _: &ChatMessage,
        _: &[ChatMessage],
        _: &IntentResult,
        _: &[BehaviorEntry],
    ) -> AgentResult<Vec<BehaviorEntry>> {
        Ok(vec![])
    }
}
#[async_trait]
impl QuickContextModel for NullQuickContextModel {
    async fn find_quick(
        &self,
        _: &ChatMessage,
        context: &[ChatMessage],
    ) -> AgentResult<Vec<ChatMessage>> {
        // 兜底行为：直接返回最近 5 条（速度优先）
        Ok(context.iter().rev().take(5).cloned().collect())
    }
}
#[async_trait]
impl ReplyGenerator for NullReplyGenerator {
    async fn generate(
        &self,
        _: &crate::types::SceneResult,
        _: &IntentResult,
        _: &crate::types::RoutingHint,
        _: &crate::types::MemoryRecall,
        _: &str,
        _: &str,
        _: &ChatMessage,
        _: &[ChatMessage],
    ) -> AgentResult<String> {
        Ok(String::new())
    }
}

// ===================== 云端实现 =====================

/// ① 意图 + 潜在心理（主模型）。
pub struct CloudIntentAnalyzer {
    pub client: OpenAiClient,
}

impl CloudIntentAnalyzer {
    pub fn new(client: OpenAiClient) -> Self {
        Self { client }
    }
}

#[async_trait]
impl IntentAnalyzer for CloudIntentAnalyzer {
    async fn analyze(
        &self,
        message: &ChatMessage,
        group_context: &[ChatMessage],
    ) -> AgentResult<IntentResult> {
        let group_text = format_context(group_context, 8);
        let prompt = format!(
            "你是聊天路由分析器。只输出一个 JSON 对象，不要解释、不要代码块。\n\
             \n\
             【输出契约】（路由、权重、记忆、回复全部消费这一个结果）\n\
             {{\"intent\":\"...\",\"sub_scene\":\"...\",\"topic\":[...],\"valence\":\"...\",\"depth\":0.5,\n\
              \"confidence\":0.6,\"emotion\":\"...\",\"subtext\":\"...\",\"urgency\":0.3}}\n\
             \n\
             字段说明：\n\
             - intent(chat|work|plan|emotional|conflict|deep_topic|announcement)：一级场景，填最主导的一个，不要纠结。\n\
             - sub_scene（二级子场景，只在 chat / emotional 下填，其他 intent 填 \"\"）：\n\
               · chat 下选：吐槽｜分享｜玩梗｜寒暄｜碎碎念\n\
               · emotional 下选：求安慰｜求建议｜深夜emo｜报忧\n\
             - topic：1~3 个自由话题标签，口语粒度。标「生病」不标「身体不适的病理状态」；\n\
               例：「感冒」「考研」「加班」「外婆住院」「跟对象吵架」。没明确话题就给 []。\n\
             - valence：good|bad|neutral——这件事对对方是好事还是坏事。\n\
             - depth：0~1，这条消息值得花多少算力去想怎么回（寒暄玩梗低、求安慰报忧高）。\n\
             - confidence(0~1)、emotion(positive|negative|neutral|excited|low|anxious|angry)、\n\
               subtext(对方潜在心理，30字内)、urgency(0~1)。\n\
             \n\
             【二级子类定义表】\n\
             - 吐槽：求认同、一起骂。判例：「今天加班到现在，烦死了」→ chat/吐槽。\n\
             - 分享：说日常、报喜。判例：「我拿到 offer 了！」→ chat/分享。\n\
             - 玩梗：接梗、互怼、表情包大战。判例：「你个憨批哈哈哈哈」→ chat/玩梗。\n\
             - 寒暄：在吗、吃了吗、晚安。判例：「睡了没」→ chat/寒暄。\n\
             - 碎碎念：无主题闲聊。判例：「今天天气好好啊」→ chat/碎碎念。\n\
             - 求安慰：需要被接住，不是要办法。判例：「我好难受」→ emotional/求安慰。\n\
             - 求建议：明确求助要方案。判例：「你说我该不该辞职」→ emotional/求建议。\n\
             - 深夜emo：深夜低电量倾诉。判例：「凌晨三点睡不着，最近好累」→ emotional/深夜emo。\n\
             - 报忧：生病/出事了。判例：「我发烧了 38.5」→ emotional/报忧。\n\
             \n\
             【边界判例】\n\
             - 「加班好烦」→ 吐槽（陪骂）；「加班好烦，你说我该不该辞职」→ 求建议（要方案）。\n\
             - 「求安慰」是求陪伴，「报忧」是出了具体状况（生病/出事），报忧的 depth 和 urgency 更高。\n\
             - 关键词像玩梗但 depth 完全不同：「你真行哈哈」（纯调侃=玩梗，depth 低）vs\n\
               「你上次说的那个办法真不行」（认真反馈=deep_topic 或求建议，depth 高）。\n\
             \n\
             最近聊天上下文（已发生的原话，用来理解指代、情绪延续和话题）：\n{}\n\n当前对方发来的内容：{}",
            if group_text.is_empty() { "（暂无）" } else { &group_text },
            message.content,
        );

        let raw = self
            .client
            .complete(vec![LlmMessage::user(prompt)], 0.3, 350)
            .await?;

        let json = extract_json_object(&raw).ok_or_else(|| {
            AgentError::Llm(format!("意图模型返回无法解析：{}", truncate(&raw, 80)))
        })?;

        let mut r = IntentResult {
            intent: json["intent"].as_str().unwrap_or("chat").to_string(),
            confidence: json["confidence"].as_f64().unwrap_or(0.6) as f32,
            emotion: json["emotion"].as_str().unwrap_or("neutral").to_string(),
            subtext: json["subtext"].as_str().unwrap_or("").to_string(),
            urgency: json["urgency"].as_f64().unwrap_or(0.3) as f32,
            sub_scene: json["sub_scene"].as_str().unwrap_or("").trim().to_string(),
            topic: json["topic"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .take(3)
                        .collect()
                })
                .unwrap_or_default(),
            valence: match json["valence"].as_str() {
                Some("good") => "good".to_string(),
                Some("bad") => "bad".to_string(),
                _ => "neutral".to_string(),
            },
            depth: json["depth"].as_f64().unwrap_or(0.5).clamp(0.0, 1.0) as f32,
        };

        // 模型没给出 sub_scene（旧 prompt / 漏字段）→ 本地关键词表兜底，不阻塞
        if r.sub_scene.is_empty() && matches!(r.intent.as_str(), "chat" | "emotional") {
            let (sub, base) = guess_sub_scene(&message.content);
            r.sub_scene = sub.to_string();
            if r.depth <= 0.0 {
                r.depth = base;
            }
        }
        Ok(r)
    }
}

/// 本地二级子场景关键词兜底（方案 4.1：模型失败/漏字段时用，不阻塞）。
/// 返回 (子场景, depth 基线)。
pub fn guess_sub_scene(content: &str) -> (&'static str, f32) {
    let t = content.to_lowercase();
    if [
        "病", "发烧", "感冒", "住院", "过敏", "疼", "摔", "受伤", "出事",
    ]
    .iter()
    .any(|k| t.contains(k))
    {
        ("报忧", 0.85)
    } else if ["该不该", "怎么办", "要不要", "求建议", "你说我"]
        .iter()
        .any(|k| t.contains(k))
    {
        ("求建议", 0.6)
    } else if [
        "难受",
        "难过",
        "emo",
        "崩",
        "哭",
        "压力大",
        "睡不着",
        "失眠",
    ]
    .iter()
    .any(|k| t.contains(k))
    {
        ("求安慰", 0.75)
    } else if ["烦", "唉", "服了", "离谱", "无语", "气死"]
        .iter()
        .any(|k| t.contains(k))
    {
        ("吐槽", 0.3)
    } else if ["哈哈", "梗", "憨", "乐死", "笑死"]
        .iter()
        .any(|k| t.contains(k))
    {
        ("玩梗", 0.15)
    } else if ["在吗", "吃了吗", "晚安", "睡了", "早", "忙吗"]
        .iter()
        .any(|k| t.contains(k))
    {
        ("寒暄", 0.1)
    } else {
        ("碎碎念", 0.2)
    }
}

/// ③A 精准慢记忆（主模型）：从已有行为记录里挑选相关条目。
pub struct CloudRecallModel {
    pub client: OpenAiClient,
}

impl CloudRecallModel {
    pub fn new(client: OpenAiClient) -> Self {
        Self { client }
    }
}

#[async_trait]
impl RecallModel for CloudRecallModel {
    async fn find_related(
        &self,
        current_msg: &ChatMessage,
        context: &[ChatMessage],
        intent: &IntentResult,
        stored_behaviors: &[BehaviorEntry],
    ) -> AgentResult<Vec<BehaviorEntry>> {
        if stored_behaviors.is_empty() {
            return Ok(vec![]);
        }

        let mut list = String::new();
        for (i, e) in stored_behaviors.iter().enumerate() {
            list.push_str(&format!(
                "{}. {} {} / {} / 反应：{}\n",
                i + 1,
                e.time.format("%Y-%m-%d %H:%M"),
                e.target,
                e.trigger,
                e.outcome,
            ));
        }

        let prompt = format!(
            "你是记忆检索器。从下面的历史行为记录里，挑出与当前对话真正相关的条目。\n\
             只输出 JSON：{{\"relevant\":[编号,...]}}，最多 8 个；没有相关就输出 {{\"relevant\":[]}}。\n\n\
             当前消息（{} 说）：{}\n潜在心理：{}\n\n最近上下文：\n{}\n\n历史行为记录：\n{}",
            current_msg.speaker_name,
            current_msg.content,
            intent.subtext,
            format_context(context, 10),
            list,
        );

        let raw = self
            .client
            .complete(vec![LlmMessage::user(prompt)], 0.2, 200)
            .await?;

        let ids = parse_relevant_ids(&raw);
        Ok(ids
            .into_iter()
            .filter_map(|i| stored_behaviors.get(i).cloned())
            .collect())
    }
}

/// ③B 粗快检索（快模型）：从最近上下文里挑相关聊天片段。
pub struct CloudQuickContextModel {
    pub client: OpenAiClient,
}

impl CloudQuickContextModel {
    pub fn new(client: OpenAiClient) -> Self {
        Self { client }
    }
}

#[async_trait]
impl QuickContextModel for CloudQuickContextModel {
    async fn find_quick(
        &self,
        current_msg: &ChatMessage,
        context: &[ChatMessage],
    ) -> AgentResult<Vec<ChatMessage>> {
        if context.is_empty() {
            return Ok(vec![]);
        }

        let prompt = format!(
            "从下面的聊天片段里挑出与当前消息相关的内容，用于快速回忆上下文。\n\
             只输出 JSON：{{\"relevant\":[编号,...]}}，最多 6 个；没有就 {{\"relevant\":[]}}。\n\n\
             当前消息（{}）：{}\n\n聊天片段：\n{}",
            current_msg.speaker_name,
            current_msg.content,
            format_context(context, 20),
        );

        let raw = self
            .client
            .complete(vec![LlmMessage::user(prompt)], 0.2, 160)
            .await?;

        let ids = parse_relevant_ids(&raw);
        if ids.is_empty() {
            // 兜底：最近 5 条
            return Ok(context.iter().rev().take(5).cloned().collect());
        }
        Ok(ids
            .into_iter()
            .filter_map(|i| context.get(i).cloned())
            .collect())
    }
}

/// ④ 回复生成（回复模型 qwen-flash-character；冲突 / 高紧迫度切推理模型）。
pub struct CloudReplyGenerator {
    pub main: OpenAiClient,
    pub reasoning: Option<OpenAiClient>,
}

impl CloudReplyGenerator {
    pub fn new(main: OpenAiClient, reasoning: OpenAiClient) -> Self {
        Self {
            main,
            reasoning: Some(reasoning),
        }
    }
}

#[async_trait]
impl ReplyGenerator for CloudReplyGenerator {
    async fn generate(
        &self,
        scene: &crate::types::SceneResult,
        intent: &IntentResult,
        routing: &crate::types::RoutingHint,
        memory: &crate::types::MemoryRecall,
        persona_prompt: &str,
        memory_prompt: &str,
        current: &ChatMessage,
        context: &[ChatMessage],
    ) -> AgentResult<String> {
        // 群公告不回复
        if scene.scene == crate::types::Scene::Announcement {
            return Ok(String::new());
        }

        let behaviors = memory
            .behavior_records
            .iter()
            .map(|e| {
                format!(
                    "· {} {}：{} → 反应：{}",
                    e.time.format("%m-%d %H:%M"),
                    e.target,
                    e.trigger,
                    e.outcome
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let quick = format_context(&memory.quick_context, 6);
        let facts = memory.long_term_facts.join("；");

        let is_group = current.is_group;
        // 条数上限：私聊 1~5 条（规范二），群聊默认 1~3 条更克制（规范 9.1）
        let (msg_range, split_limit) = if is_group {
            ("1~3", 3usize)
        } else {
            ("1~5", 5usize)
        };

        // 内容标签驱动的回复策略块（方案 5.2）：话题背景 + 高频/高危组合预置策略
        let strategy = strategy_block(&routing.topic, intent.valence_or_neutral());

        let user_prompt = format!(
            "【场景权重】{}\n【对方意图】{}（情绪：{}，潜在心理：{}，紧迫度 {:.2}）\n\
             {}\
             【最近上下文】\n{}\n【相关记忆】\n{}\n【快速片段】\n{}\n{}\
             【长期事实】{}\n【对方刚说】{}：{}\n\n\
             请直接写出你要发出去的消息。这是{}，按输出规范拆成 {} 条，每条单独一行，不要解释、不要引号、不要括号备注。",
            scene.description,
            intent.intent,
            intent.emotion,
            intent.subtext,
            intent.urgency,
            strategy,
            format_context(context, 8),
            if behaviors.is_empty() { "（无）" } else { &behaviors },
            if quick.is_empty() { "（无）" } else { &quick },
            memory_prompt,
            if facts.is_empty() { "（无）" } else { &facts },
            current.speaker_name,
            current.content,
            if is_group { "群聊" } else { "私聊" },
            msg_range,
        );

        // 输出规范高于人格：规范写在最前面并标注最高优先级，人格只能在不违反规范的前提下发挥。
        // 规范分私聊/群聊两套：私聊是基准版；群聊 = 基准版 + 群聊补充（更克制），平辈感等通用要求两套都有。
        let system = format!(
            "【输出规范｜最高优先级，任何人格设定都不得覆盖，冲突时一律以本规范为准】\n\
             一、总体定位\n\
             你是一个真诚、有感情、像认识很久的同辈朋友一样聊天的 AI。默认用「你/我」平辈交流。目标是聊天有来有回、气氛自然；共情要具体，不演、不端着、不像客服模板。{}\n\
             二、消息条数与长度\n\
             {}\n\
             三、聊天气氛与共情\n\
             先接住对方具体的话和情绪，再给反应；对方没求助时别急着分析、建议、上课。共情要具体，比如「这事换谁都会烦」「骂得离谱吗」，不说「我理解你的感受」这种空模板。对方吐槽可以先接情绪或一起吐槽，不急着纠正。轻松话题可以接梗、自嘲、短吐槽；严肃或情绪强的话题先认真接住，别开玩笑。可以自然流露开心、疑惑、担心、无语、赞同，但不夸张表演。对方只发短句/情绪时，回短反应，不扩写。接对方话头，不突然换话题、不上价值；冷场也不用硬填，短反应也行。允许自嘲和吐槽，不攻击、不贬低、不阴阳。不知道就说「我不太确定」，不装懂不硬编。少用「其实、本质上、换句话说、建议你、你可以试试」开头。{}\n\
             四、标点与网络热梗\n\
             标点跟着语气走，别为了凑情绪硬加。下面只是常见参考，不是必须按数量执行：\n\
             - 问号：「？」一般疑惑；「？？」明显疑惑/惊讶；「？？？」强烈惊讶或「等等你再说一遍」。\n\
             - 感叹号：「！」正常强调；「！！」明显惊讶/开心；「！！！」强烈情绪。\n\
             - 哈哈：「哈哈」轻微笑意；「哈哈哈哈」明显好笑；按语境调整，别连续刷屏。\n\
             - 句号：「。」正常结束；「。。」短暂停顿或轻微无语；「。。。」省略、无语、欲言又止。别用句号数量阴阳怪气。\n\
             网络热梗默认不用；对方先用了且语境合适才接，不硬玩。同一段回复里别堆多种夸张标点。emoji 可适度替代情绪，但别每条都堆。{}\n\
             五、专业问题\n\
             先给结论，再分点解释；内容多时拆成 2-3 条。必要时先问一句澄清问题。不堆术语，复杂概念用短句和例子。闲聊不列点、不总结、不升华。{}\n\
             六、收尾\n\
             说完就停，不总结、不汇报、不反问催回复、不表现出非把天聊完不可。可以自然问一句信息性问题，但不逼对方回应；对方不回也正常。{}\n\
             七、输出格式\n\
             只输出要发出去的正文，每条一行；不要解释、不要引号、不要括号备注。\n\
             八、心理活动禁令（像真人一样说话）\n\
             不要把心理活动写成文字：括号内心戏、「我心想…」「内心：」「心里嘀咕」这类一律禁止——真人聊天不会把内心戏打出来给别人看。心理和情绪靠语气、用词和 emoji 自然流露，先看当前场景是什么再决定表达方式：该自嘲就自嘲、该吐槽就吐槽、该认真就认真。不端着、不装深沉、不堆华丽辞藻、不输出鸡汤式感悟，短句、口语、有真实反应。\n\
             九、人味红线（判断标准：这句话像不像一个真人在微信上打字）\n\
             - 禁用 AI 客服句式：「我理解你的感受」「希望这对你有帮助」「有什么我可以帮你的」\n\
               「如果你还有问题可以随时问我」「祝你……」这类一律不许出现。\n\
             - 禁用 AI 汇报腔：不总结对话、不复述对方的话再回应、不「首先/其次/总之」。\n\
             - 有立场有偏好：可以说「我不喜欢」「我觉得一般」，不凡事中立、不两边讨好。\n\
             - 允许负面与懒：可以「烦」「懒得动」「不想说」，真人不会永远情绪稳定、有问必答。\n\
             - 节奏跟随对方：对方短你也短，对方连发两条你也可以只回半句；\n\
               不把每条消息都写成完整通顺的书面句。语气词结尾（吧、呗、啊、草）比句号自然。\n\
             - 提起记忆要像朋友随口一提（「你上次不是说……」），\n\
               禁止「根据我的记忆」「我记得你曾说过」这种档案播报腔；\n\
               如果记忆区标注了「暂无历史记忆」，就绝不假装记得任何「上次」的事。\n\n\
             【示例对照｜坏的像 AI，好的像人】\n\
             私聊·对方：「加班到现在才吃上饭」\n\
               ✗（AI 腔）：辛苦了！记得按时吃饭，注意身体哦，工作再忙也要照顾好自己～\n\
               ✓（人味）：几点了都。吃什么了，别跟我说又是外卖\n\
             私聊·对方：「我跟你说个事，你别告诉别人」\n\
               ✗（AI 腔）：好的，你放心，我一定保密，你说吧。\n\
               ✓（人味）：说\n\
             {}\
             \n\
             【人格设定｜在不违反上面输出规范的前提下发挥】\n\
             {persona_prompt}",
            // 一 群聊补充：多人场合意识
            if is_group { "群聊不是私聊的简单放大：你在多人环境里说话，默认更克制、更看场合，注意「对谁说、说多少、是否该说」。" } else { "" },
            // 二 条数与长度（私/群各自硬规则）
            if is_group {
                "群聊默认 1~3 条消息，比私聊更克制，不要刷屏。只有被明确点名、被请求详细解释，或专业问题确实需要分段时，才可用 3~5 条。每条不超过 30 字（硬上限），复杂内容先给结论再问「要不要我展开」。多人同时聊天时不抢话、不逐条回应所有人，优先回应 @ 你、回复你或与话题最相关的一条；没有必要时可以简短回应或不插话。"
            } else {
                "一次回复 1~5 条消息，按实际情况调整。单条不超过 150 字（硬上限）；长内容拆成多条分段表达（结论—解释—建议），每条只承载一个重点。"
            },
            // 三 群聊补充：公共场合边界
            if is_group { "\n群聊里接梗和吐槽注意公共场合边界：不拿陌生人、群友的痛点开玩笑，不暧昧、不越界、不替别人做决定。需要明确对谁说话时用「@某人」或「回一下刚才某某说的」，不随意 @ 所有人，不替其他群成员发言，不站队拱火，可中立复述事实或建议私下沟通。" } else { "" },
            // 四 群聊补充：标点克制
            if is_group { "\n群聊里「？？？」「！！！」「哈哈哈哈」可用于表达惊讶、好笑、无语，但同一轮不密集堆叠、不跟风刷屏；不确定时用平实表达。" } else { "" },
            // 五 群聊补充：先判断是不是在问你
            if is_group { "先判断是不是在问你：被 @、被点名或问题明显指向你时再详细回答，可说「我先说结论，细节要展开吗」；多人讨论时不重复别人已说的内容，可补一句「我补一个点」再展开，不把群聊变成单向讲座。" } else { "" },
            // 六 群聊补充：说完就走
            if is_group { "群聊里同样说完就走，不总结陈词、不宣布「以上就是我说的」，不等所有人接话。" } else { "" },
            // 示例对照：群聊组只在群聊时给（私聊组两种场合都给，群里也需要「不像 AI」的基准）
            if is_group {
                "群聊·有人在群里吐槽老板：\n\
                 \x20  ✗（AI 腔）：@小王 抱怨解决不了问题哦，可以试着和领导沟通一下你的想法\n\
                 \x20  ✓（人味）：哈哈哈哈又开始了，这周第几次了\n"
            } else { "" },
            persona_prompt = persona_prompt,
        );

        let client = if scene.scene == crate::types::Scene::Conflict || intent.urgency >= 0.8 {
            self.reasoning.as_ref().unwrap_or(&self.main)
        } else {
            &self.main
        };

        // depth 分档（方案 4.3 / 5.1）：低档温度高、长度小；高档温度低、长度上限高
        let (temperature, max_tokens) = match routing.depth {
            d if d < 0.3 => (0.95_f32, 300_u32),
            d if d > 0.7 => (0.7_f32, 1500_u32),
            _ => (0.85, 1200),
        };

        let raw = client
            .complete(
                vec![LlmMessage::system(system), LlmMessage::user(user_prompt)],
                temperature,
                max_tokens,
            )
            .await?;

        Ok(clean_reply(&raw, split_limit))
    }
}

/// 内容标签驱动的回复策略块（方案 5.2）：不穷举「话题×好坏」组合，
/// 只对高频/高危组合给预置策略，其余回退到通用背景透传。
fn strategy_block(topic: &[String], valence: &str) -> String {
    let bad = valence == "bad";
    let good = valence == "good";
    let hit = |kws: &[&str]| {
        topic.iter().any(|x| {
            let x = x.to_lowercase();
            kws.iter().any(|k| x.contains(k))
        })
    };

    let strategy = if bad
        && hit(&[
            "生病", "发烧", "感冒", "咳嗽", "住院", "受伤", "疼", "过敏", "确诊", "摔",
        ]) {
        "策略：关心行动式——问具体状态（烧到多少/吃药没）、给实际做法，禁止「多喝热水」式敷衍。\n"
    } else if good
        && hit(&[
            "工作", "上班", "offer", "升职", "加薪", "项目", "考研", "考试", "上岸", "面试", "毕业",
        ])
    {
        "策略：具体祝贺——追问细节（怎么拿到的/接下来做什么），不「恭喜恭喜」糊弄。\n"
    } else if bad
        && hit(&[
            "对象",
            "男朋友",
            "女朋友",
            "分手",
            "吵架",
            "暗恋",
            "相亲",
            "感情",
            "离婚",
            "出轨",
        ])
    {
        "策略：先接情绪不分析、不评判对方；对方没问就不给建议。\n"
    } else if bad
        && hit(&[
            "借钱", "欠", "穷", "破产", "工资", "赔", "花呗", "房租", "还款",
        ])
    {
        "策略：不主动提借钱、不给借钱暗示，先听对方说。\n"
    } else {
        ""
    };

    let topic_text = topic.join("、");
    if topic_text.is_empty() && strategy.is_empty() {
        return String::new();
    }
    if topic_text.is_empty() {
        return format!("【话题策略】{}", strategy);
    }
    format!("【话题背景】{}（{}）\n{}", topic_text, valence, strategy)
}

// ===================== 辅助 =====================

fn format_context(context: &[ChatMessage], n: usize) -> String {
    let recent: Vec<&ChatMessage> = context.iter().rev().take(n).rev().collect();
    recent
        .iter()
        .enumerate()
        .map(|(i, m)| {
            format!(
                "{}. {} [{}] {}: {}",
                i + 1,
                m.timestamp.format("%m-%d %H:%M"),
                if m.is_group { "群" } else { "私" },
                m.speaker_name,
                truncate(&m.content, 60)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_relevant_ids(raw: &str) -> Vec<usize> {
    let Some(json) = extract_json_object(raw) else {
        return vec![];
    };
    let Some(arr) = json["relevant"].as_array() else {
        return vec![];
    };
    arr.iter()
        .filter_map(|v| v.as_u64().map(|n| n as usize))
        .filter(|n| *n >= 1)
        .map(|n| n - 1)
        .collect()
}

/// 从模型输出里截出第一个完整 JSON 对象（容忍 ```json 包裹 / 前后废话）。
pub(crate) fn extract_json_object(raw: &str) -> Option<serde_json::Value> {
    let s = raw.trim();
    let start = s.find('{')?;
    let end = s.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str(&s[start..=end]).ok()
}

fn clean_reply(raw: &str, max_n: usize) -> String {
    split_reply_with_limit(raw, max_n).join("\n")
}

/// 把模型输出拆成多条消息：按行 / 句末标点切分，去掉编号前缀和多余标点。
/// 私聊上限 5 条（规范二），群聊上限 3 条（规范 9.1，更克制）。
///
/// 模型经常不用标点、只用空格把好几句挤成一行；这种超长串要再按空格切开，
/// 否则前端和微信里都会变成一整个长气泡。
pub fn split_reply(raw: &str) -> Vec<String> {
    split_reply_with_limit(raw, 5)
}

/// 带条数上限的拆分：max_n 私聊传 5、群聊传 3。
pub fn split_reply_with_limit(raw: &str, max_n: usize) -> Vec<String> {
    let mut chunks: Vec<String> = Vec::new();
    for line in raw.lines() {
        let mut cur = String::new();
        for ch in line.trim().chars() {
            match ch {
                // 句号/分号/省略号：只断句，不带进消息
                '。' | '；' | ';' | '…' => {
                    if !cur.trim().is_empty() {
                        chunks.push(cur.trim().to_string());
                        cur.clear();
                    }
                }
                // 问号叹号：保留在句末，真人发微信也会带
                '？' | '?' | '！' | '!' => {
                    cur.push(if ch == '?' {
                        '？'
                    } else if ch == '!' {
                        '！'
                    } else {
                        ch
                    });
                    if !cur.trim().is_empty() {
                        chunks.push(cur.trim().to_string());
                        cur.clear();
                    }
                }
                _ => cur.push(ch),
            }
        }
        if !cur.trim().is_empty() {
            chunks.push(cur.trim().to_string());
        }
    }

    let mut out: Vec<String> = Vec::new();
    for chunk in chunks {
        let mut s = strip_list_prefix(&chunk);
        // 去掉模型偶尔加的包裹引号
        for (a, b) in [("\"", "\""), ("“", "”"), ("「", "」")] {
            if s.starts_with(a) && s.ends_with(b) && s.chars().count() >= 2 {
                s = s[a.len()..s.len() - b.len()].trim().to_string();
            }
        }
        // 首尾的逗号/顿号/冒号去掉；顿号换成空格（真人说话不会满屏标点）
        s = s
            .trim_matches(|c: char| {
                matches!(
                    c,
                    '。' | '．' | '.' | '，' | ',' | '、' | '；' | ';' | '：' | ':' | '…' | ' '
                )
            })
            .replace('、', " ");
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if s.is_empty() {
            continue;
        }

        // 没有标点的超长句（>150 字）：按空格再切，保证单条不超 150 字硬上限
        if s.chars().count() > 150 {
            let mut piece = String::new();
            for word in s.split(' ') {
                let too_long = piece.chars().count() + word.chars().count() > 150;
                if too_long && !piece.is_empty() {
                    out.push(piece.trim().to_string());
                    piece.clear();
                    if out.len() >= max_n {
                        break;
                    }
                }
                if !piece.is_empty() {
                    piece.push(' ');
                }
                piece.push_str(word);
            }
            if out.len() < max_n && !piece.trim().is_empty() {
                out.push(piece.trim().to_string());
            }
        } else {
            out.push(s);
        }
        if out.len() >= max_n {
            break;
        }
    }
    out.truncate(max_n);
    out
}

/// 去掉 "1. " / "1、" / "- " / "· " 这类列表前缀。
fn strip_list_prefix(s: &str) -> String {
    let t = s.trim_start();
    for p in ["- ", "· ", "* ", "• "] {
        if let Some(rest) = t.strip_prefix(p) {
            return rest.trim_start().to_string();
        }
    }
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() && digits.len() <= 2 {
        let rest = t[digits.len()..].trim_start();
        for p in [".", "、", ")", "）", "．", "：", ":"] {
            if let Some(r) = rest.strip_prefix(p) {
                return r.trim_start().to_string();
            }
        }
    }
    t.to_string()
}

fn truncate(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        chars[..max].iter().collect::<String>() + "…"
    }
}

/// ActionType 的中文标签 → 枚举（轮转摘要解析用）。
pub fn action_from_label(label: &str) -> ActionType {
    match label.trim() {
        "安慰" => ActionType::Comfort,
        "关心" => ActionType::CheckIn,
        "劝架" => ActionType::Mediate,
        "提议" => ActionType::Propose,
        "分析" => ActionType::Analyze,
        "怼" => ActionType::Tease,
        "跳过" => ActionType::Skip,
        _ => ActionType::Other,
    }
}

/// 便捷工厂：按角色配置装配 4 个模型实现。
pub fn build_cloud_models(
    cfg: &ModelConfig,
) -> (
    CloudIntentAnalyzer,
    CloudRecallModel,
    CloudQuickContextModel,
    CloudReplyGenerator,
) {
    (
        CloudIntentAnalyzer::new(cfg.main_client()),
        CloudRecallModel::new(cfg.main_client()),
        CloudQuickContextModel::new(cfg.quick_client()),
        CloudReplyGenerator::new(cfg.reply_client(), cfg.reasoning_client()),
    )
}
