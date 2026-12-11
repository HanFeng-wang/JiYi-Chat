//! 微信界面读取与自动化。
//!
//! 微信 4.x（Qt 自绘）拿不到控件树，也不支持 chatlog / wxauto，
//! 所以走「截整窗 → 云端 VL OCR → 键盘自动化」这条链路：
//!
//!   1. `capture()`  —— PrintWindow 截取微信主窗口（不抢焦点），只裁出目标区域
//!   2. `ocr_png()`  —— 调 qwen-vl-ocr，把图转成结构化文本
//!   3. `parse_*()`  —— 容错解析模型返回的 JSON
//!   4. `send_text()` —— 激活窗口 → Ctrl+F 搜会话名 → Enter → 粘贴正文 → Enter
//!
//! 限制：窗口最小化（IsIconic）时 PrintWindow 拿不到画面，会返回 `ICONIC`。

use base64::Engine;
use chat_agent::llm::ModelConfig;
use std::collections::VecDeque;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

/// 左侧会话列表区域（相对窗口宽高的比例 x0, y0, x1, y1）。
pub const LIST_CROP: (f32, f32, f32, f32) = (0.060, 0.115, 0.340, 0.970);
/// 右侧聊天消息区域。
pub const CHAT_CROP: (f32, f32, f32, f32) = (0.345, 0.100, 0.998, 0.790);

pub const LIST_PROMPT: &str = "\
这是微信左侧会话列表的截图。只输出 JSON 数组，不要任何解释、不要代码围栏。
每个可见会话一个对象（包括白字绿底的高亮置顶会话），字段固定为：
- name：会话名称
- preview：名称下方的消息预览文字，没有就填空字符串
- time：右侧显示的时间文字，没有就填空字符串
- unread：未读红点里的数字，没有就填空字符串
- group：这是群聊还是个人会话。群聊会显示类似「某某、某某(4)」的成员数标记或多人群头像，群聊填「是」，个人会话填「否」
忽略搜索框、加号按钮、左侧灰色导航栏和头像。所有字段都用字符串。";

pub const CHAT_PROMPT: &str = "\
这是微信聊天窗口的消息区域截图。只输出 JSON 数组，不要任何解释、不要代码围栏。
按从上到下的顺序，每条聊天气泡一个对象，字段固定为：
- text：气泡里的正文
- from：气泡在右侧（绿色）填「我」；气泡在左侧（浅灰/白色）时，看气泡上方或旁边的小字昵称，填那个人的昵称；昵称实在识别不到才填「对方」
- time：该消息的时间文字，没有就填空字符串
忽略标题栏、底部输入框和工具栏；居中的「昨天 21:10」「以上是打招呼的消息」这类时间分隔提示不是消息，不要输出。所有字段都用字符串。";

/// 群聊专用：群成员连续消息只有第一条气泡上方有灰色小字昵称，
/// prompt 里描述了「无昵称沿用上一条发送者」的判定规则，否则消息没法按人分开。
pub const CHAT_PROMPT_GROUP: &str = "\
这是微信群聊窗口的消息区域截图。只输出 JSON 数组，不要任何解释、不要代码围栏。
消息区左侧是群成员发的气泡（浅灰/白色），右侧绿色气泡是「我」自己发的。
微信群聊里，每个成员一段连续消息中只有第一条气泡的上方有一行灰色小字昵称（旁边有圆形头像），这段里后面的气泡上方没有昵称。
按从上到下的顺序，每条聊天气泡一个对象，字段固定为：
- text：气泡里的正文
- from：发送者昵称。判定规则：气泡在右侧（绿色）填「我」；气泡在左侧时，看它上方最近的那行灰色小字——这条气泡正上方就有昵称，就用那个昵称；正上方没有昵称，说明是上一个人连续发的后续消息，沿用上一条左侧气泡的发送者昵称。注意昵称变了必须换成新昵称，不要把多个成员当成同一个人；整张图实在一个昵称都看不到时才填「对方」
- time：该消息的时间文字，没有就填空字符串
忽略标题栏、底部输入框和工具栏；居中的「昨天 21:10」这类时间分隔提示不是消息。所有字段都用字符串。";

/// 截图脚本 —— PrintWindow + 按比例裁剪，输出 PNG。
const SHOT_PS1: &str = r#"
param(
  [Parameter(Mandatory=$true)][string]$Out,
  [double]$X0 = 0.06, [double]$Y0 = 0.115,
  [double]$X1 = 0.34, [double]$Y1 = 0.97
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public struct WxRect { public int Left; public int Top; public int Right; public int Bottom; }
public class WxWin {
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out WxRect r);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hWnd, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
}
'@
[WxWin]::SetProcessDPIAware() | Out-Null
$p = Get-Process -Name Weixin -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { Write-Output 'NO_WINDOW'; exit 3 }
$h = [IntPtr]$p.MainWindowHandle
if ([WxWin]::IsIconic($h)) { Write-Output 'ICONIC'; exit 2 }
$r = [WxRect]::new()
if (-not [WxWin]::GetWindowRect($h, [ref]$r)) { Write-Output 'NO_RECT'; exit 4 }
$w = $r.Right - $r.Left
$ht = $r.Bottom - $r.Top
if ($w -le 0 -or $ht -le 0) { Write-Output 'BAD_RECT'; exit 4 }
$full = [System.Drawing.Bitmap]::new($w, $ht)
$g = [System.Drawing.Graphics]::FromImage($full)
$hdc = $g.GetHdc()
[WxWin]::PrintWindow($h, $hdc, 2) | Out-Null
$g.ReleaseHdc($hdc)
$g.Dispose()
$sx = [int]($w * $X0)
$sy = [int]($ht * $Y0)
$cw = [int]($w * $X1) - $sx
$ch = [int]($ht * $Y1) - $sy
if ($cw -le 0 -or $ch -le 0) { Write-Output 'BAD_CROP'; exit 5 }
$crop = [System.Drawing.Bitmap]::new($cw, $ch)
$cg = [System.Drawing.Graphics]::FromImage($crop)
$dst = [System.Drawing.Rectangle]::new(0, 0, $cw, $ch)
$src = [System.Drawing.Rectangle]::new($sx, $sy, $cw, $ch)
$cg.DrawImage($full, $dst, $src, [System.Drawing.GraphicsUnit]::Pixel)
$cg.Dispose()
$full.Dispose()
# 放大 2x 再送 OCR：群昵称这类灰色小字在原尺寸下模型读不清
$big = [System.Drawing.Bitmap]::new(($cw * 2), ($ch * 2))
$bg = [System.Drawing.Graphics]::FromImage($big)
$bg.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
$bg.DrawImage($crop, 0, 0, $big.Width, $big.Height)
$bg.Dispose()
$crop.Dispose()
$big.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$big.Dispose()
Write-Output 'OK'
"#;

/// 打开会话脚本 —— 激活窗口，Ctrl+F 搜会话名，Enter 进会话。只打开，不输入内容。
const OPEN_PS1: &str = r#"
param([Parameter(Mandatory=$true)][string]$Contact)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public class WxAct {
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int cmd);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hWnd);
}
'@
$p = Get-Process -Name Weixin -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { Write-Output 'NO_WINDOW'; exit 3 }
$h = [IntPtr]$p.MainWindowHandle
if ([WxAct]::IsIconic($h)) { [WxAct]::ShowWindow($h, 9) | Out-Null; Start-Sleep -Milliseconds 300 }
[WxAct]::SetForegroundWindow($h) | Out-Null
Start-Sleep -Milliseconds 300
Set-Clipboard -Value ([string]$Contact)
Start-Sleep -Milliseconds 100
[System.Windows.Forms.SendKeys]::SendWait('^f')
Start-Sleep -Milliseconds 300
[System.Windows.Forms.SendKeys]::SendWait('^v')
Start-Sleep -Milliseconds 500
[System.Windows.Forms.SendKeys]::SendWait('{ENTER}')
Start-Sleep -Milliseconds 800
Write-Output 'OK'
"#;

/// 输入发送脚本 —— 假设目标会话已打开，逐条粘贴正文回车发送。
const TYPE_PS1: &str = r#"
param([Parameter(Mandatory=$true)][string]$InFile)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
$j = Get-Content -Path $InFile -Raw -Encoding UTF8 | ConvertFrom-Json
$msgs = @($j.messages)
foreach ($m in $msgs) {
  $s = [string]$m
  if ($s.Trim().Length -eq 0) { continue }
  Set-Clipboard -Value $s
  Start-Sleep -Milliseconds 120
  [System.Windows.Forms.SendKeys]::SendWait('^v')
  Start-Sleep -Milliseconds 250
  [System.Windows.Forms.SendKeys]::SendWait('{ENTER}')
  Start-Sleep -Milliseconds 450
}
Write-Output 'OK'
"#;

/// 左侧会话列表条目。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ConvItem {
    pub name: String,
    pub preview: String,
    pub time: String,
    pub unread: String,
    /// OCR 判断的「是否群聊」（是/否，可能为空）。
    pub group: String,
}

/// 聊天区一条消息。
#[derive(Debug, Clone, Default)]
pub struct ChatLine {
    pub text: String,
    pub from: String,
    pub time: String,
}

/// 聊天区增量识别状态。聊天窗口是滚动视口，每一帧通常与上一帧有重叠；
/// 只保存带发送者的消息签名，避免重复 emit 和重复进入管线的同一批消息。
#[derive(Debug, Clone, Default)]
pub struct ChatSeenState {
    pub baseline_ready: bool,
    pub lines: VecDeque<String>,
}

/// 用上一帧尾部与当前帧前缀求最长重叠，返回当前帧中真正新增的消息签名。
/// 首帧只建 baseline；两帧完全衔接不上时按切屏/滚动过大处理，静默重建 baseline。
pub fn advance_chat_seen(state: &mut ChatSeenState, current: Vec<String>) -> Vec<String> {
    const MAX_LINES: usize = 80;
    if !state.baseline_ready {
        state.lines = current.into_iter().take(MAX_LINES).collect();
        state.baseline_ready = true;
        return Vec::new();
    }

    let previous: Vec<&str> = state.lines.iter().map(String::as_str).collect();
    let overlap = (0..=previous.len().min(current.len()))
        .rev()
        .find(|&n| previous[previous.len().saturating_sub(n)..] == current[..n])
        .unwrap_or(0);

    if overlap == 0 && !current.is_empty() {
        state.lines = current.into_iter().take(MAX_LINES).collect();
        return Vec::new();
    }

    let fresh = current[overlap..].to_vec();
    for sig in &fresh {
        state.lines.push_back(sig.clone());
    }
    while state.lines.len() > MAX_LINES {
        state.lines.pop_front();
    }
    fresh
}

fn work_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("LocalChatAgent");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn run_ps(script: &PathBuf, args: &[String]) -> Result<String, String> {
    let mut cmd = Command::new("powershell.exe");
    cmd.arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-WindowStyle")
        .arg("Hidden")
        .arg("-File")
        .arg(script);
    for a in args {
        cmd.arg(a);
    }
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = cmd
        .output()
        .map_err(|e| format!("无法启动 PowerShell：{e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        return Err(if stdout.is_empty() { stderr } else { stdout });
    }
    Ok(stdout)
}

fn describe(marker: &str) -> String {
    match marker {
        "ICONIC" => "微信已最小化（恢复后自动继续）".into(),
        "NO_WINDOW" => "未找到微信主窗口（微信未登录或未运行）".into(),
        "NO_RECT" | "BAD_RECT" | "BAD_CROP" => "微信窗口尺寸异常".into(),
        other => other.to_string(),
    }
}

/// 截取微信窗口指定区域，返回 PNG 字节。阻塞调用，请放在 spawn_blocking 里。
pub fn capture(crop: (f32, f32, f32, f32)) -> Result<Vec<u8>, String> {
    let dir = work_dir();
    let script = dir.join("wechat_shot.ps1");
    std::fs::write(&script, SHOT_PS1).map_err(|e| format!("写入截图脚本失败：{e}"))?;

    let out = dir.join(format!(
        "shot-{}.png",
        chrono::Utc::now().timestamp_millis()
    ));
    let args = vec![
        "-Out".to_string(),
        out.display().to_string(),
        "-X0".to_string(),
        format!("{:.4}", crop.0),
        "-Y0".to_string(),
        format!("{:.4}", crop.1),
        "-X1".to_string(),
        format!("{:.4}", crop.2),
        "-Y1".to_string(),
        format!("{:.4}", crop.3),
    ];
    let marker = run_ps(&script, &args)?;
    if marker != "OK" {
        let _ = std::fs::remove_file(&out);
        return Err(describe(&marker));
    }
    let bytes = std::fs::read(&out).map_err(|e| format!("读取截图失败：{e}"))?;
    let _ = std::fs::remove_file(&out);
    if bytes.len() < 1024 {
        return Err("截图内容为空（窗口可能被遮挡或尚未绘制）".into());
    }
    Ok(bytes)
}

/// 识别截图。默认走主模型（qwen3.8-omni-flash 多模态），失败时退回 qwen-vl-ocr。
///
/// 实测 qwen-vl-ocr 有两个硬伤：读不出「白字绿底」的高亮置顶会话行，
/// 还会把居中的时间分隔条当成消息；主模型两项都正确，所以主模型优先。
/// 注意 qwen-vl-ocr 要求图片宽高 > 10 像素（1x1 探测图会 HTTP 400）。
pub async fn ocr_png(cfg: &ModelConfig, png: &[u8], prompt: &str) -> Result<String, String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(png);
    let data_url = format!("data:image/png;base64,{b64}");
    match cfg.main_client().ocr(&data_url, prompt).await {
        Ok(t) if !t.trim().is_empty() => Ok(t),
        _ => cfg
            .ocr_client()
            .ocr(&data_url, prompt)
            .await
            .map_err(|e| e.to_string()),
    }
}

/// 去掉会话名尾部的截断省略号（微信列表把长群名显示成「xxx…」）。
/// 带着省略号去 Ctrl+F 搜索会搜不到；剥掉后剩下的前缀仍能命中完整群名。
/// 只影响搜索词，不改会话名本身。
fn strip_ellipsis(name: &str) -> String {
    let mut s = name.trim().to_string();
    loop {
        let t = s.trim_end();
        if t.ends_with("…") {
            s = t[..t.len() - "…".len()].trim_end().to_string();
        } else if t.ends_with("...") {
            s = t[..t.len() - 3].trim_end().to_string();
        } else {
            break;
        }
    }
    s
}

/// 打开指定会话（Ctrl+F 搜索会话名 → Enter）。只打开不输入，供发送前标题校验用。阻塞调用。
pub fn open_chat(contact: &str) -> Result<(), String> {
    // 搜索词先剥掉列表截断产生的尾部省略号（「xxx…」→「xxx」）
    let contact = strip_ellipsis(contact);
    if contact.is_empty() {
        return Err("会话名为空，无法打开".into());
    }
    let dir = work_dir();
    let script = dir.join("wechat_open.ps1");
    std::fs::write(&script, OPEN_PS1).map_err(|e| format!("写入打开脚本失败：{e}"))?;
    let args = vec!["-Contact".to_string(), contact];
    match run_ps(&script, &args)? {
        m if m == "OK" => Ok(()),
        m => Err(describe(&m)),
    }
}

/// 向当前已打开的会话逐条输入并发送。阻塞调用。
pub fn type_messages(messages: &[String]) -> Result<(), String> {
    if messages.is_empty() {
        return Ok(());
    }
    let dir = work_dir();
    let script = dir.join("wechat_type.ps1");
    std::fs::write(&script, TYPE_PS1).map_err(|e| format!("写入发送脚本失败：{e}"))?;

    let args_file = dir.join(format!(
        "send-{}.json",
        chrono::Utc::now().timestamp_millis()
    ));
    let payload = serde_json::json!({ "messages": messages });
    std::fs::write(
        &args_file,
        serde_json::to_string(&payload).unwrap_or_default(),
    )
    .map_err(|e| format!("写入发送参数失败：{e}"))?;

    let args = vec!["-InFile".to_string(), args_file.display().to_string()];
    let result = run_ps(&script, &args);
    let _ = std::fs::remove_file(&args_file);
    match result {
        Ok(m) if m == "OK" => Ok(()),
        Ok(m) => Err(describe(&m)),
        Err(e) => Err(describe(&e)),
    }
}

fn slice_json(raw: &str, open: char, close: char) -> String {
    let s = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    match (s.find(open), s.rfind(close)) {
        (Some(a), Some(b)) if b >= a => s[a..=b].to_string(),
        _ => s.to_string(),
    }
}

fn field_str(v: &serde_json::Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(x) = v.get(*k) {
            return match x {
                serde_json::Value::String(s) => s.trim().to_string(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                serde_json::Value::Null => String::new(),
                _ => String::new(),
            };
        }
    }
    String::new()
}

/// 解析会话列表 OCR 结果（容忍代码围栏、中英文字段名）。
pub fn parse_convs(raw: &str) -> Vec<ConvItem> {
    let body = slice_json(raw, '[', ']');
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else {
        return vec![];
    };
    let Some(arr) = v.as_array() else {
        return vec![];
    };
    let mut out = Vec::new();
    for it in arr {
        let name = field_str(it, &["name", "名称", "会话名", "会话"]);
        if name.is_empty() {
            continue;
        }
        out.push(ConvItem {
            preview: field_str(
                it,
                &["preview", "预览", "消息", "last_message", "最后一条消息"],
            ),
            time: field_str(it, &["time", "时间"]),
            unread: field_str(it, &["unread", "未读", "未读数", "红点"]),
            group: field_str(it, &["group", "群聊", "是否群聊", "type"]),
            name,
        });
    }
    out
}

/// 解析聊天区 OCR 结果。
pub fn parse_chat(raw: &str) -> Vec<ChatLine> {
    let body = slice_json(raw, '[', ']');
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else {
        return vec![];
    };
    let Some(arr) = v.as_array() else {
        return vec![];
    };
    let mut out = Vec::new();
    for it in arr {
        let text = field_str(it, &["text", "内容", "消息", "content"]);
        if text.is_empty() {
            continue;
        }
        // 群聊里 from 是成员昵称；私聊是「对方/我」。保留原文，由上层区分。
        let from = field_str(it, &["from", "来源", "发送方", "sender", "昵称"]);
        out.push(ChatLine {
            text,
            from,
            time: field_str(it, &["time", "时间"]),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{advance_chat_seen, ChatSeenState};

    fn sigs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn first_frame_only_builds_baseline() {
        let mut state = ChatSeenState::default();
        assert!(advance_chat_seen(&mut state, sigs(&["A", "B"])).is_empty());
        assert!(state.baseline_ready);
    }

    #[test]
    fn appended_message_is_returned() {
        let mut state = ChatSeenState::default();
        advance_chat_seen(&mut state, sigs(&["A", "B"]));
        assert_eq!(
            advance_chat_seen(&mut state, sigs(&["A", "B", "C"])),
            sigs(&["C"])
        );
    }

    #[test]
    fn repeated_identical_message_is_not_collapsed() {
        let mut state = ChatSeenState::default();
        advance_chat_seen(&mut state, sigs(&["A"]));
        assert_eq!(
            advance_chat_seen(&mut state, sigs(&["A", "A"])),
            sigs(&["A"])
        );
    }

    #[test]
    fn scrolled_frame_returns_only_new_tail() {
        let mut state = ChatSeenState::default();
        advance_chat_seen(&mut state, sigs(&["A", "B", "C"]));
        assert_eq!(
            advance_chat_seen(&mut state, sigs(&["B", "C", "D"])),
            sigs(&["D"])
        );
    }

    #[test]
    fn disconnected_frame_rebuilds_baseline() {
        let mut state = ChatSeenState::default();
        advance_chat_seen(&mut state, sigs(&["A", "B"]));
        assert!(advance_chat_seen(&mut state, sigs(&["X", "Y"])).is_empty());
        assert_eq!(state.lines, sigs(&["X", "Y"]));
    }
}
