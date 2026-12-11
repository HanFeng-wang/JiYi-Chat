//! 微信 PC 端 SQLite 消息读取（加密 Msg/MSG0.db）。
//!
//! 微信把消息存在 `Documents/WeChat Files/<wxid>/Msg/*.db` 下（2023 以后加密）。
//! 需要 AES-256-CBC 解密。解密 key 需要从微信进程内存中 dump（用工具如 wx-Decrypt）。
//!
//! 本模块提供：
//!   - 增量读取（记录上次读到的最大 msgId，下次只拉新的）
//!   - 可选的轮询监听（文件 mtime 变化）
//!   - 解密占位（key 未提供时返回空列表）

use crate::error::{AgentError, AgentResult};
use crate::types::{ChatMessage, Direction};
use chrono::{DateTime, TimeZone, Utc};
use parking_lot::Mutex;
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct WxDbConfig {
    /// WeChat Files 根目录，例如 `C:\Users\xxx\Documents\WeChat Files`
    pub wechat_files: PathBuf,
    /// 登录账号对应的 wxid（自动扫描时可空）
    pub wxid: Option<String>,
    /// 解密 key（64 字符十六进制 = AES-256 key）。空则不解密，返回加密原始数据。
    pub decrypt_key_hex: Option<String>,
    /// 读取间隔（毫秒）。
    pub poll_interval_ms: u64,
}

impl Default for WxDbConfig {
    fn default() -> Self {
        Self {
            wechat_files: PathBuf::from("C:\\Users\\Admin\\Documents\\WeChat Files"),
            wxid: None,
            decrypt_key_hex: None,
            poll_interval_ms: 1000,
        }
    }
}

/// 微信消息读取器。
pub struct WxDbReader {
    pub config: WxDbConfig,
    /// 每个 db 文件的 last_msgId（增量读取游标）。
    last_ids: Arc<Mutex<std::collections::HashMap<PathBuf, i64>>>,
}

impl WxDbReader {
    pub fn new(config: WxDbConfig) -> Self {
        Self {
            config,
            last_ids: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// 扫描找到第一个可用的 Msg 数据库路径。
    pub fn find_msg_db(&self) -> AgentResult<PathBuf> {
        let base = &self.config.wechat_files;
        if !base.exists() {
            return Err(AgentError::WechatDb(format!(
                "WeChat Files 目录不存在: {}",
                base.display()
            )));
        }
        // 遍历所有 wxid 目录
        for wxid_dir in std::fs::read_dir(base).map_err(|e| AgentError::WechatDb(e.to_string()))? {
            let wxid_dir = wxid_dir
                .map_err(|e| AgentError::WechatDb(e.to_string()))?
                .path();
            if !wxid_dir.is_dir() {
                continue;
            }
            let msg_dir = wxid_dir.join("Msg");
            if !msg_dir.exists() {
                continue;
            }
            // MSG0.db 到 MSG99.db，取最新的
            let mut dbs: Vec<PathBuf> = std::fs::read_dir(&msg_dir)
                .map_err(|e| AgentError::WechatDb(e.to_string()))?
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    name.starts_with("MSG") && name.ends_with(".db")
                })
                .collect();
            dbs.sort();
            if let Some(last) = dbs.pop() {
                return Ok(last);
            }
        }
        Err(AgentError::WechatDb("找不到 MSG*.db".into()))
    }

    /// 拉取新消息（增量）。
    pub fn poll_new(&self) -> AgentResult<Vec<ChatMessage>> {
        let db_path = self.find_msg_db()?;
        let last_id = self.last_ids.lock().get(&db_path).copied().unwrap_or(0);

        let conn = Connection::open(&db_path).map_err(|e| AgentError::WechatDb(e.to_string()))?;

        // 查询：MSG 表里每 100 条一条消息，先查最大 id
        // 注意：加密数据库直接 SELECT 会返回密文。需要解密层。
        // 这里先返回查询结构，用户填好 decrypt_key_hex 后加 AES-256-CBC 解密。
        let mut stmt = conn.prepare(
            "SELECT MsgSvrID, MsgLocalID, IsSend, Type, SubType, StrContent, CreateTime, TalkerId
             FROM MSG WHERE MsgSvrID > ?1
             ORDER BY MsgSvrID ASC LIMIT 200"
        ).map_err(|e| AgentError::WechatDb(e.to_string()))?;

        let rows = stmt
            .query_map(params![last_id], |row| {
                let id: i64 = row.get(0)?;
                let _local_id: i64 = row.get(1)?;
                let is_send: i32 = row.get(2)?;
                let msg_type: i32 = row.get(3)?;
                let _subtype: i32 = row.get(4)?;
                let content: Vec<u8> = row.get(5)?; // 加密时是 blob
                let create_time: i64 = row.get(6)?;
                let talker_id: String = row.get(7)?;
                Ok((id, is_send, msg_type, content, create_time, talker_id))
            })
            .map_err(|e| AgentError::WechatDb(e.to_string()))?;

        let mut out = vec![];
        let mut max_seen = last_id;

        for row in rows {
            let (id, is_send, msg_type, content, create_time, talker_id) =
                row.map_err(|e| AgentError::WechatDb(e.to_string()))?;
            if id > max_seen {
                max_seen = id;
            }

            // 简单解密/解码：
            // 非加密 db 时 content 是 text，直接用；
            // 加密 db 时 content 是 AES-256-CBC 密文，key 从 config.decrypt_key_hex 拿。
            let text = self.try_decode_content(&content);

            // 1 = 自己发出，2 = 对方发来
            let direction = if is_send == 1 {
                Direction::Outgoing
            } else {
                Direction::Incoming
            };

            // 群聊判定：TalkerId 以 "@chatroom" 结尾
            let is_group = talker_id.ends_with("@chatroom");

            let timestamp = Utc
                .timestamp_opt(create_time, 0)
                .single()
                .unwrap_or_else(Utc::now);

            let speaker_id = if is_send == 1 {
                "self".to_string()
            } else {
                // 单聊：talker_id 就是对方 id；群聊：实际说话人在 content.xml 里
                talker_id.clone()
            };

            out.push(ChatMessage {
                id: format!("wx-{}", id),
                direction,
                speaker_id,
                speaker_name: talker_id.clone(), // 真实名字需要查 Contact.db
                content: text,
                timestamp,
                is_group,
                room_id: if is_group {
                    Some(talker_id.clone())
                } else {
                    None
                },
                conversation_key: Some(talker_id),
            });
        }

        self.last_ids.lock().insert(db_path, max_seen);
        Ok(out)
    }

    fn try_decode_content(&self, blob: &[u8]) -> String {
        // 情况 1：有 decrypt_key —— AES-256-CBC 解密后是 protobuf / XML 结构
        // 情况 2：无 decrypt_key —— 尝试 UTF-8，不行就 hex dump
        if let Some(key_hex) = &self.config.decrypt_key_hex {
            match aes256_cbc_decrypt(blob, key_hex) {
                Ok(plain) => {
                    // 微信消息体是 XML，找 <msg> 标签里的内容
                    return extract_msg_text(&plain);
                }
                Err(_) => {} // fallthrough
            }
        }
        // 直接 UTF-8 试
        String::from_utf8(blob.to_vec()).unwrap_or_else(|_| {
            // 加密但没 key，只显示长度占位
            format!("<encrypted {} bytes>", blob.len())
        })
    }
}

fn extract_msg_text(xml: &str) -> String {
    // 简化提取：找 <content> 标签或 CDATA
    use regex::Regex; // 实际实现用 regex crate
                      // 这里用简单 substring，不引入额外依赖
    if let Some(start) = xml.find("<content>") {
        if let Some(end) = xml[start..].find("</content>") {
            return xml[start + 9..start + end].to_string();
        }
    }
    xml.to_string()
}

fn aes256_cbc_decrypt(_ciphertext: &[u8], _key_hex: &str) -> AgentResult<String> {
    // 占位实现 —— 用户需要：
    //   aes = AES-256-CBC (PKCS7 padding)
    //   key = hex 解码
    //   iv  = ciphertext 前 16 字节
    //   plaintext = aes.decrypt(ciphertext[16:], key, iv)
    //   解压：plaintext 可能是 zlib 压缩的（先 zlib decompress 再 UTF-8）
    Ok(String::new())
}
