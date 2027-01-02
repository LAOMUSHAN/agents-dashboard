//! 统一查询层：把 zcode 库、DSH 索引库与 Claude Code 索引库投影成一个带 `source` 列的查询面。
//!
//! 每个查询连接：
//! 1. 只读打开索引库；
//! 2. `ATTACH` zcode 库（只读 URI；库不存在时 attach 一个空内存库，保证视图结构一致）；
//! 3. 创建 `TEMP VIEW model_usage / session / tool_usage`，列名与旧表一致；
//! 4. `PRAGMA query_only=ON`，查询连接不可能写任何库。
//!
//! 这样 `queries.rs` 里的 SQL 不用改表名，只多一个 `source` 列可用；
//! 数据源范围（全部/zcode/DSH/Claude）在视图定义里过滤，查询函数无需关心。

use crate::antigravity;
use crate::claude;
use crate::codex;
use crate::delegations;
use crate::hermes;
use crate::mimo;
use crate::zcode_history;
use crate::zcode_live;
use crate::error::AppError;
use crate::sources::SourceFilter;
use rusqlite::Connection;
use std::path::Path;

/// 视图列顺序（各分支必须完全一致）
const MODEL_COLUMNS: &str = "source, id, session_id, model_id, provider_id, agent, status, \
     started_at, duration_ms, time_to_first_token_ms, input_tokens, output_tokens, \
     reasoning_tokens, cache_read_input_tokens, cache_creation_input_tokens, \
     retry_count, cancelled_by_user, context_exceeded, error_type, error_code, error_message, \
     call_count";
const TOOL_COLUMNS: &str = "source, tool_name, status, started_at, duration_ms";
const TOOL_SESS_COLUMNS: &str = "source, session_id, tool_name, status, started_at, duration_ms";

const ZL_MODEL: &str = "SELECT 'zcode', 'zc:' || id, 'zc:' || session_id, model_id, \
     'zc:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM zcode_live_model_usage";
const ZL_SESSION_INSERT: &str = "INSERT OR IGNORE INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'zcode', 'zc:' || id, CASE WHEN parent_id IS NOT NULL THEN 'zc:' || parent_id ELSE NULL END, directory, title, task_type FROM zcode_live_session";
const CLAUDE_INFLIGHT_MODEL: &str = "SELECT 'claude', 'cc:inflight:' || r.id, 'cc:' || r.session_id, \
     COALESCE(r.model, 'unknown'), 'cc:anthropic', 'main', 'running', r.started_at, NULL, NULL, \
     0, 0, 0, 0, 0, 0, 0, 0, NULL, NULL, NULL, 1 \
     FROM claude_api_request r \
     WHERE r.started_at >= (CAST(strftime('%s','now') AS INTEGER) * 1000 - 600000) \
       AND NOT EXISTS ( \
         SELECT 1 FROM claude_model_usage m \
         WHERE m.request_ref = r.id \
            OR (m.session_id = r.session_id AND m.started_at >= r.started_at) \
       ) \
       AND r.started_at = ( \
         SELECT MAX(r2.started_at) FROM claude_api_request r2 WHERE r2.session_id = r.session_id \
       )";

const ZL_TOOL_SESS: &str = "SELECT 'zcode', CASE WHEN session_id <> '' THEN 'zc:' || session_id ELSE '' END, tool_name, status, started_at, duration_ms FROM zcode_live_tool_usage";
const ZH_TOOL_SESS: &str = "SELECT 'zcode', CASE WHEN session_id <> '' THEN 'zc:' || session_id ELSE '' END, tool_name, status, started_at, duration_ms FROM zcode_history_tool_usage";
const DSH_TOOL_SESS: &str = "SELECT 'dsh', 'dsh:' || session_id, tool_name, status, started_at, duration_ms FROM dsh_tool_usage";
const CLAUDE_TOOL_SESS: &str = "SELECT 'claude', 'cc:' || session_id, tool_name, status, started_at, duration_ms FROM claude_tool_usage";
const AG_TOOL_SESS: &str = "SELECT 'antigravity', 'ag:' || session_id, tool_name, status, started_at, duration_ms FROM antigravity_tool_usage";
const CX_TOOL_SESS: &str = "SELECT 'codex', 'cx:' || session_id, tool_name, status, started_at, duration_ms FROM codex_tool_usage";
const HM_TOOL_SESS: &str = "SELECT 'hermes', CASE WHEN session_id <> '' THEN 'hm:' || session_id ELSE '' END, tool_name, status, started_at, duration_ms FROM hermes_tool_usage";
const MM_TOOL_SESS: &str = "SELECT 'mimo', CASE WHEN session_id <> '' THEN 'mm:' || session_id ELSE '' END, tool_name, status, started_at, duration_ms FROM mimo_tool_usage";
const OTHERS_TOOL_SESS: &str = "SELECT 'others', 'ot:' || session_id, tool_name, status, started_at, duration_ms FROM others_tool_usage";

const ZC_MODEL: &str = "SELECT 'zcode', 'zc:' || id, 'zc:' || session_id, model_id, \
     'zc:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM zc.model_usage";
const DSH_MODEL: &str = "SELECT 'dsh', 'dsh:' || id, 'dsh:' || session_id, model_id, \
     'dsh:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM dsh_model_usage";
const CLAUDE_MODEL: &str = "SELECT 'claude', 'cc:' || id, 'cc:' || session_id, model_id, \
     'cc:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM claude_model_usage";
const AG_MODEL: &str = "SELECT 'antigravity', 'ag:' || id, 'ag:' || session_id, model_id, \
     'ag:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM antigravity_model_usage";
const CX_MODEL: &str = "SELECT 'codex', 'cx:' || id, 'cx:' || session_id, model_id, \
     'cx:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM codex_model_usage";
const HM_MODEL: &str = "SELECT 'hermes', 'hm:' || id, 'hm:' || session_id, model_id, \
     'hm:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, call_count FROM hermes_model_usage";
const MM_MODEL: &str = "SELECT 'mimo', 'mm:' || id, 'mm:' || session_id, model_id, \
     'mm:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM mimo_model_usage";
const OTHERS_MODEL: &str = "SELECT 'others', 'ot:' || id, 'ot:' || session_id, model_id, \
     'ot:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM others_model_usage";

// session 用 TEMP TABLE 而不是 VIEW：带命名空间前缀的 id 必须是真实列 + 索引，
/// 否则 model_usage 与 session 的 join 用不上索引，7 万行会退化成几十秒。
const ZC_SESSION_INSERT: &str = "INSERT INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'zcode', 'zc:' || id, 'zc:' || parent_id, directory, title, task_type FROM zc.session";
const DSH_SESSION_INSERT: &str = "INSERT INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'dsh', 'dsh:' || id, 'dsh:' || parent_id, directory, title, task_type FROM dsh_session";
const CLAUDE_SESSION_INSERT: &str = "INSERT INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'claude', 'cc:' || id, 'cc:' || parent_id, directory, title, task_type FROM claude_session";
const AG_SESSION_INSERT: &str = "INSERT INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'antigravity', 'ag:' || id, 'ag:' || parent_id, directory, title, task_type FROM antigravity_session";
const CX_SESSION_INSERT: &str = "INSERT INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'codex', 'cx:' || id, 'cx:' || parent_id, directory, title, task_type FROM codex_session";
const HM_SESSION_INSERT: &str = "INSERT INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'hermes', 'hm:' || id, 'hm:' || parent_id, directory, title, task_type FROM hermes_session";
const MM_SESSION_INSERT: &str = "INSERT INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'mimo', 'mm:' || id, 'mm:' || parent_id, directory, title, task_type FROM mimo_session";
const OTHERS_SESSION_INSERT: &str = "INSERT INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'others', 'ot:' || id, 'ot:' || parent_id, directory, title, task_type FROM others_session";

// ---- AI Bench（隔离评测）bench_* 表：按 target_source 归入各自原生源 ----
const BENCH_ZC_MODEL: &str = "SELECT 'zcode', 'zc:' || id, 'zc:' || session_id, model_id, \
     'zc:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM bench_model_usage WHERE target_source='zcode'";
const BENCH_DSH_MODEL: &str = "SELECT 'dsh', 'dsh:' || id, 'dsh:' || session_id, model_id, \
     'dsh:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM bench_model_usage WHERE target_source='dsh'";
const BENCH_CLAUDE_MODEL: &str = "SELECT 'claude', 'cc:' || id, 'cc:' || session_id, model_id, \
     'cc:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM bench_model_usage WHERE target_source='claude'";
const BENCH_CX_MODEL: &str = "SELECT 'codex', 'cx:' || id, 'cx:' || session_id, model_id, \
     'cx:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM bench_model_usage WHERE target_source='codex'";
const BENCH_AG_MODEL: &str = "SELECT 'antigravity', 'ag:' || id, 'ag:' || session_id, model_id, \
     'ag:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM bench_model_usage WHERE target_source='antigravity'";

const BENCH_ZC_SESSION_INSERT: &str = "INSERT OR IGNORE INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'zcode', 'zc:' || id, CASE WHEN parent_id IS NOT NULL THEN 'zc:' || parent_id ELSE NULL END, directory, title, task_type FROM bench_session WHERE target_source='zcode'";
const BENCH_DSH_SESSION_INSERT: &str = "INSERT OR IGNORE INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'dsh', 'dsh:' || id, CASE WHEN parent_id IS NOT NULL THEN 'dsh:' || parent_id ELSE NULL END, directory, title, task_type FROM bench_session WHERE target_source='dsh'";
const BENCH_CLAUDE_SESSION_INSERT: &str = "INSERT OR IGNORE INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'claude', 'cc:' || id, CASE WHEN parent_id IS NOT NULL THEN 'cc:' || parent_id ELSE NULL END, directory, title, task_type FROM bench_session WHERE target_source='claude'";
const BENCH_CX_SESSION_INSERT: &str = "INSERT OR IGNORE INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'codex', 'cx:' || id, CASE WHEN parent_id IS NOT NULL THEN 'cx:' || parent_id ELSE NULL END, directory, title, task_type FROM bench_session WHERE target_source='codex'";
const BENCH_AG_SESSION_INSERT: &str = "INSERT OR IGNORE INTO session(source,id,parent_id,directory,title,task_type)
     SELECT 'antigravity', 'ag:' || id, CASE WHEN parent_id IS NOT NULL THEN 'ag:' || parent_id ELSE NULL END, directory, title, task_type FROM bench_session WHERE target_source='antigravity'";

const BENCH_ZC_TOOL: &str = "SELECT 'zcode', tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='zcode'";
const BENCH_DSH_TOOL: &str = "SELECT 'dsh', tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='dsh'";
const BENCH_CLAUDE_TOOL: &str = "SELECT 'claude', tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='claude'";
const BENCH_CX_TOOL: &str = "SELECT 'codex', tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='codex'";
const BENCH_AG_TOOL: &str = "SELECT 'antigravity', tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='antigravity'";

const BENCH_ZC_TOOL_SESS: &str = "SELECT 'zcode', 'zc:' || session_id, tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='zcode'";
const BENCH_DSH_TOOL_SESS: &str = "SELECT 'dsh', 'dsh:' || session_id, tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='dsh'";
const BENCH_CLAUDE_TOOL_SESS: &str = "SELECT 'claude', 'cc:' || session_id, tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='claude'";
const BENCH_CX_TOOL_SESS: &str = "SELECT 'codex', 'cx:' || session_id, tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='codex'";
const BENCH_AG_TOOL_SESS: &str = "SELECT 'antigravity', 'ag:' || session_id, tool_name, status, started_at, duration_ms FROM bench_tool_usage WHERE target_source='antigravity'";

// ZCode 早期用量（model_usage 表出现之前）：从 message.data / part.data 物化到索引库，
// 与实时行同属 'zcode' 源、共用 'zc:' 命名空间前缀（session 直接复用 zc.session）。
const ZH_MODEL: &str = "SELECT 'zcode', id, 'zc:' || session_id, model_id, \
     'zc:' || provider_id, agent, status, started_at, duration_ms, time_to_first_token_ms, \
     input_tokens, output_tokens, reasoning_tokens, cache_read_input_tokens, \
     cache_creation_input_tokens, retry_count, cancelled_by_user, context_exceeded, \
     error_type, error_code, error_message, 1 FROM zcode_history_model_usage";
const ZH_TOOL: &str = "SELECT 'zcode', tool_name, status, started_at, duration_ms FROM zcode_history_tool_usage";

const ZC_TOOL: &str = "SELECT 'zcode', tool_name, status, started_at, duration_ms FROM zc.tool_usage";
const DSH_TOOL: &str = "SELECT 'dsh', tool_name, status, started_at, duration_ms FROM dsh_tool_usage";
const CLAUDE_TOOL: &str = "SELECT 'claude', tool_name, status, started_at, duration_ms FROM claude_tool_usage";
const AG_TOOL: &str = "SELECT 'antigravity', tool_name, status, started_at, duration_ms FROM antigravity_tool_usage";
const CX_TOOL: &str = "SELECT 'codex', tool_name, status, started_at, duration_ms FROM codex_tool_usage";
const HM_TOOL: &str = "SELECT 'hermes', tool_name, status, started_at, duration_ms FROM hermes_tool_usage";
const MM_TOOL: &str = "SELECT 'mimo', tool_name, status, started_at, duration_ms FROM mimo_tool_usage";
const OTHERS_TOOL: &str = "SELECT 'others', tool_name, status, started_at, duration_ms FROM others_tool_usage";

/// zcode 库不存在时用它顶上，让两个分支的视图结构保持一致（空表）。
const EMPTY_ZCODE_SCHEMA: &str = "
  CREATE TABLE zc.model_usage(
    id TEXT, session_id TEXT, model_id TEXT, provider_id TEXT, agent TEXT, status TEXT,
    started_at INTEGER, duration_ms INTEGER, time_to_first_token_ms INTEGER,
    input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
    cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER,
    retry_count INTEGER, cancelled_by_user INTEGER, context_exceeded INTEGER,
    error_type TEXT, error_code TEXT, error_message TEXT
  );
  CREATE TABLE zc.session(id TEXT, parent_id TEXT, directory TEXT, title TEXT, task_type TEXT);
  CREATE TABLE zc.tool_usage(session_id TEXT, tool_name TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER);
";

pub fn open_query(
    index_path: &Path,
    zcode_path: &Path,
    filter: SourceFilter,
) -> Result<Connection, AppError> {
    // 索引库由 DshIndexer::ensure_fresh 建好。这里用读写方式打开（只读连接无法在
    // attach 的空内存库里建表），创建完视图后立刻 query_only，查询连接不可能写库。
    let conn = Connection::open(index_path).map_err(|e| {
        AppError::Unavailable(format!(
            "无法打开 DSH 索引库 {}: {e}",
            index_path.display()
        ))
    })?;
    let _ = conn.execute_batch("PRAGMA busy_timeout=5000;");
    // 各源索引表由各自索引器建；这里兜底建表，保证任意源尚未建索引时视图也能创建
    crate::dsh::ensure_tables(&conn)?;
    delegations::ensure_tables(&conn)?;
    claude::ensure_tables(&conn)?;
    zcode_history::ensure_tables(&conn)?;
    antigravity::ensure_tables(&conn)?;
    codex::ensure_tables(&conn)?;
    hermes::ensure_tables(&conn)?;
    mimo::ensure_tables(&conn)?;
    crate::others::ensure_tables(&conn)?;
    crate::bench::ensure_tables(&conn)?;
    attach_zcode(&conn, zcode_path)?;

    // session 物化成临时表（约 3 千行）：命名空间 id 作为真实主键，join 才走索引。
    // 每个查询连接各建一份，代价是毫秒级；比 7 万行 × 3 千行的嵌套循环便宜几个数量级。
    conn.execute_batch(
        "CREATE TEMP TABLE session(
            source TEXT, id TEXT PRIMARY KEY, parent_id TEXT,
            directory TEXT, title TEXT, task_type TEXT
         );
         CREATE INDEX idx_session_parent ON session(parent_id);",
    )
    .map_err(|e| AppError::Unavailable(format!("创建会话查询面失败: {e}")))?;
    match filter {
        SourceFilter::All => conn.execute_batch(&format!(
            "{ZC_SESSION_INSERT}; {CX_SESSION_INSERT}; {DSH_SESSION_INSERT}; {CLAUDE_SESSION_INSERT}; {AG_SESSION_INSERT}; {HM_SESSION_INSERT}; {MM_SESSION_INSERT}; {OTHERS_SESSION_INSERT}; {BENCH_ZC_SESSION_INSERT}; {BENCH_CX_SESSION_INSERT}; {BENCH_DSH_SESSION_INSERT}; {BENCH_CLAUDE_SESSION_INSERT}; {BENCH_AG_SESSION_INSERT};"
        )),
        SourceFilter::Zcode => conn.execute_batch(&format!("{ZC_SESSION_INSERT}; {BENCH_ZC_SESSION_INSERT}")),
        SourceFilter::Codex => conn.execute_batch(&format!("{CX_SESSION_INSERT}; {BENCH_CX_SESSION_INSERT}")),
        SourceFilter::Dsh => conn.execute_batch(&format!("{DSH_SESSION_INSERT}; {BENCH_DSH_SESSION_INSERT}")),
        SourceFilter::Claude => conn.execute_batch(&format!("{CLAUDE_SESSION_INSERT}; {BENCH_CLAUDE_SESSION_INSERT}")),
        SourceFilter::Antigravity => conn.execute_batch(&format!("{AG_SESSION_INSERT}; {BENCH_AG_SESSION_INSERT}")),
        SourceFilter::Hermes => conn.execute_batch(HM_SESSION_INSERT),
        SourceFilter::Mimo => conn.execute_batch(MM_SESSION_INSERT),
        SourceFilter::Others => conn.execute_batch(OTHERS_SESSION_INSERT),
    }
    .map_err(|e| AppError::Unavailable(format!("填充会话查询面失败: {e}")))?;

    // 历史行属于 zcode 源：All 与 Zcode 都把它们并入，前端不需要新增来源选项。
    let zc_tool_has_session = conn
        .prepare("PRAGMA zc.table_info(tool_usage)")
        .and_then(|mut st| {
            let cols = st.query_map([], |r| r.get::<_, String>(1))?;
            Ok(cols.flatten().any(|c| c == "session_id"))
        })
        .unwrap_or(false);
    let zc_tool_sess_expr = if zc_tool_has_session {
        "SELECT 'zcode', CASE WHEN COALESCE(session_id, '') <> '' THEN 'zc:' || session_id ELSE '' END, tool_name, status, started_at, duration_ms FROM zc.tool_usage"
    } else {
        "SELECT 'zcode', '', tool_name, status, started_at, duration_ms FROM zc.tool_usage"
    };
    let zc_model = format!("{ZC_MODEL} UNION ALL {ZH_MODEL} UNION ALL {BENCH_ZC_MODEL}");
    let zc_tool = format!("{ZC_TOOL} UNION ALL {ZH_TOOL} UNION ALL {BENCH_ZC_TOOL}");
    let zc_tool_s = format!("{zc_tool_sess_expr} UNION ALL {ZH_TOOL_SESS} UNION ALL {BENCH_ZC_TOOL_SESS}");
    let cx_model = format!("{CX_MODEL} UNION ALL {BENCH_CX_MODEL}");
    let cx_tool = format!("{CX_TOOL} UNION ALL {BENCH_CX_TOOL}");
    let cx_tool_s = format!("{CX_TOOL_SESS} UNION ALL {BENCH_CX_TOOL_SESS}");
    let dsh_model = format!("{DSH_MODEL} UNION ALL {BENCH_DSH_MODEL}");
    let dsh_tool = format!("{DSH_TOOL} UNION ALL {BENCH_DSH_TOOL}");
    let dsh_tool_s = format!("{DSH_TOOL_SESS} UNION ALL {BENCH_DSH_TOOL_SESS}");
    let cc_model = format!("{CLAUDE_MODEL} UNION ALL {BENCH_CLAUDE_MODEL}");
    let cc_tool = format!("{CLAUDE_TOOL} UNION ALL {BENCH_CLAUDE_TOOL}");
    let cc_tool_s = format!("{CLAUDE_TOOL_SESS} UNION ALL {BENCH_CLAUDE_TOOL_SESS}");
    let ag_model = format!("{AG_MODEL} UNION ALL {BENCH_AG_MODEL}");
    let ag_tool = format!("{AG_TOOL} UNION ALL {BENCH_AG_TOOL}");
    let ag_tool_s = format!("{AG_TOOL_SESS} UNION ALL {BENCH_AG_TOOL_SESS}");
    let (model, tool, tool_s) = match filter {
        SourceFilter::All => (
            format!("{zc_model} UNION ALL {cx_model} UNION ALL {dsh_model} UNION ALL {cc_model} UNION ALL {ag_model} UNION ALL {HM_MODEL} UNION ALL {MM_MODEL} UNION ALL {OTHERS_MODEL}"),
            format!("{zc_tool} UNION ALL {cx_tool} UNION ALL {dsh_tool} UNION ALL {cc_tool} UNION ALL {ag_tool} UNION ALL {HM_TOOL} UNION ALL {MM_TOOL} UNION ALL {OTHERS_TOOL}"),
            format!("{zc_tool_s} UNION ALL {cx_tool_s} UNION ALL {dsh_tool_s} UNION ALL {cc_tool_s} UNION ALL {ag_tool_s} UNION ALL {HM_TOOL_SESS} UNION ALL {MM_TOOL_SESS} UNION ALL {OTHERS_TOOL_SESS}"),
        ),
        SourceFilter::Zcode => (zc_model, zc_tool, zc_tool_s),
        SourceFilter::Codex => (cx_model, cx_tool, cx_tool_s),
        SourceFilter::Dsh => (dsh_model, dsh_tool, dsh_tool_s),
        SourceFilter::Claude => (cc_model, cc_tool, cc_tool_s),
        SourceFilter::Antigravity => (ag_model, ag_tool, ag_tool_s),
        SourceFilter::Hermes => (HM_MODEL.to_string(), HM_TOOL.to_string(), HM_TOOL_SESS.to_string()),
        SourceFilter::Mimo => (MM_MODEL.to_string(), MM_TOOL.to_string(), MM_TOOL_SESS.to_string()),
        SourceFilter::Others => (OTHERS_MODEL.to_string(), OTHERS_TOOL.to_string(), OTHERS_TOOL_SESS.to_string()),
    };
    conn.execute_batch(&format!(
        "CREATE TEMP VIEW model_usage({MODEL_COLUMNS}) AS {model};
         CREATE TEMP VIEW tool_usage({TOOL_COLUMNS}) AS {tool};
         CREATE TEMP VIEW tool_usage_with_session({TOOL_SESS_COLUMNS}) AS {tool_s};"
    ))
    .map_err(|e| AppError::Unavailable(format!("创建统一查询视图失败: {e}")))?;
    // 查询连接不允许写任何库（包括 attach 的 zcode）
    conn.execute_batch("PRAGMA query_only=ON;")
        .map_err(|e| AppError::Unavailable(format!("设置只读查询失败: {e}")))?;
    Ok(conn)
}

/// 纯索引库查询连接（不 ATTACH 5GB+ zcode 主库）：
/// ZCode 实时数据走紧凑镜像 `zcode_live_*`，Claude 补并在途 `claude_api_request`，
/// 并暴露带 `session_id` 的 `tool_usage_with_session` 视图供请求日志逐步骤归属工具调用。
pub fn open_index_query(
    index_path: &Path,
    filter: SourceFilter,
) -> Result<Connection, AppError> {
    let conn = Connection::open(index_path).map_err(|e| {
        AppError::Unavailable(format!(
            "无法打开 DSH 索引库 {}: {e}",
            index_path.display()
        ))
    })?;
    let _ = conn.execute_batch("PRAGMA busy_timeout=5000;");
    crate::dsh::ensure_tables(&conn)?;
    delegations::ensure_tables(&conn)?;
    claude::ensure_tables(&conn)?;
    zcode_history::ensure_tables(&conn)?;
    zcode_live::ensure_tables(&conn)?;
    antigravity::ensure_tables(&conn)?;
    codex::ensure_tables(&conn)?;
    hermes::ensure_tables(&conn)?;
    mimo::ensure_tables(&conn)?;
    crate::others::ensure_tables(&conn)?;
    crate::bench::ensure_tables(&conn)?;

    conn.execute_batch(
        "CREATE TEMP TABLE session(
            source TEXT, id TEXT PRIMARY KEY, parent_id TEXT,
            directory TEXT, title TEXT, task_type TEXT
         );
         CREATE INDEX idx_session_parent ON session(parent_id);",
    )
    .map_err(|e| AppError::Unavailable(format!("创建会话查询面失败: {e}")))?;
    match filter {
        SourceFilter::All => conn.execute_batch(&format!(
            "{ZL_SESSION_INSERT}; {CX_SESSION_INSERT}; {DSH_SESSION_INSERT}; {CLAUDE_SESSION_INSERT}; {AG_SESSION_INSERT}; {HM_SESSION_INSERT}; {MM_SESSION_INSERT}; {OTHERS_SESSION_INSERT}; {BENCH_ZC_SESSION_INSERT}; {BENCH_CX_SESSION_INSERT}; {BENCH_DSH_SESSION_INSERT}; {BENCH_CLAUDE_SESSION_INSERT}; {BENCH_AG_SESSION_INSERT};"
        )),
        SourceFilter::Zcode => conn.execute_batch(&format!("{ZL_SESSION_INSERT}; {BENCH_ZC_SESSION_INSERT}")),
        SourceFilter::Codex => conn.execute_batch(&format!("{CX_SESSION_INSERT}; {BENCH_CX_SESSION_INSERT}")),
        SourceFilter::Dsh => conn.execute_batch(&format!("{DSH_SESSION_INSERT}; {BENCH_DSH_SESSION_INSERT}")),
        SourceFilter::Claude => conn.execute_batch(&format!("{CLAUDE_SESSION_INSERT}; {BENCH_CLAUDE_SESSION_INSERT}")),
        SourceFilter::Antigravity => conn.execute_batch(&format!("{AG_SESSION_INSERT}; {BENCH_AG_SESSION_INSERT}")),
        SourceFilter::Hermes => conn.execute_batch(HM_SESSION_INSERT),
        SourceFilter::Mimo => conn.execute_batch(MM_SESSION_INSERT),
        SourceFilter::Others => conn.execute_batch(OTHERS_SESSION_INSERT),
    }
    .map_err(|e| AppError::Unavailable(format!("填充会话查询面失败: {e}")))?;

    // 仅「全部」视图下将已登记且父会话真实存在的跨源子会话挂入父根会话；
    // 单源视图保持各自完全独立，不混入任何异源行，底层 model_usage.source 始终保持真实执行源。
    if filter == SourceFilter::All {
        conn.execute_batch(
            "UPDATE session
                SET parent_id = (
                        SELECT COALESCE(p.parent_id, l.parent_root_key)
                          FROM cross_agent_links l
                          JOIN session p ON p.id = l.parent_root_key
                         WHERE l.child_key = session.id
                         LIMIT 1
                    ),
                    task_type = 'subagent_child'
              WHERE id IN (
                        SELECT l.child_key
                          FROM cross_agent_links l
                          JOIN session p ON p.id = l.parent_root_key
                    );",
        )
        .map_err(|e| AppError::Unavailable(format!("应用跨源协作挂载失败: {e}")))?;
    }

    let zc_model = format!("{ZL_MODEL} UNION ALL {ZH_MODEL} UNION ALL {BENCH_ZC_MODEL}");
    let zc_tool_s = format!("{ZL_TOOL_SESS} UNION ALL {ZH_TOOL_SESS} UNION ALL {BENCH_ZC_TOOL_SESS}");
    let cx_model = format!("{CX_MODEL} UNION ALL {BENCH_CX_MODEL}");
    let cx_tool_s = format!("{CX_TOOL_SESS} UNION ALL {BENCH_CX_TOOL_SESS}");
    let dsh_model = format!("{DSH_MODEL} UNION ALL {BENCH_DSH_MODEL}");
    let dsh_tool_s = format!("{DSH_TOOL_SESS} UNION ALL {BENCH_DSH_TOOL_SESS}");
    let cc_model = format!("{CLAUDE_MODEL} UNION ALL {CLAUDE_INFLIGHT_MODEL} UNION ALL {BENCH_CLAUDE_MODEL}");
    let cc_tool_s = format!("{CLAUDE_TOOL_SESS} UNION ALL {BENCH_CLAUDE_TOOL_SESS}");
    let ag_model = format!("{AG_MODEL} UNION ALL {BENCH_AG_MODEL}");
    let ag_tool_s = format!("{AG_TOOL_SESS} UNION ALL {BENCH_AG_TOOL_SESS}");
    let (model, tool_s) = match filter {
        SourceFilter::All => (
            format!("{zc_model} UNION ALL {cx_model} UNION ALL {dsh_model} UNION ALL {cc_model} UNION ALL {ag_model} UNION ALL {HM_MODEL} UNION ALL {MM_MODEL} UNION ALL {OTHERS_MODEL}"),
            format!("{zc_tool_s} UNION ALL {cx_tool_s} UNION ALL {dsh_tool_s} UNION ALL {cc_tool_s} UNION ALL {ag_tool_s} UNION ALL {HM_TOOL_SESS} UNION ALL {MM_TOOL_SESS} UNION ALL {OTHERS_TOOL_SESS}"),
        ),
        SourceFilter::Zcode => (zc_model, zc_tool_s),
        SourceFilter::Codex => (cx_model, cx_tool_s),
        SourceFilter::Dsh => (dsh_model, dsh_tool_s),
        SourceFilter::Claude => (cc_model, cc_tool_s),
        SourceFilter::Antigravity => (ag_model, ag_tool_s),
        SourceFilter::Hermes => (HM_MODEL.to_string(), HM_TOOL_SESS.to_string()),
        SourceFilter::Mimo => (MM_MODEL.to_string(), MM_TOOL_SESS.to_string()),
        SourceFilter::Others => (OTHERS_MODEL.to_string(), OTHERS_TOOL_SESS.to_string()),
    };
    conn.execute_batch(&format!(
        "CREATE TEMP VIEW model_usage({MODEL_COLUMNS}) AS {model};
         CREATE TEMP VIEW tool_usage_with_session({TOOL_SESS_COLUMNS}) AS {tool_s};"
    ))
    .map_err(|e| AppError::Unavailable(format!("创建索引查询视图失败: {e}")))?;
    // 记录当前查询范围供行内红点计算区分「全部/DSH」与单源视图（须在 query_only=ON 前写入 TEMP 表）
    let scope_str = match filter {
        SourceFilter::All => "all",
        SourceFilter::Zcode => "zcode",
        SourceFilter::Codex => "codex",
        SourceFilter::Dsh => "dsh",
        SourceFilter::Claude => "claude",
        SourceFilter::Antigravity => "antigravity",
        SourceFilter::Hermes => "hermes",
        SourceFilter::Mimo => "mimo",
        SourceFilter::Others => "others",
    };
    conn.execute_batch(&format!(
        "CREATE TEMP TABLE IF NOT EXISTS _query_scope(source_filter TEXT NOT NULL PRIMARY KEY);         DELETE FROM _query_scope;         INSERT INTO _query_scope(source_filter) VALUES('{scope_str}');"
    ))
    .map_err(|e| AppError::Unavailable(format!("写入查询范围上下文失败: {e}")))?;
    conn.execute_batch("PRAGMA query_only=ON;")
        .map_err(|e| AppError::Unavailable(format!("设置只读查询失败: {e}")))?;
    Ok(conn)
}

fn attach_zcode(conn: &Connection, zcode_path: &Path) -> Result<(), AppError> {
    if zcode_path.exists() {
        let uri = format!("file:{}?mode=ro", path_for_uri(zcode_path));
        if conn.execute("ATTACH DATABASE ?1 AS zc", [uri.as_str()]).is_ok() {
            return Ok(());
        }
        // URI attach 不被支持时退回普通路径；query_only 会阻止误写
        conn.execute(
            "ATTACH DATABASE ?1 AS zc",
            [zcode_path.to_string_lossy().to_string()],
        )
        .map_err(|e| {
            AppError::Unavailable(format!("无法 attach zcode 库 {}: {e}", zcode_path.display()))
        })?;
        return Ok(());
    }
    conn.execute("ATTACH DATABASE ':memory:' AS zc", [])
        .map_err(|e| AppError::Unavailable(format!("无法创建空 zcode 查询面: {e}")))?;
    conn.execute_batch(EMPTY_ZCODE_SCHEMA)
        .map_err(|e| AppError::Unavailable(format!("无法创建空 zcode 表: {e}")))?;
    Ok(())
}

fn path_for_uri(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace('?', "%3f")
        .replace('#', "%23")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsh::DshIndexer;
    use std::fs;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("unified-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_zcode(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE model_usage(
                id TEXT, session_id TEXT, model_id TEXT, provider_id TEXT, agent TEXT, status TEXT,
                started_at INTEGER, duration_ms INTEGER, time_to_first_token_ms INTEGER,
                input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER,
                retry_count INTEGER, cancelled_by_user INTEGER, context_exceeded INTEGER,
                error_type TEXT, error_code TEXT, error_message TEXT
             );
             CREATE TABLE session(id TEXT, parent_id TEXT, directory TEXT, title TEXT, task_type TEXT);
             CREATE TABLE tool_usage(tool_name TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER);
             INSERT INTO session VALUES('s1', NULL, 'C:\\proj', 'zcode title', 'interactive');
             INSERT INTO model_usage VALUES('u1','s1','m-zcode','p1','zcode-agent','completed',
                1000,100,10,100,20,0,30,0,0,0,0,NULL,NULL,NULL);
             INSERT INTO tool_usage VALUES('Read','completed',1000,5);",
        )
        .unwrap();
    }

    fn make_dsh(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let sess = dir.join("sessions").join("proj").join("sess");
        fs::create_dir_all(&sess).unwrap();
        let frame = [
            r#"{"type":"session","version":4,"id":"session-d1","createdAt":2000,"cwd":"C:\\proj"}"#,
            r#"{"type":"session/title","time":2001,"data":{"title":"dsh title"}}"#,
            r#"{"type":"step/start","time":2100,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"assistant/message","time":2200,"data":{"turn":1,"step":1,"message":{"source":{"provider":"workbuddy","model":"m-dsh"}},"usage":{"inputTokens":10,"outputTokens":5,"cacheReadTokens":40}}}"#,
            r#"{"type":"tool/call","time":2150,"data":{"turn":1,"step":1,"callId":"c1","name":"read"}}"#,
            r#"{"type":"tool/result","time":2160,"data":{"turn":1,"step":1,"message":{"source":{"kind":"tool","callId":"c1"},"content":[{"type":"tool-result","toolCallId":"c1","isError":false}]}}}"#,
            r#"{"type":"turn/end","time":2200,"data":{"turn":1,"reason":{"kind":"completed"}}}"#,
        ]
        .join("\n")
            + "\n";
        fs::write(
            sess.join("session.jsonl.zstd"),
            zstd::stream::encode_all(frame.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        let index = dir.join("dsh-index.sqlite");
        let mut indexer = DshIndexer::new(dir.join("sessions"), index.clone());
        indexer.ensure_fresh(true).unwrap();
        (index, dir.join("zcode.sqlite"))
    }

    #[test]
    fn unions_and_filters_both_sources() {
        let dir = temp_dir("union");
        let (index, zcode) = make_dsh(&dir);
        make_zcode(&zcode);

        let all = open_query(&index, &zcode, SourceFilter::All).unwrap();
        let rows: Vec<(String, i64)> = all
            .prepare("SELECT source, COUNT(*) FROM model_usage GROUP BY source ORDER BY source")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, vec![("dsh".to_string(), 1), ("zcode".to_string(), 1)]);

        let ids: Vec<String> = all
            .prepare("SELECT id FROM model_usage ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(ids.iter().any(|s| s.starts_with("zc:")), "ids={ids:?}");
        assert!(ids.iter().any(|s| s.starts_with("dsh:")), "ids={ids:?}");

        let zc_only = open_query(&index, &zcode, SourceFilter::Zcode).unwrap();
        let n: i64 = zc_only
            .query_row("SELECT COUNT(*) FROM model_usage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let title: String = zc_only
            .query_row("SELECT title FROM session", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "zcode title");

        let dsh_only = open_query(&index, &zcode, SourceFilter::Dsh).unwrap();
        let n: i64 = dsh_only
            .query_row("SELECT COUNT(*) FROM model_usage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let (input, output, read): (i64, i64, i64) = dsh_only
            .query_row(
                "SELECT input_tokens, output_tokens, cache_read_input_tokens FROM model_usage",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((input, output, read), (50, 5, 40));

        // zcode 库不存在时仍能查询 DSH，且不报错
        let no_zc = open_query(&index, &dir.join("missing.sqlite"), SourceFilter::All).unwrap();
        let rows: Vec<(String, i64)> = no_zc
            .prepare("SELECT source, COUNT(*) FROM model_usage GROUP BY source")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, vec![("dsh".to_string(), 1)]);

        // 写入 Codex 索引行并验证 All 与 SourceFilter::Codex 筛选
        {
            let idx_conn = Connection::open(&index).unwrap();
            crate::codex::ensure_tables(&idx_conn).unwrap();
            idx_conn
                .execute_batch(
                    "INSERT INTO codex_session VALUES('s-cx', NULL, 'C:\\proj', 'codex title', 'interactive');
                     INSERT INTO codex_model_usage VALUES('u-cx','/f','s-cx','gpt-5.6-luna','openai','main','completed',
                        3000,500,NULL,200,40,10,150,0,0,0,0,NULL,NULL,NULL);
                     INSERT INTO codex_tool_usage VALUES('/f','s-cx','exec','completed',3000,12);",
                )
                .unwrap();
        }
        let cx_only = open_query(&index, &zcode, SourceFilter::Codex).unwrap();
        let cx_cnt: i64 = cx_only
            .query_row("SELECT COUNT(*) FROM model_usage WHERE source = 'codex'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cx_cnt, 1);
        let cx_prov: String = cx_only
            .query_row("SELECT provider_id FROM model_usage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cx_prov, "cx:openai");

        let all_with_cx = open_query(&index, &zcode, SourceFilter::All).unwrap();
        let all_sources: Vec<(String, i64)> = all_with_cx
            .prepare("SELECT source, COUNT(*) FROM model_usage GROUP BY source ORDER BY source")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            all_sources,
            vec![
                ("codex".to_string(), 1),
                ("dsh".to_string(), 1),
                ("zcode".to_string(), 1),
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_query_surfaces_running_errors_tools_and_filters() {
        let dir = temp_dir("idx-req-log");
        let index = dir.join("dsh-index.sqlite");
        let pricing = dir.join("pricing.json");
        let now = crate::queries::now_ms();

        {
            let conn = Connection::open(&index).unwrap();
            crate::zcode_live::ensure_tables(&conn).unwrap();
            crate::claude::ensure_tables(&conn).unwrap();
            conn.execute_batch(&format!(
                "INSERT INTO zcode_live_session VALUES('s-done', NULL, 'C:\\\\projA', 'Finished task', 'interactive');
                 INSERT INTO zcode_live_model_usage VALUES('u1','s-done','model-a','p1','main','completed',
                    {},5000,1200,1000,200,80,700,0,0,0,0,NULL,NULL,NULL);
                 INSERT INTO zcode_live_model_usage VALUES('u2','s-done','model-a','p1','main','error',
                    {},3000,NULL,0,0,0,0,0,1,0,0,'timeout','504','stream idle timeout');
                 INSERT INTO zcode_live_tool_usage VALUES(1,'s-done','read_file','completed',{},40);
                 INSERT INTO zcode_live_tool_usage VALUES(2,'s-done','read_file','completed',{},60);
                 INSERT INTO zcode_live_tool_usage VALUES(3,'s-done','run_command','error',{},250);

                 INSERT INTO claude_session(id,raw_id,parent_id,directory,title,task_type,origin,agent,time_created,time_updated)
                    VALUES('s-live','s-live',NULL,'C:\\\\projB','Live Claude chat','interactive','code','main',{},{});
                 INSERT INTO claude_api_request VALUES('req-live-1','s-live',{},'claude-opus-5-5');",
                now - 120_000,
                now - 60_000,
                now - 119_500,
                now - 119_000,
                now - 118_500,
                now - 30_000,
                now - 10_000,
                now - 10_000,
            ))
            .unwrap();
        }

        let conn = open_index_query(&index, SourceFilter::All).unwrap();
        let range = crate::types::Range::default();
        let all = crate::queries::get_request_log_filtered(
            &conn,
            &range,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &crate::types::RequestLogFilters::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(all.total, 2);
        // 正在运行的 Claude 合成会话应排在第一位
        assert_eq!(all.groups[0].session_id, "cc:s-live");
        assert_eq!(all.groups[0].requests[0].status, "running");

        // 已完成会话保留了 error 行且步骤 #1 正确归属了工具摘要
        let done = &all.groups[1];
        assert_eq!(done.session_id, "zc:s-done");
        assert_eq!(done.requests.len(), 2);
        assert_eq!(done.requests[0].seq, 1);
        assert_eq!(done.requests[1].seq, 2);
        assert_eq!(done.requests[0].reasoning_tokens, 80);
        assert_eq!(done.requests[0].tools.len(), 2);
        assert_eq!(done.requests[0].tools[0].name, "run_command"); // 含错误的工具排在最前
        assert_eq!(done.requests[0].tools[0].errors, 1);
        assert_eq!(done.requests[0].tools[1].name, "read_file");
        assert_eq!(done.requests[0].tools[1].count, 2);
        assert_eq!(done.requests[1].status, "error");
        assert_eq!(done.requests[1].error_message.as_deref(), Some("stream idle timeout"));

        // 按状态 error 筛选只返回含错会话的 error 行
        let errs = crate::queries::get_request_log_filtered(
            &conn,
            &range,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &crate::types::RequestLogFilters {
                status: Some("error".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(errs.total, 1);
        assert_eq!(errs.groups[0].requests.len(), 1);
        assert_eq!(errs.groups[0].requests[0].status, "error");
        // 按状态筛选只命中第 2 步，真实步骤序号仍保留为 #02 而非重排为 #01
        assert_eq!(errs.groups[0].requests[0].seq, 2);

        // 按 search 筛选匹配 error_message
        let searched = crate::queries::get_request_log_filtered(
            &conn,
            &range,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &crate::types::RequestLogFilters {
                search: Some("idle timeout".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(searched.total, 1);
        assert_eq!(searched.groups[0].session_id, "zc:s-done");

        // 精确多模型匹配（含大小写不敏感）：不串型、且能命中 Claude 在途行
        let by_models = crate::queries::get_request_log_filtered(
            &conn,
            &range,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &crate::types::RequestLogFilters {
                models: Some(vec!["MODEL-A".into(), "claude-opus-5-5".into()]),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(by_models.total, 2);

        // 精确供应商匹配：zc:p1 只命中 zcode 会话，过滤掉 Claude 在途
        let by_provider = crate::queries::get_request_log_filtered(
            &conn,
            &range,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &crate::types::RequestLogFilters {
                providers: Some(vec!["zc:p1".into()]),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(by_provider.total, 1);
        assert_eq!(by_provider.groups[0].session_id, "zc:s-done");
        assert_eq!(by_provider.groups[0].requests.len(), 2);

        // 窄时间窗只命中 u1，排除 u2 与 Claude 在途
        let narrow = crate::types::Range {
            from: Some(now - 130_000),
            to: Some(now - 90_000),
        };
        let by_window = crate::queries::get_request_log_filtered(
            &conn,
            &narrow,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &crate::types::RequestLogFilters::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(by_window.total, 1);
        assert_eq!(by_window.groups[0].requests.len(), 1);
        assert_eq!(by_window.groups[0].requests[0].id, "zc:u1");

        // 窄时间窗只命中第 2 步 u2，验证时间窗下钻后仍保留真实序号 #02
        let narrow_u2 = crate::types::Range {
            from: Some(now - 80_000),
            to: Some(now - 40_000),
        };
        let by_window_u2 = crate::queries::get_request_log_filtered(
            &conn,
            &narrow_u2,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &crate::types::RequestLogFilters::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(by_window_u2.total, 1);
        assert_eq!(by_window_u2.groups[0].requests.len(), 1);
        assert_eq!(by_window_u2.groups[0].requests[0].id, "zc:u2");
        assert_eq!(by_window_u2.groups[0].requests[0].seq, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cross_agent_delegation_three_scope_views_and_existence_guard() {
        let dir = temp_dir("cross-agent");
        let index = dir.join("dsh-index.sqlite");
        let pricing = dir.join("pricing.json");
        let now = crate::queries::now_ms();

        {
            let conn = Connection::open(&index).unwrap();
            crate::dsh::ensure_tables(&conn).unwrap();
            crate::antigravity::ensure_tables(&conn).unwrap();
            crate::delegations::ensure_tables(&conn).unwrap();
            conn.execute_batch(&format!(
                "INSERT INTO antigravity_session(id,parent_id,directory,title,task_type,time_created,time_updated)
                    VALUES('ag-root', NULL, 'C:\\\\proj', '黑管儿天师重制', 'interactive', {}, {});
                 INSERT INTO antigravity_model_usage(id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,duration_ms,time_to_first_token_ms,input_tokens,output_tokens,reasoning_tokens,cache_read_input_tokens,cache_creation_input_tokens,retry_count,cancelled_by_user,context_exceeded)
                    VALUES('ag-u1','ag-root',1,1,'gemini-4-neon','google-gemini','main','completed',{},{},4000,1200,1000,200,50,800,0,0,0,0);

                 INSERT INTO dsh_session(id,raw_id,parent_id,directory,title,task_type,origin,agent,time_created,time_updated)
                    VALUES('dsh-w1','session-dsh-w1',NULL,'C:\\\\proj','[worker:voice-act·黑管儿天师]','interactive',NULL,'dsh-worker:voice-act',{},{}),
                          ('dsh-orphan','session-dsh-orphan',NULL,'C:\\\\proj','[worker:diag·孤儿测试]','interactive',NULL,'dsh-worker:diag',{},{});
                 INSERT INTO dsh_model_usage(id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,duration_ms,time_to_first_token_ms,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens)
                    VALUES('dsh-u1','dsh-w1',1,1,'deepseek-v4.1-flash','workbuddy','dsh-worker:voice-act','completed',{},{},2000,500,500,100,400,0),
                          ('dsh-u2','dsh-orphan',1,1,'deepseek-v4.1-flash','workbuddy','dsh-worker:diag','completed',{},{},1500,400,300,80,200,0);

                 INSERT INTO cross_agent_links(child_key,child_source,child_session_id,parent_key,parent_source,parent_session_id,parent_root_key,parent_root_session_id,framework,role,task_label,created_at)
                    VALUES('dsh:dsh-w1','dsh','dsh-w1','ag:ag-root','antigravity','ag-root','ag:ag-root','ag-root','dsh-worker','dsh-worker:voice-act','[worker:voice-act·黑管儿天师]',{}),
                          ('dsh:dsh-orphan','dsh','dsh-orphan','ag:missing-parent','antigravity','missing-parent','ag:missing-parent','missing-parent','dsh-worker','dsh-worker:diag','[worker:diag·孤儿测试]',{});",
                now - 60_000, now - 10_000,
                now - 55_000, now - 51_000,
                now - 50_000, now - 40_000,
                now - 30_000, now - 20_000,
                now - 48_000, now - 46_000,
                now - 28_000, now - 26_500,
                now - 50_000,
                now - 30_000,
            )).unwrap();
        }

        let range = crate::types::Range::default();
        let filters = crate::types::RequestLogFilters::default();

        // 1) 「全部」视图：dsh-w1 挂入 ag-root（保留 source=dsh），dsh-orphan 因父不在库守卫退回独立组
        let conn_all = open_index_query(&index, SourceFilter::All).unwrap();
        let all_res = crate::queries::get_request_log_filtered(&conn_all, &range, 1, 15, &pricing, crate::types::DataScope::All, &filters, None, None).unwrap();
        assert_eq!(all_res.total, 2);
        let ag_grp = all_res.groups.iter().find(|g| g.session_id == "ag:ag-root").unwrap();
        assert_eq!(ag_grp.requests.len(), 2);
        assert_eq!(ag_grp.collab_sources, vec!["antigravity", "dsh"]);
        assert!(ag_grp.delegated_children.is_empty());
        let dsh_row = ag_grp.requests.iter().find(|r| r.source == "dsh").unwrap();
        assert_eq!(dsh_row.task_type.as_deref(), Some("subagent_child"));
        assert_eq!(dsh_row.delegation_role.as_deref(), Some("dsh-worker:voice-act"));
        let orphan_grp = all_res.groups.iter().find(|g| g.session_id == "dsh:dsh-orphan").unwrap();
        assert_eq!(orphan_grp.collab_sources, vec!["antigravity", "dsh"]);
        assert_eq!(orphan_grp.delegated_from.as_ref().unwrap().source, "antigravity");

        // 2) 「仅 DSH」视图：完整保留 dsh-w1，双点保持 ["antigravity", "dsh"]，带 delegatedFrom + 父标题
        let conn_dsh = open_index_query(&index, SourceFilter::Dsh).unwrap();
        let dsh_res = crate::queries::get_request_log_filtered(&conn_dsh, &range, 1, 15, &pricing, crate::types::DataScope::All, &filters, None, None).unwrap();
        assert_eq!(dsh_res.total, 2);
        let w1 = dsh_res.groups.iter().find(|g| g.session_id == "dsh:dsh-w1").unwrap();
        assert_eq!(w1.collab_sources, vec!["antigravity", "dsh"]);
        let from = w1.delegated_from.as_ref().unwrap();
        assert_eq!(from.source, "antigravity");
        assert_eq!(from.session_id, "ag:ag-root");
        assert_eq!(from.title.as_deref(), Some("黑管儿天师重制"));

        // 3) 「仅 Antigravity」视图：仅含 1 条 AG 请求（0 混入 DSH），双点保持 ["antigravity", "dsh"]，带 delegatedChildren
        let conn_ag = open_index_query(&index, SourceFilter::Antigravity).unwrap();
        let ag_res = crate::queries::get_request_log_filtered(&conn_ag, &range, 1, 15, &pricing, crate::types::DataScope::All, &filters, None, None).unwrap();
        assert_eq!(ag_res.total, 1);
        let ag_only = &ag_res.groups[0];
        assert_eq!(ag_only.requests.len(), 1);
        assert_eq!(ag_only.requests[0].source, "antigravity");
        assert_eq!(ag_only.collab_sources, vec!["antigravity", "dsh"]);
        assert_eq!(ag_only.delegated_children.len(), 1);
        assert_eq!(ag_only.delegated_children[0].source, "dsh");
        assert_eq!(ag_only.delegated_children[0].sessions, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_subagent_delegation_end_to_end_across_all_three_views() {
        let dir = temp_dir("nested-cross-agent");
        let index = dir.join("dsh-index.sqlite");
        let jsonl = dir.join("delegations.jsonl");
        let pricing = dir.join("pricing.json");
        let now = crate::queries::now_ms();

        {
            let conn = Connection::open(&index).unwrap();
            crate::dsh::ensure_tables(&conn).unwrap();
            crate::antigravity::ensure_tables(&conn).unwrap();
            crate::delegations::ensure_tables(&conn).unwrap();
            conn.execute_batch(&format!(
                "INSERT INTO antigravity_session(id,parent_id,directory,title,task_type,time_created,time_updated)
                    VALUES('ag-root', NULL, 'C:\\\\proj', '根主对话标题', 'interactive', {t0}, {t5}),
                          ('ag-sub', 'ag-root', 'C:\\\\proj', '子智能体标题', 'subagent', {t1}, {t4});
                 INSERT INTO antigravity_model_usage(id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,duration_ms,time_to_first_token_ms,input_tokens,output_tokens,reasoning_tokens,cache_read_input_tokens,cache_creation_input_tokens,retry_count,cancelled_by_user,context_exceeded)
                    VALUES('ag-u1','ag-root',1,1,'gemini-4-neon','google-gemini','main','completed',{t1},{t2},4000,1000,1000,200,50,800,0,0,0,0),
                          ('ag-u2','ag-sub',1,1,'gemini-4-neon','google-gemini','research','completed',{t2},{t3},2000,600,500,100,20,400,0,0,0,0);

                 INSERT INTO dsh_session(id,raw_id,parent_id,directory,title,task_type,origin,agent,time_created,time_updated)
                    VALUES('dsh-w1','session-dsh-w1',NULL,'C:\\\\proj','[worker:explore·demo]','interactive',NULL,'dsh-worker:explore',{t3},{t4});
                 INSERT INTO dsh_model_usage(id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,duration_ms,time_to_first_token_ms,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens)
                    VALUES('dsh-u1','dsh-w1',1,1,'deepseek-v4.1-flash','workbuddy','dsh-worker:explore','completed',{t3},{t4},2000,500,500,100,400,0);
                 INSERT INTO dsh_worker_runs(session_id,has_receipt,ok,exit_code,failure_kind,error_message,started_at,ended_at,elapsed_ms,preset)
                    VALUES('dsh-w1',1,0,1,'exit_error','lint failed',{t3},{t4},2000,'explore');",
                t0 = now - 60_000,
                t1 = now - 55_000,
                t2 = now - 50_000,
                t3 = now - 40_000,
                t4 = now - 30_000,
                t5 = now - 10_000,
            ))
            .unwrap();
        }

        // Hook 仅提供子会话 ag-sub（不含 rootConversationId）
        fs::write(
            &jsonl,
            format!(
                r#"{{"v":1,"createdAt":{},"framework":"dsh-worker","role":"dsh-worker:explore","taskLabel":"[worker:explore·demo]","parent":{{"source":"antigravity","sessionId":"ag-sub","rootSessionId":"ag-sub"}},"child":{{"source":"dsh","sessionId":"dsh-w1"}}}}"#,
                now - 40_000
            ),
        )
        .unwrap();
        let mut store = crate::delegations::DelegationStore::new(jsonl, index.clone());
        let snap = store.ensure_fresh_with_versions(&[1]).unwrap();
        assert_eq!(snap.get_by_child("dsh:dsh-w1").unwrap().parent_root_key, "ag:ag-root");

        let range = crate::types::Range::default();
        let collab_filters = crate::types::RequestLogFilters {
            collab_only: Some(true),
            ..Default::default()
        };

        // 1) 「全部」视图 + collab_only：ag:ag-root 完整含主+子+DSH 3 条请求、多源圆点与 worker 失败汇总
        let conn_all = open_index_query(&index, SourceFilter::All).unwrap();
        let all_res = crate::queries::get_request_log_filtered(
            &conn_all,
            &range,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &collab_filters,
            None,
            None,
        )
        .unwrap();
        assert_eq!(all_res.total, 1);
        let root_grp = &all_res.groups[0];
        assert_eq!(root_grp.session_id, "ag:ag-root");
        assert_eq!(root_grp.requests.len(), 3);
        assert_eq!(root_grp.collab_sources, vec!["antigravity", "dsh"]);
        assert_eq!(root_grp.worker_summary.as_ref().unwrap().failed_runs, 1);

        // 2) 「仅 Antigravity」单源视图：仍带多源圆点、delegatedChildren 与子 worker 失败汇总
        let conn_ag = open_index_query(&index, SourceFilter::Antigravity).unwrap();
        let ag_res = crate::queries::get_request_log_filtered(
            &conn_ag,
            &range,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &collab_filters,
            None,
            None,
        )
        .unwrap();
        assert_eq!(ag_res.total, 1);
        let ag_grp = &ag_res.groups[0];
        assert_eq!(ag_grp.session_id, "ag:ag-root");
        assert_eq!(ag_grp.collab_sources, vec!["antigravity", "dsh"]);
        assert_eq!(ag_grp.delegated_children.len(), 1);
        assert_eq!(ag_grp.worker_summary.as_ref().unwrap().failed_runs, 1);

        // 3) 「仅 DSH」单源视图：delegated_from 指向顶层主对话 ag:ag-root 与其标题（而非子会话 ag:ag-sub）
        let conn_dsh = open_index_query(&index, SourceFilter::Dsh).unwrap();
        let dsh_res = crate::queries::get_request_log_filtered(
            &conn_dsh,
            &range,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &collab_filters,
            None,
            None,
        )
        .unwrap();
        assert_eq!(dsh_res.total, 1);
        let from = dsh_res.groups[0].delegated_from.as_ref().unwrap();
        assert_eq!(from.session_id, "ag:ag-root");
        assert_eq!(from.title.as_deref(), Some("根主对话标题"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_failure_summary_and_outcomes_stay_separate_across_three_views() {
        let dir = temp_dir("worker-outcomes");
        let index = dir.join("dsh-index.sqlite");
        let pricing = dir.join("pricing.json");
        let now = crate::queries::now_ms();

        {
            let conn = Connection::open(&index).unwrap();
            crate::dsh::ensure_tables(&conn).unwrap();
            crate::antigravity::ensure_tables(&conn).unwrap();
            crate::delegations::ensure_tables(&conn).unwrap();
            conn.execute_batch(&format!(
                "INSERT INTO antigravity_session(id,parent_id,directory,title,task_type,time_created,time_updated)
                    VALUES('root1', NULL, 'C:\\proj', '主调研对话', 'interactive', {now}-600000, {now}-10000);
                 INSERT INTO antigravity_model_usage(id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,duration_ms,time_to_first_token_ms,input_tokens,output_tokens,reasoning_tokens,cache_read_input_tokens,cache_creation_input_tokens,retry_count,cancelled_by_user,context_exceeded,error_type,error_code,error_message)
                    VALUES('ag-ok','root1',1,1,'gemini-4-neon','google-gemini','main','completed',{now}-500000,{now}-496000,4000,1200,1000,200,50,800,0,0,0,0,NULL,NULL,NULL),
                          ('ag-err','root1',1,2,'gemini-4-neon','google-gemini','main','error',{now}-200000,{now}-196000,4000,NULL,0,0,0,0,0,0,0,0,'rate_limit','429','RESOURCE_EXHAUSTED');

                 INSERT INTO dsh_session(id,raw_id,parent_id,directory,title,task_type,origin,agent,time_created,time_updated)
                    VALUES('w-tool','session-w-tool',NULL,'C:\\proj','[worker:t1]','interactive',NULL,'dsh-worker:t',{now}-590000,{now}-230000),
                          ('w-crash','session-w-crash',NULL,'C:\\proj','[worker:t2]','interactive',NULL,'dsh-worker:t',{now}-180000,{now}-170000),
                          ('w-ok','session-w-ok',NULL,'C:\\proj','[worker:t3]','interactive',NULL,'dsh-worker:t',{now}-100000,{now}-90000);
                 INSERT INTO dsh_model_usage(id,session_id,turn,step,model_id,provider_id,agent,status,started_at,completed_at,duration_ms,time_to_first_token_ms,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens)
                    VALUES('m-w1','w-tool',1,1,'deepseek-v4.1-flash','workbuddy','dsh-worker:t','completed',{now}-590000,{now}-588000,2000,500,500,100,400,0),
                          ('m-w2a','w-crash',1,1,'deepseek-v4.1-flash','workbuddy','dsh-worker:t','completed',{now}-180000,{now}-178000,2000,500,500,100,400,0),
                          ('m-w2b','w-crash',1,2,'deepseek-v4.1-flash','workbuddy','dsh-worker:t','error',{now}-172000,{now}-170000,2000,NULL,0,0,0,0),
                          ('m-w3','w-ok',1,1,'deepseek-v4.1-flash','workbuddy','dsh-worker:t','completed',{now}-100000,{now}-98000,2000,500,500,100,400,0);
                 UPDATE dsh_model_usage SET error_type='worker_crash', error_code='3221226505', error_message='crash' WHERE id='m-w2b';
                 INSERT INTO antigravity_tool_usage(id,session_id,tool_call_id,tool_name,status,started_at,completed_at,duration_ms)
                    VALUES('ag-t-err','root1','ac1','read_file','error',{now}-490000,{now}-489000,1000),
                          ('ag-t-open','root1','ac2','pwsh','cancelled',{now}-480000,NULL,NULL),
                           ('ag-t-nodur','root1','ac3','read_file','error',{now}-470000,NULL,NULL);
                 INSERT INTO dsh_tool_usage(id,session_id,tool_call_id,tool_name,status,started_at,completed_at,duration_ms)
                    VALUES('t-w1','w-tool','c1','pwsh','error',{now}-588000,{now}-230000,120000),
                          ('t-w2-open','w-crash','c2','bash','cancelled',{now}-175000,NULL,NULL),
                           ('t-w2-nodur','w-crash','c3','pwsh','error',{now}-174000,NULL,NULL);

                 INSERT INTO dsh_worker_runs(session_id,has_receipt,ok,exit_code,failure_kind,error_message,started_at,ended_at,elapsed_ms)
                    VALUES('w-tool',1,0,124,'timeout','Timed out after 360s; process tree terminated cleanly',{now}-590000,{now}-230000,360000),
                          ('w-crash',1,0,3221226505,'crash','dsh exited with code 3221226505',{now}-180000,{now}-180000,180000),
                          ('w-ok',1,1,0,NULL,'',{now}-100000,{now}-40000,60000);

                 INSERT INTO cross_agent_links(child_key,child_source,child_session_id,parent_key,parent_source,parent_session_id,parent_root_key,parent_root_session_id,framework,role,task_label,created_at)
                    VALUES('dsh:w-tool','dsh','w-tool','ag:root1','antigravity','root1','ag:root1','root1','dsh-worker','dsh-worker:t','[worker:t1]',{now}-590000),
                          ('dsh:w-crash','dsh','w-crash','ag:root1','antigravity','root1','ag:root1','root1','dsh-worker','dsh-worker:t','[worker:t2]',{now}-180000),
                          ('dsh:w-ok','dsh','w-ok','ag:root1','antigravity','root1','ag:root1','root1','dsh-worker','dsh-worker:t','[worker:t3]',{now}-100000);"
            )).unwrap();
        }

        let range = crate::types::Range::default();
        let filters = crate::types::RequestLogFilters::default();

        // 1) 全部视图：主 Agent 自身模型报错 1 条，子 worker 失败 2 次（其中 w-tool 0 条模型报错也有失败明细）
        let conn_all = open_index_query(&index, SourceFilter::All).unwrap();
        let all_res = crate::queries::get_request_log_filtered(&conn_all, &range, 1, 15, &pricing, crate::types::DataScope::All, &filters, None, None).unwrap();
        let g = all_res.groups.iter().find(|g| g.session_id == "ag:root1").unwrap();
        let main_err = g.requests.iter().filter(|r| r.source == "antigravity" && r.status == "error").count();
        assert_eq!(main_err, 1, "主 Agent 自身模型报错保持 1 条");
        let ws = g.worker_summary.as_ref().expect("应有子 worker 汇总");
        assert_eq!(ws.total_runs, 3);
        assert_eq!(ws.failed_runs, 2);
        assert_eq!(ws.timeout_count, 1);
        assert_eq!(ws.crash_count, 1);
        assert_eq!(ws.child_model_errors, 1);
        let w_tool = g.worker_runs.iter().find(|w| w.session_id == "dsh:w-tool").unwrap();
        assert!(!w_tool.ok);
        assert_eq!(w_tool.failure_kind.as_deref(), Some("timeout"));

        let eb = g.error_breakdown.as_ref().expect("应有主/子报错类型构成");
        assert_eq!(eb.main_model_errors, 1);
        assert_eq!(eb.main_model_slices[0].key, "rate_limit");
        assert_eq!(eb.main_tool_errors, 2, "已返回失败但无耗时的工具计入；取消的未闭合工具不计入");
        assert_eq!(eb.main_tool_slices[0].key, "tool:read_file");
        assert_eq!(eb.main_tool_slices[0].count, 2);
        assert_eq!(eb.child_model_errors, 1);
        assert_eq!(eb.child_model_slices[0].key, "worker_crash");
        assert_eq!(eb.child_tool_errors, 2, "子侧已返回失败无耗时工具计入，取消未闭合不计入");
        assert_eq!(eb.child_tool_slices[0].key, "tool:pwsh");
        assert_eq!(eb.child_tool_slices[0].count, 2);
        assert_eq!(g.row_error_count, 5, "全部视图行内红点 = 主侧 1+2 + 失败 worker 2");

        // 2) 仅 Antigravity：不混入 DSH 请求行，但能看到派出的 2 次 worker 失败
        let conn_ag = open_index_query(&index, SourceFilter::Antigravity).unwrap();
        let ag_res = crate::queries::get_request_log_filtered(&conn_ag, &range, 1, 15, &pricing, crate::types::DataScope::All, &filters, None, None).unwrap();
        let ga = ag_res.groups.iter().find(|g| g.session_id == "ag:root1").unwrap();
        assert!(ga.requests.iter().all(|r| r.source == "antigravity"));
        assert_eq!(ga.worker_summary.as_ref().unwrap().failed_runs, 2);
        let eba = ga.error_breakdown.as_ref().expect("单源 AG 也应有完整主/子报错构成");
        assert_eq!(eba.main_model_errors, 1);
        assert_eq!(eba.main_tool_errors, 2);
        assert_eq!(ga.row_error_count, 3, "单源 AG 视图只计主侧报错，外部 DSH worker 归属提示不计入行内红点");
        assert_eq!(eba.child_model_errors, 1, "单源 AG 子模型报错仍从 DSH 物理表精确统计");
        assert_eq!(eba.child_tool_errors, 2, "单源 AG 子工具报错仍从 DSH 物理表精确统计（含无耗时失败工具）");

        // 3) 仅 DSH：worker 自身组带上自身结果，供单源列表直接显示该 worker 失败徽标
        let conn_dsh = open_index_query(&index, SourceFilter::Dsh).unwrap();
        let dsh_res = crate::queries::get_request_log_filtered(&conn_dsh, &range, 1, 15, &pricing, crate::types::DataScope::All, &filters, None, None).unwrap();
        let gw = dsh_res.groups.iter().find(|g| g.session_id == "dsh:w-tool").unwrap();
        let own = gw.worker_runs.iter().find(|w| w.session_id == "dsh:w-tool").expect("DSH 组应有自身 outcome");
        assert!(!own.ok);
        assert!(gw.worker_summary.is_none(), "无子 worker 时 worker_summary 应为空");
        let ebw = gw.error_breakdown.as_ref().expect("worker 自身组也应有报错构成");
        assert_eq!(ebw.main_model_errors, 0);
        assert_eq!(ebw.main_tool_errors, 1, "DSH 组自身的 pwsh 工具报错归到该组主智能体工具报错");
        assert_eq!(gw.row_error_count, 1, "DSH worker 自身组行内红点包含自身工具报错且不重复加失败次数");
        assert_eq!(ebw.child_model_errors, 0);
        assert_eq!(ebw.child_tool_errors, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn expected_nonzero_tools_are_separate_from_error_counts() {
        let dir = temp_dir("expected-nonzero-tools");
        let index = dir.join("dsh-index.sqlite");
        let pricing = dir.join("pricing.json");
        let now = crate::queries::now_ms();
        {
            let conn = Connection::open(&index).unwrap();
            crate::codex::ensure_tables(&conn).unwrap();
            conn.execute_batch(&format!(
                "INSERT INTO codex_session(id,parent_id,directory,title,task_type)
                    VALUES('root', NULL, 'C:\\proj', 'Codex 主会话', 'interactive'),
                          ('child', 'root', 'C:\\proj', 'Codex 子会话', 'subagent_child'),
                          ('root2', NULL, 'C:\\proj', '只有非零退出的会话', 'interactive');
                 INSERT INTO codex_model_usage(
                    id,file_path,session_id,model_id,provider_id,agent,status,started_at,duration_ms,
                    time_to_first_token_ms,input_tokens,output_tokens,reasoning_tokens,
                    cache_read_input_tokens,cache_creation_input_tokens,retry_count,
                    cancelled_by_user,context_exceeded,error_type,error_code,error_message)
                    VALUES('m-root','f','root','gpt-5.2-codex','openai','main','completed',{now}-10000,1000,100,100,20,0,0,0,0,0,0,NULL,NULL,NULL),
                          ('m-child','f','child','gpt-5.2-codex','openai','subagent','completed',{now}-4000,1000,100,100,20,0,0,0,0,0,0,NULL,NULL,NULL),
                          ('m-root2','f','root2','gpt-5.2-codex','openai','main','completed',{now}-5000,1000,100,100,20,0,0,0,0,0,0,NULL,NULL,NULL);
                 INSERT INTO codex_tool_usage(file_path,session_id,tool_name,status,started_at,duration_ms)
                    VALUES('f','root','exec_command','expected_nonzero',{now}-9000,10),
                          ('f','root','exec_command','expected_nonzero',{now}-8000,10),
                          ('f','root','exec_command','error',{now}-7000,10),
                          ('f','child','exec_command','expected_nonzero',{now}-3500,10),
                          ('f','root2','exec_command','expected_nonzero',{now}-4500,10);"
            )).unwrap();
        }

        let conn = open_index_query(&index, SourceFilter::Codex).unwrap();
        let range = crate::types::Range::default();
        let filters = crate::types::RequestLogFilters::default();
        let res = crate::queries::get_request_log_filtered(
            &conn,
            &range,
            1,
            15,
            &pricing,
            crate::types::DataScope::All,
            &filters,
            None,
            None,
        )
        .unwrap();

        let g = res
            .groups
            .iter()
            .find(|g| g.session_id == "cx:root")
            .expect("应有 Codex 主会话");
        assert_eq!(g.row_error_count, 1, "真实工具错误仍进入红点");
        assert_eq!(g.row_expected_nonzero_count, 3, "主侧 2 + 子侧 1 预期非零退出");
        let eb = g.error_breakdown.as_ref().expect("有真实错误与非零退出应有构成");
        assert_eq!(eb.main_tool_errors, 1);
        assert_eq!(eb.main_expected_nonzero, 2);
        assert_eq!(eb.main_expected_nonzero_slices[0].key, "tool:exec_command");
        assert_eq!(eb.main_expected_nonzero_slices[0].count, 2);
        assert_eq!(eb.child_tool_errors, 0);
        assert_eq!(eb.child_expected_nonzero, 1);
        assert_eq!(eb.child_expected_nonzero_slices[0].key, "tool:exec_command");
        assert_eq!(eb.child_expected_nonzero_slices[0].count, 1);

        let g2 = res
            .groups
            .iter()
            .find(|g| g.session_id == "cx:root2")
            .expect("应有只有预期非零退出的会话");
        assert_eq!(g2.row_error_count, 0, "预期非零退出不能点亮红点");
        assert_eq!(g2.row_expected_nonzero_count, 1);
        let eb2 = g2.error_breakdown.as_ref().expect("只有预期非零退出也应保留构成");
        assert_eq!(eb2.main_tool_errors, 0);
        assert_eq!(eb2.main_expected_nonzero, 1);

        let stats_conn = open_query(&index, &dir.join("zcode.sqlite"), SourceFilter::Codex).unwrap();
        let stats = crate::queries::get_tool_stats(&stats_conn, &range).unwrap();
        let cx = stats
            .iter()
            .find(|s| s.source == "codex" && s.tool_name == "exec_command")
            .expect("应有 Codex exec_command 工具统计");
        assert_eq!(cx.calls, 5);
        assert_eq!(cx.errors, 1, "工具错误率只计 status='error'，不把 expected_nonzero 算错");

        let _ = fs::remove_dir_all(&dir);
    }

    /// 真实数据冒烟：VACUUM INTO 只读快照生产库 → 跑真实 ~/.dsh 与真实 metrics.jsonl → 核对 8bc66c88 对话。
    /// 运行：cargo test --lib real_worker_failure_reconcile_smoke -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_worker_failure_reconcile_smoke() {
        let config_dir = dirs::config_dir().unwrap().join("io.github.laomushan.agents-dashboard");
        let src = crate::sources::dsh_index_path(&config_dir);
        assert!(src.exists(), "生产索引库不存在: {}", src.display());

        let dir = temp_dir("real-worker-smoke");
        let copy = dir.join("snapshot.sqlite");
        {
            let src_conn = Connection::open_with_flags(&src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            src_conn
                .execute("VACUUM INTO ?1", rusqlite::params![copy.to_string_lossy().to_string()])
                .unwrap();
        }

        let metrics_path = dirs::home_dir().unwrap().join("AgentTools/dsh-worker/metrics.jsonl");
        let mut indexer = crate::dsh::DshIndexer::new_multi(crate::dsh::default_sessions_roots(), copy.clone())
            .with_worker_metrics_path(Some(metrics_path));
        let st = indexer.force_refresh().unwrap();
        eprintln!(
            "index stats: sessions={} requests={} tools={} parsed={} last_err={:?}",
            st.sessions, st.requests, st.tools, st.parsed_files, st.last_error
        );

        let raw = Connection::open(&copy).unwrap();
        let (m_running, t_running, wr_fail, wr_ok): (i64, i64, i64, i64) = raw
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM dsh_model_usage WHERE status='running'),
                    (SELECT COUNT(*) FROM dsh_tool_usage WHERE status='running'),
                    (SELECT COUNT(*) FROM dsh_worker_runs WHERE ok=0),
                    (SELECT COUNT(*) FROM dsh_worker_runs WHERE ok=1)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        eprintln!(
            "after reconcile: running_model={m_running} running_tool={t_running} worker_fail={wr_fail} worker_ok={wr_ok}"
        );
        assert_eq!(m_running, 0, "死透的模型 running 应全部收口（当前无活跃 DSH 吐字）");
        assert_eq!(t_running, 0, "死透的工具 running 应全部收口");

        let range = crate::types::Range::default();
        let mut filters = crate::types::RequestLogFilters::default();
        filters.search = Some("抖音视频动效".to_string());
        let target = "ag:8bc66c88-154d-40d6-a34b-1b9524297a0a";

        let conn_all = open_index_query(&copy, SourceFilter::All).unwrap();
        let res_all = crate::queries::get_request_log_filtered(
            &conn_all, &range, 1, 15,
            &config_dir.join("pricing.json"),
            crate::types::DataScope::All, &filters, None, None,
        ).unwrap();
        let g = res_all.groups.iter().find(|g| g.session_id == target).expect("应找到目标主对话组");
        let main_err = g.requests.iter().filter(|r| r.source == "antigravity" && r.status == "error").count();
        let child_err = g.requests.iter().filter(|r| r.source != "antigravity" && r.status == "error").count();
        let ws = g.worker_summary.as_ref().unwrap();
        eprintln!(
            "ALL view: main_model_errors={main_err} child_model_errors={child_err} worker_summary={ws:?}"
        );
        assert_eq!(main_err, 1);
        assert_eq!(ws.failed_runs, 46);
        assert_eq!(ws.timeout_count, 34);
        assert_eq!(ws.crash_count, 2);
        assert_eq!(ws.no_receipt_count, 10);

        let conn_ag = open_index_query(&copy, SourceFilter::Antigravity).unwrap();
        let res_ag = crate::queries::get_request_log_filtered(
            &conn_ag, &range, 1, 15,
            &config_dir.join("pricing.json"),
            crate::types::DataScope::All, &filters, None, None,
        ).unwrap();
        let ga = res_ag.groups.iter().find(|g| g.session_id == target).expect("单源也应找到目标组");
        assert_eq!(ga.worker_summary.as_ref().unwrap().failed_runs, 46);
        assert!(ga.requests.iter().all(|r| r.source == "antigravity"));

        let _ = std::fs::remove_dir_all(&dir);
    }

}
