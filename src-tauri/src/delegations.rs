//! 通用跨 Agent 委托关系存储（只读消费 `delegations.jsonl` → `cross_agent_links` 表 + 内存快照）。
//!
//! 设计原则（双层解耦）：
//! 1. **账本独立**：各数据源的 Token/费用/速度/工具/错误统计始终按真实执行 `source` 分账；
//! 2. **拓扑跨源**：本模块记录「父 Agent 会话 → 外部子 Agent 会话」的协作关系，供「全部」视图下的
//!    请求日志父子挂载、实时运行态联动、根会话去重统计及单源视图的溯源标注使用；
//! 3. **零后台活动**：无后台线程、无文件 watcher，仅在 `ensure_fresh` 被显式调用时用 `(mtime, len)`
//!    指纹判定是否需要重载；文件无变化时零磁盘读取、零 SQLite 写入。

use crate::error::AppError;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// 默认协议文件路径：`%APPDATA%/io.github.laomushan.agents-dashboard/delegations.jsonl`
///（支持环境变量 `AGENTS_DASHBOARD_DELEGATIONS_FILE` 覆盖，方便测试与外部框架接入）。
pub fn default_delegations_path(config_dir: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("AGENTS_DASHBOARD_DELEGATIONS_FILE") {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    config_dir.join("delegations.jsonl")
}

/// 标准化数据源名称，返回规范 source ID 与对应会话命名空间前缀。
pub fn canonical_source_and_prefix(raw: &str) -> Option<(&'static str, &'static str)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "zcode" | "zc" => Some(("zcode", "zc:")),
        "codex" | "cx" => Some(("codex", "cx:")),
        "dsh" => Some(("dsh", "dsh:")),
        "claude" | "claude-code" | "cc" => Some(("claude", "cc:")),
        "antigravity" | "ag" => Some(("antigravity", "ag:")),
        "hermes" | "hm" => Some(("hermes", "hm:")),
        "mimo" | "mm" => Some(("mimo", "mm:")),
        _ => None,
    }
}

/// 规范化裸会话 ID（去来源特有前缀如 DSH 的 `session-` 或误带命名空间前缀）。
pub fn normalize_raw_session_id(source: &str, prefix: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    let no_ns = trimmed.strip_prefix(prefix).unwrap_or(trimmed);
    if source == "dsh" {
        no_ns.strip_prefix("session-").unwrap_or(no_ns).to_string()
    } else {
        no_ns.to_string()
    }
}

/// 固定数据源展示排序（与前端 `SOURCE_ORDER` 一致）。
pub fn source_sort_rank(source: &str) -> u8 {
    match source {
        "zcode" => 0,
        "codex" => 1,
        "dsh" => 2,
        "claude" => 3,
        "antigravity" => 4,
        "hermes" => 5,
        "mimo" => 6,
        _ => 7,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossAgentLink {
    /// 带命名空间前缀的子会话键（如 `dsh:<uuid>`）
    pub child_key: String,
    pub child_source: String,
    pub child_session_id: String,
    /// 带命名空间前缀的直接父会话键（如 `ag:<uuid>`）
    pub parent_key: String,
    pub parent_source: String,
    pub parent_session_id: String,
    /// 带命名空间前缀的根父会话键（多层嵌套时直接锚定顶层根会话）
    pub parent_root_key: String,
    pub parent_root_session_id: String,
    pub framework: Option<String>,
    pub role: Option<String>,
    pub task_label: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Default)]
pub struct DelegationSnapshot {
    pub version: u64,
    /// child_key -> CrossAgentLink
    pub by_child: HashMap<String, CrossAgentLink>,
    /// parent_root_key -> Vec<CrossAgentLink>
    pub by_parent_root: HashMap<String, Vec<CrossAgentLink>>,
}

impl DelegationSnapshot {
    pub fn is_empty(&self) -> bool {
        self.by_child.is_empty()
    }

    pub fn get_by_child(&self, child_key: &str) -> Option<&CrossAgentLink> {
        self.by_child.get(child_key)
    }

    #[allow(dead_code)]
    pub fn children_of(&self, parent_root_key: &str) -> Option<&[CrossAgentLink]> {
        self.by_parent_root.get(parent_root_key).map(Vec::as_slice)
    }

    pub fn has_collab_for_session(&self, session_key: &str) -> bool {
        self.by_parent_root.contains_key(session_key) || self.by_child.contains_key(session_key)
    }

    /// 给定某个协作根父会话，返回有序去重的参与源列表（主源在前，协作源按固定源序在后）。
    pub fn collab_sources_for_parent(&self, parent_root_key: &str) -> Vec<String> {
        let Some(children) = self.by_parent_root.get(parent_root_key) else {
            return Vec::new();
        };
        let Some(first) = children.first() else {
            return Vec::new();
        };
        let mut extras: BTreeSet<(u8, String)> = BTreeSet::new();
        for c in children {
            if c.child_source != first.parent_source {
                extras.insert((source_sort_rank(&c.child_source), c.child_source.clone()));
            }
        }
        if extras.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(1 + extras.len());
        out.push(first.parent_source.clone());
        for (_, s) in extras {
            out.push(s);
        }
        out
    }

    /// 给定子会话键，返回其所属协作对话的完整有序来源列表（与父对话圆点顺序完全一致）。
    #[allow(dead_code)]
    pub fn collab_sources_for_child(&self, child_key: &str) -> Vec<String> {
        let Some(link) = self.by_child.get(child_key) else {
            return Vec::new();
        };
        let full = self.collab_sources_for_parent(&link.parent_root_key);
        if !full.is_empty() {
            return full;
        }
        if link.parent_source != link.child_source {
            vec![link.parent_source.clone(), link.child_source.clone()]
        } else {
            Vec::new()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEndpoint {
    source: String,
    session_id: String,
    #[serde(default)]
    root_session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDelegationLine {
    #[serde(default)]
    created_at: Option<i64>,
    #[serde(default)]
    framework: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    task_label: Option<String>,
    parent: RawEndpoint,
    child: RawEndpoint,
}

/// 兜底创建 `cross_agent_links` 表（可与任意索引库共用）。
pub fn ensure_tables(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS cross_agent_links (
            child_key TEXT PRIMARY KEY,
            child_source TEXT NOT NULL,
            child_session_id TEXT NOT NULL,
            parent_key TEXT NOT NULL,
            parent_source TEXT NOT NULL,
            parent_session_id TEXT NOT NULL,
            parent_root_key TEXT NOT NULL,
            parent_root_session_id TEXT NOT NULL,
            framework TEXT,
            role TEXT,
            task_label TEXT,
            created_at INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS idx_cal_parent_root ON cross_agent_links(parent_root_key);",
    )?;
    Ok(())
}

/// 从 JSONL 文本解析有效跨源委托记录（按 child_key 去重，后写入覆盖前写入）。
pub fn parse_delegations_jsonl(text: &str) -> Vec<CrossAgentLink> {
    let mut by_child: HashMap<String, CrossAgentLink> = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Ok(raw) = serde_json::from_str::<RawDelegationLine>(trimmed) else {
            continue;
        };
        let Some((p_src, p_pfx)) = canonical_source_and_prefix(&raw.parent.source) else {
            continue;
        };
        let Some((c_src, c_pfx)) = canonical_source_and_prefix(&raw.child.source) else {
            continue;
        };
        let p_sid = normalize_raw_session_id(p_src, p_pfx, &raw.parent.session_id);
        let p_root_sid = raw
            .parent
            .root_session_id
            .as_deref()
            .map(|r| normalize_raw_session_id(p_src, p_pfx, r))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| p_sid.clone());
        let c_sid = normalize_raw_session_id(c_src, c_pfx, &raw.child.session_id);
        if p_sid.is_empty() || c_sid.is_empty() {
            continue;
        }
        let parent_key = format!("{p_pfx}{p_sid}");
        let parent_root_key = format!("{p_pfx}{p_root_sid}");
        let child_key = format!("{c_pfx}{c_sid}");
        if child_key == parent_key || child_key == parent_root_key {
            continue;
        }
        let link = CrossAgentLink {
            child_key: child_key.clone(),
            child_source: c_src.to_string(),
            child_session_id: c_sid,
            parent_key,
            parent_source: p_src.to_string(),
            parent_session_id: p_sid,
            parent_root_key,
            parent_root_session_id: p_root_sid,
            framework: raw
                .framework
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            role: raw
                .role
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            task_label: raw
                .task_label
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            created_at: raw.created_at.unwrap_or(0),
        };
        by_child.insert(child_key, link);
    }
    let mut out: Vec<CrossAgentLink> = by_child.into_values().collect();
    out.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.child_key.cmp(&b.child_key))
    });
    out
}

fn build_snapshot(version: u64, links: Vec<CrossAgentLink>) -> DelegationSnapshot {
    let mut by_child: HashMap<String, CrossAgentLink> = HashMap::with_capacity(links.len());
    let mut by_parent_root: HashMap<String, Vec<CrossAgentLink>> = HashMap::new();
    for link in links {
        by_parent_root
            .entry(link.parent_root_key.clone())
            .or_default()
            .push(link.clone());
        by_child.insert(link.child_key.clone(), link);
    }
    DelegationSnapshot {
        version,
        by_child,
        by_parent_root,
    }
}

/// 按规范数据源名映射到索引库中对应的原生会话表名（用于沿 `parent_id` 链归并嵌套子智能体到顶层根会话）。
fn source_session_table(source: &str) -> Option<&'static str> {
    match source {
        "zcode" => Some("zcode_live_session"),
        "codex" => Some("codex_session"),
        "dsh" => Some("dsh_session"),
        "claude" => Some("claude_session"),
        "antigravity" => Some("antigravity_session"),
        "hermes" => Some("hermes_session"),
        "mimo" => Some("mimo_session"),
        _ => None,
    }
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        != 0
}

/// 利用索引库各源 `*_session`（及 `bench_session`）中的 `parent_id` 链，将 `parent_root_key`
/// 从子智能体会话 ID 规范化为真正的顶层根会话 ID（同时保留原始 `parent_key` 以便追溯直连调用者）。
/// 典型场景：Antigravity Hook 仅提供当前子智能体 `conversationId` 而不含 `rootConversationId`，
/// 或多层嵌套子智能体派发外部 worker 时，`delegations.jsonl` 写入的 `parent.rootSessionId` 实为子会话 ID。
pub fn resolve_parent_roots_in_db(
    conn: &Connection,
    raw_links: &[CrossAgentLink],
) -> Vec<CrossAgentLink> {
    if raw_links.is_empty() {
        return Vec::new();
    }

    let has_bench = table_exists(conn, "bench_session");
    let mut table_cache: HashMap<&'static str, bool> = HashMap::new();
    // (source, raw_sid) -> Option<direct_parent_raw_sid>
    let mut direct_parent_cache: HashMap<(String, String), Option<String>> = HashMap::new();
    // (source, start_raw_sid) -> top_root_raw_sid
    let mut top_root_cache: HashMap<(String, String), String> = HashMap::new();

    let mut out = Vec::with_capacity(raw_links.len());
    for link in raw_links {
        let mut resolved = link.clone();
        let Some((_, p_pfx)) = canonical_source_and_prefix(&link.parent_source) else {
            out.push(resolved);
            continue;
        };
        let Some(tbl) = source_session_table(&link.parent_source) else {
            out.push(resolved);
            continue;
        };
        let has_native = *table_cache
            .entry(tbl)
            .or_insert_with(|| table_exists(conn, tbl));
        if !has_native && !has_bench {
            out.push(resolved);
            continue;
        }

        let start_sid = link.parent_root_session_id.clone();
        let cache_key = (link.parent_source.clone(), start_sid.clone());
        let top_sid = if let Some(cached) = top_root_cache.get(&cache_key) {
            cached.clone()
        } else {
            let mut cur = start_sid.clone();
            let mut visited: HashSet<String> = HashSet::new();
            visited.insert(cur.clone());
            for _ in 0..16 {
                let dk = (link.parent_source.clone(), cur.clone());
                let next_parent = if let Some(p) = direct_parent_cache.get(&dk) {
                    p.clone()
                } else {
                    let mut found: Option<String> = None;
                    if has_native {
                        let sql = format!("SELECT parent_id FROM {tbl} WHERE id = ?1 LIMIT 1");
                        if let Ok(Some(Some(p))) = conn
                            .query_row(&sql, [&cur], |r| r.get::<_, Option<String>>(0))
                            .optional()
                        {
                            let p_norm = p.trim().strip_prefix(p_pfx).unwrap_or(p.trim());
                            if !p_norm.is_empty() && p_norm != cur {
                                found = Some(p_norm.to_string());
                            }
                        }
                    }
                    if found.is_none() && has_bench {
                        if let Ok(Some(Some(p))) = conn
                            .query_row(
                                "SELECT parent_id FROM bench_session WHERE target_source = ?1 AND id = ?2 LIMIT 1",
                                params![&link.parent_source, &cur],
                                |r| r.get::<_, Option<String>>(0),
                            )
                            .optional()
                        {
                            let p_norm = p.trim().strip_prefix(p_pfx).unwrap_or(p.trim());
                            if !p_norm.is_empty() && p_norm != cur {
                                found = Some(p_norm.to_string());
                            }
                        }
                    }
                    direct_parent_cache.insert(dk, found.clone());
                    found
                };

                let Some(parent_sid) = next_parent else {
                    break;
                };
                if !visited.insert(parent_sid.clone()) {
                    break;
                }
                cur = parent_sid;
            }
            top_root_cache.insert(cache_key, cur.clone());
            cur
        };

        if top_sid != resolved.parent_root_session_id {
            let new_root_key = format!("{p_pfx}{top_sid}");
            if new_root_key != resolved.child_key {
                resolved.parent_root_session_id = top_sid;
                resolved.parent_root_key = new_root_key;
            }
        }
        out.push(resolved);
    }
    out
}

/// 轻量只读消费器：按 `(mtime, len)` 指纹与源会话版本懒刷新，无后台线程。
pub struct DelegationStore {
    jsonl_path: PathBuf,
    index_path: PathBuf,
    last_stamp: Option<(Option<SystemTime>, u64)>,
    last_source_versions: Vec<u64>,
    raw_links: Vec<CrossAgentLink>,
    resolved_links: Vec<CrossAgentLink>,
    initialized: bool,
    version: u64,
    snapshot: Arc<DelegationSnapshot>,
}

impl DelegationStore {
    pub fn new(jsonl_path: PathBuf, index_path: PathBuf) -> Self {
        DelegationStore {
            jsonl_path,
            index_path,
            last_stamp: None,
            last_source_versions: Vec::new(),
            raw_links: Vec::new(),
            resolved_links: Vec::new(),
            initialized: false,
            version: 1,
            snapshot: Arc::new(DelegationSnapshot {
                version: 1,
                ..Default::default()
            }),
        }
    }

    pub fn snapshot(&self) -> Arc<DelegationSnapshot> {
        Arc::clone(&self.snapshot)
    }

    /// 检查 `delegations.jsonl` 是否变动；仅在变动或首次调用时解析并同步 `cross_agent_links` 表。
    #[allow(dead_code)]
    pub fn ensure_fresh(&mut self) -> Result<Arc<DelegationSnapshot>, AppError> {
        self.ensure_fresh_with_versions(&[])
    }

    /// 结合各源索引版本号同步跨源委托拓扑：
    /// - `delegations.jsonl` 指纹未变且源会话版本未变（或无任何委托记录）时，纯内存命中，零 SQLite 打开与写入；
    /// - 当上游源会话表因增量索引更新（`source_versions` 变化）时，以只读连接复核一次父根链；
    ///   仅当确实有子智能体父根被上溯归一化为新顶层根时才写库并递增版本号。
    pub fn ensure_fresh_with_versions(
        &mut self,
        source_versions: &[u64],
    ) -> Result<Arc<DelegationSnapshot>, AppError> {
        let cur_stamp: Option<(Option<SystemTime>, u64)> = fs::metadata(&self.jsonl_path)
            .ok()
            .map(|m| (m.modified().ok(), m.len()));

        let file_changed = !self.initialized || self.last_stamp != cur_stamp;
        let versions_changed =
            !source_versions.is_empty() && self.last_source_versions.as_slice() != source_versions;

        if !file_changed && (self.raw_links.is_empty() || !versions_changed) {
            if versions_changed {
                self.last_source_versions = source_versions.to_vec();
            }
            return Ok(Arc::clone(&self.snapshot));
        }

        if file_changed {
            let raw_links = match fs::read_to_string(&self.jsonl_path) {
                Ok(text) => parse_delegations_jsonl(&text),
                Err(_) => Vec::new(),
            };
            let resolved_links = self.resolve_and_sync_sqlite(&raw_links)?;
            self.version = self.version.saturating_add(1);
            self.snapshot = Arc::new(build_snapshot(self.version, resolved_links.clone()));
            self.raw_links = raw_links;
            self.resolved_links = resolved_links;
            self.last_stamp = cur_stamp;
            self.last_source_versions = source_versions.to_vec();
            self.initialized = true;
            return Ok(Arc::clone(&self.snapshot));
        }

        // 文件未变但源会话表版本已递增：只读复核父根解析，无变化时零写盘、零版本递增
        self.last_source_versions = source_versions.to_vec();
        let Ok(ro_conn) = Connection::open_with_flags(
            &self.index_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            return Ok(Arc::clone(&self.snapshot));
        };
        let _ = ro_conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=3000;");
        let new_resolved = resolve_parent_roots_in_db(&ro_conn, &self.raw_links);
        drop(ro_conn);

        if new_resolved == self.resolved_links {
            return Ok(Arc::clone(&self.snapshot));
        }

        self.sync_sqlite(&new_resolved)?;
        self.version = self.version.saturating_add(1);
        self.snapshot = Arc::new(build_snapshot(self.version, new_resolved.clone()));
        self.resolved_links = new_resolved;
        Ok(Arc::clone(&self.snapshot))
    }

    fn resolve_and_sync_sqlite(
        &self,
        raw_links: &[CrossAgentLink],
    ) -> Result<Vec<CrossAgentLink>, AppError> {
        if let Some(dir) = self.index_path.parent() {
            fs::create_dir_all(dir).map_err(|e| {
                AppError::Unavailable(format!("无法创建索引目录 {}: {e}", dir.display()))
            })?;
        }
        let mut conn = Connection::open(&self.index_path).map_err(|e| {
            AppError::Unavailable(format!(
                "无法打开索引库同步跨源关联 {}: {e}",
                self.index_path.display()
            ))
        })?;
        let _ = conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=3000;",
        );
        ensure_tables(&conn)?;
        let resolved = resolve_parent_roots_in_db(&conn, raw_links);
        Self::write_links_tx(&mut conn, &resolved)?;
        Ok(resolved)
    }

    fn sync_sqlite(&self, links: &[CrossAgentLink]) -> Result<(), AppError> {
        if let Some(dir) = self.index_path.parent() {
            fs::create_dir_all(dir).map_err(|e| {
                AppError::Unavailable(format!("无法创建索引目录 {}: {e}", dir.display()))
            })?;
        }
        let mut conn = Connection::open(&self.index_path).map_err(|e| {
            AppError::Unavailable(format!(
                "无法打开索引库同步跨源关联 {}: {e}",
                self.index_path.display()
            ))
        })?;
        let _ = conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=3000;",
        );
        ensure_tables(&conn)?;
        Self::write_links_tx(&mut conn, links)?;
        Ok(())
    }

    fn write_links_tx(conn: &mut Connection, links: &[CrossAgentLink]) -> Result<(), AppError> {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM cross_agent_links", [])?;
        if !links.is_empty() {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO cross_agent_links
                 (child_key, child_source, child_session_id,
                  parent_key, parent_source, parent_session_id,
                  parent_root_key, parent_root_session_id,
                  framework, role, task_label, created_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            )?;
            for l in links {
                stmt.execute(params![
                    l.child_key,
                    l.child_source,
                    l.child_session_id,
                    l.parent_key,
                    l.parent_source,
                    l.parent_session_id,
                    l.parent_root_key,
                    l.parent_root_session_id,
                    l.framework,
                    l.role,
                    l.task_label,
                    l.created_at
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("deleg-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_normalizes_and_syncs_links() {
        let dir = temp_dir("sync");
        let jsonl = dir.join("delegations.jsonl");
        let db = dir.join("index.sqlite");
        fs::write(
            &jsonl,
            concat!(
                r#"{"v":1,"createdAt":1000,"framework":"dsh-worker","role":"dsh-worker:voice-act","taskLabel":"[worker:voice-act·demo]","parent":{"source":"antigravity","sessionId":"sub-1","rootSessionId":"root-1"},"child":{"source":"dsh","sessionId":"session-c1"}}"#,
                "\n",
                "malformed json line\n",
                r#"{"v":1,"createdAt":2000,"framework":"dsh-worker","role":"dsh-worker:precheck","taskLabel":"[worker:precheck·demo]","parent":{"source":"antigravity","sessionId":"root-1"},"child":{"source":"dsh","sessionId":"c2"}}"#,
                "\n",
            ),
        )
        .unwrap();

        let mut store = DelegationStore::new(jsonl.clone(), db.clone());
        let snap1 = store.ensure_fresh().unwrap();
        assert_eq!(snap1.by_child.len(), 2);
        assert_eq!(snap1.version, 2);

        let l1 = snap1.get_by_child("dsh:c1").unwrap();
        assert_eq!(l1.parent_key, "ag:sub-1");
        assert_eq!(l1.parent_root_key, "ag:root-1");
        assert_eq!(l1.role.as_deref(), Some("dsh-worker:voice-act"));
        assert_eq!(
            snap1.collab_sources_for_parent("ag:root-1"),
            vec!["antigravity".to_string(), "dsh".to_string()]
        );
        assert_eq!(
            snap1.collab_sources_for_child("dsh:c1"),
            vec!["antigravity".to_string(), "dsh".to_string()]
        );

        // 文件未变时二次刷新命中指纹缓存，版本号不递增
        let snap2 = store.ensure_fresh().unwrap();
        assert_eq!(snap2.version, snap1.version);

        // 验证 SQLite 表落盘一致
        let conn = Connection::open(&db).unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM cross_agent_links", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_nested_subagent_parent_roots_and_re_syncs_on_version_bump() {
        let dir = temp_dir("nested-root");
        let jsonl = dir.join("delegations.jsonl");
        let db = dir.join("index.sqlite");
        fs::write(
            &jsonl,
            concat!(
                r#"{"v":1,"createdAt":1000,"framework":"dsh-worker","role":"dsh-worker:explore","taskLabel":"[worker:explore·demo]","parent":{"source":"antigravity","sessionId":"sub-2","rootSessionId":"sub-2"},"child":{"source":"dsh","sessionId":"w1"}}"#,
                "\n",
            ),
        )
        .unwrap();

        // 1) 初始同步时尚无 antigravity_session 表，保留原值 ag:sub-2
        let mut store = DelegationStore::new(jsonl.clone(), db.clone());
        let snap1 = store.ensure_fresh_with_versions(&[1, 1]).unwrap();
        let l1 = snap1.get_by_child("dsh:w1").unwrap();
        assert_eq!(l1.parent_key, "ag:sub-2");
        assert_eq!(l1.parent_root_key, "ag:sub-2");

        // 2) 随后 Antigravity 增量索引写入 2 层嵌套会话链：root-1 <- sub-1 <- sub-2
        {
            let conn = Connection::open(&db).unwrap();
            crate::antigravity::ensure_tables(&conn).unwrap();
            conn.execute_batch(
                "INSERT INTO antigravity_session(id,parent_id,directory,title,task_type,time_created,time_updated)
                 VALUES('root-1', NULL, 'C:\\\\proj', '顶层主对话', 'interactive', 100, 200),
                       ('sub-1', 'root-1', 'C:\\\\proj', '一级子智能体', 'subagent', 110, 190),
                       ('sub-2', 'sub-1', 'C:\\\\proj', '二级子智能体', 'subagent', 120, 180);",
            )
            .unwrap();
        }

        // 3) 源版本未变：零读盘缓存命中，版本不递增
        let snap2 = store.ensure_fresh_with_versions(&[1, 1]).unwrap();
        assert_eq!(snap2.version, snap1.version);

        // 4) 源版本递增（delegations.jsonl 未动）：自动沿 parent_id 上溯并回写 cross_agent_links
        let snap3 = store.ensure_fresh_with_versions(&[1, 2]).unwrap();
        assert!(snap3.version > snap2.version);
        let l3 = snap3.get_by_child("dsh:w1").unwrap();
        assert_eq!(l3.parent_key, "ag:sub-2");
        assert_eq!(l3.parent_session_id, "sub-2");
        assert_eq!(l3.parent_root_key, "ag:root-1");
        assert_eq!(l3.parent_root_session_id, "root-1");
        assert!(snap3.has_collab_for_session("ag:root-1"));
        assert_eq!(
            snap3.collab_sources_for_parent("ag:root-1"),
            vec!["antigravity".to_string(), "dsh".to_string()]
        );

        let conn = Connection::open(&db).unwrap();
        let (pk, prk): (String, String) = conn
            .query_row(
                "SELECT parent_key, parent_root_key FROM cross_agent_links WHERE child_key = 'dsh:w1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(pk, "ag:sub-2");
        assert_eq!(prk, "ag:root-1");

        // 5) 再次递增源版本但父根无新变化：零写盘、版本不递增
        let snap4 = store.ensure_fresh_with_versions(&[1, 3]).unwrap();
        assert_eq!(snap4.version, snap3.version);

        let _ = fs::remove_dir_all(&dir);
    }
}
