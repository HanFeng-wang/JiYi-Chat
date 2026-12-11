//! 云端 LLM 客户端 —— OpenAI 兼容协议。
//!
//! 两套端点：
//!   千问 / 通义（DashScope 兼容模式）：https://dashscope.aliyuncs.com/compatible-mode/v1
//!   DeepSeek：                        https://api.deepseek.com/v1
//!
//! 角色 → 模型（用户在设置/config.json 里可改）：
//!   快模型   意图分类 tongyi-intent-detect-v3 ② 路由分类、安全审核（maas 端点）
//!   粗检索   伶鹊-对话分析-pro tongyi-xiaomi-analysis-pro（maas 端点）
//!   主模型   qwen3.8-omni-flash   ① 意图+心理、③A 精准记忆（多模态，截图 OCR 也走它）
//!   回复模型 qwen-flash-character ④ 回复生成（角色扮演，更有拟人味）
//!   轮转模型 DeepSeek Flash       上下文轮转、长摘要
//!   推理模型 伶鹊-对话分析-flash    复杂消息、冲突记忆、轮转质检（maas 端点）
//!   Embedding text-embedding-v3   记忆检索、片段召回

use crate::error::{AgentError, AgentResult};
use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

// ===================== 真实 token 消耗统计 =====================

/// 进程级累计：所有模型调用（对话 / embedding / OCR）返回的 usage.total_tokens 之和。
/// 上下文窗口里那个 current_tokens 是本地估算，这个才是 API 真实计费消耗。
static TOTAL_TOKENS_USED: AtomicU64 = AtomicU64::new(0);
/// 持久化文件路径（tokens_used.txt，纯数字）。初始化时回灌，之后每次累加都写回。
static TOKENS_FILE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// 初始化 token 计数持久化：从文件回灌历史累计值并登记路径。
/// 必须在任何模型调用之前调用一次（main 启动早期）。
pub fn init_token_persistence(path: impl Into<std::path::PathBuf>) {
    let path = path.into();
    if let Ok(s) = std::fs::read_to_string(&path) {
        if let Ok(n) = s.trim().parse::<u64>() {
            TOTAL_TOKENS_USED.store(n, Ordering::Relaxed);
            tracing::info!("token 累计消耗回灌：{}", n);
        }
    }
    let _ = TOKENS_FILE.set(path);
}

fn add_usage(obj: &serde_json::Value) {
    if let Some(n) = obj["usage"]["total_tokens"].as_u64() {
        let total = TOTAL_TOKENS_USED.fetch_add(n, Ordering::Relaxed) + n;
        // 落盘（fail-open：写失败只影响下次回灌，不影响本次计数）
        if let Some(p) = TOKENS_FILE.get() {
            let _ = std::fs::write(p, total.to_string());
        }
    }
}

/// 读取累计真实 token 消耗。
pub fn total_tokens_used() -> u64 {
    TOTAL_TOKENS_USED.load(Ordering::Relaxed)
}

/// LLM 客户端抽象。模型层所有调用最终走这里。
#[async_trait]
pub trait LlmClient: Send + Sync {
    /// 流式调用（主链路用流式，边生成边展示思考过程）。
    async fn chat_stream(&self, req: ChatRequest) -> AgentResult<ChatStream>;

    /// 非流式单次调用（摘要压缩等后台任务用）。
    async fn chat(&self, req: ChatRequest) -> AgentResult<String>;
}

/// 聊天请求。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub messages: Vec<LlmMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmMessage {
    pub role: String, // "system" | "user" | "assistant"
    pub content: String,
}

impl LlmMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
        }
    }
}

/// 流式响应 —— chunk 字符串流。
pub type ChatStream = Pin<Box<dyn Stream<Item = AgentResult<String>> + Send>>;

/// 占位实现 —— 所有调用返回空。
pub struct NullLlmClient;

#[async_trait]
impl LlmClient for NullLlmClient {
    async fn chat_stream(&self, _req: ChatRequest) -> AgentResult<ChatStream> {
        Ok(Box::pin(futures::stream::empty()))
    }
    async fn chat(&self, _req: ChatRequest) -> AgentResult<String> {
        Ok(String::new())
    }
}

pub const DEFAULT_QWEN_BASE: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";
pub const DEFAULT_DEEPSEEK_BASE: &str = "https://api.deepseek.com/v1";
/// qianwenai 平台（伶鹊-对话分析系列）。
pub const DEFAULT_QIANWENAI_BASE: &str =
    "https://cn-beijing.maas.qianwenaiapi.com/compatible-mode/v1";

/// 各角色的云端模型配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelConfig {
    /// 快模型（意图分类）：② 路由分类、安全审核
    pub fast_base_url: String,
    pub fast_api_key: String,
    pub fast_model: String,

    /// ③B Context 粗检索（伶鹊-对话分析-pro）
    pub quick_base_url: String,
    pub quick_api_key: String,
    pub quick_model: String,

    /// 主模型（qwen3.8-omni-flash）：① 意图+心理、③A 精准记忆（多模态）
    pub main_base_url: String,
    pub main_api_key: String,
    pub main_model: String,

    /// 回复模型（qwen-flash-character）：④ 回复生成，角色扮演更有拟人味
    pub reply_base_url: String,
    pub reply_api_key: String,
    pub reply_model: String,

    /// 长上下文 / 轮转（对话分析 Flash：摘要与结构化提取）
    pub rotation_base_url: String,
    pub rotation_api_key: String,
    pub rotation_model: String,

    /// 推理（低频）：复杂消息、冲突记忆、轮转质检（伶鹊-对话分析-flash）
    pub reasoning_base_url: String,
    pub reasoning_api_key: String,
    pub reasoning_model: String,

    /// Embedding（text-embedding-v3）
    pub embedding_base_url: String,
    pub embedding_api_key: String,
    pub embedding_model: String,

    /// 截图 OCR（qwen-vl-ocr）：识别微信左侧会话列表
    pub ocr_base_url: String,
    pub ocr_api_key: String,
    pub ocr_model: String,

    /// 上下文窗口（token），用于 85% 轮转判定。占用统计 = 滚动上下文 + 行为记忆 + 用户习惯 三层总和。
    pub context_window: u32,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            fast_base_url: DEFAULT_QIANWENAI_BASE.into(),
            fast_api_key: String::new(),
            fast_model: "tongyi-intent-detect-v3".into(),

            quick_base_url: DEFAULT_QIANWENAI_BASE.into(),
            quick_api_key: String::new(),
            quick_model: "tongyi-xiaomi-analysis-pro".into(),

            main_base_url: DEFAULT_QWEN_BASE.into(),
            main_api_key: String::new(),
            main_model: "qwen3.8-omni-flash".into(),

            reply_base_url: DEFAULT_QIANWENAI_BASE.into(),
            reply_api_key: String::new(),
            reply_model: "qwen3.8-flash".into(),

            rotation_base_url: DEFAULT_QIANWENAI_BASE.into(),
            rotation_api_key: String::new(),
            rotation_model: "tongyi-xiaomi-analysis-flash".into(),

            reasoning_base_url: DEFAULT_QIANWENAI_BASE.into(),
            reasoning_api_key: String::new(),
            reasoning_model: "tongyi-xiaomi-analysis-flash".into(),

            embedding_base_url: DEFAULT_QWEN_BASE.into(),
            embedding_api_key: String::new(),
            embedding_model: "text-embedding-v3".into(),

            ocr_base_url: DEFAULT_QWEN_BASE.into(),
            ocr_api_key: String::new(),
            ocr_model: "qwen-vl-ocr".into(),

            context_window: 16_384,
        }
    }
}

impl ModelConfig {
    /// 极忆系列当前使用一把共享 Key；各角色端点仍可独立配置，便于以后拆分。
    pub fn set_shared_api_key(&mut self, api_key: &str) {
        let api_key = api_key.trim().to_string();
        self.fast_api_key = api_key.clone();
        self.quick_api_key = api_key.clone();
        self.main_api_key = api_key.clone();
        self.reply_api_key = api_key.clone();
        self.rotation_api_key = api_key.clone();
        self.reasoning_api_key = api_key.clone();
        self.embedding_api_key = api_key.clone();
        self.ocr_api_key = api_key;
    }

    /// Key 只从环境变量注入，配置对象和 config.json 中不保留明文。
    pub fn clear_api_keys(&mut self) {
        self.set_shared_api_key("");
    }

    pub fn fast_client(&self) -> OpenAiClient {
        OpenAiClient::new(&self.fast_base_url, &self.fast_api_key, &self.fast_model)
    }
    pub fn quick_client(&self) -> OpenAiClient {
        OpenAiClient::new(&self.quick_base_url, &self.quick_api_key, &self.quick_model)
    }
    pub fn main_client(&self) -> OpenAiClient {
        OpenAiClient::new(&self.main_base_url, &self.main_api_key, &self.main_model)
    }
    pub fn reply_client(&self) -> OpenAiClient {
        OpenAiClient::new(&self.reply_base_url, &self.reply_api_key, &self.reply_model)
    }
    pub fn rotation_client(&self) -> OpenAiClient {
        OpenAiClient::new(
            &self.rotation_base_url,
            &self.rotation_api_key,
            &self.rotation_model,
        )
    }
    pub fn reasoning_client(&self) -> OpenAiClient {
        OpenAiClient::new(
            &self.reasoning_base_url,
            &self.reasoning_api_key,
            &self.reasoning_model,
        )
    }
    pub fn embedding_client(&self) -> OpenAiClient {
        OpenAiClient::new(
            &self.embedding_base_url,
            &self.embedding_api_key,
            &self.embedding_model,
        )
    }
    pub fn ocr_client(&self) -> OpenAiClient {
        OpenAiClient::new(&self.ocr_base_url, &self.ocr_api_key, &self.ocr_model)
    }
}

// ===================== OpenAI 兼容实现 =====================

/// OpenAI 兼容客户端 —— /chat/completions + /embeddings。
#[derive(Clone)]
pub struct OpenAiClient {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub http: reqwest::Client,
}

impl OpenAiClient {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .expect("reqwest client"),
        }
    }

    pub fn endpoint_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// 非流式对话。
    pub async fn complete(
        &self,
        messages: Vec<LlmMessage>,
        temperature: f32,
        max_tokens: u32,
    ) -> AgentResult<String> {
        let url = self.endpoint_url("chat/completions");
        let body = serde_json::json!({
            "model": self.model,
            "messages": messages,
            "temperature": temperature,
            "max_tokens": max_tokens,
            "stream": false,
        });

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| AgentError::Llm(format!("请求失败（{}）：{e}", self.model)))?;

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(AgentError::Llm(format!(
                "{} HTTP {}：{}",
                self.model, status, text
            )));
        }

        let obj: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| AgentError::Llm(format!("响应解析失败：{e}")))?;

        add_usage(&obj);
        Ok(extract_content(&obj["choices"][0]["message"]["content"]))
    }

    /// Embedding（默认 1024 维）。
    pub async fn embed(&self, input: &str) -> AgentResult<Vec<f32>> {
        let url = self.endpoint_url("embeddings");
        let body = serde_json::json!({ "model": self.model, "input": input });

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| AgentError::Llm(format!("Embedding 请求失败：{e}")))?;

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(AgentError::Llm(format!(
                "{} HTTP {}：{}",
                self.model, status, text
            )));
        }

        let obj: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| AgentError::Llm(format!("Embedding 响应解析失败：{e}")))?;
        add_usage(&obj);
        Ok(obj["data"][0]["embedding"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_f64().map(|f| f as f32))
                    .collect()
            })
            .unwrap_or_default())
    }
    /// 图片 OCR（qwen-vl-ocr）：传 data URL（data:image/png;base64,...），返回识别文本。
    pub async fn ocr(&self, image_data_url: &str, prompt: &str) -> AgentResult<String> {
        let url = self.endpoint_url("chat/completions");
        let body = serde_json::json!({
            "model": self.model,
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": image_data_url } },
                    { "type": "text", "text": prompt },
                ]
            }],
            "max_tokens": 2048,
            "stream": false,
        });

        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| AgentError::Llm(format!("OCR 请求失败（{}）：{e}", self.model)))?;

        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(AgentError::Llm(format!(
                "{} HTTP {}：{}",
                self.model, status, text
            )));
        }

        let obj: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| AgentError::Llm(format!("OCR 响应解析失败：{e}")))?;
        add_usage(&obj);
        Ok(extract_content(&obj["choices"][0]["message"]["content"]))
    }
}

/// 兼容 content 为字符串 / 多模态数组两种返回。
fn extract_content(v: &serde_json::Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(arr) = v.as_array() {
        return arr
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("");
    }
    String::new()
}

#[async_trait]
impl LlmClient for OpenAiClient {
    async fn chat(&self, req: ChatRequest) -> AgentResult<String> {
        let model = req.model.unwrap_or_else(|| self.model.clone());
        let url = self.endpoint_url("chat/completions");
        let body = serde_json::json!({
            "model": model,
            "messages": req.messages,
            "temperature": req.temperature.unwrap_or(0.7),
            "max_tokens": req.max_tokens.unwrap_or(2048),
            "stream": false,
        });
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| AgentError::Llm(e.to_string()))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(AgentError::Llm(format!("HTTP {}：{}", status, text)));
        }
        let obj: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| AgentError::Llm(e.to_string()))?;
        add_usage(&obj);
        Ok(extract_content(&obj["choices"][0]["message"]["content"]))
    }

    async fn chat_stream(&self, req: ChatRequest) -> AgentResult<ChatStream> {
        // 先取完整内容，再按字符切块 —— 保持接口形态，界面可逐字显示。
        let full = self.chat(req).await?;
        let chars: Vec<char> = full.chars().collect();
        Ok(Box::pin(futures::stream::unfold(
            (chars, 0usize),
            |(chars, i)| async move {
                if i >= chars.len() {
                    return None;
                }
                Some((Ok(chars[i].to_string()), (chars, i + 1)))
            },
        )))
    }
}

// ===================== 连接探测 =====================

/// 真实发一条最小对话，验证「端点 + Key + 模型」三项都可用。
pub async fn probe_chat(
    base_url: &str,
    api_key: &str,
    model: &str,
    timeout_ms: u64,
) -> AgentResult<()> {
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .build()
        .map_err(|e| AgentError::Llm(e.to_string()))?;

    let body = serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": "ping" }],
        "max_tokens": 4,
        "stream": false,
    });

    let resp = http
        .post(&url)
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| AgentError::Llm(e.to_string()))?;

    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let brief = text.chars().take(120).collect::<String>();
        return Err(AgentError::Llm(format!("HTTP {} {}", status, brief)));
    }
    Ok(())
}

/// 真实发一次 embedding，验证向量模型可用。
pub async fn probe_embedding(
    base_url: &str,
    api_key: &str,
    model: &str,
    timeout_ms: u64,
) -> AgentResult<usize> {
    let url = format!("{}/embeddings", base_url.trim_end_matches('/'));
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .build()
        .map_err(|e| AgentError::Llm(e.to_string()))?;

    let body = serde_json::json!({ "model": model, "input": "ping" });
    let resp = http
        .post(&url)
        .bearer_auth(api_key)
        .json(&body)
        .send()
        .await
        .map_err(|e| AgentError::Llm(e.to_string()))?;

    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let brief = text.chars().take(120).collect::<String>();
        return Err(AgentError::Llm(format!("HTTP {} {}", status, brief)));
    }
    let obj: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| AgentError::Llm(e.to_string()))?;
    Ok(obj["data"][0]["embedding"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0))
}

// ===================== Prompt 模板 =====================

pub const INTENT_PROMPT_TEMPLATE: &str = r#"你是聊天意图分析器。只输出 JSON，不要解释、不要代码块：
{
  "intent": "chat|work|plan|emotional|conflict|deep_topic|announcement",
  "confidence": 0.0-1.0,
  "emotion": "positive|negative|neutral|excited|low|anxious|angry",
  "subtext": "对方潜在心理，30字内",
  "urgency": 0.0-1.0
}

群聊上下文（可选）：
{group_context}

消息内容：
{message}"#;
