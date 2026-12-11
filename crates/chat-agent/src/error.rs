//! 统一错误类型。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("LLM 调用失败: {0}")]
    Llm(String),

    #[error("记忆层错误: {0}")]
    Memory(String),

    #[error("微信数据库读取失败: {0}")]
    WechatDb(String),

    #[error("UI 自动化发送失败: {0}")]
    UiSend(String),

    #[error("配置错误: {0}")]
    Config(String),

    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

pub type AgentResult<T> = Result<T, AgentError>;
