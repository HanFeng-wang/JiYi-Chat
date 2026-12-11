//! 会话日志持久化 —— SQLite 追加 + timestamp。
//!
//! 仿 LocalDevAgent AuditRepository 的独立写事务模式：
//!   - 每条消息一次写事务（crash-safe，不中断上层）
//!   - 自动补齐 timestamp（不允许空）
//!   - 支持 recover()：进程重启后从 SQLite 回捞恢复 ContextBuffer
//!
//! 简化自 LD 的哈希链审计（砍掉 prev_hash/record_hash/trace_id 等字段，
//! 聊天场景不需要审计追踪，只需要 crash-safe 的 append + 恢复能力）。

use crate::error::{AgentError, AgentResult};
use crate::memory::DIRECT_MEMORY_SCOPE;
use crate::types::{ChatMessage, Direction};
use chrono::{DateTime, TimeZone, Utc};
use parking_lot::Mutex;
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};

/// SQLite 会话日志存储。
pub struct ConversationLogStore {
    path: PathBuf,
    conn: Mutex<Connection>,
}

impl ConversationLogStore {
    pub fn new(path: impl AsRef<Path>) -> AgentResult<Self> {
        let path = path.as_ref().to_path_buf();

        // 多级 fallback：目标目录 → 系统临时目录 → 当前目录
        let (final_path, created) = Self::ensure_writable(&path);
        if created {
            tracing::warn!(
                "ConversationLogStore 目录不可写，已降级到: {}",
                final_path.display()
            );
        }

        let conn = match Connection::open(&final_path) {
            Ok(c) => c,
            Err(_) => {
                // 最后一搏：memory 数据库（全部 fail-open，管线继续跑）
                tracing::warn!("ConversationLogStore 磁盘不可用，降级为内存数据库（不持久化）");
                Connection::open_in_memory().map_err(|e| AgentError::Memory(e.to_string()))?
            }
        };

        // 单进程本地库，用 rollback journal 就够了。
        // 不用 WAL：WAL 依赖的 -wal/-shm 在进程被强杀后偶尔会让下次打开报 disk I/O error。
        let _ = conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=NORMAL;");

        conn.execute_batch(CREATE_TABLE_SQL)
            .map_err(|e| AgentError::Memory(e.to_string()))?;

        // 旧库补列：source（来源 ocr/manual/agent）、conversation_key（会话归属）
        Self::ensure_column(
            &conn,
            "conversation_log",
            "source",
            "TEXT NOT NULL DEFAULT 'agent'",
        );
        Self::ensure_column(&conn, "conversation_log", "conversation_key", "TEXT");
        Self::ensure_column(
            &conn,
            "conversation_meta",
            "channel",
            "TEXT NOT NULL DEFAULT 'wechat'",
        );
        Self::ensure_column(
            &conn,
            "conversation_meta",
            "persona_id",
            "TEXT NOT NULL DEFAULT 'big_brother'",
        );
        Self::ensure_column(
            &conn,
            "conversation_meta",
            "aliases_json",
            "TEXT NOT NULL DEFAULT '[]'",
        );

        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_log_room  ON conversation_log(room_id);",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_log_ts    ON conversation_log(timestamp);",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_log_spk   ON conversation_log(speaker_id);",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_log_ckey  ON conversation_log(conversation_key);",
            [],
        );

        Ok(Self {
            path: final_path,
            conn: Mutex::new(conn),
        })
    }

    /// 列不存在才 ALTER 追加（兼容已有 db 文件）。
    fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) {
        let exists = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .ok()
            .map(|mut stmt| {
                stmt.query_map([], |row| row.get::<_, String>(1))
                    .map(|rows| rows.flatten().any(|n| n == column))
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if !exists {
            let _ = conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
                [],
            );
        }
    }

    /// 尝试创建目录，失败则 fallback 到 std::env::temp_dir() / 当前目录。
    fn ensure_writable(preferred: &Path) -> (PathBuf, bool) {
        if let Some(parent) = preferred.parent() {
            if std::fs::create_dir_all(parent).is_ok() {
                if std::fs::metadata(parent).is_ok() {
                    return (preferred.to_path_buf(), false);
                }
            }
        }
        // fallback 1: temp dir
        let tmp = std::env::temp_dir();
        let p = tmp
            .join("LocalChatAgent")
            .join(preferred.file_name().unwrap_or_default());
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        return (p, true);
        // fallback 2: current dir
        let p = std::env::current_dir()
            .unwrap_or_default()
            .join("LocalChatAgent")
            .join(preferred.file_name().unwrap_or_default());
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        (p, true)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 追加一条消息。自动补 timestamp（Utc::now()），独立写事务。
    /// 写盘失败 fail-open —— 返回 Err，但不阻断上层 ContextBuffer 的内存追加。
    pub fn append(&self, msg: &mut ChatMessage) -> AgentResult<()> {
        self.append_with_source(msg, "agent", None)
    }

    /// 带来源追加（ocr / manual / agent）。source 用于区分消息从哪来。
    pub fn append_with_source(
        &self,
        msg: &mut ChatMessage,
        source: &str,
        _dedup_key: Option<&str>,
    ) -> AgentResult<()> {
        // 强制补齐 timestamp
        if msg.timestamp.timestamp() == 0 {
            msg.timestamp = Utc::now();
        }
        let ts = msg.timestamp.timestamp_millis();
        let ckey = msg.conversation_key();

        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO conversation_log
             (id, direction, speaker_id, speaker_name, content, timestamp, is_group, room_id, source, conversation_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                msg.id,
                direction_str(&msg.direction),
                msg.speaker_id,
                msg.speaker_name,
                msg.content,
                ts,
                msg.is_group as i32,
                msg.room_id.as_deref(),
                source,
                ckey.as_deref(),
            ],
        ).map_err(|e| AgentError::Memory(format!("ConversationLog append 失败: {}", e)))?;

        Ok(())
    }

    /// 追加多条 —— 一次事务，提升吞吐。
    pub fn append_batch(&self, messages: &mut [ChatMessage]) -> AgentResult<()> {
        let conn = self.conn.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        for msg in messages {
            if msg.timestamp.timestamp() == 0 {
                msg.timestamp = Utc::now();
            }
            let ckey = msg.conversation_key();
            tx.execute(
                "INSERT INTO conversation_log
                 (id, direction, speaker_id, speaker_name, content, timestamp, is_group, room_id, source, conversation_key)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'agent', ?9)",
                params![
                    msg.id, direction_str(&msg.direction),
                    msg.speaker_id, msg.speaker_name, msg.content,
                    msg.timestamp.timestamp_millis(),
                    msg.is_group as i32, msg.room_id.as_deref(),
                    ckey.as_deref(),
                ],
            ).map_err(|e| AgentError::Memory(e.to_string()))?;
        }
        tx.commit().map_err(|e| AgentError::Memory(e.to_string()))?;
        Ok(())
    }

    /// 进程重启恢复：从 SQLite 拉取最近 N 条（按 timestamp 升序）。
    /// 返回的消息可直接重新 push 进 ContextBuffer。
    pub fn recover_recent(&self, limit: usize) -> AgentResult<Vec<ChatMessage>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, direction, speaker_id, speaker_name, content, timestamp, is_group, room_id, conversation_key
             FROM conversation_log
             ORDER BY timestamp DESC LIMIT ?1"
        ).map_err(|e| AgentError::Memory(e.to_string()))?;

        let rows = stmt
            .query_map(params![limit as i64], |row| {
                let ts_ms: i64 = row.get(5)?;
                let dt = Utc
                    .timestamp_millis_opt(ts_ms)
                    .single()
                    .unwrap_or_else(Utc::now);
                Ok(ChatMessage {
                    id: row.get(0)?,
                    direction: direction_from_str(&row.get::<_, String>(1)?),
                    speaker_id: row.get(2)?,
                    speaker_name: row.get(3)?,
                    content: row.get(4)?,
                    timestamp: dt,
                    is_group: row.get::<_, i32>(6)? != 0,
                    room_id: row.get(7)?,
                    conversation_key: row.get(8)?,
                })
            })
            .map_err(|e| AgentError::Memory(e.to_string()))?;

        let mut out = vec![];
        for row in rows {
            out.push(row.map_err(|e| AgentError::Memory(e.to_string()))?);
        }
        // DESC 取的是最近 N 条，恢复时要按时间升序回灌。
        out.reverse();
        Ok(out)
    }

    /// 按记忆作用域取最近消息（按时间升序）。
    ///
    /// 直聊作用域会跨越所有 `direct:*` 界面会话；微信仍按原始会话键精确查询。
    pub fn recent_for_memory_scope(
        &self,
        scope: &str,
        limit: usize,
    ) -> AgentResult<Vec<ChatMessage>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn.lock();
        let (sql, filter): (&str, Option<&str>) = if scope == DIRECT_MEMORY_SCOPE {
            (
                "SELECT id, direction, speaker_id, speaker_name, content, timestamp, is_group, room_id, conversation_key
                 FROM conversation_log
                 WHERE conversation_key LIKE 'direct:%'
                 ORDER BY timestamp DESC LIMIT ?1",
                None,
            )
        } else {
            (
                "SELECT id, direction, speaker_id, speaker_name, content, timestamp, is_group, room_id, conversation_key
                 FROM conversation_log
                 WHERE (room_id = ?2 OR conversation_key = ?2)
                 ORDER BY timestamp DESC LIMIT ?1",
                Some(scope),
            )
        };
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<ChatMessage> {
            let ts_ms: i64 = row.get(5)?;
            let dt = Utc
                .timestamp_millis_opt(ts_ms)
                .single()
                .unwrap_or_else(Utc::now);
            Ok(ChatMessage {
                id: row.get(0)?,
                direction: direction_from_str(&row.get::<_, String>(1)?),
                speaker_id: row.get(2)?,
                speaker_name: row.get(3)?,
                content: row.get(4)?,
                timestamp: dt,
                is_group: row.get::<_, i32>(6)? != 0,
                room_id: row.get(7)?,
                conversation_key: row.get(8)?,
            })
        };
        let rows = match filter {
            Some(scope) => stmt.query_map(params![limit as i64, scope], map_row),
            None => stmt.query_map(params![limit as i64], map_row),
        }
        .map_err(|e| AgentError::Memory(e.to_string()))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| AgentError::Memory(e.to_string()))?);
        }
        out.reverse();
        Ok(out)
    }

    /// 按时间范围查询（调试 / 回灌 / 分析用）。
    pub fn query_range(
        &self,
        from_ms: i64,
        to_ms: i64,
        room_id: Option<&str>,
        speaker_id: Option<&str>,
    ) -> AgentResult<Vec<ChatMessage>> {
        let conn = self.conn.lock();
        let mut sql = String::from(
            "SELECT id, direction, speaker_id, speaker_name, content, timestamp, is_group, room_id, conversation_key
             FROM conversation_log
             WHERE timestamp BETWEEN ?1 AND ?2"
        );
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(from_ms), Box::new(to_ms)];
        if let Some(room) = room_id {
            // key 既可能是群 room_id，也可能是单聊对方 id —— 用会话键兜底。
            sql.push_str(" AND (room_id = ? OR conversation_key = ?)");
            params_vec.push(Box::new(room.to_string()));
            params_vec.push(Box::new(room.to_string()));
        }
        if let Some(spk) = speaker_id {
            sql.push_str(" AND speaker_id = ?");
            params_vec.push(Box::new(spk.to_string()));
        }
        sql.push_str(" ORDER BY timestamp ASC");

        let params_refs: Vec<&dyn rusqlite::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();

        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        let rows = stmt
            .query_map(params_refs.as_slice(), |row| {
                let ts_ms: i64 = row.get(5)?;
                let dt = Utc
                    .timestamp_millis_opt(ts_ms)
                    .single()
                    .unwrap_or_else(Utc::now);
                Ok(ChatMessage {
                    id: row.get(0)?,
                    direction: direction_from_str(&row.get::<_, String>(1)?),
                    speaker_id: row.get(2)?,
                    speaker_name: row.get(3)?,
                    content: row.get(4)?,
                    timestamp: dt,
                    is_group: row.get::<_, i32>(6)? != 0,
                    room_id: row.get(7)?,
                    conversation_key: row.get(8)?,
                })
            })
            .map_err(|e| AgentError::Memory(e.to_string()))?;

        let mut out = vec![];
        for row in rows {
            out.push(row.map_err(|e| AgentError::Memory(e.to_string()))?);
        }
        Ok(out)
    }

    /// 按 room 聚合条数（调试）。
    pub fn room_counts(&self) -> AgentResult<Vec<(String, usize)>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT COALESCE(room_id, '(private)') as r, COUNT(*) as c
             FROM conversation_log GROUP BY r ORDER BY c DESC",
            )
            .map_err(|e| AgentError::Memory(e.to_string()))?;

        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
            })
            .map_err(|e| AgentError::Memory(e.to_string()))?;

        let mut out = vec![];
        for row in rows {
            out.push(row.map_err(|e| AgentError::Memory(e.to_string()))?);
        }
        Ok(out)
    }

    /// 总条数。
    pub fn total_count(&self) -> AgentResult<usize> {
        let conn = self.conn.lock();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM conversation_log", [], |r| r.get(0))
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        Ok(n as usize)
    }

    /// 最早和最晚时间戳（null 表示表空）。
    pub fn time_range(&self) -> AgentResult<Option<(DateTime<Utc>, DateTime<Utc>)>> {
        let conn = self.conn.lock();
        let row = conn
            .query_row(
                "SELECT MIN(timestamp), MAX(timestamp) FROM conversation_log",
                [],
                |r| {
                    let min: Option<i64> = r.get(0)?;
                    let max: Option<i64> = r.get(1)?;
                    Ok((min, max))
                },
            )
            .map_err(|e| AgentError::Memory(e.to_string()))?;

        match row {
            (Some(a), Some(b)) => Ok(Some((
                Utc.timestamp_millis_opt(a)
                    .single()
                    .unwrap_or_else(Utc::now),
                Utc.timestamp_millis_opt(b)
                    .single()
                    .unwrap_or_else(Utc::now),
            ))),
            _ => Ok(None),
        }
    }
}

const CREATE_TABLE_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS conversation_log (
    id               TEXT    PRIMARY KEY,
    direction        TEXT    NOT NULL,       -- 'incoming' / 'outgoing' / 'system'
    speaker_id       TEXT    NOT NULL,
    speaker_name     TEXT    NOT NULL,
    content          TEXT    NOT NULL,
    timestamp        INTEGER NOT NULL,       -- unix ms
    is_group         INTEGER NOT NULL DEFAULT 0,
    room_id          TEXT,                   -- NULL for 单聊
    source           TEXT    NOT NULL DEFAULT 'agent',  -- ocr / manual / agent
    conversation_key TEXT                    -- 会话归属（群 room_id / 单聊对方 id）
);

CREATE TABLE IF NOT EXISTS conversation_meta (
    key           TEXT PRIMARY KEY,          -- 会话键
    name          TEXT NOT NULL,             -- 显示名
    is_group      INTEGER NOT NULL DEFAULT 0,
    last_message  TEXT NOT NULL DEFAULT '',
    last_time     TEXT NOT NULL DEFAULT '',
    last_time_ms  INTEGER NOT NULL DEFAULT 0,
    unread        INTEGER NOT NULL DEFAULT 0,
    source        TEXT NOT NULL DEFAULT 'ocr',
    channel       TEXT NOT NULL DEFAULT 'wechat',          -- direct / wechat
    persona_id    TEXT NOT NULL DEFAULT 'big_brother',     -- 当前会话人格
    aliases_json  TEXT NOT NULL DEFAULT '[]'               -- 同一会话的 OCR 名称变体
);
"#;

/// 会话元数据（左侧会话列表持久化）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ConversationMeta {
    pub key: String,
    pub name: String,
    pub is_group: bool,
    pub last_message: String,
    pub last_time: String,
    pub last_time_ms: i64,
    pub unread: usize,
    pub source: String,
    #[serde(default = "default_channel")]
    pub channel: String,
    #[serde(default = "default_persona")]
    pub persona_id: String,
    #[serde(default)]
    pub aliases: Vec<String>,
}

fn default_channel() -> String {
    "wechat".into()
}
fn default_persona() -> String {
    "big_brother".into()
}

impl ConversationLogStore {
    /// 写入/更新一条会话元数据（左侧列表持久化）。
    pub fn upsert_conversation(&self, meta: &ConversationMeta) -> AgentResult<()> {
        let aliases = serde_json::to_string(&meta.aliases)
            .map_err(|e| AgentError::Memory(format!("序列化会话别名失败：{e}")))?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO conversation_meta
             (key, name, is_group, last_message, last_time, last_time_ms, unread, source, channel, persona_id, aliases_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(key) DO UPDATE SET
                name = excluded.name,
                is_group = excluded.is_group,
                last_message = excluded.last_message,
                last_time = excluded.last_time,
                last_time_ms = excluded.last_time_ms,
                unread = excluded.unread,
                source = excluded.source,
                channel = excluded.channel,
                persona_id = excluded.persona_id,
                aliases_json = excluded.aliases_json",
            params![
                meta.key,
                meta.name,
                meta.is_group as i32,
                meta.last_message,
                meta.last_time,
                meta.last_time_ms,
                meta.unread as i64,
                meta.source,
                meta.channel,
                meta.persona_id,
                aliases,
            ],
        ).map_err(|e| AgentError::Memory(e.to_string()))?;
        Ok(())
    }

    /// 读取全部会话元数据（按最近活跃倒序）。
    pub fn load_conversations(&self, limit: usize) -> AgentResult<Vec<ConversationMeta>> {
        let conn = self.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT key, name, is_group, last_message, last_time, last_time_ms, unread, source,
                    channel, persona_id, aliases_json
             FROM conversation_meta
             ORDER BY last_time_ms DESC LIMIT ?1",
            )
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        let rows = stmt
            .query_map(params![limit as i64], conversation_meta_from_row)
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        let mut out = vec![];
        for row in rows {
            out.push(row.map_err(|e| AgentError::Memory(e.to_string()))?);
        }
        Ok(out)
    }

    /// 读取单个会话元数据。
    pub fn get_conversation(&self, key: &str) -> AgentResult<Option<ConversationMeta>> {
        use rusqlite::OptionalExtension;
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT key, name, is_group, last_message, last_time, last_time_ms, unread, source,
                    channel, persona_id, aliases_json
             FROM conversation_meta WHERE key = ?1",
            params![key],
            conversation_meta_from_row,
        )
        .optional()
        .map_err(|e| AgentError::Memory(e.to_string()))
    }

    /// 删除一个界面对话及其消息；共享记忆作用域由调用方按业务语义处理。
    pub fn delete_conversation(&self, key: &str) -> AgentResult<(usize, usize)> {
        let conn = self.conn.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        let messages = tx
            .execute(
                "DELETE FROM conversation_log
                 WHERE conversation_key = ?1
                    OR (conversation_key IS NULL AND room_id = ?1)",
                params![key],
            )
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        let metadata = tx
            .execute("DELETE FROM conversation_meta WHERE key = ?1", params![key])
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        tx.commit().map_err(|e| AgentError::Memory(e.to_string()))?;
        Ok((messages, metadata))
    }

    /// 为某个会话切换人格；返回是否找到该会话。
    pub fn set_conversation_persona(&self, key: &str, persona_id: &str) -> AgentResult<bool> {
        let conn = self.conn.lock();
        let n = conn
            .execute(
                "UPDATE conversation_meta SET persona_id = ?1 WHERE key = ?2",
                params![persona_id, key],
            )
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        Ok(n > 0)
    }

    /// 合并重复会话：历史消息、群聊 room_id、别名、未读数和最新预览一并迁移到主会话。
    pub fn merge_conversations(
        &self,
        primary_key: &str,
        duplicate_keys: &[String],
    ) -> AgentResult<Option<ConversationMeta>> {
        use rusqlite::OptionalExtension;
        let mut duplicates: Vec<String> = duplicate_keys
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != primary_key)
            .collect();
        duplicates.sort();
        duplicates.dedup();

        let conn = self.conn.lock();
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        let primary = tx
            .query_row(
                "SELECT key, name, is_group, last_message, last_time, last_time_ms, unread, source,
                    channel, persona_id, aliases_json
             FROM conversation_meta WHERE key = ?1",
                params![primary_key],
                conversation_meta_from_row,
            )
            .optional()
            .map_err(|e| AgentError::Memory(e.to_string()))?;
        let Some(primary) = primary else {
            return Ok(None);
        };

        let mut merged = primary.clone();
        let mut alias_candidates: Vec<String> = primary.aliases.clone();
        alias_candidates.push(primary.name.clone());
        let mut found_duplicates = Vec::new();
        for key in duplicates {
            let meta = tx.query_row(
                "SELECT key, name, is_group, last_message, last_time, last_time_ms, unread, source,
                        channel, persona_id, aliases_json
                 FROM conversation_meta WHERE key = ?1",
                params![key],
                conversation_meta_from_row,
            ).optional().map_err(|e| AgentError::Memory(e.to_string()))?;
            let Some(meta) = meta else { continue };
            found_duplicates.push(key);
            merged.unread = merged.unread.saturating_add(meta.unread);
            if meta.last_time_ms >= merged.last_time_ms {
                merged.name = meta.name.clone();
                merged.is_group = meta.is_group;
                merged.last_message = meta.last_message.clone();
                merged.last_time = meta.last_time.clone();
                merged.last_time_ms = meta.last_time_ms;
                merged.source = meta.source.clone();
            }
            alias_candidates.push(meta.name);
            alias_candidates.extend(meta.aliases);
        }

        if found_duplicates.is_empty() {
            return Ok(Some(primary));
        }

        for key in &found_duplicates {
            tx.execute(
                "UPDATE conversation_log SET room_id = ?1
                 WHERE conversation_key = ?2 AND is_group = 1",
                params![primary_key, key],
            )
            .map_err(|e| AgentError::Memory(e.to_string()))?;
            tx.execute(
                "UPDATE conversation_log SET conversation_key = ?1 WHERE conversation_key = ?2",
                params![primary_key, key],
            )
            .map_err(|e| AgentError::Memory(e.to_string()))?;
            tx.execute("DELETE FROM conversation_meta WHERE key = ?1", params![key])
                .map_err(|e| AgentError::Memory(e.to_string()))?;
        }

        merged.key = primary_key.to_string();
        merged.channel = primary.channel;
        merged.persona_id = primary.persona_id;
        let mut seen = std::collections::HashSet::new();
        merged.aliases = alias_candidates
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != &merged.name)
            .filter(|s| seen.insert(s.to_lowercase()))
            .take(32)
            .collect();
        let aliases = serde_json::to_string(&merged.aliases)
            .map_err(|e| AgentError::Memory(format!("序列化会话别名失败：{e}")))?;
        tx.execute(
            "INSERT INTO conversation_meta
             (key, name, is_group, last_message, last_time, last_time_ms, unread, source, channel, persona_id, aliases_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(key) DO UPDATE SET
                name = excluded.name, is_group = excluded.is_group,
                last_message = excluded.last_message, last_time = excluded.last_time,
                last_time_ms = excluded.last_time_ms, unread = excluded.unread,
                source = excluded.source, channel = excluded.channel,
                persona_id = excluded.persona_id, aliases_json = excluded.aliases_json",
            params![
                merged.key, merged.name, merged.is_group as i32, merged.last_message,
                merged.last_time, merged.last_time_ms, merged.unread as i64, merged.source,
                merged.channel, merged.persona_id, aliases,
            ],
        ).map_err(|e| AgentError::Memory(e.to_string()))?;
        tx.commit().map_err(|e| AgentError::Memory(e.to_string()))?;
        Ok(Some(merged))
    }
}

fn conversation_meta_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConversationMeta> {
    let aliases_raw: String = row.get(10)?;
    Ok(ConversationMeta {
        key: row.get(0)?,
        name: row.get(1)?,
        is_group: row.get::<_, i32>(2)? != 0,
        last_message: row.get(3)?,
        last_time: row.get(4)?,
        last_time_ms: row.get(5)?,
        unread: row.get::<_, i64>(6)? as usize,
        source: row.get(7)?,
        channel: row.get(8)?,
        persona_id: row.get(9)?,
        aliases: serde_json::from_str(&aliases_raw).unwrap_or_default(),
    })
}

fn direction_str(d: &Direction) -> &'static str {
    match d {
        Direction::Incoming => "incoming",
        Direction::Outgoing => "outgoing",
        Direction::System => "system",
    }
}

fn direction_from_str(s: &str) -> Direction {
    match s {
        "outgoing" => Direction::Outgoing,
        "system" => Direction::System,
        _ => Direction::Incoming,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(content: &str, key: &str) -> ChatMessage {
        ChatMessage {
            id: content.into(),
            direction: Direction::Incoming,
            speaker_id: "user".into(),
            speaker_name: "我".into(),
            content: content.into(),
            timestamp: Utc::now(),
            is_group: false,
            room_id: None,
            conversation_key: Some(key.into()),
        }
    }

    #[test]
    fn direct_scope_reads_all_direct_logs_but_wechat_stays_isolated() {
        let path = std::env::temp_dir().join(format!(
            "jiyi-chat-scope-{}-{}.db",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let store = ConversationLogStore::new(&path).expect("create test store");
        for (content, key) in [
            ("旧直聊消息", "direct:old-1"),
            ("默认直聊消息", "direct:main"),
            ("甲方消息", "alice"),
            ("乙方消息", "bob"),
        ] {
            let mut msg = message(content, key);
            store.append(&mut msg).expect("append message");
        }

        let direct = store
            .recent_for_memory_scope(DIRECT_MEMORY_SCOPE, 20)
            .expect("read direct scope");
        assert_eq!(direct.len(), 2);
        assert!(direct.iter().any(|m| m.content == "旧直聊消息"));
        assert!(direct.iter().any(|m| m.content == "默认直聊消息"));
        assert!(direct
            .iter()
            .all(|m| !m.content.contains("甲方") && !m.content.contains("乙方")));

        let alice = store
            .recent_for_memory_scope("alice", 20)
            .expect("read alice scope");
        assert_eq!(alice.len(), 1);
        assert_eq!(alice[0].content, "甲方消息");

        drop(store);
        let _ = std::fs::remove_file(path);
    }
}
