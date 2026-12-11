//! 打断式增量思考 —— 稳定-锁定两阶段模型。
//!
//! 原理（参考 PIAgent 模型思考打断机制）：
//!   群聊场景下，用户发消息后 Agent 进入思考，但其他用户也在并发发。
//!   Agent 不能"第一次分析完就直接生成回复"，必须：
//!
//!   ┌─ 稳定阶段（可打断）──────────────────────────────────┐
//!   │  收到消息 → 注入记忆 → 路由 → 意图分析 → 装配件      │
//!   │     ↑ debounce(500ms) 内有新消息?                    │
//!   │     └─YES→ 新消息注入 → 重新路由+分析（回到 ↑）       │
//!   │     └─NO → 稳定信号                                    │
//!   └───────────────────────────┬────────────────────────────┘
//!                               ▼
//!   ┌─ 锁定阶段（不可打断）──────────────────────────────────┐
//!   │  基于"最终稳定状态"生成回复 → 发出                     │
//!   │  新消息? 进下一轮思考队列（不打断当前锁定阶段）        │
//!   └───────────────────────────────────────────────────────┘
//!
//! 私聊场景是单 speaker_id 的并发，机制完全一致。
//! 群聊多 speaker_id —— 共享同一个 ContextBuffer，
//!                     但 intent_analyzer 对每个 speaker 独立分析，
//!                     记忆装配时按"每个 speaker 看自己的上下文"做区分。
//!
//! 防死循环：iteration_limit 上限 + 最长思考时间 wall-clock 熔断。

use crate::error::AgentResult;
use crate::group::{GroupDedup, GroupMemberMemory};
use crate::memory::MemoryLayer;
use crate::models::{IntentAnalyzer, ReplyGenerator};
use crate::personality::Persona;
use crate::scene::SceneRouter;
use crate::types::{
    ChatMessage, IntentResult, MemoryRecall, SceneResult, TurnInput, TurnTrace, ThinkingStep,
};
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

/// 稳定-锁定两阶段管线（可打断）。
pub struct SteadyLockPipeline {
    pub memory: MemoryLayer,
    pub scene_router: SceneRouter,
    pub persona: Persona,
    pub group_dedup: GroupDedup,
    pub group_members: GroupMemberMemory,

    /// 新消息入口队列（所有外部新消息 push 进来，思考循环 drain）。
    ingress: Arc<AsyncMutex<VecDeque<ChatMessage>>>,
    intent_analyzer: Arc<dyn IntentAnalyzer>,
    reply_generator: Arc<dyn ReplyGenerator>,

    /// 稳定判定：连续多少毫秒无新消息视为"稳定"。
    pub debounce_ms: u64,
    /// 思考循环最大迭代次数（防死循环）。
    pub max_iterations: u32,
    /// 单次思考最长 wall-clock（秒）。
    pub max_think_secs: u64,
}

/// 思考循环迭代产出（每次迭代更新）。
#[derive(Debug, Clone, Default)]
pub struct IterationState {
    /// 当前轮次序号。
    pub iteration: u32,
    /// 本轮处理到的新消息条数。
    pub ingressed: u32,
    /// 每个 speaker 的最新意图分析结果（群聊多 speaker 各自独立）。
    pub intents: std::collections::HashMap<String, IntentResult>,
    /// 全群/全会话的"主导场景"（取最高权重）。
    pub dominant_scene: Option<SceneResult>,
    /// 基于当前所有已注入消息的记忆装配。
    pub memory_recall: MemoryRecall,
    /// 是否已经稳定（最近 debounce_ms 无新消息）。
    pub stable: bool,
}

impl SteadyLockPipeline {
    pub fn new(
        data_dir: impl AsRef<std::path::Path>,
        intent: impl IntentAnalyzer + 'static,
        reply: impl ReplyGenerator + 'static,
    ) -> Self {
        Self {
            memory: MemoryLayer::new(data_dir),
            scene_router: SceneRouter::new(),
            persona: Persona::default(),
            group_dedup: GroupDedup::new(),
            group_members: GroupMemberMemory::new(),
            ingress: Arc::new(AsyncMutex::new(VecDeque::new())),
            intent_analyzer: Arc::new(intent),
            reply_generator: Arc::new(reply),
            debounce_ms: 500,
            max_iterations: 8,
            max_think_secs: 30,
        }
    }

    /// 外部（WeChat 监听器）把新消息推进思考队列。
    pub async fn push_ingress(&self, msg: ChatMessage) {
        let mut q = self.ingress.lock().await;
        q.push_back(msg);
    }

    /// 一次性 drain 所有待处理新消息（非阻塞返回可能空）。
    async fn drain_ingress(&self) -> Vec<ChatMessage> {
        let mut q = self.ingress.lock().await;
        let mut out = vec![];
        while let Some(m) = q.pop_front() {
            out.push(m);
        }
        out
    }

    /// 主入口：跑一轮完整的"思考→锁定→生成"。
    pub async fn run(&mut self) -> AgentResult<TurnOutput> {
        let start = std::time::Instant::now();
        let mut state = IterationState::default();
        let mut trace = TurnTrace::default();
        let mut all_ingressed: Vec<ChatMessage> = vec![];

        // ========== 阶段一：稳定（可打断） ==========
        for i in 0..self.max_iterations {
            state.iteration = i + 1;
            let wall_elapsed = start.elapsed().as_secs();

            // 1. drain ingress
            let batch = self.drain_ingress().await;
            state.ingressed = batch.len() as u32;

            if batch.is_empty() {
                // 等 debounce —— 用 tokio::select! 做真·可打断
                let debounce_deadline = start.elapsed()
                    + std::time::Duration::from_millis(self.debounce_ms);

                let ingress = self.ingress.clone();
                let debounce_ms = self.debounce_ms;

                tokio::select! {
                    // 新消息来 → 被打断，继续下一轮迭代
                    _ = wait_for_ingress(ingress, debounce_ms) => {
                        trace.thinking_steps.push(ThinkingStep {
                            tag: "思考".into(),
                            detail: format!("[迭代 {}] 被新消息打断，继续分析", state.iteration),
                            done: true,
                        });
                        // 继续下一轮（自动 drain）
                        continue;
                    }
                    // wall-clock 熔断
                    _ = async {
                        tokio::time::sleep(std::time::Duration::from_secs(self.max_think_secs)).await;
                    }, if wall_elapsed < self.max_think_secs => {
                        // 这个分支不会触发（wall 未到熔断时间，debounce 还在等）
                        // 真正的熔断在下一层
                        continue;
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(self.debounce_ms)) => {
                        // 稳定了！
                        state.stable = true;
                        trace.thinking_steps.push(ThinkingStep {
                            tag: "思考".into(),
                            detail: format!("[迭代 {}] ✅ 稳定信号（{}ms 无新消息）", state.iteration, self.debounce_ms),
                            done: true,
                        });
                    }
                }

                if state.stable { break; }

                // wall-clock 熔断
                if start.elapsed().as_secs() >= self.max_think_secs {
                    trace.thinking_steps.push(ThinkingStep {
                        tag: "系统".into(),
                        detail: format!("⚠ 思考超过 {}s 熔断，强行进入锁定阶段", self.max_think_secs),
                        done: true,
                    });
                    break;
                }
            }

            // 2. 按 speaker_id 分角色，逐个做路由 + 意图
            let mut scene_scores: Vec<(crate::types::Scene, f32)> = vec![];
            for msg in &batch {
                all_ingressed.push(msg.clone());

                // 群聊注册 + 去重
                if msg.is_group {
                    if let Some(room) = &msg.room_id {
                        self.group_members.register(room, &msg.speaker_id, &msg.speaker_name);
                        self.group_dedup.observe(msg);
                        if let Some(hint) = self.group_dedup.check(room, &msg.content) {
                            trace.thinking_steps.push(ThinkingStep {
                                tag: "去重".into(),
                                detail: format!("⚠ 「{}」之前说过类似内容，回复要换角度", hint.said_by),
                                done: true,
                            });
                        }
                    }
                }

                // 路由
                let scene = self.scene_router.route(msg, &all_ingressed);
                trace.thinking_steps.push(ThinkingStep {
                    tag: "场景".into(),
                    detail: format!("[{}] {} → {}", msg.speaker_name, msg.content.chars().take(30).collect::<String>(), scene.description),
                    done: true,
                });

                // 每个 scene +1 权重
                let entry = scene_scores.iter_mut()
                    .find(|(s, _)| *s == scene.scene);
                if let Some((_, w)) = entry { *w += 1.0; } else { scene_scores.push((scene.scene, 1.0)); }

                // 意图分析（每个 speaker 独立）
                let intent = self.intent_analyzer.analyze(msg, &all_ingressed).await?;
                state.intents.insert(msg.speaker_id.clone(), intent.clone());
                trace.thinking_steps.push(ThinkingStep {
                    tag: "思考".into(),
                    detail: format!("[{}] intent={} emotion={} urgency={:.2}",
                        msg.speaker_name, intent.intent, intent.emotion, intent.urgency),
                    done: true,
                });

                // 注入记忆（按 speaker 分角色进 context buffer）
                self.memory.push(msg.clone());
            }

            // 3. 装配件（迭代间会更新，因为 all_ingressed 在持续增长）
            let dominant = scene_scores.iter().max_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
                .map(|(s, _)| SceneResult {
                    scene: *s,
                    description: s.display().into(),
                    group_mode: batch.iter().any(|m| m.is_group),
                })
                .unwrap_or_else(|| SceneResult {
                    scene: crate::types::Scene::Chat,
                    description: "闲聊".into(),
                    group_mode: false,
                });
            state.dominant_scene = Some(dominant.clone());
            state.memory_recall = self.memory.assemble("global", dominant.scene);

            trace.thinking_steps.push(ThinkingStep {
                tag: "记忆".into(),
                detail: format!("召回：上下文 {} 条 / 偏好 {} 条 / 事实 {} 条",
                    state.memory_recall.context_messages.len(),
                    state.memory_recall.preferences.len(),
                    state.memory_recall.long_term_facts.len()),
                done: true,
            });

            // 4. 检查是否达到了"可以锁定"的条件：
            //    如果这是最后一轮迭代（没有 batch 进来 → 进入 debounce），上面已经处理。
            //    有 batch 进来 → 继续迭代，等下轮 debounce。
        }

        // wall-clock 熔断保护
        if start.elapsed().as_secs() >= self.max_think_secs {
            // 强行装一次 memory（即使 state 里 scene/intent 可能不完整）
            if state.dominant_scene.is_none() {
                state.dominant_scene = Some(SceneResult {
                    scene: crate::types::Scene::Chat,
                    description: "闲聊（熔断兜底）".into(),
                    group_mode: all_ingressed.iter().any(|m| m.is_group),
                });
            }
        }

        // ========== 阶段二：锁定（不可打断） ==========
        let scene_result = state.dominant_scene.clone().unwrap_or_else(|| SceneResult {
            scene: crate::types::Scene::Chat,
            description: "闲聊".into(),
            group_mode: all_ingressed.iter().any(|m| m.is_group),
        });

        // 意图选紧迫度最高的 speaker（群聊里优先回 emo/冲突的人）
        let primary_intent = state.intents.values()
            .max_by(|a, b| a.urgency.partial_cmp(&b.urgency).unwrap())
            .cloned()
            .unwrap_or_default();

        let persona_prompt = self.persona.build_prompt_legacy(scene_result.scene);

        trace.thinking_steps.push(ThinkingStep {
            tag: "生成".into(),
            detail: format!("🔒 锁定阶段开始，场景={}，针对紧迫 speaker 生成回复", scene_result.description),
            done: false,
        });

        // 群聊场景的 dedup hint 注入 prompt（在 assemble 里没带，这里补）
        let mut memory_recall = state.memory_recall.clone();
        if scene_result.group_mode {
            memory_recall.group_dedup_hints = self.group_dedup.build_hints(
                all_ingressed.first().and_then(|m| m.room_id.as_deref()).unwrap_or(""),
                5,
            ).iter().map(|h| format!("「{}」已说过相关话题", h.said_by)).collect();
        }

        let reply = self.reply_generator.generate(
            &scene_result, &primary_intent, &memory_recall, &persona_prompt,
        ).await.unwrap_or_default();

        trace.thinking_steps.push(ThinkingStep {
            tag: "生成".into(),
            detail: if reply.is_empty() { "⚠ 模型未配置，回复为空".into() } else { reply.clone() },
            done: true,
        });

        // 回复自己也 push 进 context（但这次带 outgoing 标记）
        let now = chrono::Utc::now();
        let outgoing = ChatMessage {
            id: format!("agent-outgoing-{}", now.timestamp_millis()),
            direction: crate::types::Direction::Outgoing,
            speaker_id: "self".into(),
            speaker_name: "我".into(),
            content: reply.clone(),
            timestamp: now,
            is_group: scene_result.group_mode,
            room_id: all_ingressed.first().and_then(|m| m.room_id.clone()),
            conversation_key: all_ingressed.first().and_then(|m| m.conversation_key()),
        };
        self.memory.push(outgoing);

        // 可能的轮转
        if let Some(summary) = self.memory.maybe_rotate().await {
            trace.thinking_steps.push(ThinkingStep {
                tag: "系统".into(),
                detail: format!("⚠ 上下文轮转，生成摘要 {} 字", summary.len()),
                done: true,
            });
        }

        // 装 TurnTrace 返回
        trace.scene = scene_result;
        trace.intent = primary_intent;
        trace.memory_recall = memory_recall;
        trace.reply = reply.clone();

        Ok(TurnOutput { reply, trace })
    }
}

/// 等 ingress 队列里有东西或超时。
async fn wait_for_ingress(
    ingress: Arc<AsyncMutex<VecDeque<ChatMessage>>>,
    debounce_ms: u64,
) {
    let start = std::time::Instant::now();
    loop {
        // 每 80ms 轮询一次，足够灵敏
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let q = ingress.lock().await;
        if !q.is_empty() { return; }
        if start.elapsed().as_millis() as u64 >= debounce_ms { return; }
    }
}

/// 一次完整推理的输出。
pub struct TurnOutput {
    pub reply: String,
    pub trace: TurnTrace,
}

// ====== 与 pipeline.rs 的关系 ======
//
// Pipeline v1 (pipeline.rs)   —— 单次调用、不可打断、先 drain ingress 再一次性分析。
// SteadyLockPipeline (本文件) —— 稳定-锁定两阶段、可打断、debounce 判定稳定后锁定。
//
// 两者并列存在，Tauri 壳层根据配置选一个。SteadyLockPipeline 是主实现。
