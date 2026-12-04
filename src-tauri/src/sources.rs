//! 数据源范围与状态。
//!
//! 查询层把五个源（zcode / Codex / DSH / Claude Code / Antigravity）投影成一个带 `source` 列的查询面；
//! 本模块只定义范围枚举、展示名和路径，不持有任何连接或后台任务。

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// 前端传来的数据源范围：全部 / 只看 zcode / 只看 Codex / 只看 DSH / 只看 Claude Code / 只看 Antigravity。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SourceFilter {
    #[default]
    All,
    Zcode,
    Codex,
    Dsh,
    Claude,
    Antigravity,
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
}

impl SourceId {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceId::Zcode => "zcode",
            SourceId::Codex => "codex",
            SourceId::Dsh => "dsh",
            SourceId::Claude => "claude",
            SourceId::Antigravity => "antigravity",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SourceId::Zcode => "zcode",
            SourceId::Codex => "Codex",
            SourceId::Dsh => "DSH",
            SourceId::Claude => "Claude",
            SourceId::Antigravity => "Antigravity",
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

pub fn dsh_sessions_root() -> PathBuf {
    crate::dsh::default_sessions_root()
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
