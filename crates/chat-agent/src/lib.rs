//! LocalChatAgent —— 微信聊天 Agent 核心库。
//!
//! 管线版本：
//!   v1 pipeline.rs         —— 单次不可打断，单元测试
//!   v2 pipeline_v2.rs      —— 稳定-锁定两阶段可打断（PIAgent 风格）
//!   v3 pipeline_v3.rs      —— ★ **主线** 5 步线性 + 两路并发记忆 + 行为轮转

pub mod error;
pub mod group;
pub mod llm;
pub mod memory;
pub mod models;
pub mod personality;
pub mod pipeline;
pub mod pipeline_v3;
pub mod scene;
pub mod types;
pub mod wechat;

pub use error::AgentError;
pub use pipeline_v3::AgentPipeline;
pub use types::*;
