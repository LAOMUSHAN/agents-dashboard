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

macro_rules! define_source_ids {
    ($($variant:ident => ($key:literal, $label:literal, $index:expr)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum SourceId {
            $($variant),+
        }

        impl SourceId {
            /// 固定索引顺序；由同一份宏清单生成，新增数据源时自动同步。
            pub const ALL: &'static [SourceId] = &[$(SourceId::$variant),+];

            pub const fn index(self) -> usize {
                match self {
                    $(SourceId::$variant => $index),+
                }
            }

            pub fn as_str(self) -> &'static str {
                match self {
                    $(SourceId::$variant => $key),+
                }
            }

            pub fn label(self) -> &'static str {
                match self {
                    $(SourceId::$variant => $label),+
                }
            }
        }
    };
}

define_source_ids! {
    Zcode => ("zcode", "zcode", 0),
    Codex => ("codex", "Codex", 1),
    Dsh => ("dsh", "DSH", 2),
    Claude => ("claude", "Claude", 3),
    Antigravity => ("antigravity", "Antigravity", 4),
    Hermes => ("hermes", "Hermes", 5),
    Mimo => ("mimo", "MiMo", 6),
    Others => ("others", "外部调用", 7),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const ALL_SOURCES: &[SourceId] = SourceId::ALL;

    #[test]
    fn source_filters_cover_every_source_and_roundtrip() {
        let mut seen = HashSet::new();
        for &id in ALL_SOURCES {
            assert_eq!(ALL_SOURCES[id.index()], id, "SourceId::index 与 ALL 顺序不一致");
            let key = id.as_str();
            assert!(seen.insert(key), "重复的 SourceId: {key}");
            assert!(!key.is_empty());
            assert!(!id.label().is_empty());

            let filter: SourceFilter = serde_json::from_str(&format!("\"{key}\""))
                .unwrap_or_else(|e| panic!("SourceFilter 反序列化失败 {key}: {e}"));
            assert!(filter.includes(id));
            for &other in ALL_SOURCES {
                if other != id {
                    assert!(!filter.includes(other), "{key} 不应包含 {}", other.as_str());
                }
            }
        }

        let all: SourceFilter = serde_json::from_str("\"all\"").expect("all 范围");
        assert_eq!(all, SourceFilter::All);
        for &id in ALL_SOURCES {
            assert!(all.includes(id));
        }
    }

    #[test]
    fn frontend_source_contract_matches_rust() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("src-tauri 应有仓库父目录");
        let rust_ids: Vec<String> = ALL_SOURCES.iter().map(|id| id.as_str().to_string()).collect();

        let shared = std::fs::read_to_string(repo_root.join("shared/types.ts"))
            .expect("读取 shared/types.ts");
        let ts_ids = quoted_values_after(&shared, "export type SourceId =", ';');
        assert_eq!(
            ts_ids, rust_ids,
            "shared/types.ts 的 SourceId 必须与 Rust SourceId 保持同一集合和顺序"
        );

        let registry = std::fs::read_to_string(repo_root.join("src/lib/sourceRegistry.ts"))
            .expect("读取 src/lib/sourceRegistry.ts");
        let order = quoted_values_after(&registry, "export const SOURCE_ORDER =", ']');
        assert_eq!(
            order, rust_ids,
            "SOURCE_ORDER 必须覆盖全部数据源，并与 Rust 的固定顺序一致"
        );
    }

    fn quoted_values_after(source: &str, marker: &str, terminator: char) -> Vec<String> {
        let start = source
            .find(marker)
            .unwrap_or_else(|| panic!("找不到标记: {marker}"))
            + marker.len();
        let mut chars = source[start..].chars().peekable();
        let mut out = Vec::new();
        let mut found_terminator = false;
        while let Some(c) = chars.next() {
            match c {
                '/' if chars.peek() == Some(&'/') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    let mut prev = '\0';
                    for c in chars.by_ref() {
                        if prev == '*' && c == '/' {
                            break;
                        }
                        prev = c;
                    }
                }
                '"' | '\'' => {
                    let quote = c;
                    let mut value = String::new();
                    let mut escaped = false;
                    for c in chars.by_ref() {
                        if escaped {
                            value.push(c);
                            escaped = false;
                        } else if c == '\\' {
                            escaped = true;
                        } else if c == quote {
                            break;
                        } else {
                            value.push(c);
                        }
                    }
                    out.push(value);
                }
                c if c == terminator => {
                    found_terminator = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(
            found_terminator,
            "标记 {marker} 缺少结束符 {terminator}"
        );
        out
    }
}
