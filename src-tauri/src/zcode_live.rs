//! ZCode 实时库增量镜像（`zcode_live_*` 表，存于共享索引库 `dsh-index.sqlite`）。
//!
//! ZCode 主库 `~/.zcode/cli/db/db.sqlite` 包含百万级 `part` 正文，体积可达数 GB；
//! 冷启动时直接扫主库里的 `model_usage` / `tool_usage` 会触发大量随机磁盘读。
//! 本模块将 `zc.session` / `zc.model_usage` / `zc.tool_usage` 按 `(size, mtime, wal)` 与
//! `rowid` 水位增量镜像到紧凑的索引库中，供内存分析引擎单遍快速加载：
//! - 源库与 WAL 未变化时，不打开源库、不写索引库；
//! - 仅 `message` / `part` 变动而用量表未变动时，不递增 `data_version`、不触发重算；
//! - 对源库始终只读（`mode=ro` + `query_only=ON`），没有后台线程，退出即停。

use crate::error::AppError;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: &str = "2";
/// 增量回看尾部行数，用于捕捉刚刚原地更新的请求/工具行
const TAIL_RECHECK_ROWS: i64 = 32;
/// 在途消息/子会话的最大回看时长（长模型调用可超过 25s 宽限）
const LIVE_MAX_AGE_MS: i64 = 10 * 60 * 1000;

/// 单个 ZCode 权威活跃线程（workflow actor / 模型调用在途的主会话或子智能体）
#[derive(Clone, Debug, Default)]
pub struct ZcodeLiveThread {
    pub session_id: String,
    pub root_session_id: String,
    pub agent: Option<String>,
    pub is_subagent: bool,
}

/// ZCode 权威运行态快照（纯内存，不落盘）
/// - `workflow_active`：动态 workflow 运行中且节点仍在 running 的 actor（权威状态）
/// - `inflight_threads`：最新 assistant 消息尚未完成（模型调用在途）的主会话与子会话
#[derive(Clone, Debug, Default)]
pub struct ZcodeLiveSnapshot {
    pub available: bool,
    pub workflow_active: Vec<ZcodeLiveThread>,
    pub inflight_threads: Vec<ZcodeLiveThread>,
}

pub struct ZcodeLiveIndexer {
    zcode_path: PathBuf,
    db_path: PathBuf,
    min_interval: Duration,
    last_run: Option<Instant>,
    schema_ready: bool,
    initialized: bool,
    last_available: bool,
    last_stamp: Option<String>,
    live_snapshot: ZcodeLiveSnapshot,
    live_snapshot_ready: bool,
    /// 每次源数据实际发生变化时递增，供内存分析引擎按分区增量重载
    data_version: u64,
}

impl ZcodeLiveIndexer {
    pub fn new(zcode_path: PathBuf, db_path: PathBuf) -> Self {
        ZcodeLiveIndexer {
            zcode_path,
            db_path,
            min_interval: Duration::from_secs(2),
            last_run: None,
            schema_ready: false,
            initialized: false,
            last_available: false,
            last_stamp: None,
            live_snapshot: ZcodeLiveSnapshot::default(),
            live_snapshot_ready: false,
            data_version: 1,
        }
    }

    pub fn data_version(&self) -> u64 {
        self.data_version
    }

    pub fn live_snapshot(&self) -> ZcodeLiveSnapshot {
        self.live_snapshot.clone()
    }

    pub fn available(&self) -> bool {
        self.zcode_path.exists()
    }

    /// 供查询前调用：2 秒节流 + 文件指纹快路径；源库未变时零 SQLite 打开。
    pub fn ensure_fresh(&mut self, full: bool) -> Result<bool, AppError> {
        if !full {
            if let Some(t) = self.last_run {
                if t.elapsed() < self.min_interval && self.initialized {
                    return Ok(self.last_available);
                }
            }
        }

        if !self.zcode_path.exists() {
            if !self.initialized || self.last_available || full {
                let conn = self.open_index()?;
                self.init_schema(&conn, false)?;
                // 上游 db.sqlite 暂时缺失/迁出时绝不清空已镜像的历史总账，仅清空实时运行态快照
                let had_rows: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM zcode_live_model_usage)
                             OR EXISTS(SELECT 1 FROM zcode_live_session)
                             OR EXISTS(SELECT 1 FROM zcode_live_tool_usage)",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(false);
                self.initialized = true;
                self.last_available = had_rows;
                self.last_stamp = None;
                self.live_snapshot = ZcodeLiveSnapshot::default();
                self.live_snapshot_ready = false;
            }
            self.last_run = Some(Instant::now());
            return Ok(self.last_available);
        }

        let stamp = file_stamp(&self.zcode_path);
        if !full && self.initialized && self.last_stamp.as_deref() == Some(stamp.as_str()) {
            self.last_run = Some(Instant::now());
            return Ok(true);
        }

        let mut conn = self.open_index()?;
        let schema_rebuilt = self.init_schema(&conn, full)?;

        if !full && !schema_rebuilt && self.live_snapshot_ready {
            let saved_stamp: Option<String> = conn
                .query_row(
                    "SELECT value FROM zcode_live_meta WHERE key = 'source_stamp'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if saved_stamp.as_deref() == Some(stamp.as_str()) {
                self.last_stamp = Some(stamp);
                self.last_available = true;
                self.initialized = true;
                self.last_run = Some(Instant::now());
                return Ok(true);
            }
        }

        let src = open_zcode_ro(&self.zcode_path)?;
        // 源库打开即刷新权威子智能体快照；即使用量三表未变（仅 message/part 写入），
        // 在途状态也能在下一次心跳生效（不递增 data_version、不触发分区重载）。
        self.live_snapshot = load_live_snapshot(&src, now_ms());
        self.live_snapshot_ready = true;
        let canonical = canonical_key(&self.zcode_path);
        let prev_path: Option<String> = conn
            .query_row(
                "SELECT value FROM zcode_live_meta WHERE key = 'source_path'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let force_full = full || schema_rebuilt;
        let path_changed = prev_path.as_deref() != Some(canonical.as_str());

        let changed = sync_all(&mut conn, &src, &canonical, &stamp, force_full, path_changed)?;
        if changed {
            self.data_version += 1;
        }
        self.last_stamp = Some(stamp);
        self.last_available = true;
        self.initialized = true;
        self.last_run = Some(Instant::now());
        Ok(true)
    }

    fn open_index(&self) -> Result<Connection, AppError> {
        if let Some(dir) = self.db_path.parent() {
            fs::create_dir_all(dir).map_err(|e| {
                AppError::Unavailable(format!("无法创建索引目录 {}: {e}", dir.display()))
            })?;
        }
        let conn = Connection::open(&self.db_path).map_err(|e| {
            AppError::Unavailable(format!("无法打开索引库 {}: {e}", self.db_path.display()))
        })?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;",
        )
        .map_err(|e| AppError::Unavailable(format!("初始化索引库失败: {e}")))?;
        Ok(conn)
    }

    fn init_schema(&mut self, conn: &Connection, full: bool) -> Result<bool, AppError> {
        if self.schema_ready && !full {
            return Ok(false);
        }
        ensure_tables(conn)?;
        let cur: Option<String> = conn
            .query_row(
                "SELECT value FROM zcode_live_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let rebuilt = full || cur.as_deref() != Some(SCHEMA_VERSION);
        if rebuilt {
            conn.execute_batch(
                "DELETE FROM zcode_live_session;
                 DELETE FROM zcode_live_model_usage;
                 DELETE FROM zcode_live_tool_usage;
                 DELETE FROM zcode_live_meta;",
            )?;
            conn.execute(
                "INSERT INTO zcode_live_meta(key, value) VALUES('schema_version', ?1)",
                [SCHEMA_VERSION],
            )?;
        }
        self.schema_ready = true;
        Ok(rebuilt)
    }
}

pub fn ensure_tables(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS zcode_live_meta(
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS zcode_live_session(
            id TEXT PRIMARY KEY,
            parent_id TEXT,
            directory TEXT NOT NULL DEFAULT '',
            title TEXT,
            task_type TEXT
         );
         CREATE TABLE IF NOT EXISTS zcode_live_model_usage(
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            model_id TEXT NOT NULL,
            provider_id TEXT NOT NULL,
            agent TEXT,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            duration_ms INTEGER,
            time_to_first_token_ms INTEGER,
            input_tokens INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            reasoning_tokens INTEGER NOT NULL DEFAULT 0,
            cache_read_input_tokens INTEGER NOT NULL DEFAULT 0,
            cache_creation_input_tokens INTEGER NOT NULL DEFAULT 0,
            retry_count INTEGER NOT NULL DEFAULT 0,
            cancelled_by_user INTEGER NOT NULL DEFAULT 0,
            context_exceeded INTEGER NOT NULL DEFAULT 0,
            error_type TEXT,
            error_code TEXT,
            error_message TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_zl_mu_started ON zcode_live_model_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_zl_mu_status ON zcode_live_model_usage(status);
         CREATE INDEX IF NOT EXISTS idx_zl_mu_session ON zcode_live_model_usage(session_id, started_at);
         CREATE TABLE IF NOT EXISTS zcode_live_tool_usage(
            src_rowid INTEGER PRIMARY KEY,
            session_id TEXT NOT NULL DEFAULT '',
            tool_name TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            duration_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS idx_zl_tu_started ON zcode_live_tool_usage(started_at);
         CREATE INDEX IF NOT EXISTS idx_zl_tu_status ON zcode_live_tool_usage(status);",
    )?;
    if !table_has_col(conn, "zcode_live_tool_usage", "session_id") {
        let _ = conn.execute(
            "ALTER TABLE zcode_live_tool_usage ADD COLUMN session_id TEXT NOT NULL DEFAULT ''",
            [],
        );
    }
    let _ = conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_zl_tu_session ON zcode_live_tool_usage(session_id, started_at)",
        [],
    );
    Ok(())
}

fn sync_all(
    idx: &mut Connection,
    src: &Connection,
    canonical: &str,
    stamp: &str,
    force_full: bool,
    rescan_all: bool,
) -> Result<bool, AppError> {
    let mut any_changed = force_full;

    // 1. 快速探查源库三表是否有变化（仅读 COUNT + MAX(rowid) 与少量尾部指纹）
    let (src_sess_cnt, src_sess_max_rid): (i64, i64) = src.query_row(
        "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM session",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let has_sess_updated = table_has_col(src, "session", "time_updated");
    let src_sess_max_upd: i64 = if has_sess_updated {
        src.query_row("SELECT COALESCE(MAX(time_updated), 0) FROM session", [], |r| r.get(0))
            .unwrap_or(0)
    } else {
        0
    };
    // ZCode 自动/手动改名只写 title + time_title_updated，不推进 time_updated；
    // 必须单独跟踪，否则全局 time_updated 水位已越过旧会话时会永久漏同步标题。
    let has_sess_title_updated = table_has_col(src, "session", "time_title_updated");
    let src_sess_max_title_upd: i64 = if has_sess_title_updated {
        src.query_row(
            "SELECT COALESCE(MAX(time_title_updated), 0) FROM session",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
    } else {
        0
    };

    let (src_mu_cnt, src_mu_max_rid): (i64, i64) = src.query_row(
        "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM model_usage",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (src_tu_cnt, src_tu_max_rid): (i64, i64) = src.query_row(
        "SELECT COUNT(*), COALESCE(MAX(rowid), 0) FROM tool_usage",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;

    let mir_sess_cnt: i64 =
        idx.query_row("SELECT COUNT(*) FROM zcode_live_session", [], |r| r.get(0))?;
    let mir_mu_cnt: i64 =
        idx.query_row("SELECT COUNT(*) FROM zcode_live_model_usage", [], |r| r.get(0))?;
    let mir_tu_cnt: i64 =
        idx.query_row("SELECT COUNT(*) FROM zcode_live_tool_usage", [], |r| r.get(0))?;

    let prev_sess_rid = meta_i64(idx, "sess_rowid")?;
    let prev_sess_upd = meta_i64(idx, "sess_updated")?;
    let prev_sess_title_upd = meta_opt_i64(idx, "sess_title_updated")?;
    let prev_mu_rid = meta_i64(idx, "mu_rowid")?;
    let prev_tu_rid = meta_i64(idx, "tu_rowid")?;
    // 记录上次见到的源库行数（而非与镜像总行数对比），允许镜像保留上游已被清理的历史行且不触发死循环重扫
    let prev_src_sess_cnt = meta_opt_i64(idx, "src_sess_cnt")?.unwrap_or(mir_sess_cnt);
    let prev_src_mu_cnt = meta_opt_i64(idx, "src_mu_cnt")?.unwrap_or(mir_mu_cnt);
    let prev_src_tu_cnt = meta_opt_i64(idx, "src_tu_cnt")?.unwrap_or(mir_tu_cnt);

    let mu_running: Vec<String> = {
        let mut st = idx.prepare("SELECT id FROM zcode_live_model_usage WHERE status = 'running'")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let tu_running: Vec<i64> = {
        let mut st = idx.prepare("SELECT src_rowid FROM zcode_live_tool_usage WHERE status = 'running'")?;
        let rows = st.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let sess_title_migrated = has_sess_title_updated && prev_sess_title_upd.is_none();
    let sess_dirty = force_full
        || rescan_all
        || !has_sess_updated
        || sess_title_migrated
        || (has_sess_title_updated
            && prev_sess_title_upd != Some(src_sess_max_title_upd))
        || (mir_sess_cnt == 0 && src_sess_cnt > 0)
        || src_sess_cnt != prev_src_sess_cnt
        || src_sess_max_rid != prev_sess_rid
        || src_sess_max_upd != prev_sess_upd;
    let mu_tail_sig = if !force_full
        && !rescan_all
        && src_mu_cnt == prev_src_mu_cnt
        && src_mu_max_rid == prev_mu_rid
        && mu_running.is_empty()
    {
        Some(mu_tail_signature(src, (src_mu_max_rid - TAIL_RECHECK_ROWS).max(0))?)
    } else {
        None
    };
    let prev_mu_tail = meta_str(idx, "mu_tail_sig")?;
    let mu_dirty = force_full
        || rescan_all
        || (mir_mu_cnt == 0 && src_mu_cnt > 0)
        || src_mu_cnt != prev_src_mu_cnt
        || src_mu_max_rid != prev_mu_rid
        || !mu_running.is_empty()
        || mu_tail_sig.as_deref() != prev_mu_tail.as_deref();

    let tu_tail_sig = if !force_full
        && !rescan_all
        && src_tu_cnt == prev_src_tu_cnt
        && src_tu_max_rid == prev_tu_rid
        && tu_running.is_empty()
    {
        Some(tu_tail_signature(src, (src_tu_max_rid - TAIL_RECHECK_ROWS).max(0))?)
    } else {
        None
    };
    let prev_tu_tail = meta_str(idx, "tu_tail_sig")?;
    // 工具状态判错口径一次性迁移：全量无损 UPSERT（非 force_full，绝不 DELETE 镜像表），并写入完成标记
    let tool_status_migrated = meta_str(idx, "tool_status_version")?.as_deref() != Some("1");
    let tu_dirty = force_full
        || tool_status_migrated
        || rescan_all
        || (mir_tu_cnt == 0 && src_tu_cnt > 0)
        || src_tu_cnt != prev_src_tu_cnt
        || src_tu_max_rid != prev_tu_rid
        || !tu_running.is_empty()
        || tu_tail_sig.as_deref() != prev_tu_tail.as_deref();

    if !sess_dirty && !mu_dirty && !tu_dirty {
        // 源库只有 message/part 写入、三张统计表丝毫未变：不写索引库也不触发内存重载
        return Ok(false);
    }

    let tx = idx.transaction()?;

    // 2. 同步 session（非显式 full 重建时仅做无损 INSERT OR REPLACE，保留上游已清理的历史会话）
    if sess_dirty {
        if force_full {
            tx.execute("DELETE FROM zcode_live_session", [])?;
            copy_sessions(src, &tx, None)?;
        } else {
            let full_upsert = rescan_all
                || !has_sess_updated
                || sess_title_migrated
                || mir_sess_cnt == 0
                || src_sess_cnt < prev_src_sess_cnt
                || src_sess_max_rid < prev_sess_rid;
            if full_upsert {
                copy_sessions(src, &tx, None)?;
            } else {
                copy_sessions(
                    src,
                    &tx,
                    Some((prev_sess_rid, prev_sess_upd, prev_sess_title_upd.unwrap_or(0))),
                )?;
                let after_cnt: i64 =
                    tx.query_row("SELECT COUNT(*) FROM zcode_live_session", [], |r| r.get(0))?;
                if after_cnt < src_sess_cnt {
                    copy_sessions(src, &tx, None)?;
                }
            }
        }
        any_changed = true;
    }

    // 3. 同步 model_usage（非显式 full 重建时无损合并，避免上游清理旧会话导致历史用量蒸发）
    if mu_dirty {
        if force_full {
            tx.execute("DELETE FROM zcode_live_model_usage", [])?;
            copy_model_usage_since(src, &tx, 0)?;
        } else {
            let full_upsert = rescan_all
                || mir_mu_cnt == 0
                || src_mu_cnt < prev_src_mu_cnt
                || src_mu_max_rid < prev_mu_rid;
            if full_upsert {
                copy_model_usage_since(src, &tx, 0)?;
                if !mu_running.is_empty() {
                    refresh_running_model_usage(src, &tx, &mu_running)?;
                }
            } else {
                let floor = (prev_mu_rid - TAIL_RECHECK_ROWS).max(0);
                copy_model_usage_since(src, &tx, floor)?;
                if !mu_running.is_empty() {
                    refresh_running_model_usage(src, &tx, &mu_running)?;
                }
                let after_cnt: i64 =
                    tx.query_row("SELECT COUNT(*) FROM zcode_live_model_usage", [], |r| r.get(0))?;
                if after_cnt < src_mu_cnt {
                    copy_model_usage_since(src, &tx, 0)?;
                }
            }
        }
        any_changed = true;
    }

    // 4. 同步 tool_usage（同样无损合并，避免上游清理时删库）
        if tu_dirty {
        if force_full {
            tx.execute("DELETE FROM zcode_live_tool_usage", [])?;
            copy_tool_usage_since(src, &tx, 0)?;
        } else {
            let full_upsert = tool_status_migrated
                || rescan_all
                || mir_tu_cnt == 0
                || src_tu_cnt < prev_src_tu_cnt
                || src_tu_max_rid < prev_tu_rid;
            if full_upsert {
                copy_tool_usage_since(src, &tx, 0)?;
                if !tu_running.is_empty() {
                    refresh_running_tool_usage(src, &tx, &tu_running)?;
                }
            } else {
                let floor = (prev_tu_rid - TAIL_RECHECK_ROWS).max(0);
                copy_tool_usage_since(src, &tx, floor)?;
                if !tu_running.is_empty() {
                    refresh_running_tool_usage(src, &tx, &tu_running)?;
                }
                let after_cnt: i64 =
                    tx.query_row("SELECT COUNT(*) FROM zcode_live_tool_usage", [], |r| r.get(0))?;
                if after_cnt < src_tu_cnt {
                    copy_tool_usage_since(src, &tx, 0)?;
                }
            }
        }
        any_changed = true;
    }

    let new_mu_tail = mu_tail_signature(src, (src_mu_max_rid - TAIL_RECHECK_ROWS).max(0))?;
    let new_tu_tail = tu_tail_signature(src, (src_tu_max_rid - TAIL_RECHECK_ROWS).max(0))?;

    for (k, v) in [
        ("schema_version", SCHEMA_VERSION.to_string()),
        ("source_path", canonical.to_string()),
        ("source_stamp", stamp.to_string()),
        ("sess_rowid", src_sess_max_rid.to_string()),
        ("sess_updated", src_sess_max_upd.to_string()),
        ("mu_rowid", src_mu_max_rid.to_string()),
        ("tu_rowid", src_tu_max_rid.to_string()),
        ("src_sess_cnt", src_sess_cnt.to_string()),
        ("src_mu_cnt", src_mu_cnt.to_string()),
        ("src_tu_cnt", src_tu_cnt.to_string()),
        ("mu_tail_sig", new_mu_tail),
        ("tu_tail_sig", new_tu_tail),
        ("tool_status_version", "1".to_string()),
    ] {
        tx.execute(
            "INSERT INTO zcode_live_meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![k, v],
        )?;
    }
    if has_sess_title_updated {
        tx.execute(
            "INSERT INTO zcode_live_meta(key, value) VALUES('sess_title_updated', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [src_sess_max_title_upd.to_string()],
        )?;
    } else {
        tx.execute("DELETE FROM zcode_live_meta WHERE key = 'sess_title_updated'", [])?;
    }
    tx.commit()?;
    Ok(any_changed)
}

fn copy_sessions(
    src: &Connection,
    tx: &rusqlite::Transaction<'_>,
    since: Option<(i64, i64, i64)>,
) -> Result<(), AppError> {
    let mut ins = tx.prepare(
        "INSERT OR REPLACE INTO zcode_live_session(id, parent_id, directory, title, task_type)
         VALUES(?1, ?2, ?3, ?4, ?5)",
    )?;
    if let Some((after_rid, after_upd, after_title_upd)) = since {
        let has_title_upd = table_has_col(src, "session", "time_title_updated");
        let sql = if has_title_upd {
            "SELECT id, parent_id, COALESCE(directory, ''), title, task_type
             FROM session
             WHERE rowid > ?1 OR time_updated > ?2 OR time_title_updated > ?3"
        } else {
            "SELECT id, parent_id, COALESCE(directory, ''), title, task_type
             FROM session
             WHERE rowid > ?1 OR time_updated > ?2"
        };
        let mut st = src.prepare(sql)?;
        let mut q = if has_title_upd {
            st.query(params![after_rid, after_upd, after_title_upd])?
        } else {
            st.query(params![after_rid, after_upd])?
        };
        while let Some(r) = q.next()? {
            ins.execute(params![
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ])?;
        }
    } else {
        let mut st = src.prepare(
            "SELECT id, parent_id, COALESCE(directory, ''), title, task_type FROM session",
        )?;
        let mut q = st.query([])?;
        while let Some(r) = q.next()? {
            ins.execute(params![
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ])?;
        }
    }
    Ok(())
}

fn copy_model_usage_since(
    src: &Connection,
    tx: &rusqlite::Transaction<'_>,
    after_rowid: i64,
) -> Result<(), AppError> {
    let mut st = src.prepare(
        "SELECT id, session_id, model_id, provider_id, agent, status,
                started_at, duration_ms, time_to_first_token_ms,
                COALESCE(input_tokens, 0), COALESCE(output_tokens, 0),
                COALESCE(reasoning_tokens, 0), COALESCE(cache_read_input_tokens, 0),
                COALESCE(cache_creation_input_tokens, 0), COALESCE(retry_count, 0),
                COALESCE(cancelled_by_user, 0), COALESCE(context_exceeded, 0),
                error_type, error_code, error_message
         FROM model_usage
         WHERE rowid > ?1",
    )?;
    let mut ins = tx.prepare(
        "INSERT OR REPLACE INTO zcode_live_model_usage(
            id, session_id, model_id, provider_id, agent, status,
            started_at, duration_ms, time_to_first_token_ms,
            input_tokens, output_tokens, reasoning_tokens,
            cache_read_input_tokens, cache_creation_input_tokens,
            retry_count, cancelled_by_user, context_exceeded,
            error_type, error_code, error_message
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
    )?;
    let mut q = st.query([after_rowid])?;
    while let Some(r) = q.next()? {
        ins.execute(params![
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, Option<i64>>(7)?,
            r.get::<_, Option<i64>>(8)?,
            r.get::<_, i64>(9)?,
            r.get::<_, i64>(10)?,
            r.get::<_, i64>(11)?,
            r.get::<_, i64>(12)?,
            r.get::<_, i64>(13)?,
            r.get::<_, i64>(14)?,
            r.get::<_, i64>(15)?,
            r.get::<_, i64>(16)?,
            r.get::<_, Option<String>>(17)?,
            r.get::<_, Option<String>>(18)?,
            r.get::<_, Option<String>>(19)?,
        ])?;
    }
    Ok(())
}

fn refresh_running_model_usage(
    src: &Connection,
    tx: &rusqlite::Transaction<'_>,
    ids: &[String],
) -> Result<(), AppError> {
    let mut st = src.prepare(
        "SELECT id, session_id, model_id, provider_id, agent, status,
                started_at, duration_ms, time_to_first_token_ms,
                COALESCE(input_tokens, 0), COALESCE(output_tokens, 0),
                COALESCE(reasoning_tokens, 0), COALESCE(cache_read_input_tokens, 0),
                COALESCE(cache_creation_input_tokens, 0), COALESCE(retry_count, 0),
                COALESCE(cancelled_by_user, 0), COALESCE(context_exceeded, 0),
                error_type, error_code, error_message
         FROM model_usage
         WHERE id = ?1",
    )?;
    let mut ins = tx.prepare(
        "INSERT OR REPLACE INTO zcode_live_model_usage(
            id, session_id, model_id, provider_id, agent, status,
            started_at, duration_ms, time_to_first_token_ms,
            input_tokens, output_tokens, reasoning_tokens,
            cache_read_input_tokens, cache_creation_input_tokens,
            retry_count, cancelled_by_user, context_exceeded,
            error_type, error_code, error_message
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
    )?;
    let mut del = tx.prepare("DELETE FROM zcode_live_model_usage WHERE id = ?1")?;
    for id in ids {
        let mut q = st.query([id])?;
        if let Some(r) = q.next()? {
            ins.execute(params![
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, i64>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, i64>(12)?,
                r.get::<_, i64>(13)?,
                r.get::<_, i64>(14)?,
                r.get::<_, i64>(15)?,
                r.get::<_, i64>(16)?,
                r.get::<_, Option<String>>(17)?,
                r.get::<_, Option<String>>(18)?,
                r.get::<_, Option<String>>(19)?,
            ])?;
        } else {
            del.execute([id])?;
        }
    }
    Ok(())
}

fn map_zcode_tool_status(raw: &str, exit_code: Option<i64>, cancelled_by_user: i64) -> String {
    if cancelled_by_user != 0 || raw == "cancelled" {
        "cancelled".to_string()
    } else if exit_code.is_some_and(|c| c != 0) {
        "error".to_string()
    } else {
        raw.to_string()
    }
}

fn zcode_tool_select_sql(src: &Connection, where_clause: &str) -> String {
    let sid_expr = if table_has_col(src, "tool_usage", "session_id") {
        "COALESCE(session_id, '')"
    } else {
        "''"
    };
    let ec_expr = if table_has_col(src, "tool_usage", "exit_code") {
        "exit_code"
    } else {
        "NULL"
    };
    let canc_expr = if table_has_col(src, "tool_usage", "cancelled_by_user") {
        "COALESCE(cancelled_by_user, 0)"
    } else {
        "0"
    };
    format!(
        "SELECT rowid, {sid_expr}, tool_name, status, started_at, duration_ms, {ec_expr}, {canc_expr}
         FROM tool_usage {where_clause}"
    )
}

fn copy_tool_usage_since(
    src: &Connection,
    tx: &rusqlite::Transaction<'_>,
    after_rowid: i64,
) -> Result<(), AppError> {
    let sql = zcode_tool_select_sql(src, "WHERE rowid > ?1");
    let mut st = src.prepare(&sql)?;
    let mut ins = tx.prepare(
        "INSERT OR REPLACE INTO zcode_live_tool_usage(src_rowid, session_id, tool_name, status, started_at, duration_ms)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut q = st.query([after_rowid])?;
    while let Some(r) = q.next()? {
        let raw_status: String = r.get(3)?;
        let exit_code: Option<i64> = r.get(6)?;
        let canc_by_user: i64 = r.get(7)?;
        ins.execute(params![
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            map_zcode_tool_status(&raw_status, exit_code, canc_by_user),
            r.get::<_, i64>(4)?,
            r.get::<_, Option<i64>>(5)?,
        ])?;
    }
    Ok(())
}

fn refresh_running_tool_usage(
    src: &Connection,
    tx: &rusqlite::Transaction<'_>,
    rowids: &[i64],
) -> Result<(), AppError> {
    let sql = zcode_tool_select_sql(src, "WHERE rowid = ?1");
    let mut st = src.prepare(&sql)?;
    let mut ins = tx.prepare(
        "INSERT OR REPLACE INTO zcode_live_tool_usage(src_rowid, session_id, tool_name, status, started_at, duration_ms)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut del = tx.prepare("DELETE FROM zcode_live_tool_usage WHERE src_rowid = ?1")?;
    for &rid in rowids {
        let mut q = st.query([rid])?;
        if let Some(r) = q.next()? {
            let raw_status: String = r.get(3)?;
            let exit_code: Option<i64> = r.get(6)?;
            let canc_by_user: i64 = r.get(7)?;
            ins.execute(params![
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                map_zcode_tool_status(&raw_status, exit_code, canc_by_user),
                r.get::<_, i64>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ])?;
        } else {
            del.execute([rid])?;
        }
    }
    Ok(())
}

fn mu_tail_signature(src: &Connection, after_rowid: i64) -> Result<String, AppError> {
    let mut st = src.prepare(
        "SELECT rowid, status, COALESCE(duration_ms,-1), COALESCE(input_tokens,0), COALESCE(output_tokens,0)
         FROM model_usage WHERE rowid > ?1 ORDER BY rowid",
    )?;
    let mut q = st.query([after_rowid])?;
    let mut out = String::new();
    while let Some(r) = q.next()? {
        let rid: i64 = r.get(0)?;
        let status: String = r.get(1)?;
        let dur: i64 = r.get(2)?;
        let inp: i64 = r.get(3)?;
        let outp: i64 = r.get(4)?;
        out.push_str(&format!("{rid}:{status}:{dur}:{inp}:{outp};"));
    }
    Ok(out)
}

fn tu_tail_signature(src: &Connection, after_rowid: i64) -> Result<String, AppError> {
    let ec_expr = if table_has_col(src, "tool_usage", "exit_code") {
        "exit_code"
    } else {
        "NULL"
    };
    let canc_expr = if table_has_col(src, "tool_usage", "cancelled_by_user") {
        "COALESCE(cancelled_by_user, 0)"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT rowid, status, COALESCE(duration_ms,-1), {ec_expr}, {canc_expr}
         FROM tool_usage WHERE rowid > ?1 ORDER BY rowid"
    );
    let mut st = src.prepare(&sql)?;
    let mut q = st.query([after_rowid])?;
    let mut out = String::new();
    while let Some(r) = q.next()? {
        let rid: i64 = r.get(0)?;
        let status: String = r.get(1)?;
        let dur: i64 = r.get(2)?;
        let ec: Option<i64> = r.get(3)?;
        let canc: i64 = r.get(4)?;
        let ec_s = ec.map(|v| v.to_string()).unwrap_or_else(|| "n".to_string());
        out.push_str(&format!("{rid}:{status}:{dur}:{ec_s}:{canc};"));
    }
    Ok(out)
}

fn table_has_col(conn: &Connection, table: &str, col: &str) -> bool {
    let mut cols = HashSet::new();
    if let Ok(mut st) = conn.prepare(&format!("PRAGMA table_info(\"{table}\")")) {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1)) {
            for c in rows.flatten() {
                cols.insert(c);
            }
        }
    }
    cols.contains(col)
}

fn meta_opt_i64(conn: &Connection, key: &str) -> Result<Option<i64>, AppError> {
    Ok(conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM zcode_live_meta WHERE key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()?)
}

fn meta_i64(conn: &Connection, key: &str) -> Result<i64, AppError> {
    Ok(meta_opt_i64(conn, key)?.unwrap_or(0))
}

fn meta_str(conn: &Connection, key: &str) -> Result<Option<String>, AppError> {
    Ok(conn
        .query_row(
            "SELECT value FROM zcode_live_meta WHERE key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()?)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
        [table],
        |_| Ok(()),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn load_live_snapshot(src: &Connection, now: i64) -> ZcodeLiveSnapshot {
    try_load_live_snapshot(src, now).unwrap_or_default()
}

/// 读取 ZCode 权威运行态：
/// 1. 动态 workflow：`dwf_run.status='running'` 且 `dwf_node.status='running'` 的 actor；
/// 2. 主会话与子会话：最近活跃会话中，最新 assistant 消息无 `time.completed`（模型调用在途）。
///    主会话 root 取自身，子会话 root 取 `parent_id`；ZCode 的 `model_usage` 完成后才落行，
///    该信号用于覆盖模型生成期（含 >25s 长思考），工具执行期仍由 `active_tools` 覆盖。
/// 只读小表 + 按 `(session_id, sequence)` 索引点查 message，不扫 `part` 正文。
fn try_load_live_snapshot(src: &Connection, now: i64) -> Result<ZcodeLiveSnapshot, AppError> {
    let mut snap = ZcodeLiveSnapshot {
        available: true,
        ..Default::default()
    };

    if table_exists(src, "dwf_node")
        && table_exists(src, "dwf_actor")
        && table_exists(src, "dwf_run")
    {
        let has_session = table_exists(src, "session");
        let sql = if has_session {
            "SELECT a.session_id,
                    COALESCE(r.parent_session_id, s.parent_id, ''),
                    a.name
             FROM dwf_node n
             JOIN dwf_run r ON r.id = n.run_id
             JOIN dwf_actor a ON a.run_id = n.run_id
                  AND a.site_id = n.actor_site_id
                  AND a.ordinal = n.actor_ordinal
             LEFT JOIN session s ON s.id = a.session_id
             WHERE r.status = 'running'
               AND n.status = 'running'
               AND a.session_id IS NOT NULL"
        } else {
            "SELECT a.session_id,
                    COALESCE(r.parent_session_id, ''),
                    a.name
             FROM dwf_node n
             JOIN dwf_run r ON r.id = n.run_id
             JOIN dwf_actor a ON a.run_id = n.run_id
                  AND a.site_id = n.actor_site_id
                  AND a.ordinal = n.actor_ordinal
             WHERE r.status = 'running'
               AND n.status = 'running'
               AND a.session_id IS NOT NULL"
        };
        let mut st = src.prepare(sql)?;
        let mut q = st.query([])?;
        while let Some(r) = q.next()? {
            let sid: String = r.get(0)?;
            let root: String = r.get(1)?;
            let name: Option<String> = r.get(2)?;
            if sid.is_empty() || root.is_empty() {
                continue;
            }
            snap.workflow_active.push(ZcodeLiveThread {
                session_id: sid,
                root_session_id: root,
                agent: name.filter(|s| !s.trim().is_empty()),
                is_subagent: true,
            });
        }
    }

    if table_exists(src, "session") && table_exists(src, "message") {
        let has_task_type = table_has_col(src, "session", "task_type");
        let cutoff = now.saturating_sub(LIVE_MAX_AGE_MS);
        let sql = if has_task_type {
            "SELECT id, COALESCE(parent_id, '') FROM session
             WHERE time_updated >= ?1
               AND COALESCE(task_type, '') <> 'workflow_child'"
        } else {
            "SELECT id, COALESCE(parent_id, '') FROM session
             WHERE time_updated >= ?1"
        };
        let mut st = src.prepare(sql)?;
        let candidates: Vec<(String, String)> = st
            .query_map([cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(st);
        let wf_ids: HashSet<String> = snap
            .workflow_active
            .iter()
            .map(|t| t.session_id.clone())
            .collect();
        let mut msg_st = src.prepare(
            "SELECT json_extract(data, '$.role'),
                    json_extract(data, '$.time.completed'),
                    time_created
             FROM message
             WHERE session_id = ?1
             ORDER BY sequence DESC
             LIMIT 1",
        )?;
        for (sid, parent) in candidates {
            if wf_ids.contains(&sid) {
                continue;
            }
            let is_subagent = !parent.is_empty();
            let root_sid = if is_subagent {
                parent
            } else {
                sid.clone()
            };
            let row = msg_st
                .query_row([&sid], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .optional()?;
            if let Some((role, completed, created)) = row {
                if role.as_deref() == Some("assistant")
                    && completed.is_none()
                    && created <= now
                    && now.saturating_sub(created) <= LIVE_MAX_AGE_MS
                {
                    snap.inflight_threads.push(ZcodeLiveThread {
                        session_id: sid,
                        root_session_id: root_sid,
                        agent: None,
                        is_subagent,
                    });
                }
            }
        }
    }

    Ok(snap)
}

fn open_zcode_ro(path: &Path) -> Result<Connection, AppError> {
    let uri = format!("file:{}?mode=ro", path_for_uri(path));
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .or_else(|_| {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    })
    .map_err(|e| AppError::Unavailable(format!("无法只读打开 ZCode 库 {}: {e}", path.display())))?;
    let _ = conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;");
    Ok(conn)
}

fn path_for_uri(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace('?', "%3f")
        .replace('#', "%23")
}

fn canonical_key(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/")
}

fn file_stamp(path: &Path) -> String {
    let mut parts = vec![canonical_key(path)];
    for p in [path.to_path_buf(), PathBuf::from(format!("{}-wal", path.display()))] {
        if let Ok(m) = fs::metadata(&p) {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            parts.push(format!("{}:{mt}", m.len()));
        } else {
            parts.push("0:0".to_string());
        }
    }
    parts.join("|")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session(
                id TEXT PRIMARY KEY,
                parent_id TEXT,
                time_updated INTEGER,
                task_type TEXT
             );
             CREATE TABLE message(
                session_id TEXT,
                sequence INTEGER,
                data TEXT,
                time_created INTEGER
             );
             CREATE TABLE dwf_run(
                id TEXT PRIMARY KEY,
                parent_session_id TEXT,
                status TEXT
             );
             CREATE TABLE dwf_actor(
                run_id TEXT,
                site_id TEXT,
                ordinal INTEGER,
                name TEXT,
                session_id TEXT
             );
             CREATE TABLE dwf_node(
                run_id TEXT,
                actor_site_id TEXT,
                actor_ordinal INTEGER,
                status TEXT
             );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn snapshot_counts_running_workflow_nodes_and_inflight_subagent_messages() {
        let conn = setup_conn();
        let now = 10_000_000i64;
        conn.execute_batch(&format!(
            "INSERT INTO session VALUES('root-1', NULL, {now}, 'interactive');
             INSERT INTO session VALUES('wf-run-1', 'root-1', {now}, 'workflow_child');
             INSERT INTO session VALUES('wf-done-1', 'root-1', {now}, 'workflow_child');
             INSERT INTO session VALUES('sub-run-1', 'root-1', {now}, 'subagent_child');
             INSERT INTO session VALUES('sub-done-1', 'root-1', {now}, 'subagent_child');
             INSERT INTO dwf_run VALUES('run-1', 'root-1', 'running');
             INSERT INTO dwf_actor VALUES('run-1', 'actor#1', 1, '拆解员·EP01', 'wf-run-1');
             INSERT INTO dwf_actor VALUES('run-1', 'actor#1', 2, '拆解员·EP02', 'wf-done-1');
             INSERT INTO dwf_node VALUES('run-1', 'actor#1', 1, 'running');
             INSERT INTO dwf_node VALUES('run-1', 'actor#1', 2, 'completed');"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES(?1, 1, ?2, ?3)",
            params![
                "sub-run-1",
                format!("{{\"role\":\"assistant\",\"time\":{{\"created\":{}}}}}", now - 3_000),
                now - 3_000
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES(?1, 1, ?2, ?3)",
            params![
                "root-1",
                format!("{{\"role\":\"assistant\",\"time\":{{\"created\":{}}}}}", now - 4_000),
                now - 4_000
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message VALUES(?1, 1, ?2, ?3)",
            params![
                "sub-done-1",
                format!(
                    "{{\"role\":\"assistant\",\"time\":{{\"created\":{},\"completed\":{}}}}}",
                    now - 9_000,
                    now - 1_000
                ),
                now - 9_000
            ],
        )
        .unwrap();

        let snap = try_load_live_snapshot(&conn, now).unwrap();
        assert!(snap.available);
        assert_eq!(snap.workflow_active.len(), 1);
        assert_eq!(snap.workflow_active[0].session_id, "wf-run-1");
        assert_eq!(snap.workflow_active[0].root_session_id, "root-1");
        assert_eq!(
            snap.workflow_active[0].agent.as_deref(),
            Some("拆解员·EP01")
        );
        assert!(snap.workflow_active[0].is_subagent);
        // 主会话与普通子智能体各一条：主会话 root 取自身，子会话 root 取 parent_id
        assert_eq!(snap.inflight_threads.len(), 2);
        let main = snap
            .inflight_threads
            .iter()
            .find(|t| t.session_id == "root-1")
            .unwrap();
        assert_eq!(main.root_session_id, "root-1");
        assert!(!main.is_subagent);
        let sub = snap
            .inflight_threads
            .iter()
            .find(|t| t.session_id == "sub-run-1")
            .unwrap();
        assert_eq!(sub.root_session_id, "root-1");
        assert!(sub.is_subagent);
    }

    #[test]
    fn snapshot_handles_missing_dwf_tables() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session(
                id TEXT PRIMARY KEY,
                parent_id TEXT,
                time_updated INTEGER
             );
             CREATE TABLE message(
                session_id TEXT,
                sequence INTEGER,
                data TEXT,
                time_created INTEGER
             );
             INSERT INTO session VALUES('root-1', NULL, 100);",
        )
        .unwrap();
        let snap = try_load_live_snapshot(&conn, 200).unwrap();
        assert!(snap.available);
        assert!(snap.workflow_active.is_empty());
        assert!(snap.inflight_threads.is_empty());
    }

    #[test]
    fn retains_history_on_upstream_prune_and_missing_db() {
        let dir = std::env::temp_dir().join(format!(
            "zcode-live-retain-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("zcode.sqlite");
        let idx_path = dir.join("index.sqlite");

        {
            let src = Connection::open(&src_path).unwrap();
            src.execute_batch(
                "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT, task_type TEXT, time_updated INTEGER);
                 CREATE TABLE model_usage(
                    id TEXT PRIMARY KEY, session_id TEXT, model_id TEXT, provider_id TEXT, agent TEXT, status TEXT,
                    started_at INTEGER, duration_ms INTEGER, time_to_first_token_ms INTEGER,
                    input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                    cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER,
                    retry_count INTEGER, cancelled_by_user INTEGER, context_exceeded INTEGER,
                    error_type TEXT, error_code TEXT, error_message TEXT
                 );
                 CREATE TABLE tool_usage(session_id TEXT, tool_name TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER);
                 INSERT INTO session VALUES('s1', NULL, 'C:\\p', 'old', 'interactive', 1000);
                 INSERT INTO session VALUES('s2', NULL, 'C:\\p', 'keep', 'interactive', 2000);
                 INSERT INTO model_usage VALUES('m1','s1','deepseek','ds','main','completed',1000,500,100,100,20,0,0,0,0,0,0,NULL,NULL,NULL);
                 INSERT INTO model_usage VALUES('m2','s2','deepseek','ds','main','completed',2000,500,100,200,40,0,0,0,0,0,0,NULL,NULL,NULL);
                 INSERT INTO tool_usage VALUES('s1','read','completed',1000,10);
                 INSERT INTO tool_usage VALUES('s2','read','completed',2000,10);",
            )
            .unwrap();
        }

        let mut indexer = ZcodeLiveIndexer::new(src_path.clone(), idx_path.clone());
        indexer.min_interval = Duration::ZERO;
        assert!(indexer.ensure_fresh(true).unwrap());

        // 1) 上游删除 s1/m1/tu1，同时新增 s3/m3/tu3：镜像必须保留 s1 历史行并合并 s3
        {
            let src = Connection::open(&src_path).unwrap();
            src.execute_batch(
                "DELETE FROM session WHERE id='s1';
                 DELETE FROM model_usage WHERE id='m1';
                 DELETE FROM tool_usage WHERE session_id='s1';
                 INSERT INTO session VALUES('s3', NULL, 'C:\\p', 'new', 'interactive', 3000);
                 INSERT INTO model_usage VALUES('m3','s3','deepseek','ds','main','completed',3000,500,100,300,60,0,0,0,0,0,0,NULL,NULL,NULL);
                 INSERT INTO tool_usage VALUES('s3','write','completed',3000,20);",
            )
            .unwrap();
        }
        // 确保源库指纹变化（mtime 至少前进）
        let t_future = std::time::SystemTime::now() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&src_path)
            .unwrap()
            .set_modified(t_future)
            .unwrap();

        assert!(indexer.ensure_fresh(false).unwrap());
        let v_after_merge = indexer.data_version();
        {
            let idx = Connection::open(&idx_path).unwrap();
            let s_cnt: i64 = idx
                .query_row("SELECT COUNT(*) FROM zcode_live_session", [], |r| r.get(0))
                .unwrap();
            let m_cnt: i64 = idx
                .query_row("SELECT COUNT(*) FROM zcode_live_model_usage", [], |r| r.get(0))
                .unwrap();
            let t_cnt: i64 = idx
                .query_row("SELECT COUNT(*) FROM zcode_live_tool_usage", [], |r| r.get(0))
                .unwrap();
            assert_eq!((s_cnt, m_cnt, t_cnt), (3, 3, 3), "上游清理后历史行必须保留且新行入库");
        }

        // 2) 再次空转：因 src_*_cnt 已记录为 2，不应触发反复重扫
        indexer.last_stamp = None;
        assert!(indexer.ensure_fresh(false).unwrap());
        assert_eq!(indexer.data_version(), v_after_merge);

        // 3) 源库暂时缺失：绝不清空 zcode_live_*，且保持 available=true
        fs::remove_file(&src_path).unwrap();
        assert!(indexer.ensure_fresh(false).unwrap());
        let idx = Connection::open(&idx_path).unwrap();
        let m_cnt: i64 = idx
            .query_row("SELECT COUNT(*) FROM zcode_live_model_usage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(m_cnt, 3, "源库消失时不得清空已镜像历史总账");

        drop(idx);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn syncs_title_only_rename_and_migrates_existing_mirror() {
        let dir = std::env::temp_dir().join(format!(
            "zcode-live-title-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src_path = dir.join("zcode.sqlite");
        let idx_path = dir.join("index.sqlite");

        {
            let src = Connection::open(&src_path).unwrap();
            src.execute_batch(
                "CREATE TABLE session(
                    id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT,
                    task_type TEXT, time_updated INTEGER, time_title_updated INTEGER
                 );
                 CREATE TABLE model_usage(
                    id TEXT PRIMARY KEY, session_id TEXT, model_id TEXT, provider_id TEXT, agent TEXT, status TEXT,
                    started_at INTEGER, duration_ms INTEGER, time_to_first_token_ms INTEGER,
                    input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                    cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER,
                    retry_count INTEGER, cancelled_by_user INTEGER, context_exceeded INTEGER,
                    error_type TEXT, error_code TEXT, error_message TEXT
                 );
                 CREATE TABLE tool_usage(session_id TEXT, tool_name TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER);
                 INSERT INTO session VALUES('s1', NULL, 'C:\\p', '旧标题', 'interactive', 1000, 1000);
                 INSERT INTO session VALUES('s2', NULL, 'C:\\p', '另一个会话', 'interactive', 10000, 1000);
                 INSERT INTO model_usage VALUES('m1','s1','deepseek','ds','main','completed',1000,500,100,100,20,0,0,0,0,0,0,NULL,NULL,NULL);
                 INSERT INTO model_usage VALUES('m2','s2','deepseek','ds','main','completed',10000,500,100,200,40,0,0,0,0,0,0,NULL,NULL,NULL);
                 INSERT INTO tool_usage VALUES('s1','read','completed',1000,10);
                 INSERT INTO tool_usage VALUES('s2','read','completed',10000,10);",
            )
            .unwrap();
        }

        let mut indexer = ZcodeLiveIndexer::new(src_path.clone(), idx_path.clone());
        indexer.min_interval = Duration::ZERO;
        assert!(indexer.ensure_fresh(true).unwrap());
        let title = |id: &str| -> String {
            Connection::open(&idx_path)
                .unwrap()
                .query_row(
                    "SELECT title FROM zcode_live_session WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(title("s1"), "旧标题");

        // 1) 模拟旧版镜像：标题被写成 stale 且没有 sess_title_updated 水位；
        //    源库只改 title + time_title_updated（time_updated 仍远小于 s2 的 10000）。
        {
            let idx = Connection::open(&idx_path).unwrap();
            idx.execute("UPDATE zcode_live_session SET title = 'stale' WHERE id = 's1'", [])
                .unwrap();
            idx.execute(
                "DELETE FROM zcode_live_meta WHERE key = 'sess_title_updated'",
                [],
            )
            .unwrap();
        }
        {
            let src = Connection::open(&src_path).unwrap();
            src.execute(
                "UPDATE session SET title = '第一次改名', time_title_updated = 3000 WHERE id = 's1'",
                [],
            )
            .unwrap();
        }
        let t1 = std::time::SystemTime::now() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&src_path)
            .unwrap()
            .set_modified(t1)
            .unwrap();
        let v1 = indexer.data_version();
        assert!(indexer.ensure_fresh(false).unwrap());
        assert_eq!(title("s1"), "第一次改名");
        assert!(indexer.data_version() > v1, "title-only rename must bump data_version");

        // 2) 水位已建立后再次只改标题：增量路径仍须命中该行。
        {
            let src = Connection::open(&src_path).unwrap();
            src.execute(
                "UPDATE session SET title = '第二次改名', time_title_updated = 4000 WHERE id = 's1'",
                [],
            )
            .unwrap();
        }
        let t2 = std::time::SystemTime::now() + Duration::from_secs(10);
        fs::File::options()
            .write(true)
            .open(&src_path)
            .unwrap()
            .set_modified(t2)
            .unwrap();
        let v2 = indexer.data_version();
        assert!(indexer.ensure_fresh(false).unwrap());
        assert_eq!(title("s1"), "第二次改名");
        assert!(indexer.data_version() > v2);

        let _ = fs::remove_dir_all(&dir);
    }
}
#[cfg(test)]
mod tool_status_migration_tests {
    use super::*;

    #[test]
    fn map_status_prioritizes_cancelled_then_nonzero_exit() {
        assert_eq!(map_zcode_tool_status("completed", Some(2), 0), "error");
        assert_eq!(map_zcode_tool_status("completed", Some(0), 0), "completed");
        assert_eq!(map_zcode_tool_status("completed", None, 0), "completed");
        assert_eq!(map_zcode_tool_status("completed", Some(2), 1), "cancelled");
        assert_eq!(map_zcode_tool_status("completed", Some(0), 1), "cancelled");
        assert_eq!(map_zcode_tool_status("error", Some(2), 1), "cancelled");
    }

    #[test]
    fn migration_upserts_without_deleting_retained_mirror_rows() {
        let dir = std::env::temp_dir().join(format!(
            "zcode-live-tumig-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::create_dir_all(&dir);
        let src_path = dir.join("zcode.sqlite");
        let idx_path = dir.join("index.sqlite");

        {
            let src = Connection::open(&src_path).unwrap();
            src.execute_batch(
                "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT, title TEXT, task_type TEXT, time_updated INTEGER);
                 CREATE TABLE model_usage(
                    id TEXT PRIMARY KEY, session_id TEXT, model_id TEXT, provider_id TEXT, agent TEXT, status TEXT,
                    started_at INTEGER, duration_ms INTEGER, time_to_first_token_ms INTEGER,
                    input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                    cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER,
                    retry_count INTEGER, cancelled_by_user INTEGER, context_exceeded INTEGER,
                    error_type TEXT, error_code TEXT, error_message TEXT
                 );
                 CREATE TABLE tool_usage(session_id TEXT, tool_name TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER, exit_code INTEGER, cancelled_by_user INTEGER);
                 INSERT INTO session VALUES('s1', NULL, 'C:\\p', 't', 'interactive', 1000);
                 INSERT INTO tool_usage(session_id, tool_name, status, started_at, duration_ms, exit_code, cancelled_by_user)
                    VALUES('s1', 'Bash', 'completed', 1000, 100, 2, 0);
                 INSERT INTO tool_usage(session_id, tool_name, status, started_at, duration_ms, exit_code, cancelled_by_user)
                    VALUES('s1', 'Bash', 'error', 1100, 50, 1, 1);",
            )
            .unwrap();
        }

        {
            let mut indexer = ZcodeLiveIndexer::new(src_path.clone(), idx_path.clone());
            indexer.min_interval = Duration::ZERO;
            indexer.ensure_fresh(false).unwrap();
        }

        // 模拟旧版镜像：退出码 2 存成 completed、用户取消存成 error，且有一条上游已清理的留存行；迁移标记置旧
        {
            let idx = Connection::open(&idx_path).unwrap();
            idx.execute_batch(
                "UPDATE zcode_live_meta SET value='0' WHERE key='tool_status_version';
                 INSERT INTO zcode_live_tool_usage(src_rowid, session_id, tool_name, status, started_at, duration_ms)
                    VALUES(9999, 'gone-session', 'Bash', 'error', 10, 5);",
            )
            .unwrap();
        }

        {
            let mut indexer = ZcodeLiveIndexer::new(src_path.clone(), idx_path.clone());
            indexer.min_interval = Duration::ZERO;
            indexer.ensure_fresh(false).unwrap();
        }

        let idx = Connection::open(&idx_path).unwrap();
        let statuses: Vec<(String, String)> = {
            let mut st = idx
                .prepare("SELECT session_id, status FROM zcode_live_tool_usage ORDER BY src_rowid")
                .unwrap();
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert_eq!(
            statuses,
            vec![
                ("s1".to_string(), "error".to_string()),
                ("s1".to_string(), "cancelled".to_string()),
                ("gone-session".to_string(), "error".to_string()),
            ]
        );
        let ver: String = idx
            .query_row("SELECT value FROM zcode_live_meta WHERE key='tool_status_version'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, "1");
        drop(idx);

        // 兼容无 exit_code / cancelled_by_user 列的旧源表：映射函数回退 NULL/0 不报错
        let src_no_cols = Connection::open_in_memory().unwrap();
        src_no_cols
            .execute_batch("CREATE TABLE tool_usage(session_id TEXT, tool_name TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER);")
            .unwrap();
        let sql = zcode_tool_select_sql(&src_no_cols, "WHERE rowid > 0");
        src_no_cols.prepare(&sql).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }
}
