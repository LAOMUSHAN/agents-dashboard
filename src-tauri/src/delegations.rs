//! 通用跨 Agent 委托关系存储（只读消费 `delegations.jsonl` → `cross_agent_links` 表 + 内存快照）。
//!
//! 设计原则（双层解耦）：
//! 1. **账本独立**：各数据源的 Token/费用/速度/工具/错误统计始终按真实执行 `source` 分账；
//! 2. **拓扑跨源**：本模块记录「父 Agent 会话 → 外部子 Agent 会话」的协作关系，供「全部」视图下的
//!    请求日志父子挂载、实时运行态联动、根会话去重统计及单源视图的溯源标注使用；
//! 3. **零后台活动**：无后台线程、无文件 watcher，仅在 `ensure_fresh` 被显式调用时用 `(mtime, len)`
//!    指纹判定是否需要重载；文件无变化时零磁盘读取、零 SQLite 写入。

use crate::error::AppError;
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap};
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

#[derive(Debug, Clone)]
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

/// 轻量只读消费器：按 `(mtime, len)` 指纹懒刷新，无后台线程。
pub struct DelegationStore {
    jsonl_path: PathBuf,
    index_path: PathBuf,
    last_stamp: Option<(Option<SystemTime>, u64)>,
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
    pub fn ensure_fresh(&mut self) -> Result<Arc<DelegationSnapshot>, AppError> {
        let cur_stamp: Option<(Option<SystemTime>, u64)> = fs::metadata(&self.jsonl_path)
            .ok()
            .map(|m| (m.modified().ok(), m.len()));

        if self.initialized && self.last_stamp == cur_stamp {
            return Ok(Arc::clone(&self.snapshot));
        }

        let links = match fs::read_to_string(&self.jsonl_path) {
            Ok(text) => parse_delegations_jsonl(&text),
            Err(_) => Vec::new(),
        };

        self.sync_sqlite(&links)?;
        self.version = self.version.saturating_add(1);
        self.snapshot = Arc::new(build_snapshot(self.version, links));
        self.last_stamp = cur_stamp;
        self.initialized = true;
        Ok(Arc::clone(&self.snapshot))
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
}
