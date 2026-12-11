//! AgentPipeline v3 —— 简化版 5 步线性管线。
//!
//! 用户设计（精确还原）：
//!   ① 接收用户消息 → 记录意图+潜在心理 → 追加上下文
//!   ② 路由仅进行场景分类 → 追加上下文
//!   ③ 记忆层（两路并发）
//!        模型 A 精准慢：在上下文中找相关记忆 + 明确时间 → BehaviorEntry 列表
//!        模型 B 粗快：快速找聊天片段 → Vec<ChatMessage>
//!        ⚠ 新消息监听从思考一开始（Step ① 之前）就常开，不是到第三层才开：
//!          - ①② 执行期间每步做完就非阻塞抽取（drain_pending），不漏连发
//!          - ③ 里 5s 防抖等静默，整批并入 B 的上下文
//!          - 思考与记录并行：新消息只做两件事 —— 实时落库 + 追加进 B 的执行内容
//!          - 新消息不改变①②：不触发重新意图分析、不重新场景路由
//!          - B 不重复跑：等 A 完成后，用含全部追加消息的上下文跑一次 B
//!          - A 与 B 各跑一次，最终回复用 A 的稳定结果 + B 的实时结果
//!   ④ 回复总结（人格 + 场景 + 记忆 → 输出）
//!   ⑤ 发送 + 追加上下文
//!      行为记忆不在每轮生成 —— 只在轮转时由轮转模型从旧消息统一总结：
//!        - BehaviorEntry：时间 + 对象 + 对方身边发生了什么 + Agent 回复行为类型 + 对方的反应
//!        - 用户习惯（生病/喜好/习惯）：含源消息时间点 + 完整原始消息
//!      轮转后行为记忆与用户习惯各自只保留最近 20 条；
//!      上下文占用 = 滚动上下文 + 行为记忆 + 用户习惯 三层总和。

use crate::error::{AgentError, AgentResult};
use crate::group::{GroupDedup, GroupMemberMemory};
use crate::memory::summarizer::SessionSummarizer;
use crate::memory::{memory_scope_for_conversation, BehaviorStore, MemoryLayer};
use crate::models::{IntentAnalyzer, QuickContextModel, RecallModel, ReplyGenerator};
use crate::personality::{Persona, PersonaLibrary};
use crate::scene::SceneRouter;
use crate::types::{
    BehaviorEntry, ChatMessage, Direction, MemoryRecall, ThinkingStep, TurnInput, TurnTrace,
};
use std::sync::Arc;

// broadcast: 微信轮询实时推新消息 → B 任务在 debounce 期间可以监听并立即重跑
use tokio::sync::broadcast;

/// AgentPipeline v3 —— 5 步线性。
pub struct AgentPipeline {
    pub memory: MemoryLayer,
    pub behavior_store: BehaviorStore,
    pub scene_router: SceneRouter,
    pub persona: Persona,
    pub personas: PersonaLibrary,
    pub group_dedup: GroupDedup,
    pub group_members: GroupMemberMemory,

    /// 当前会话作用域。行为记忆、习惯和轮转结果都只在这个作用域内读写。
    current_scope: String,

    intent_analyzer: Arc<dyn IntentAnalyzer>,
    recall_model: Arc<dyn RecallModel>,
    quick_model: Arc<dyn QuickContextModel>,
    reply_generator: Arc<dyn ReplyGenerator>,

    /// 轮转摘要模型（DeepSeek Flash）。未配置时回退规则版摘要。
    summarizer_client: Option<crate::llm::OpenAiClient>,

    /// 轮转后台化（方案 3.1 / 六-2）：全量再整理在后台 spawn 执行，不阻塞当前回复；
    /// 后台任务直接落盘 + 把结果经此通道送回，下一次 run() 开头统一应用到内存。
    rotation_tx: tokio::sync::mpsc::UnboundedSender<RotationResult>,
    rotation_rx: Option<tokio::sync::mpsc::UnboundedReceiver<RotationResult>>,

    /// 新消息广播接收器：记忆层 B 的 5s 防抖 + 中途注入用。
    /// 由外层（tauri 轮询循环）在每次 run 前通过 set_new_msg_rx 装填。
    new_msg_rx: Option<broadcast::Receiver<ChatMessage>>,
}

/// 后台轮转的产物（全量再整理后的两套记忆）。
#[derive(Debug, Clone, Default)]
pub struct RotationResult {
    pub scope: String,
    pub entries: Vec<BehaviorEntry>,
    pub habits: Vec<crate::memory::UserHabit>,
}

// Arc 需要 Send+Sync 才能跨 await
fn _assert_send_sync<T: Send + Sync>() {}
fn _compile_check() {
    _assert_send_sync::<Arc<dyn IntentAnalyzer>>();
}

impl AgentPipeline {
    pub fn new(
        data_dir: impl AsRef<std::path::Path>,
        intent: impl IntentAnalyzer + 'static,
        recall: impl RecallModel + 'static,
        quick: impl QuickContextModel + 'static,
        reply: impl ReplyGenerator + 'static,
    ) -> Self {
        let dir = data_dir.as_ref();
        let (rotation_tx, rotation_rx) = tokio::sync::mpsc::unbounded_channel::<RotationResult>();
        Self {
            memory: MemoryLayer::new(dir),
            behavior_store: BehaviorStore::new(dir.join("behavior_entries.json")),
            scene_router: SceneRouter::new(),
            persona: Persona::default(),
            personas: PersonaLibrary::new(dir),
            group_dedup: GroupDedup::new(),
            group_members: GroupMemberMemory::new(),
            current_scope: String::new(),
            intent_analyzer: Arc::new(intent),
            recall_model: Arc::new(recall),
            quick_model: Arc::new(quick),
            reply_generator: Arc::new(reply),
            summarizer_client: None,
            rotation_tx,
            rotation_rx: Some(rotation_rx),
            new_msg_rx: None,
        }
    }

    /// 装填新消息广播接收器（每次 run 之前调一次）。
    /// 轮询循环检测到新消息时 broadcast::Sender 发送，B 模型据此防抖/中途注入。
    pub fn set_new_msg_rx(&mut self, rx: broadcast::Receiver<ChatMessage>) {
        self.new_msg_rx = Some(rx);
    }

    /// 按云端模型配置装配整条管线（全部角色均走云端 API）。
    pub fn cloud(data_dir: impl AsRef<std::path::Path>, cfg: &crate::llm::ModelConfig) -> Self {
        let (intent, recall, quick, reply) = crate::models::build_cloud_models(cfg);
        let mut pipeline = Self::new(data_dir, intent, recall, quick, reply);
        pipeline.apply_model_config(cfg);
        pipeline
    }

    /// 首次保存 API Key 后热更新云端模型，无需重启应用。
    pub fn apply_model_config(&mut self, cfg: &crate::llm::ModelConfig) {
        let (intent, recall, quick, reply) = crate::models::build_cloud_models(cfg);
        self.intent_analyzer = Arc::new(intent);
        self.recall_model = Arc::new(recall);
        self.quick_model = Arc::new(quick);
        self.reply_generator = Arc::new(reply);
        self.memory.context.context_window = cfg.context_window;
        self.summarizer_client = Some(cfg.rotation_client());
    }

    /// 模型未配置时的回退（让管线能跑通，方便前端联调）。
    pub fn null(data_dir: impl AsRef<std::path::Path>) -> Self {
        use crate::models::{
            NullIntentAnalyzer, NullQuickContextModel, NullRecallModel, NullReplyGenerator,
        };
        Self::new(
            data_dir,
            NullIntentAnalyzer,
            NullRecallModel,
            NullQuickContextModel,
            NullReplyGenerator,
        )
    }

    pub fn current_scope(&self) -> &str {
        &self.current_scope
    }

    pub fn set_conversation_scope(&mut self, scope: &str) {
        let scope = memory_scope_for_conversation(scope);
        self.current_scope = scope.clone();
        self.memory.set_focus_room(Some(scope));
    }

    pub fn set_persona_by_id(&mut self, id: &str) -> bool {
        let Some(persona) = self.personas.set_persona(id) else {
            return false;
        };
        self.persona = persona;
        true
    }

    // ========== 5 步线性推理 ==========

    pub async fn run(&mut self, input: TurnInput) -> AgentResult<TurnOutput> {
        let conversation_key = input
            .incoming
            .conversation_key()
            .unwrap_or_else(|| format!("legacy:{}", input.incoming.speaker_id));
        let scope = memory_scope_for_conversation(&conversation_key);
        self.set_conversation_scope(&scope);
        // 后台轮转产物先应用到内存（上次 run 触发的全量再整理此时已落盘完成）
        self.apply_pending_rotation();

        let mut trace = TurnTrace::default();
        let mut steps: Vec<ThinkingStep> = vec![];
        let push_step = |steps: &mut Vec<ThinkingStep>, tag: &str, detail: &str, done: bool| {
            steps.push(ThinkingStep {
                tag: tag.to_string(),
                detail: detail.to_string(),
                done,
            });
        };

        // ===== 新消息监听常开：从思考一开始（Step ① 之前）就取走接收器 =====
        // ①② 执行期间每步做完就非阻塞抽一次（drain_pending），③ 里再做 5s 防抖等静默。
        // 收到的所有新消息统一并入记忆层 B 的上下文，监听一直开到 B 最终结果落定。
        let mut rx_opt = self.new_msg_rx.take();
        let mut live_new: Vec<ChatMessage> = vec![];

        // ========== Step ① 意图 + 心理分析 → 追加上下文 ==========
        push_step(&mut steps, "①意图", "分析意图+潜在心理…", false);
        // 先取本会话的近期上下文，让意图/场景能结合前面说过的话（否则对方连发几条会只看最后一句）。
        let ctx_before = self.memory.context.recent();
        let intent = self
            .intent_analyzer
            .analyze(&input.incoming, &ctx_before)
            .await?;
        push_step(
            &mut steps,
            "①意图",
            &format!(
                "intent={} 子场景={} 话题={:?} 好坏={} depth={:.2} 情绪={} 紧迫度={:.2}",
                intent.intent,
                intent.sub_scene,
                intent.topic,
                intent.valence_or_neutral(),
                final_depth(&intent),
                intent.emotion,
                intent.urgency
            ),
            true,
        );
        trace.intent = intent.clone();

        // ===== depth 思考权重（方案 4.3）：子场景预置基线 + 模型微调，valence=bad 抬一档 =====
        let depth = final_depth(&intent);
        let routing = crate::types::RoutingHint {
            sub_scene: intent.sub_scene.clone(),
            topic: intent.topic.clone(),
            valence: intent.valence.clone(),
            depth,
        };
        // 快车道 = depth 路由低档（原「短消息早退」收编，方案 4.3）。
        // 防误判保留：短消息但含问号/情绪词的不过快车道；urgency ≥ 0.3 一律走全流程。
        let fast_lane =
            depth < 0.3 && intent.urgency < 0.3 && !looks_important(&input.incoming.content);

        // ========== Step ① 追加上下文：对方消息 + 意图/心理分析 ==========
        // 顺序：先对方原话，再分析（分析引用原话，不能反）。
        // 去重：如果这条消息在上一轮思考期间已被实时记录过（经 broadcast 注入），
        // 就不再重复落库，只照常做意图分析。
        if !self.memory.already_recorded(&input.incoming.id) {
            self.memory.push(input.incoming.clone());
        }
        self.memory.push(ChatMessage {
            id: format!("intent-{}", input.incoming.id),
            direction: Direction::System,
            speaker_id: "agent".into(),
            speaker_name: "[Agent 内部]".into(),
            content: format!(
                "意图分析：意图={} 情绪={} 潜在心理={} 紧迫度={:.2}",
                intent.intent,
                intent.emotion,
                truncate(&intent.subtext, 60),
                intent.urgency,
            ),
            timestamp: input.incoming.timestamp,
            is_group: input.incoming.is_group,
            room_id: input.incoming.room_id.clone(),
            conversation_key: input.incoming.conversation_key(),
        });

        // ① 执行期间来的新消息先收下（非阻塞），统一并入 B 的上下文
        let n = drain_pending(rx_opt.as_mut(), &mut live_new);
        if n > 0 {
            // 思考与记录并行：新消息立即落库（SQLite + 上下文），不等这轮结束
            for m in live_new.iter().rev().take(n).rev() {
                self.memory.push(m.clone());
            }
            push_step(
                &mut steps,
                "①意图",
                &format!("思考期间检测到 {n} 条新消息，已实时记录并入记忆层 B 上下文"),
                true,
            );
        }

        // ========== Step ② 场景分类 → 追加上下文 ==========
        push_step(&mut steps, "②场景", "场景分类…", false);
        let scene_result = self.scene_router.route(&input.incoming, &ctx_before);
        push_step(
            &mut steps,
            "②场景",
            &format!("命中场景：{}", scene_result.description),
            true,
        );
        trace.scene = scene_result.clone();

        // ========== Step ② 追加上下文：场景分类（独立一条，不与意图合并） ==========
        self.memory.push(ChatMessage {
            id: format!("scene-{}", input.incoming.id),
            direction: Direction::System,
            speaker_id: "agent".into(),
            speaker_name: "[Agent 内部]".into(),
            content: format!("场景分类：{}", scene_result.description),
            timestamp: input.incoming.timestamp,
            is_group: input.incoming.is_group,
            room_id: input.incoming.room_id.clone(),
            conversation_key: input.incoming.conversation_key(),
        });

        // ② 执行期间来的新消息同样收下（监听常开）
        let n = drain_pending(rx_opt.as_mut(), &mut live_new);
        if n > 0 {
            // 思考与记录并行：新消息立即落库（SQLite + 上下文）
            for m in live_new.iter().rev().take(n).rev() {
                self.memory.push(m.clone());
            }
            push_step(
                &mut steps,
                "②场景",
                &format!("思考期间检测到 {n} 条新消息，已实时记录并入记忆层 B 上下文"),
                true,
            );
        }

        // ========== Step ③ 记忆层（depth 路由 + A/B 真并行，方案 4.3 / 六-1） ==========
        push_step(
            &mut steps,
            "③记忆",
            if fast_lane {
                "快车道（depth 低档）：跳过模型 A/B，只取最近 5 条 + 习惯 Top3"
            } else if depth > 0.7 {
                "两路并发记忆召回（模型 A 精准慢 + 模型 B 粗快）…"
            } else {
                "中档：模型 B 粗快 + 本地标签匹配（跳过模型 A）…"
            },
            false,
        );

        let ctx_for_recall = self.memory.context.recent();
        let intent_clone = intent.clone();
        // 对象仍按 speaker_id 区分；作用域由 conversation_key 隔离。
        let target_speaker = input.incoming.speaker_id.clone();

        // 记忆层整段包进作用域：内部 future 借着 self 的模型字段，
        // 必须在 Step ⑤ 的 &mut self（轮转）之前结束生命周期。
        let (behavior_records, quick_context) = {
            let stored_behaviors = self.behavior_store.get_recent(&scope, &target_speaker, 20);

            if fast_lane {
                // 快车道：不防抖（省 5s 延迟），非阻塞收一次已到达的消息即可
                let n = drain_pending(rx_opt.as_mut(), &mut live_new);
                if n > 0 {
                    for m in live_new.iter().skip(live_new.len() - n) {
                        self.memory.push(m.clone());
                    }
                    push_step(
                        &mut steps,
                        "③记忆",
                        &format!("思考期间检测到 {n} 条新消息，已实时记录"),
                        true,
                    );
                }
                self.new_msg_rx = rx_opt;
                // 最近 5 条真实消息（系统注入的分析记录不算对话）
                let quick: Vec<ChatMessage> = ctx_for_recall
                    .iter()
                    .rev()
                    .filter(|m| m.direction != Direction::System)
                    .take(5)
                    .cloned()
                    .collect();
                (Vec::new(), quick)
            } else {
                // A/B 真并行 + 超时兜底（方案六-1）：A（仅高档）与 B 同时发起；
                // A 超 8s → 空结果继续；B 超时 → 取最近 N 条。任何一路失败不阻塞回复。
                let use_a = depth > 0.7;
                let recall_fut = async {
                    if !use_a {
                        return Ok(Vec::new());
                    }
                    let f = self.recall_model.find_related(
                        &input.incoming,
                        &ctx_for_recall,
                        &intent_clone,
                        &stored_behaviors,
                    );
                    match tokio::time::timeout(std::time::Duration::from_secs(8), f).await {
                        Ok(r) => r,
                        Err(_) => {
                            tracing::warn!("模型 A 超时 8s，空结果继续");
                            Ok(Vec::new())
                        }
                    }
                };

                // 5s 防抖：等最后一波连发静默满 5s，整批并入 B 的上下文再跑 B
                if let Some(rx) = rx_opt.as_mut() {
                    let batch = debounce_recv(rx, std::time::Duration::from_secs(5)).await;
                    for m in batch.iter() {
                        self.memory.push(m.clone());
                    }
                    live_new.extend(batch);
                }
                if !live_new.is_empty() {
                    push_step(
                        &mut steps,
                        "③记忆",
                        &format!(
                            "防抖窗口捕获 {} 条连发新消息，并入模型 B 上下文",
                            live_new.len()
                        ),
                        true,
                    );
                }

                let mut ctx_b = ctx_for_recall.clone();
                for m in &live_new {
                    ctx_b.push(m.clone());
                }
                let quick_fut = async {
                    let f = self.quick_model.find_quick(&input.incoming, &ctx_b);
                    match tokio::time::timeout(std::time::Duration::from_secs(6), f).await {
                        Ok(Ok(v)) => v,
                        Ok(Err(e)) => {
                            tracing::warn!("模型 B 失败，取最近消息兜底：{e}");
                            ctx_b
                                .iter()
                                .rev()
                                .filter(|m| m.direction != Direction::System)
                                .take(5)
                                .cloned()
                                .collect()
                        }
                        Err(_) => {
                            tracing::warn!("模型 B 超时 6s，取最近消息兜底");
                            ctx_b
                                .iter()
                                .rev()
                                .filter(|m| m.direction != Direction::System)
                                .take(5)
                                .cloned()
                                .collect()
                        }
                    }
                };

                // A 与 B 真并发推进；期间来的新消息实时落库（B 的输入已定，供下一轮使用）
                tokio::pin!(recall_fut, quick_fut);
                let mut a_res: Option<Vec<BehaviorEntry>> = None;
                let mut b_res: Option<Vec<ChatMessage>> = None;
                while a_res.is_none() || b_res.is_none() {
                    tokio::select! {
                        r = &mut recall_fut, if a_res.is_none() => {
                            a_res = Some(r.unwrap_or_default());
                        }
                        r = &mut quick_fut, if b_res.is_none() => {
                            b_res = Some(r);
                        }
                        m = recv_new_msg(rx_opt.as_mut()) => {
                            if let Some(m) = m {
                                push_step(&mut steps, "③记忆",
                                    &format!("检测到新消息「{}」——实时记录，①②不受影响", truncate(&m.content, 30)),
                                    true);
                                self.memory.push(m.clone());
                                live_new.push(m);
                            } else {
                                // Lagged / 无发送方：歇一下再收，避免 select 空转
                                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            }
                        }
                    }
                }
                self.new_msg_rx = rx_opt;
                (a_res.unwrap_or_default(), b_res.unwrap_or_default())
            }
        }; // —— 记忆层作用域结束，内部 future 已释放

        push_step(
            &mut steps,
            "③记忆",
            &format!(
                "模型 A 命中 {} 条行为记录；模型 B 命中 {} 条聊天片段",
                behavior_records.len(),
                quick_context.len()
            ),
            true,
        );

        // 装配完整 MemoryRecall
        let mut recall = MemoryRecall {
            behavior_records: behavior_records.clone(),
            quick_context,
            long_term_facts: self.memory.facts.search(&target_speaker, 5),
            rolling_entries: self.behavior_store.get_recent(&scope, &target_speaker, 20),
            group_dedup_hints: vec![],
        };

        // 群聊 dedup
        if input.incoming.is_group {
            if let Some(room) = &input.incoming.room_id {
                self.group_members.register(
                    room,
                    &input.incoming.speaker_id,
                    &input.incoming.speaker_name,
                );
                self.group_dedup.observe(&input.incoming);
                recall.group_dedup_hints = self
                    .group_dedup
                    .build_hints(room, 5)
                    .iter()
                    .map(|h| format!("「{}」已说过相关话题", h.said_by))
                    .collect();
            }
        }

        trace.memory_recall = recall.clone();

        // ========== Step ④ 回复总结 ==========
        push_step(&mut steps, "④生成", "人格+场景+记忆 → 生成回复…", false);
        let persona_prompt = self.persona.build_prompt(&scene_result);

        // 记忆注入按子场景分派（方案 5.1）：检索和注入格式跟 sub_scene 走，不再所有场景灌同一坨；
        // token 预算按 depth 分档收紧（方案六-3）；冷启动明确写「无历史记忆」防幻觉。
        let habits_for_target: Vec<crate::memory::UserHabit> = self
            .memory
            .habits
            .get_for(&scope, &target_speaker)
            .into_iter()
            .cloned()
            .collect();
        let entries_prompt_text =
            build_memory_prompt(&routing, &recall.rolling_entries, &habits_for_target);

        let reply = match self
            .reply_generator
            .generate(
                &scene_result,
                &intent,
                &routing,
                &recall,
                &persona_prompt,
                &entries_prompt_text,
                &input.incoming,
                &ctx_for_recall,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                push_step(&mut steps, "④生成", &format!("⚠ 回复生成失败：{e}"), true);
                String::new()
            }
        };

        push_step(
            &mut steps,
            "④生成",
            if reply.is_empty() {
                "⚠ 回复为空（公告场景不回复，或模型未配置/生成失败）"
            } else {
                &reply
            },
            true,
        );
        trace.reply = reply.clone();

        // ========== Step ⑤ 发送 + 追加上下文 ==========
        // 行为记忆不在每轮生成 —— 只在上下文轮转时由轮转模型统一总结旧消息生成。
        push_step(
            &mut steps,
            "⑤收尾",
            "追加上下文（占用达 85% 才轮转生成行为记忆+用户习惯）…",
            false,
        );

        let now = chrono::Utc::now();
        let is_direct = input
            .incoming
            .conversation_key
            .as_deref()
            .map(|k| k.starts_with("direct:"))
            .unwrap_or(false);
        let outgoing = ChatMessage {
            id: format!("agent-outgoing-{}", now.timestamp_millis()),
            direction: Direction::Outgoing,
            speaker_id: "self".into(),
            speaker_name: if is_direct {
                self.persona.name.clone()
            } else {
                "我".into()
            },
            content: reply.clone(),
            timestamp: now,
            is_group: input.incoming.is_group,
            room_id: input.incoming.room_id.clone(),
            conversation_key: input.incoming.conversation_key(),
        };
        // 空回复（公告场景 / 生成失败）不入上下文，避免出现空的「我：」记录
        if !reply.is_empty() {
            self.memory.push(outgoing.clone());
        }
        push_step(
            &mut steps,
            "⑤收尾",
            "✅ 已追加上下文（行为记忆只在轮转时生成）",
            true,
        );

        // 上下文轮转 → 全量再整理（consolidate_all，方案 3.1 / 六-2）
        // 判定不变（三层总占用）；轮转执行移到后台 spawn，不阻塞当前回复：
        //   - rotate_out 同步截断滚动上下文（期间新消息照常进新的滚动上下文）
        //   - 「滚出的新段 + 现有全部行为记忆 + 全部习惯」交给后台一次 LLM 整体重写：
        //     合并去重 → 时间段式重写 → importance 打分 → 标签归并 → 覆盖写回
        //   - 结果经通道送回，下一次 run() 开头应用到内存（apply_pending_rotation）
        let usage_pct = self.memory_usage_ratio() * 100.0;
        let before_len = self.memory.context.len();
        if self.memory_usage_ratio() >= self.memory.context.policy.rotate_ratio {
            let old = self.memory.context.rotate_out();
            if !old.is_empty() {
                let drained = before_len.saturating_sub(self.memory.context.len());
                // 滚动摘要先用本地规则版顶上（不等 LLM），prompt 连续性不受后台延迟影响
                let preview = SessionSummarizer::roll_to_entries(&old);
                self.memory
                    .context
                    .set_rolling_summary(SessionSummarizer::entries_to_prompt(&preview, 50));
                let n_old = old.len();
                let n_entries = self.behavior_store.total_for_scope(&scope);
                let n_habits = self.memory.habits.total_for_scope(&scope);
                let client = self.summarizer_client.clone();
                let mut e_store = self.behavior_store.clone();
                let mut h_store = self.memory.habits.clone();
                let tx = self.rotation_tx.clone();
                let job_scope = scope.clone();
                tokio::spawn(async move {
                    let now = chrono::Utc::now();
                    let existing_entries = e_store.all_for_scope(&job_scope);
                    let existing_habits = h_store.all_for_scope(&job_scope);
                    let result = match &client {
                        Some(c) => match consolidate_via_llm(
                            c,
                            &old,
                            &existing_entries,
                            &existing_habits,
                            &job_scope,
                        )
                        .await
                        {
                            Ok(r) => r,
                            Err(e) => {
                                // LLM 失败：旧记忆原样保留 + 新段规则合并（幂等，下次轮转重试再整理）
                                tracing::warn!("全量再整理 LLM 失败，规则兜底合并：{e}");
                                merge_rule_based(
                                    &old,
                                    &existing_entries,
                                    &existing_habits,
                                    now,
                                    &job_scope,
                                )
                            }
                        },
                        None => merge_rule_based(
                            &old,
                            &existing_entries,
                            &existing_habits,
                            now,
                            &job_scope,
                        ),
                    };
                    // 后台任务直接覆盖写盘（幂等）
                    e_store.replace_scope(&job_scope, result.entries.clone());
                    h_store.replace_scope(&job_scope, result.habits.clone());
                    tracing::info!(
                        "后台轮转完成：滚出 {n_old} 条旧消息 → 全量再整理后行为记忆 {} 条 / 用户习惯 {} 条",
                        result.entries.len(), result.habits.len()
                    );
                    let _ = tx.send(result);
                });
                push_step(&mut steps, "⑤轮转",
                    &format!("⚠ 上下文总占用 {:.0}%，触发轮转：压缩 {} 条旧消息；全量再整理（含现有 {} 条行为记忆 + {} 条习惯）已转后台执行，不阻塞回复",
                        usage_pct, drained, n_entries, n_habits),
                    true);
                trace.rotation_entries = preview;
            }
        }

        trace.thinking_steps = steps;
        Ok(TurnOutput { reply, trace })
    }

    /// 把后台轮转（全量再整理）送回的结果应用到内存里的两个 store。
    /// 在每次 run() 开头调用：后台任务已直接落盘，这里只同步内存副本。
    fn apply_pending_rotation(&mut self) {
        let Some(rx) = self.rotation_rx.as_mut() else {
            return;
        };
        while let Ok(res) = rx.try_recv() {
            let scope = if res.scope.is_empty() {
                self.current_scope.clone()
            } else {
                res.scope
            };
            self.behavior_store.replace_scope(&scope, res.entries);
            self.memory.habits.replace_scope(&scope, res.habits);
        }
    }

    /// 上下文三层总占用（滚动上下文 + 行为记忆 + 用户习惯）的估算 token。
    pub fn memory_tokens(&self) -> usize {
        self.memory.context.current_tokens()
            + self.behavior_store.token_estimate_for(&self.current_scope)
            + self.memory.habits.token_estimate_for(&self.current_scope)
    }

    /// 三层总占用占窗口的比例（0.0 ~ 1.0+）。
    pub fn memory_usage_ratio(&self) -> f32 {
        let w = self.memory.context.context_window;
        if w == 0 {
            return 0.0;
        }
        self.memory_tokens() as f32 / w as f32
    }

    // ========== 状态查询 ==========

    pub fn status(&self) -> serde_json::Value {
        let m = &self.memory.context;
        let rolling = m.current_tokens();
        let behavior = self.behavior_store.token_estimate_for(&self.current_scope);
        let habits = self.memory.habits.token_estimate_for(&self.current_scope);
        serde_json::json!({
            "context_len": m.len(),
            // 三层占用拆分（本地估算）
            "rolling_tokens": rolling,
            "behavior_tokens": behavior,
            "habit_tokens": habits,
            // 三层总占用 = 滚动上下文 + 行为记忆 + 用户习惯
            "memory_tokens": rolling + behavior + habits,
            "current_tokens": rolling + behavior + habits,
            // API 真实计费消耗累计（usage.total_tokens 之和），区别于本地估算
            "total_tokens_used": crate::llm::total_tokens_used(),
            "context_window": m.context_window,
            "rolling_summary_chars": m.rolling_summary().map(|s| s.len()),
            "behavior_entries_total": self.behavior_store.total_for_scope(&self.current_scope),
            "habits_total": self.memory.habits.total_for_scope(&self.current_scope),
            "conversation_scope": self.current_scope,
        })
    }
}

/// 把轮转模型输出的「对象」（昵称文字）映射回按「人」区分的稳定键 speaker_id。
/// 在本轮被压缩的旧消息里按 speaker_name 找对应消息；找不到（模型改写了名字）就原样保留。
fn normalize_target(name: &str, old: &[ChatMessage]) -> String {
    old.iter()
        .find(|m| m.speaker_name == name)
        .map(|m| m.speaker_id.clone())
        .unwrap_or_else(|| name.to_string())
}

/// 全量再整理（方案 3.1）：把「滚出的新段 + 现有全部行为记忆 + 全部习惯」放在一起，
/// 一次 LLM 调用整体重写，在同一次调用里完成四件事：
///   1. 合并去重（同一模式合成一条，seen_count 累加，period 更新为覆盖时间段）
///   2. 重写为时间段式软记忆（精确时间点 → 「上周」「最近三天」等相对粒度）
///   3. importance(1~5) 打分，低价值软记忆直接丢弃
///   4. 标签归并（近义标签合并为主标签，防止标签爆炸）
/// 输出整体覆盖写回（由后台任务落盘）。两个数组都为空视为坏输出返回 Err。
async fn consolidate_via_llm(
    client: &crate::llm::OpenAiClient,
    old: &[ChatMessage],
    existing_entries: &[BehaviorEntry],
    existing_habits: &[crate::memory::UserHabit],
    scope: &str,
) -> AgentResult<RotationResult> {
    use crate::llm::LlmMessage;
    use crate::memory::scoring::{evict_score, merge_topics, should_drop};

    // 输入 A：滚出的新对话段（带精确时间，LLM 据此写时间段）
    let mut old_list = String::new();
    for m in old {
        old_list.push_str(&format!(
            "{} [{}] {}: {}\n",
            m.timestamp.format("%Y-%m-%d %H:%M"),
            if m.is_group { "群" } else { "私" },
            m.speaker_name,
            truncate(&m.content, 200),
        ));
    }
    // 输入 B：现有行为记忆（target 原样保留，不许改写）
    let mut entry_list = String::new();
    for (i, e) in existing_entries.iter().enumerate() {
        entry_list.push_str(&format!(
            "{}. target={}｜时间段={}｜做过={}｜我方={}｜反应={}｜重要度={}｜标签={:?}｜出现{}次\n",
            i,
            e.target,
            e.period,
            truncate(&e.trigger, 50),
            e.action_type.display(),
            truncate(&e.outcome, 30),
            e.importance,
            e.topics,
            e.seen_count,
        ));
    }
    // 输入 C：现有用户习惯
    let mut habit_list = String::new();
    for (i, h) in existing_habits.iter().enumerate() {
        habit_list.push_str(&format!(
            "{}. target={}｜类别={}｜时间段={}｜内容={}｜重要度={}｜标签={:?}｜出现{}次\n",
            i,
            h.target,
            h.category,
            h.period,
            truncate(h.pattern_or_content(), 50),
            h.importance,
            h.topics,
            h.seen_count,
        ));
    }

    let prompt = format!(
        "你是记忆再整理器。把「新滚出的对话段 + 现有行为记忆 + 现有用户习惯」整体重写为一套更精炼的长期记忆。只输出 JSON，不要解释。\n\
         \n\
         输出格式：\n\
         {{\"entries\":[{{\"period\":\"时间段\",\"target\":\"对象\",\"pattern\":\"用户说了什么/做了什么（概括）\",\"action\":\"安慰|关心|劝架|提议|分析|怼|跳过\",\"reaction\":\"对方的反应\",\"importance\":1,\"topics\":[\"标签\"],\"seen_count\":1}}],\n\
         \"habits\":[{{\"period\":\"时间段\",\"target\":\"对象\",\"category\":\"生病|喜好|习惯|其他\",\"pattern\":\"习惯内容概括\",\"reaction\":\"对方的反应\",\"importance\":1,\"topics\":[\"标签\"],\"seen_count\":1}}]}}\n\
         \n\
         任务（一次完成）：\n\
         1. 合并去重：同一模式多次出现 → 合成一条，seen_count 累加，period 更新为覆盖的时间段（如「11月上旬」）。\n\
         2. 重写格式：时间段式——period 用相对粒度（「上周」「最近三天」「11月初」），禁止精确时间戳；pattern 是概括不是原文。\n\
         3. importance 打分 1~5：「不吃香菜」「周三有课」「生病在吃药」一次即 4~5 分；「哈哈哈哈」「好的」一次即 1 分。importance ≤ 2 且只出现一次且超过 7 天的条目直接丢弃（不输出）。\n\
         4. 标签归并：topics 用口语主标签，语义相近的合并（「感冒」「发烧」「不舒服」→「生病」）；同一 topic 出现 ≥ 2 次的常聊话题也要写进 habits（category=习惯，pattern 带 topic）。\n\
         \n\
         硬性约束：\n\
         - target 原样使用输入里的值，一个字都不要改。\n\
         - habits 条数 ≤ 15、entries 条数 ≤ 20，超出按 importance×新鲜度淘汰低分条目。\n\
         - entries.reaction 必须写【对方对我方行为的反应/事态走向】，不是我方回复内容。\n\
         - 没有可保留的内容时对应数组输出空。\n\
         \n\
         【现有行为记忆】\n{entry_list}\n\
         【现有用户习惯】\n{habit_list}\n\
         【新滚出的对话段】\n{old_list}"
    );

    let raw = client
        .complete(vec![LlmMessage::user(prompt)], 0.3, 2000)
        .await?;

    let json = crate::models::extract_json_object(&raw).ok_or_else(|| {
        AgentError::Llm(format!("全量再整理输出无法解析：{}", truncate(&raw, 80)))
    })?;

    let now = chrono::Utc::now();
    // 已知 target 集合：现有条目的 target + 本段消息的 speaker_id（LLM 改名时映射回稳定键）
    let known_targets: Vec<String> = existing_entries
        .iter()
        .map(|e| e.target.clone())
        .chain(existing_habits.iter().map(|h| h.target.clone()))
        .collect();

    let mut entries: Vec<BehaviorEntry> = json["entries"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| {
            let pattern = v["pattern"].as_str()?.trim();
            if pattern.is_empty() {
                return None;
            }
            let raw_target = v["target"].as_str().unwrap_or("对方").trim().to_string();
            let target = if known_targets.iter().any(|t| t == &raw_target) {
                raw_target
            } else {
                normalize_target(&raw_target, old)
            };
            // 找匹配的旧条目：保留其真实时间（LLM 只给时间段，丢了精确时间戳）
            let matched = existing_entries.iter().find(|e| {
                e.target == target && (e.trigger.contains(pattern) || pattern.contains(&e.trigger))
            });
            let importance = v["importance"].as_u64().unwrap_or(3).clamp(1, 5) as u8;
            Some(BehaviorEntry {
                time: matched.map(|e| e.time).unwrap_or(now),
                scope: scope.to_string(),
                target,
                trigger: pattern.to_string(),
                action_type: crate::models::action_from_label(v["action"].as_str().unwrap_or("")),
                outcome: v["reaction"].as_str().unwrap_or("").to_string(),
                period: v["period"].as_str().unwrap_or("").trim().to_string(),
                importance: if importance > 0 {
                    importance
                } else {
                    crate::memory::rule_importance("", pattern)
                },
                topics: merge_topics(
                    &v["topics"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default(),
                ),
                seen_count: v["seen_count"].as_u64().unwrap_or(1).max(1) as u32,
            })
        })
        .collect();

    let mut habits: Vec<crate::memory::UserHabit> = json["habits"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| {
            let pattern = v["pattern"].as_str()?.trim();
            if pattern.is_empty() {
                return None;
            }
            let raw_target = v["target"].as_str().unwrap_or("对方").trim().to_string();
            let target = if known_targets.iter().any(|t| t == &raw_target) {
                raw_target
            } else {
                normalize_target(&raw_target, old)
            };
            // 匹配旧习惯：备查字段（source_time/source_message/recorded_at）原样保留
            let matched = existing_habits.iter().find(|h| {
                h.target == target
                    && (h.pattern_or_content().contains(pattern)
                        || pattern.contains(h.pattern_or_content()))
            });
            let importance = v["importance"].as_u64().unwrap_or(3).clamp(1, 5) as u8;
            Some(crate::memory::UserHabit {
                id: format!("habit-{}", now.timestamp_millis()),
                scope: scope.to_string(),
                target,
                category: v["category"].as_str().unwrap_or("其他").trim().to_string(),
                content: pattern.to_string(),
                source_time: matched.map(|h| h.source_time).unwrap_or(now),
                source_message: matched
                    .map(|h| h.source_message.clone())
                    .unwrap_or_default(),
                recorded_at: matched.map(|h| h.recorded_at).unwrap_or(now),
                period: v["period"].as_str().unwrap_or("").trim().to_string(),
                pattern: pattern.to_string(),
                reaction: v["reaction"].as_str().unwrap_or("").to_string(),
                importance: if importance > 0 {
                    importance
                } else {
                    crate::memory::rule_importance(v["category"].as_str().unwrap_or(""), pattern)
                },
                topics: merge_topics(
                    &v["topics"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default(),
                ),
                seen_count: v["seen_count"].as_u64().unwrap_or(1).max(1) as u32,
            })
        })
        .collect();

    // 两个数组全空 → 视为坏输出（避免把存量记忆清空），走规则兜底
    if entries.is_empty() && habits.is_empty() {
        return Err(AgentError::Llm("全量再整理输出为空".into()));
    }

    // 容量治理（方案 3.1/3.3）：先按淘汰线丢弃，再按 importance×新鲜度加权留 Top-N
    entries.retain(|e| !should_drop(e.time, e.importance, e.seen_count, now));
    entries.sort_by(|a, b| {
        evict_score(b.time, b.importance, b.seen_count, now)
            .partial_cmp(&evict_score(a.time, a.importance, a.seen_count, now))
            .unwrap()
    });
    entries.truncate(20);
    entries.sort_by(|a, b| a.time.cmp(&b.time));

    habits.retain(|h| !should_drop(h.recorded_at, h.importance, h.seen_count, now));
    habits.sort_by(|a, b| {
        evict_score(b.recorded_at, b.importance, b.seen_count, now)
            .partial_cmp(&evict_score(a.recorded_at, a.importance, a.seen_count, now))
            .unwrap()
    });
    habits.truncate(15);
    habits.sort_by(|a, b| a.recorded_at.cmp(&b.recorded_at));

    Ok(RotationResult {
        scope: scope.to_string(),
        entries,
        habits,
    })
}

/// 规则兜底合并（LLM 不可用 / 失败时）：保留现状逻辑（新段压条目 + 关键词抽习惯），
/// 但同样走全量覆盖写——existing ++ 新段，去重合并（seen_count 累加）、迁移补全、打分淘汰。
fn merge_rule_based(
    old: &[ChatMessage],
    existing_entries: &[BehaviorEntry],
    existing_habits: &[crate::memory::UserHabit],
    now: chrono::DateTime<chrono::Utc>,
    scope: &str,
) -> RotationResult {
    use crate::memory::scoring::{evict_score, should_drop};

    // 行为记忆：existing ++ 新段
    let mut entries: Vec<BehaviorEntry> = existing_entries.to_vec();
    for mut e in SessionSummarizer::roll_to_entries(old) {
        e.scope = scope.to_string();
        if e.period.is_empty() {
            e.period = crate::memory::period_text(e.time, now);
        }
        if e.importance == 0 {
            e.importance = crate::memory::rule_importance("", &e.trigger);
        }
        if e.topics.is_empty() {
            e.topics = crate::memory::extract_topics(&e.trigger);
        }
        if e.seen_count == 0 {
            e.seen_count = 1;
        }
        if let Some(x) = entries
            .iter_mut()
            .find(|x| x.target == e.target && x.trigger == e.trigger)
        {
            x.seen_count += 1;
            if e.outcome.len() > x.outcome.len() {
                x.outcome = e.outcome;
            }
            x.time = e.time; // 最近一次出现
            if e.period.len() > x.period.len() {
                x.period = e.period;
            }
            x.importance = x.importance.max(e.importance);
            continue;
        }
        entries.push(e);
    }
    entries.retain(|e| !should_drop(e.time, e.importance, e.seen_count, now));
    entries.sort_by(|a, b| {
        evict_score(b.time, b.importance, b.seen_count, now)
            .partial_cmp(&evict_score(a.time, a.importance, a.seen_count, now))
            .unwrap()
    });
    entries.truncate(20);
    entries.sort_by(|a, b| a.time.cmp(&b.time));

    // 用户习惯：existing ++ 规则抽取的新段
    let mut habits: Vec<crate::memory::UserHabit> = existing_habits.to_vec();
    for mut h in extract_habits_rule_based(old, now) {
        h.scope = scope.to_string();
        if h.period.is_empty() {
            h.period = crate::memory::period_text(h.source_time, now);
        }
        if h.pattern.is_empty() {
            h.pattern = truncate(&h.source_message, 40);
        }
        if h.importance == 0 {
            h.importance = crate::memory::rule_importance(&h.category, &h.content);
        }
        if h.topics.is_empty() {
            h.topics = crate::memory::extract_topics(&h.content);
        }
        if h.seen_count == 0 {
            h.seen_count = 1;
        }
        if let Some(x) = habits
            .iter_mut()
            .find(|x| x.target == h.target && x.content.trim() == h.content.trim())
        {
            x.seen_count += 1;
            x.source_time = h.source_time;
            x.source_message = h.source_message;
            x.recorded_at = h.recorded_at;
            x.importance = x.importance.max(h.importance);
            continue;
        }
        habits.push(h);
    }
    habits.retain(|h| !should_drop(h.recorded_at, h.importance, h.seen_count, now));
    habits.sort_by(|a, b| {
        evict_score(b.recorded_at, b.importance, b.seen_count, now)
            .partial_cmp(&evict_score(a.recorded_at, a.importance, a.seen_count, now))
            .unwrap()
    });
    habits.truncate(15);
    habits.sort_by(|a, b| a.recorded_at.cmp(&b.recorded_at));

    RotationResult {
        scope: scope.to_string(),
        entries,
        habits,
    }
}

/// depth 思考权重（方案 4.3）：子场景预置基线 + 模型微调（取均值），
/// valence=bad 时 +0.2（方案 4.2 四路联动①），整体夹紧 0~1。
/// 模型没给 depth（=0，旧格式/漏字段）时纯用基线，稳定且省 token。
fn final_depth(intent: &crate::types::IntentResult) -> f32 {
    let base = depth_baseline(&intent.sub_scene, &intent.intent);
    let mut d = if intent.depth > 0.0 {
        (base + intent.depth) / 2.0
    } else {
        base
    };
    if intent.valence_or_neutral() == "bad" {
        d += 0.2;
    }
    d.clamp(0.0, 1.0)
}

/// 二级子场景 → depth 基线（方案 4.1/4.3：寒暄玩梗低、求安慰报忧高）。
fn depth_baseline(sub_scene: &str, intent: &str) -> f32 {
    match sub_scene {
        "寒暄" => 0.1,
        "玩梗" => 0.15,
        "碎碎念" => 0.2,
        "吐槽" | "分享" => 0.3,
        "求建议" => 0.6,
        "求安慰" => 0.75,
        "深夜emo" => 0.8,
        "报忧" => 0.85,
        _ => match intent {
            "conflict" => 0.8,
            "deep_topic" => 0.75,
            "emotional" => 0.7,
            "work" => 0.6,
            "plan" => 0.4,
            _ => 0.5,
        },
    }
}

/// 快车道防误判（方案 4.3）：短消息但含问号/情绪词/求助信号的不走快车道。
fn looks_important(content: &str) -> bool {
    let t = content.to_lowercase();
    t.contains('？')
        || t.contains('?')
        || [
            "烦", "累", "难", "病", "疼", "救", "帮", "哭", "急", "难受", "生气", "气死", "别",
            "等",
        ]
        .iter()
        .any(|k| t.contains(k))
}

/// 记忆注入按子场景分派（方案 5.1）：检索和注入格式跟 sub_scene 走，不再所有场景灌同一坨。
/// token 预算按 depth 分档收紧（方案六-3）：低档只给 ≤3 条一行式；
/// 裁剪顺序 importance 降序 → 同分 seen_count 高者优先；冷启动明确写「无历史记忆」防幻觉。
fn build_memory_prompt(
    routing: &crate::types::RoutingHint,
    entries: &[BehaviorEntry],
    habits: &[crate::memory::UserHabit],
) -> String {
    use crate::memory::scoring::{merge_topics, topics_hit};

    if entries.is_empty() && habits.is_empty() {
        return "【记忆】（该联系人暂无历史记忆——不要假装记得任何「上次」的事，不要编造共同经历）"
            .to_string();
    }

    let topic = merge_topics(&routing.topic);
    let sub = routing.sub_scene.as_str();
    let low = routing.depth < 0.3;

    // importance 降序 → 同分 seen_count 高者优先（方案六-3 裁剪顺序）
    let mut sorted: Vec<&BehaviorEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| {
        b.importance
            .cmp(&a.importance)
            .then(b.seen_count.cmp(&a.seen_count))
    });

    // 一行式（轻场景）：「上周 他说加班的事｜你怼过，他笑了」
    let one_line = |e: &BehaviorEntry| -> String {
        format!(
            "· {} 他说/做：{}｜你{}过，他反应：{}",
            e.period,
            truncate(&e.trigger, 30),
            e.action_type.display(),
            truncate(&e.outcome, 20)
        )
    };
    // 时间段式全文（深聊场景）
    let full_line = |e: &BehaviorEntry| -> String {
        let period = if e.period.is_empty() {
            e.time.format("%m-%d").to_string()
        } else {
            e.period.clone()
        };
        format!(
            "·【时间段】{} ｜他说/做：{} ｜反应：{} ｜[重要度{}]",
            period,
            truncate(&e.trigger, 40),
            truncate(&e.outcome, 25),
            e.importance
        )
    };
    let habit_full = |h: &crate::memory::UserHabit| -> String { crate::memory::habit_line(h) };
    let habit_brief = |h: &crate::memory::UserHabit| -> String {
        format!("· {} {}", h.period, h.pattern_or_content())
    };

    let topic_hit_e = |e: &BehaviorEntry| topics_hit(&topic, &e.topics);
    let topic_hit_h = |h: &crate::memory::UserHabit| topics_hit(&topic, &h.topics);

    let mut lines: Vec<String> = vec![];
    let push_line = |lines: &mut Vec<String>, l: String| {
        if !l.is_empty() && !lines.contains(&l) {
            lines.push(l);
        }
    };

    match sub {
        // 吐槽：历史吐槽话题 + 之前同类事的反应；玩梗：梗历史 + 雷区，都一行式
        "吐槽" | "玩梗" => {
            let hit: Vec<&&BehaviorEntry> =
                sorted.iter().filter(|e| topic_hit_e(e)).take(3).collect();
            if hit.is_empty() {
                for e in sorted.iter().take(3) {
                    push_line(&mut lines, one_line(e));
                }
            } else {
                for e in hit {
                    push_line(&mut lines, one_line(e));
                }
            }
            for h in habits.iter().filter(|h| topic_hit_h(h)).take(2) {
                push_line(&mut lines, habit_brief(h));
            }
            if sub == "玩梗" && lines.is_empty() {
                // 玩梗无梗历史也要防幻觉：不给记忆比编记忆好
                return "【记忆】（暂无两人梗历史）".to_string();
            }
            lines.truncate(3);
        }
        // 分享：兴趣习惯一行式提示
        "分享" => {
            for h in habits
                .iter()
                .filter(|h| h.category == "喜好" || topic_hit_h(h))
                .take(3)
            {
                push_line(&mut lines, habit_brief(h));
            }
            if lines.is_empty() {
                for e in sorted.iter().take(2) {
                    push_line(&mut lines, one_line(e));
                }
            }
        }
        // 求安慰：安慰偏好 + 类似低谷记忆，时间段式两三行，含「上次安慰什么有效」
        "求安慰" => {
            for h in habits
                .iter()
                .filter(|h| topic_hit_h(h) || h.category == "生病" || h.category == "习惯")
                .take(3)
            {
                push_line(&mut lines, habit_full(h));
            }
            for e in sorted.iter().filter(|e| topic_hit_e(e)).take(2) {
                push_line(&mut lines, full_line(e));
            }
        }
        // 报忧 / 深夜emo：健康类习惯 + 重要事件，完整时间段式展开
        "报忧" | "深夜emo" => {
            for h in habits
                .iter()
                .filter(|h| h.category == "生病" || topic_hit_h(h))
                .take(3)
            {
                push_line(&mut lines, habit_full(h));
            }
            for e in sorted
                .iter()
                .filter(|e| e.importance >= 4 || topic_hit_e(e))
                .take(3)
            {
                push_line(&mut lines, full_line(e));
            }
            for h in habits.iter().filter(|h| h.importance >= 4).take(2) {
                push_line(&mut lines, habit_full(h));
            }
        }
        // 寒暄 / 碎碎念：只带 importance 最高的两三条一行式
        "寒暄" | "碎碎念" => {
            let n = if low { 2 } else { 3 };
            for e in sorted.iter().take(n) {
                push_line(&mut lines, one_line(e));
            }
        }
        // 求建议 / 其他一级场景（work/plan/conflict/deep_topic）：标签命中优先，时间段式
        _ => {
            let hit: Vec<&&BehaviorEntry> =
                sorted.iter().filter(|e| topic_hit_e(e)).take(3).collect();
            if hit.is_empty() {
                for e in sorted.iter().take(2) {
                    push_line(&mut lines, full_line(e));
                }
            } else {
                for e in hit {
                    push_line(&mut lines, full_line(e));
                }
            }
            for h in habits
                .iter()
                .filter(|h| topic_hit_h(h) || h.importance >= 4)
                .take(2)
            {
                push_line(&mut lines, habit_full(h));
            }
        }
    }

    if low {
        lines.truncate(3);
    }
    if lines.is_empty() {
        return "【记忆】（该联系人暂无相关历史记忆——不要假装记得任何「上次」的事）".to_string();
    }
    let header = if low {
        "【记忆】（一行式随口参考，像朋友随口一提，不要档案播报）"
    } else {
        "【记忆】（时间段式软记忆，像朋友随口一提「你上次不是说……」，不要档案播报）"
    };
    format!("{header}：\n{}", lines.join("\n"))
}

/// 规则版用户习惯提取（轮转模型不可用时的兜底）。
/// 只抓关键词级事实，source 记录完整原话 + 时间点。
fn extract_habits_rule_based(
    messages: &[ChatMessage],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<crate::memory::UserHabit> {
    const RULES: &[(&str, &str)] = &[
        // (关键词, 类别)
        ("感冒", "生病"),
        ("发烧", "生病"),
        ("咳嗽", "生病"),
        ("头疼", "生病"),
        ("生病", "生病"),
        ("不舒服", "生病"),
        ("过敏", "生病"),
        ("住院", "生病"),
        ("喜欢", "喜好"),
        ("爱吃", "喜好"),
        ("爱喝", "喜好"),
        ("最爱", "喜好"),
        ("讨厌", "喜好"),
        ("不吃", "喜好"),
        ("忌口", "习惯"),
        ("习惯", "习惯"),
        ("熬夜", "习惯"),
        ("加班", "习惯"),
    ];

    let mut out = vec![];
    for m in messages {
        // 只从对方消息里提取习惯（我方消息不算用户习惯）
        if m.direction != crate::types::Direction::Incoming {
            continue;
        }
        for (kw, category) in RULES {
            if m.content.contains(kw) {
                out.push(crate::memory::UserHabit {
                    id: format!("habit-{}-{}", m.speaker_id, m.timestamp.timestamp_millis()),
                    scope: memory_scope_for_conversation(
                        &m.conversation_key()
                            .unwrap_or_else(|| format!("legacy:{}", m.speaker_id)),
                    ),
                    target: m.speaker_id.clone(),
                    category: category.to_string(),
                    content: truncate(&m.content, 60),
                    source_time: m.timestamp,
                    source_message: m.content.clone(),
                    recorded_at: now,
                    // 时间段式新字段：规则版给初值，轮转全量再整理时由 LLM 重写
                    period: crate::memory::period_text(m.timestamp, now),
                    pattern: truncate(&m.content, 40),
                    reaction: String::new(),
                    importance: crate::memory::rule_importance(category, &m.content),
                    topics: crate::memory::extract_topics(&m.content),
                    seen_count: 1,
                });
                break; // 一条消息只记一条习惯
            }
        }
    }
    out
}

fn truncate(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        chars[..max].iter().collect::<String>() + "…"
    }
}

/// 5s 防抖收集：等待窗口内到达的新消息；每收到一条就重置 5s 计时，
/// 直到静默满 5s 才返回（对方连发时攒成一批）。
async fn debounce_recv(
    rx: &mut broadcast::Receiver<ChatMessage>,
    wait: std::time::Duration,
) -> Vec<ChatMessage> {
    let mut out = vec![];
    loop {
        match tokio::time::timeout(wait, rx.recv()).await {
            Ok(Ok(m)) => out.push(m),
            // 超时 / 通道关闭 / 无订阅者 → 结束收集
            _ => break,
        }
    }
    out
}

/// select 分支用：有接收器就收新消息，没有就永远挂起（select 只剩 A 完成这一个出口）。
async fn recv_new_msg(rx: Option<&mut broadcast::Receiver<ChatMessage>>) -> Option<ChatMessage> {
    match rx {
        Some(rx) => rx.recv().await.ok(),
        None => std::future::pending().await,
    }
}

/// 非阻塞抽取：把此刻通道里已到达的新消息全部抽走（①② 执行期间监听常开，
/// 每步做完就收一次，不漏过思考过程中到达的连发消息）。
fn drain_pending(
    rx: Option<&mut broadcast::Receiver<ChatMessage>>,
    into: &mut Vec<ChatMessage>,
) -> usize {
    let mut n = 0;
    if let Some(rx) = rx {
        while let Ok(m) = rx.try_recv() {
            into.push(m);
            n += 1;
        }
    }
    n
}

pub struct TurnOutput {
    pub reply: String,
    pub trace: TurnTrace,
}
