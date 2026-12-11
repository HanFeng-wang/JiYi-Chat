# 极忆 Chat 2.0.1

极忆 Chat 是极忆系列面向桌面端的本地 AI 聊天产品。它支持不依赖微信的直接聊天、微信好友消息处理、自动检测品牌共享 API Key，以及内置和自定义人格。

安装后只需配置 `JIYI_API_KEY`，无需另外安装 Node.js、Python、数据库或本地模型服务。应用会把其中需要的运行时、SQLite、前端资源和 WebView2 离线安装程序一起打进安装包；首次安装 WebView2 不需要联网，但 AI 聊天仍需要网络和有效的模型服务。

## 架构

```
┌─ chat-agent (核心库) ───────────────────────────────┐
│                                                      │
│  SteadyLockPipeline (稳定-锁定两阶段、可打断)       │
│   ├─ 稳定阶段：debounce 判定"无新消息"才锁定        │
│   │   ├─ SceneRouter      (场景分类，7 类)          │
│   │   ├─ IntentAnalyzer   (主模型，意图+情绪+心理)  │
│   │   ├─ MemoryLayer      (5 层记忆)               │
│   │   └─ GroupDedup       (群聊去重)               │
│   └─ 锁定阶段：ReplyGenerator 生成回复              │
│                                                      │
│  MemoryLayer                                          │
│   ├─ ContextBuffer       (32k 窗口 + 轮转)          │
│   ├─ ConversationLogStore(SQLite 追加 + timestamp)   │
│   ├─ SessionSummarizer   (摘要压缩)                 │
│   ├─ PreferenceStore     (用户偏好 JSON)            │
│   └─ FactStore           (长期事实 JSON)            │
│                                                      │
│  模型层（留空，用户注入）                            │
│   ├─ IntentAnalyzer trait  (意图分析)               │
│   └─ ReplyGenerator trait  (聊天回复)               │
│                                                      │
│  微信接口（留空，用户填路径/key）                    │
│   ├─ WxDbReader           (SQLite 增量读取)          │
│   └─ WxSender             (UIAutomation 发送)        │
└──────────────────────────────────────────────────────┘

┌─ chat-tauri (Tauri 壳) ──────────────────────────────┐
│   invoke 桥接: push_message / think_once /            │
│   wechat_start_poll / wechat_stop_poll /             │
│   pipeline_status / store_status / ping               │
└──────────────────────────────────────────────────────┘
```

## 开发与打包

```bash
# 安装 Rust + Tauri 工具链
rustup default stable
cargo install tauri-cli

# 开发模式（内嵌 mock 微信轮询，每 2s 吐一条）
cd crates/chat-tauri
cargo tauri dev

# Windows 安装包（NSIS）
cd crates/chat-tauri
cargo tauri build --bundles nsis
```

安装包输出到 `target/release/bundle/nsis/`。

## API Key

极忆系列产品统一读取 `JIYI_API_KEY`。首次启动会自动依次检查当前进程、Windows 用户变量和系统变量；检测成功后直接进入应用，不会在界面中显示完整 Key。

```powershell
[Environment]::SetEnvironmentVariable('JIYI_API_KEY', '<你的 API Key>', 'User')
```

设置后重新启动极忆 Chat。模型端点、模型名和上下文窗口保存在应用配置中，API Key 不写入项目源码或聊天数据。

首次启动会先显示极忆 Chat 使用协议；确认后才会自动检测 API Key。协议同时也作为安装包许可内容随安装程序分发。

## 模型配置

- `intent_model` —— 意图 + 心理分析（小模型就行）
- `reply_model`  —— 聊天回复生成（大模型，32k 上下文）
- `summarizer_model` —— 摘要压缩（最小模型）
- `context_window` —— 32768

## 微信接入

- **SQLite 增量读取**：填 `wechat_files` 路径 + `decrypt_key_hex`（AES-256-CBC 解密 key）
- **UIAutomation 发送**：默认 `WeChatMainWndForPC`，UI Automation TreeWalker 找联系人 → 聚焦 → 粘贴 + Enter

## 人格

**外冷内热的大哥哥**。外冷：句子短、陈述句多、不用软萌词。内热：emo 时主动关心、冲突时劝架拉偏架、记得对方重要日期。

## 设计取舍

聊天场景与通用编程助手的需求差异很大，管线在此做了以下取舍：

| 项目 | 选择 | 原因 |
|---|---|---|
| 记忆层 | 32k 上下文窗口轮转 + SQLite 追加式对话日志 | 单人聊天有连续上下文，不需要向量检索 |
| 路由 | 7 类场景分类器（闲聊 / 求助 / emo / 群聊 / 日程 / 系统 / 其他） | 聊天意图集中，单一分类器够用 |
| 并发 | SteadyLockPipeline（稳定-锁定两阶段） | 微信消息会连续涌入，必须 debounce 避免被打断 |
| 模型 | 小模型做意图/心理分析 + 大模型做回复生成 | 小模型够快、够省 token；回复才需要大模型 |
| 审计 | 无（用户本机数据，不对外） | 聊天记录是隐私数据，哈希链审计属于过度设计 |
| 调度 | 无 Planner / Coder / Diagnoser 三模型管线 | 聊天不需要规划任务、生成代码、诊断故障 |
| 数据库 | 仅 SQLite 追加 + timestamp | 对话日志天然 append-only，写入线程独立即可，不需要事务调度 |
