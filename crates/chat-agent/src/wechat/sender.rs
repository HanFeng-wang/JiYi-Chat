//! UI 自动化发送消息 —— Windows UIAutomation API。
//!
//! 方案：先找到微信主窗口（class WeChatMainWndForPC），
//! 再在左侧联系人列表里找到目标会话，
//! 再把回复文本粘贴进输入框，回车发送。
//!
//! 本模块先提供接口骨架 + Windows 消息查找辅助，
//! 真实 UIAutomation 实现需要 winapi crate（留空，用户按需启用）。

use crate::error::{AgentError, AgentResult};

#[derive(Debug, Clone)]
pub struct WxSendConfig {
    /// 微信窗口 class 名（默认 WeChatMainWndForPC）
    pub window_class: String,
    /// 微信可执行路径（用于查找进程/窗口）
    pub wechat_exe: String,
    /// 发送间隔（秒）
    pub send_gap_secs: u64,
}

impl Default for WxSendConfig {
    fn default() -> Self {
        Self {
            window_class: "WeChatMainWndForPC".into(),
            wechat_exe: "C:\\Program Files\\Tencent\\WeChat\\WeChat.exe".into(),
            send_gap_secs: 3,
        }
    }
}

/// UI 自动化发送器。
pub struct WxSender {
    pub config: WxSendConfig,
}

impl WxSender {
    pub fn new(config: WxSendConfig) -> Self {
        Self { config }
    }

    /// 查找微信主窗口 HWND。
    #[cfg(target_os = "windows")]
    pub fn find_wechat_window(&self) -> AgentResult<isize> {
        use std::ffi::CString;
        // 留空实现：真实实现用 winapi::um::windows::EnumWindows + GetClassName
        Err(AgentError::UiSend("find_wechat_window 未实现".into()))
    }

    /// 按昵称查找左侧联系人项（返回是否找到）。
    pub fn focus_contact(&self, _wechat_hwnd: isize, _nickname: &str) -> AgentResult<bool> {
        // 真实实现：UIAutomation TreeWalker 遍历联系人列表 → 匹配 name property → Invoke / SetFocus
        Ok(false)
    }

    /// 发送一条消息。
    pub async fn send(&self, nickname: &str, content: &str) -> AgentResult<()> {
        // Step 1: 找微信窗口
        #[cfg(target_os = "windows")]
        let hwnd = self.find_wechat_window()?;
        #[cfg(not(target_os = "windows"))]
        let hwnd: isize = 0;

        // Step 2: 聚焦到目标联系人
        self.focus_contact(hwnd, nickname)?;

        // Step 3: 粘贴 + Enter
        // 真实实现：SetForegroundWindow → 发送 WM_PASTE 或 keybd_event(VK_CONTROL+V) → keybd_event(VK_RETURN)

        // Step 4: 按 send_gap_secs 等一下
        tokio::time::sleep(std::time::Duration::from_secs(self.config.send_gap_secs)).await;

        tracing::info!("发送到「{}」: {}", nickname, content);
        Ok(())
    }
}
