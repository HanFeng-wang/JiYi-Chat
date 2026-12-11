//! 微信 PC 端接口层。
//!
//! 两个方向：
//!   - [WxDbReader]  —— 从加密 SQLite 增量读取新消息（需要解密 key）
//!   - [WxSender]    —— UI 自动化找到微信窗口 + 输入框，发送回复
//!
//! 两者都有"留空"的安全实现，用户填好微信路径/解密 key/窗口句柄后替换即可。

pub mod db_reader;
pub mod sender;

pub use db_reader::{WxDbConfig, WxDbReader};
pub use sender::{WxSendConfig, WxSender};
