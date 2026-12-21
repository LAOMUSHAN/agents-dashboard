//! 数据源范围与状态。
//!
//! 查询层把八个源（zcode / Codex / DSH / Claude Code / Antigravity / Hermes / MiMo / Others）投影成一个带 `source` 列的查询面；
//! 本模块只定义范围枚举、展示名和路径，不持有任何连接或后台任务。

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// 前端传来的数据源范围：全部 / zcode / Codex / DSH / Claude Code / Antigravity / Hermes / MiMo / Others。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SourceFilter {
    #[default]
    All,
    Zcode,
    Codex,
    Dsh,
    Claude,
    Antigravity,
    Hermes,
    Mimo,
    Others,
}

impl SourceFilter {
    /// 该范围是否包含某个源；前端/状态展示用。
    #[allow(dead_code)]
    pub fn includes(self, id: SourceId) -> bool {
        match self {
            SourceFilter::All => true,
            SourceFilter::Zcode => id == SourceId::Zcode,
            SourceFilter::Codex => id == SourceId::Codex,
            SourceFilter::Dsh => id == SourceId::Dsh,
            SourceFilter::Claude => id == SourceId::Claude,
            SourceFilter::Antigravity => id == SourceId::Antigravity,
            SourceFilter::Hermes => id == SourceId::Hermes,
            SourceFilter::Mimo => id == SourceId::Mimo,
            SourceFilter::Others => id == SourceId::Others,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceId {
    Zcode,
    Codex,
    Dsh,
    Claude,
    Antigravity,
    Hermes,
    Mimo,
    Others,
}

impl SourceId {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceId::Zcode => "zcode",
            SourceId::Codex => "codex",
            SourceId::Dsh => "dsh",
            SourceId::Claude => "claude",
            SourceId::Antigravity => "antigravity",
            SourceId::Hermes => "hermes",
            SourceId::Mimo => "mimo",
            SourceId::Others => "others",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SourceId::Zcode => "zcode",
            SourceId::Codex => "Codex",
            SourceId::Dsh => "DSH",
            SourceId::Claude => "Claude",
            SourceId::Antigravity => "Antigravity",
            SourceId::Hermes => "Hermes",
            SourceId::Mimo => "MiMo",
            SourceId::Others => "Others",
        }
    }
}

/// 每个源的可用性 / 新鲜度，随 DashboardPayload 一起返回。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceStatus {
    pub id: &'static str,
    pub label: &'static str,
    pub available: bool,
    /// DSH/Claude/Antigravity 索引最后更新时间（epoch ms）；zcode 是实时库，固定 0
    pub indexed_at: i64,
    pub error: Option<String>,
}

pub fn zcode_db_path() -> PathBuf {
    crate::db::db_path()
}

pub fn dsh_index_path(config_dir: &Path) -> PathBuf {
    config_dir.join("dsh-index.sqlite")
}

#[allow(dead_code)]
pub fn dsh_sessions_root() -> PathBuf {
    crate::dsh::default_sessions_root()
}

pub fn dsh_sessions_roots() -> Vec<PathBuf> {
    crate::dsh::default_sessions_roots()
}

pub fn claude_projects_root() -> PathBuf {
    crate::claude::default_projects_root()
}

pub fn antigravity_roots() -> Vec<PathBuf> {
    crate::antigravity::default_roots()
}

pub fn codex_home() -> PathBuf {
    crate::codex::default_codex_home()
}

pub fn hermes_source_dbs(config_dir: &Path) -> Vec<PathBuf> {
    crate::hermes::default_source_dbs(config_dir)
}

pub fn mimo_db_path() -> PathBuf {
    crate::mimo::default_db_path()
}
