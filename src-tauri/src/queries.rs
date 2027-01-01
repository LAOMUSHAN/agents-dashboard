#![allow(dead_code)]

use crate::pricing;
use crate::types::*;
use rusqlite::{params, params_from_iter, Connection};
use std::collections::{BTreeMap, HashMap, HashSet};

// model_usage 一行 = 一次模型调用;子代理会话通过 parent_id 挂到父会话的项目上
const FROM_CLAUSE: &str = "
  FROM model_usage mu
  JOIN session s ON s.id = mu.session_id
  LEFT JOIN session p ON p.id = s.parent_id
";

const PROJECT_DIR: &str = "COALESCE(p.directory, s.directory)";
const SESSION_KEY: &str = "COALESCE(s.parent_id, mu.session_id)";

/// AI Bench 会话 ID 的合法前缀：裸 `bench:` + 统一视图的六个源命名空间。
/// 用前缀白名单而不是宽泛的 `%:bench:%`，避免把恰好包含该片段的原生会话误判成 benchmark。
const BENCH_SESSION_PREFIXES: [&str; 7] = [
    "bench:",
    "zc:bench:",
    "dsh:bench:",
    "cc:bench:",
    "cx:bench:",
    "ag:bench:",
    "ot:bench:",
];

/// 判断根会话是否来自 AI Bench。
pub(crate) fn is_benchmark_session_id(id: &str) -> bool {
    BENCH_SESSION_PREFIXES.iter().any(|p| id.starts_with(p))
}

/// SQL 侧与 `is_benchmark_session_id` 同口径的 benchmark 会话谓词。
fn benchmark_scope_cond(col: &str) -> String {
    let parts: Vec<String> = BENCH_SESSION_PREFIXES
        .iter()
        .map(|p| format!("{col} LIKE '{p}%'"))
        .collect();
    format!("({})", parts.join(" OR "))
}

/// 组合键分隔符(bucket × model 等);控制字符不会出现在模型名/供应商名里
const KEY_SEP: char = '\x1f';

fn build_where(range: &Range) -> (String, Vec<i64>) {
    let mut conds = vec!["mu.status = 'completed'".to_string()];
    let mut params: Vec<i64> = vec![];
    if let Some(from) = range.from {
        conds.push("mu.started_at >= ?".into());
        params.push(from);
    }
    if let Some(to) = range.to {
        conds.push("mu.started_at <= ?".into());
        params.push(to);
    }
    (format!("WHERE {}", conds.join(" AND ")), params)
}

/// 只按时间范围生成条件(不过滤状态),供错误/工具/热力图等统计自行组合
fn range_conds(col: &str, range: &Range) -> (Vec<String>, Vec<i64>) {
    let mut conds: Vec<String> = vec![];
    let mut params: Vec<i64> = vec![];
    if let Some(from) = range.from {
        conds.push(format!("{col} >= ?"));
        params.push(from);
    }
    if let Some(to) = range.to {
        conds.push(format!("{col} <= ?"));
        params.push(to);
    }
    (conds, params)
}

fn query_rows<T>(
    conn: &Connection,
    sql: &str,
    params: &[i64],
    map: impl Fn(&rusqlite::Row) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params_from_iter(params.iter().copied()), map)?;
    rows.collect()
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// 价格估算:用给定配置对某模型在范围内的请求逐行计价求和(只读,不落库)。
/// 供设置界面「价格估算」使用,口径与正式计费完全一致
pub fn cost_in_range(
    conn: &Connection,
    range: &Range,
    cfg: &PricingConfig,
    model_id: &str,
) -> rusqlite::Result<f64> {
    let (where_sql, params) = build_where(range);
    let mut stmt = conn.prepare(&format!(
        "SELECT mu.started_at, mu.input_tokens, mu.output_tokens,
                mu.cache_read_input_tokens, mu.cache_creation_input_tokens,
                mu.call_count
         {FROM_CLAUSE} {where_sql} AND mu.model_id = ?"
    ))?;
    let mut binds: Vec<rusqlite::types::Value> = params
        .iter()
        .map(|v| rusqlite::types::Value::Integer(*v))
        .collect();
    binds.push(rusqlite::types::Value::Text(model_id.to_string()));
    let rows = stmt.query_map(params_from_iter(binds.iter()), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<i64>>(1)?.unwrap_or(0),
            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
            r.get::<_, Option<i64>>(3)?.unwrap_or(0),
            r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            r.get::<_, Option<i64>>(5)?.unwrap_or(1),
        ))
    })?;
    let mut total = 0.0;
    for row in rows {
        let (ts, i, o, cr, cw, calls) = row?;
        total += cfg.row_cost_for_calls(model_id, ts, i, o, cr, cw, calls).cost;
    }
    Ok(total)
}

pub fn earliest_timestamp(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row("SELECT MIN(started_at) FROM model_usage", [], |r| r.get(0))
}

/// 逐请求计价后按 key 聚合的费用(唯一计费路径)。
/// 分段价(峰谷/长上下文)无法由「聚合 tokens × 单价」还原,故一律先按请求算价再聚合;
/// key_expr 是 SQL 表达式(如 mu.model_id、PROJECT_DIR、时间桶表达式),
/// 多列组合键用 char(1) 拼接。返回 (key→美元金额, 出现过但未配置单价的模型集合)
/// 逐请求计价的聚合结果:按 key 分组的费用 + 未配置价格的模型 + 缓存节省总额
struct CostAgg {
    /// key → 费用合计(美元口径,两种币种定价的模型都折成美元后相加)
    cost: HashMap<String, f64>,
    /// key → 其中按人民币定价的模型那部分(美元口径)。与 cost 相减即美元定价部分,
    /// 展示时再乘汇率还原成人民币——分组行可能同时含两种币种的模型,必须分开留存
    cost_cny_usd: HashMap<String, f64>,
    unpriced: std::collections::BTreeSet<String>,
    savings: f64,
    /// 缓存节省同样按币种归属:美元价模型省下的(美元) / 人民币价模型省下的(美元口径)
    savings_usd_priced: f64,
    savings_cny_priced_usd: f64,
}

fn cost_rows(
    conn: &Connection,
    range: &Range,
    cfg: &PricingConfig,
    key_expr: &str,
    join_session: bool,
) -> rusqlite::Result<CostAgg> {
    let (where_sql, params) = build_where(range);
    // 只有按项目目录分组时才需要 join session；其余 key 全在 model_usage 里，
    // 省掉 7 万行的两次索引查找。
    let from_clause = if join_session { FROM_CLAUSE } else { "FROM model_usage mu" };
    let rows = query_rows(
        conn,
        &format!(
            "SELECT {key_expr} AS k, mu.model_id, mu.started_at,
                    mu.input_tokens, mu.output_tokens,
                    mu.cache_read_input_tokens, mu.cache_creation_input_tokens,
                    mu.call_count
             {from_clause} {where_sql}"
        ),
        &params,
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                r.get::<_, Option<i64>>(7)?.unwrap_or(1),
            ))
        },
    )?;
    let mut cost: HashMap<String, f64> = HashMap::new();
    let mut cost_cny_usd: HashMap<String, f64> = HashMap::new();
    let mut unpriced: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut savings = 0.0;
    let mut savings_usd_priced = 0.0;
    let mut savings_cny_priced_usd = 0.0;
    // 同一分钟内的请求共用一次时区换算：7 万行通常只落在几百个分钟上
    let mut minute_cache: HashMap<i64, i64> = HashMap::new();
    for (k, model, ts, i, o, cr, cw, calls) in rows {
        let minute = *minute_cache
            .entry(ts / 60_000)
            .or_insert_with(|| pricing::local_minute(ts));
        let row = cfg.row_cost_at_minute_for_calls(&model, minute, i, o, cr, cw, calls);
        if !row.priced {
            unpriced.insert(model);
        }
        savings += row.saving;
        if row.priced {
            if row.is_cny {
                *cost_cny_usd.entry(k.clone()).or_insert(0.0) += row.cost;
                savings_cny_priced_usd += row.saving;
            } else {
                savings_usd_priced += row.saving;
            }
        }
        *cost.entry(k).or_insert(0.0) += row.cost;
    }
    Ok(CostAgg {
        cost,
        cost_cny_usd,
        unpriced,
        savings,
        savings_usd_priced,
        savings_cny_priced_usd,
    })
}

impl CostAgg {
    /// 某个分组 key 的分币种金额:(美元定价模型的费用, 人民币定价模型的费用)。
    /// 返回值各是真实金额——分组行可能同时含两种币种的模型,不能只看总额贴一个符号。
    /// 分组键不存在时返回 (0, 0)
    fn split(&self, key: &str, rate: f64) -> (f64, f64) {
        let total = *self.cost.get(key).unwrap_or(&0.0);
        let cny_usd = *self.cost_cny_usd.get(key).unwrap_or(&0.0);
        (total - cny_usd, cny_usd * rate)
    }

    /// 全部 key 的三元合计:(总额, 美元定价部分, 人民币定价部分)。
    /// 总额直接取按 key 求和,不由两侧相加还原,避免浮点误差累积
    fn split_total(&self, rate: f64) -> (f64, f64, f64) {
        let total: f64 = self.cost.values().sum();
        let cny_usd: f64 = self.cost_cny_usd.values().sum();
        (total, total - cny_usd, cny_usd * rate)
    }
}

pub fn get_summary(conn: &Connection, range: &Range, pricing_path: &std::path::Path) -> rusqlite::Result<Summary> {
    let (where_sql, params) = build_where(range);

    let mut row = query_rows(
        conn,
        &format!(
            "SELECT COALESCE(SUM(mu.call_count), 0) AS requests,
                    COUNT(DISTINCT {SESSION_KEY}) AS sessions,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    SUM(mu.reasoning_tokens) AS reasoningTokens,
                    SUM(mu.cache_read_input_tokens) AS cacheReadTokens,
                    SUM(mu.cache_creation_input_tokens) AS cacheCreateTokens,
                    {SPEED_SUMS},
                    {DECODE_SUMS}
             {FROM_CLAUSE} {where_sql}"
        ),
        &params,
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                // 无 GROUP BY 的聚合在空范围内 SUM 返回 NULL,必须按 Option 读
                r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                r.get::<_, Option<i64>>(9)?.unwrap_or(0),
                r.get::<_, Option<i64>>(10)?.unwrap_or(0),
            ))
        },
    )?;
    let (requests, sessions, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_create_tokens, speed_duration_ms, speed_output_tokens, decode_duration_ms, decode_output_tokens) =
        row.pop().expect("COUNT 聚合必有且仅有一行");

    // 逐请求计价(含峰谷/长上下文),再按模型聚合
    let cfg = pricing::load(pricing_path);
    let agg = cost_rows(conn, range, &cfg, "mu.model_id", false)?;
    // 按币种分账:两个数字各自是真实支出,不是同一个总额的两种换算
    let (cost, cost_usd, cost_cny) = agg.split_total(cfg.usd_cny_rate);
    let unpriced_models: Vec<String> = agg.unpriced.iter().cloned().collect();
    let cache_savings_usd = agg.savings_usd_priced;
    let cache_savings_cny = agg.savings_cny_priced_usd * cfg.usd_cny_rate;


    Ok(Summary {
        requests,
        sessions,
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cache_read_tokens,
        cache_create_tokens,
        tokens_per_sec: weighted_tokens_per_sec(speed_output_tokens, Some(speed_duration_ms)),
        decode_tokens_per_sec: weighted_tokens_per_sec(decode_output_tokens, Some(decode_duration_ms)),
        cost,
        cost_usd,
        cost_cny,
        cache_savings: agg.savings,
        cache_savings_usd,
        cache_savings_cny,
        unpriced_models,
        collab_sessions: 0,
        collab_offloaded_requests: 0,
        collab_offloaded_tokens: 0,
    })
}

/// 实时 Token 速度：把每个已完成调用的输出摊到它的解码段上，只统计与采样窗口
/// 重叠的部分，再除以「窗口内有调用在跑的墙钟并集」。
///
/// 分子只取 `output_tokens`：与总览「总速度」同口径。input（DSH 里 94%–99% 是
/// 缓存读）不参与，否则单次 60k–180k 的预填充会把读数拉到万级。
///
/// 分母取忙碌并集（`started_at` → 完成，含预填充），因为总速度的分母是 LLM 耗时；
/// 多个会话同时跑时并集不叠加、输出叠加，所以 N 个并行约等于 N × 单请求总速度。
/// 窗口内没有调用在跑就是 0。
///
/// `decode_tokens_per_sec` 是另一种参照：Σ输出 ÷ Σ解码时长（不含预填充，不叠加并行），
/// 与 DSH 会话底栏显示的数一致。
///
/// 数据源只写已完成的调用：正在生成的请求要等落库后才补进窗口。下界取 24 小时，
/// 避免为了找跨窗口的长请求而扫全表（真实 LLM 调用不会持续一整天）。
pub fn get_token_rate(
    conn: &Connection,
    window_sec: i64,
    now: i64,
) -> rusqlite::Result<TokenRate> {
    let window_sec = window_sec.clamp(1, 86_400);
    let window_from = now - window_sec * 1000;
    let lower = window_from - 86_400_000;

    let mut stmt = conn.prepare(
        "SELECT mu.started_at,
                COALESCE(mu.duration_ms, 0),
                mu.time_to_first_token_ms,
                COALESCE(mu.input_tokens, 0),
                COALESCE(mu.output_tokens, 0),
                COALESCE(mu.cache_read_input_tokens, 0),
                mu.session_id,
                mu.source
           FROM model_usage mu
          WHERE mu.status = 'completed'
            AND mu.call_count = 1
            AND mu.started_at < ?1
            AND mu.started_at >= ?2
            AND mu.started_at + COALESCE(mu.duration_ms, 0) > ?3",
    )?;
    let rows = stmt.query_map(params![now, lower, window_from], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
        ))
    })?;

    /// 单个来源的窗口内累计；分母统一用全体忙碌并集，分项才能加总成总速度
    #[derive(Default)]
    struct SourceAcc {
        input_in: f64,
        output_in: f64,
        cache_read_in: f64,
        requests: i64,
        sessions: HashSet<String>,
    }

    let mut input_in = 0.0f64;
    let mut output_in = 0.0f64;
    let mut decode_output_in = 0.0f64;
    let mut cache_read_in = 0.0f64;
    let mut busy_spans: Vec<(i64, i64)> = Vec::new();
    let mut busy_ms_total = 0i64;
    let mut decode_ms_total = 0i64;
    let mut sessions = HashSet::new();
    let mut requests = 0i64;
    let mut by_source: HashMap<String, SourceAcc> = HashMap::new();

    for row in rows {
        let (start, duration, ttft_opt, input, output, cache_read, sid, source) = row?;
        let ttft = ttft_opt.unwrap_or(0);
        let end = start + duration;
        let decode_start = start + ttft;
        requests += 1;
        sessions.insert(sid.clone());

        let acc = by_source.entry(source).or_default();
        acc.requests += 1;
        acc.sessions.insert(sid);

        // 输入：预填充段；无 TTFT 时按开始时刻的瞬时事件（只作参考，不进主数字）
        let input_frac = if ttft <= 0 || ttft >= duration {
            if start >= window_from && start < now { 1.0 } else { 0.0 }
        } else {
            overlap_ms(start, start + ttft, window_from, now) as f64 / ttft as f64
        };
        let row_input_in = input as f64 * input_frac;
        input_in += row_input_in;
        acc.input_in += row_input_in;
        let row_cache_read_in = cache_read as f64 * input_frac;
        cache_read_in += row_cache_read_in;
        acc.cache_read_in += row_cache_read_in;

        // 输出：有 TTFT 才摊到解码段；没有 TTFT（或 TTFT >= duration）时按 [start, end]
        // 线性摊分到总速度（避免跨窗口左边界时分子加 0、分母照加），但不计入解码速度。
        if ttft > 0 && duration > ttft {
            let overlap = overlap_ms(decode_start, end, window_from, now);
            let frac = overlap as f64 / (duration - ttft) as f64;
            let row_output_in = output as f64 * frac;
            output_in += row_output_in;
            acc.output_in += row_output_in;
            decode_output_in += row_output_in;
            decode_ms_total += overlap;
        } else if duration > 0 {
            let overlap = overlap_ms(start, end, window_from, now);
            let frac = overlap as f64 / duration as f64;
            let row_output_in = output as f64 * frac;
            output_in += row_output_in;
            acc.output_in += row_output_in;
        } else if start >= window_from && start < now {
            output_in += output as f64;
            acc.output_in += output as f64;
        }

        // 忙碌区间：整次调用与窗口的交集（含预填充），总速度的分母
        let busy_start = start.max(window_from);
        let busy_end = end.min(now);
        if busy_end > busy_start {
            busy_spans.push((busy_start, busy_end));
            busy_ms_total += busy_end - busy_start;
        }
    }

    // 忙碌区间并集：先按起点排序，再顺序合并重叠区间
    busy_spans.sort_unstable();
    let mut active_ms = 0i64;
    let mut cur: Option<(i64, i64)> = None;
    for (a, b) in busy_spans {
        match cur {
            None => cur = Some((a, b)),
            Some((ca, cb)) => {
                if a <= cb {
                    cur = Some((ca, cb.max(b)));
                } else {
                    active_ms += cb - ca;
                    cur = Some((a, b));
                }
            }
        }
    }
    if let Some((ca, cb)) = cur {
        active_ms += cb - ca;
    }

    let input_tokens = input_in.round() as i64;
    let output_tokens = output_in.round() as i64;
    let cache_read_tokens = cache_read_in.round() as i64;
    let secs = window_sec as f64;
    let active_secs = active_ms as f64 / 1000.0;
    let decode_secs = decode_ms_total as f64 / 1000.0;

    // 分项贡献的分母刻意用全体忙碌并集，而不是各来源自己的忙碌时长：
    // 两个来源同时跑时各自算自己的并集会重复计算墙钟，分项之和就会大于总速度。
    let mut by_source: Vec<SourceRate> = by_source
        .into_iter()
        .map(|(source, acc)| SourceRate {
            source,
            output_tokens: acc.output_in.round() as i64,
            input_tokens: acc.input_in.round() as i64,
            cache_read_tokens: acc.cache_read_in.round() as i64,
            tokens_per_sec: if active_secs > 0.0 {
                acc.output_in / active_secs
            } else {
                0.0
            },
            live_output_tokens: acc.output_in.round() as i64,
            live_tokens_per_sec: if active_secs > 0.0 {
                acc.output_in / active_secs
            } else {
                0.0
            },
            requests: acc.requests,
            sessions: acc.sessions.len() as i64,
        })
        .collect();
    by_source.sort_by(|a, b| {
        source_rank(&a.source)
            .cmp(&source_rank(&b.source))
            .then_with(|| a.source.cmp(&b.source))
    });

    Ok(TokenRate {
        window_sec,
        window_from,
        sampled_at: now,
        tokens: input_tokens + output_tokens,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        tokens_per_sec: (input_in + output_in) / secs,
        output_tokens_per_sec: output_in / secs,
        active_ms,
        active_tokens_per_sec: if active_secs > 0.0 {
            output_in / active_secs
        } else {
            0.0
        },
        decode_tokens_per_sec: if decode_secs > 0.0 {
            decode_output_in / decode_secs
        } else {
            0.0
        },
        concurrency: if active_ms > 0 {
            busy_ms_total as f64 / active_ms as f64
        } else {
            0.0
        },
        requests,
        sessions: sessions.len() as i64,
        by_source,
        in_flight_requests: 0,
        in_flight_oldest_ms: None,
        in_flight_by_source: Vec::new(),
        estimated_active_ms: active_ms,
        estimated_active_tokens_per_sec: None,
        estimated_in_flight_output: 0,
        estimated_concurrency: None,
        live_output_tokens: output_tokens,
        live_active_ms: active_ms,
        live_tokens_per_sec: if active_secs > 0.0 {
            output_in / active_secs
        } else {
            0.0
        },
        live_concurrency: if active_ms > 0 {
            busy_ms_total as f64 / active_ms as f64
        } else {
            0.0
        },
    })
}

/// 来源固定展示顺序：zcode → Codex → DSH → Claude → Antigravity → Hermes → MiMo → 其他（按名称）
fn source_rank(source: &str) -> u8 {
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

/// 半开区间的重叠毫秒数：`max(0, min(b, hi) - max(a, lo))`
fn overlap_ms(a: i64, b: i64, lo: i64, hi: i64) -> i64 {
    (b.min(hi) - a.max(lo)).max(0)
}

/// 解析时间范围并决定分桶粒度(缺省时跨度 ≤24h 按小时,否则按天)
struct Buckets {
    from: i64,
    to: i64,
    grain: TrendGranularity,
    bucket_expr: &'static str,
}

fn resolve_buckets(
    range: &Range,
    earliest: Option<i64>,
    granularity: Option<TrendGranularity>,
) -> Buckets {
    use chrono::{Local, TimeZone, Timelike};
    let to = range.to.unwrap_or_else(now_ms);
    let from = range.from.or(earliest).unwrap_or(to - 7 * 86_400_000);
    // 修正半开零点上界（例如「昨天」to = 今天 00:00:00.000），避免补桶多吐次日 00:00 空桶
    let fill_to = if range.to.is_some() && to > from {
        let is_midnight = Local
            .timestamp_millis_opt(to)
            .single()
            .map(|dt| dt.hour() == 0 && dt.minute() == 0 && dt.second() == 0 && dt.nanosecond() == 0)
            .unwrap_or(false);
        if is_midnight { to - 1 } else { to }
    } else {
        to
    };
    let grain = granularity.unwrap_or_else(|| {
        if to - from <= 24 * 3_600_000 {
            TrendGranularity::Hour
        } else {
            TrendGranularity::Day
        }
    });
    let bucket_expr = match grain {
        TrendGranularity::Hour => {
            "strftime('%Y-%m-%dT%H:00:00', mu.started_at/1000, 'unixepoch', 'localtime')"
        }
        TrendGranularity::Day => "date(mu.started_at/1000, 'unixepoch', 'localtime')",
        // 本地时间所在周的周一：weekday 0 取下一个周日（含当天），减 6 天即本周一
        TrendGranularity::Week => {
            "'W' || date(mu.started_at/1000, 'unixepoch', 'localtime', 'weekday 0', '-6 days')"
        }
        TrendGranularity::Month => "strftime('%Y-%m', mu.started_at/1000, 'unixepoch', 'localtime')",
    };
    Buckets {
        from,
        to: fill_to,
        grain,
        bucket_expr,
    }
}

/// 从 from 到 to 补齐空桶让曲线连续(最多 500 个),make 负责生成每个桶的初始值。
/// 桶键按本地时间生成,与 SQL 里的 'localtime' 修饰符一致
fn fill_buckets<T>(
    from: i64,
    to: i64,
    grain: TrendGranularity,
    mut make: impl FnMut(&str) -> T,
) -> Vec<T> {
    use chrono::{Datelike, Duration, Local, TimeZone, Timelike};
    let start = Local.timestamp_millis_opt(from).single().unwrap_or_else(Local::now);
    let end = Local.timestamp_millis_opt(to).single().unwrap_or_else(Local::now);
    if start > end {
        return Vec::new();
    }
    let mut points = Vec::new();
    match grain {
        TrendGranularity::Hour => {
            let mut dt = start
                .with_minute(0)
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .unwrap();
            while dt.timestamp_millis() <= to && points.len() < 500 {
                let key = dt.format("%Y-%m-%dT%H:00:00").to_string();
                points.push(make(&key));
                dt += Duration::hours(1);
            }
        }
        TrendGranularity::Day => {
            let mut day = start.date_naive();
            let end_day = end.date_naive();
            while day <= end_day && points.len() < 500 {
                let key = day.format("%Y-%m-%d").to_string();
                points.push(make(&key));
                day += Duration::days(1);
            }
        }
        TrendGranularity::Week => {
            let offset = start.date_naive().weekday().num_days_from_monday() as i64;
            let mut week_mon = start.date_naive() - Duration::days(offset);
            let end_day = end.date_naive();
            while week_mon <= end_day && points.len() < 500 {
                let key = week_mon.format("W%Y-%m-%d").to_string();
                points.push(make(&key));
                week_mon += Duration::days(7);
            }
        }
        TrendGranularity::Month => {
            let mut y = start.year();
            let mut m = start.month();
            let end_ym = (end.year(), end.month());
            while (y, m) <= end_ym && points.len() < 500 {
                let key = format!("{y:04}-{m:02}");
                points.push(make(&key));
                if m == 12 {
                    y += 1;
                    m = 1;
                } else {
                    m += 1;
                }
            }
        }
    }
    points
}

struct BucketModelRow {
    bucket: String,
    model_id: String,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_create_tokens: i64,
    speed_duration_ms: i64,
    speed_output_tokens: i64,
    /// 配对剔除后的 Σ(总耗时−TTFT) 与 Σ输出;TTFT 缺失或差值 ≤0 的行不参与
    decode_duration_ms: i64,
    decode_output_tokens: i64,
    /// 首字累计量与有效条数
    ttft_sum_ms: i64,
    ttft_count: i64,
}

fn calc_hit_rate(cache_read: i64, prompt_tokens: i64) -> Option<f64> {
    if prompt_tokens > 0 {
        Some(((cache_read as f64 / prompt_tokens as f64) * 100.0).clamp(0.0, 100.0))
    } else {
        None
    }
}

/// SQL 片段:配对剔除后累计总速度耗时与输出，避免无耗时行（如 Hermes 批量归档）的输出拉偏总速度。
const SPEED_SUMS: &str = "
                    SUM(CASE WHEN mu.duration_ms IS NOT NULL AND mu.duration_ms > 0
                        THEN mu.duration_ms ELSE 0 END) AS speedDurationMs,
                    SUM(CASE WHEN mu.duration_ms IS NOT NULL AND mu.duration_ms > 0
                        THEN mu.output_tokens ELSE 0 END) AS speedOutputTokens";

/// SQL 片段:配对剔除后累计解码时长与解码输出(deepseek harness 口径)。
/// 门禁:decode = duration − TTFT 必须 > 0,且 ≥ 输出tokens(隐含速度 ≤ 1000 tok/s),
/// 排除整包缓冲的非流式响应(整段输出随首 chunk 一次到达,decode 段只剩网络传输)
const DECODE_SUMS: &str = "
                    SUM(CASE WHEN mu.time_to_first_token_ms IS NOT NULL AND mu.duration_ms IS NOT NULL
                             AND mu.duration_ms > mu.time_to_first_token_ms
                             AND mu.duration_ms - mu.time_to_first_token_ms >= mu.output_tokens
                        THEN mu.duration_ms - mu.time_to_first_token_ms ELSE 0 END) AS decodeDurationMs,
                    SUM(CASE WHEN mu.time_to_first_token_ms IS NOT NULL AND mu.duration_ms IS NOT NULL
                             AND mu.duration_ms > mu.time_to_first_token_ms
                             AND mu.duration_ms - mu.time_to_first_token_ms >= mu.output_tokens
                        THEN mu.output_tokens ELSE 0 END) AS decodeOutputTokens";

/// SQL 片段:首字延迟累计量与有效条数（仅非 NULL 计入，供桶内加权平均）
const TTFT_SUMS: &str = "
                    COALESCE(SUM(mu.time_to_first_token_ms), 0) AS ttftSumMs,
                    COUNT(mu.time_to_first_token_ms) AS ttftCount";

fn bucket_model_rows(
    conn: &Connection,
    range: &Range,
    extra_select: &str,
    extra_group: &str,
    bucket_expr: &str,
) -> rusqlite::Result<(Vec<BucketModelRow>, Vec<i64>)> {
    let (where_sql, params) = build_where(range);
    let rows = query_rows(
        conn,
        &format!(
            "SELECT {bucket_expr} AS bucket,
                    {extra_select}
                    mu.model_id AS modelId,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    SUM(mu.cache_read_input_tokens) AS cacheReadTokens,
                    SUM(mu.cache_creation_input_tokens) AS cacheCreateTokens,
                    {SPEED_SUMS},
                    {DECODE_SUMS},
                    {TTFT_SUMS}
             {FROM_CLAUSE} {where_sql}
             GROUP BY bucket, {extra_group}mu.model_id"
        ),
        &params,
        |r| {
            Ok(BucketModelRow {
                bucket: r.get(0)?,
                model_id: r.get(1)?,
                input_tokens: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                cache_read_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                cache_create_tokens: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                speed_duration_ms: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                speed_output_tokens: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                decode_duration_ms: r.get::<_, i64>(8)?,
                decode_output_tokens: r.get::<_, i64>(9)?,
                ttft_sum_ms: r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                ttft_count: r.get::<_, Option<i64>>(11)?.unwrap_or(0),
            })
        },
    )?;
    Ok((rows, params))
}

struct BucketSourceRow {
    bucket: String,
    source: String,
    requests: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_create_tokens: i64,
    speed_duration_ms: i64,
    speed_output_tokens: i64,
    decode_duration_ms: i64,
    decode_output_tokens: i64,
    ttft_sum_ms: i64,
    ttft_count: i64,
}

/// 按「时间桶 × 来源」汇总 token、请求数与速度原始累加量，供 get_trend 与 get_monthly_trend 共用
fn bucket_source_rows(
    conn: &Connection,
    range: &Range,
    bucket_expr: &str,
) -> rusqlite::Result<Vec<BucketSourceRow>> {
    let (where_sql, params) = build_where(range);
    query_rows(
        conn,
        &format!(
            "SELECT {bucket_expr} AS bucket,
                    mu.source AS source,
                    COALESCE(SUM(mu.call_count), 0) AS requests,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    SUM(mu.cache_read_input_tokens) AS cacheReadTokens,
                    SUM(mu.cache_creation_input_tokens) AS cacheCreateTokens,
                    {SPEED_SUMS},
                    {DECODE_SUMS},
                    {TTFT_SUMS}
             {FROM_CLAUSE} {where_sql}
             GROUP BY bucket, mu.source"
        ),
        &params,
        |r| {
            Ok(BucketSourceRow {
                bucket: r.get(0)?,
                source: r.get(1)?,
                requests: r.get::<_, i64>(2)?,
                input_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                cache_read_tokens: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                cache_create_tokens: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                speed_duration_ms: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                speed_output_tokens: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                decode_duration_ms: r.get::<_, i64>(9)?,
                decode_output_tokens: r.get::<_, i64>(10)?,
                ttft_sum_ms: r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                ttft_count: r.get::<_, Option<i64>>(12)?.unwrap_or(0),
            })
        },
    )
}

pub fn get_trend(
    conn: &Connection,
    range: &Range,
    pricing_path: &std::path::Path,
    granularity: Option<TrendGranularity>,
) -> rusqlite::Result<Vec<TrendPoint>> {
    let earliest = if range.from.is_some() { None } else { earliest_timestamp(conn)? };
    let buckets = resolve_buckets(range, earliest, granularity);
    let rows = bucket_source_rows(conn, range, buckets.bucket_expr)?;

    // 逐请求计价(含峰谷/长上下文),再按「时间桶 × 来源」聚合
    let cfg = pricing::load(pricing_path);
    let cost_by_bs = cost_rows(
        conn,
        range,
        &cfg,
        &format!("({}) || char(31) || mu.source", buckets.bucket_expr),
        false,
    )?;
    let mut by_bucket: BTreeMap<String, TrendPoint> = BTreeMap::new();
    // 桶内累计 Σoutput/Σduration 与解码配对的 Σoutput/Σdecode,用于算两种全量加权速度(供核心指标卡迷你趋势线)
    let mut speed: BTreeMap<String, (i64, i64, i64, i64)> = BTreeMap::new();
    for r in &rows {
        let point = by_bucket.entry(r.bucket.clone()).or_insert_with(|| TrendPoint {
            bucket: r.bucket.clone(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_create_tokens: 0,
            tokens_per_sec: None,
            decode_tokens_per_sec: None,
            cost: 0.0,
            by_source: BTreeMap::new(),
            sources: BTreeMap::new(),
            speed_output_tokens: 0,
            speed_duration_ms: 0,
            decode_output_tokens: 0,
            decode_duration_ms: 0,
        });
        let tokens = r.input_tokens + r.output_tokens;
        let src_cost = *cost_by_bs
            .cost
            .get(&format!("{}{}{}", r.bucket, KEY_SEP, r.source))
            .unwrap_or(&0.0);
        point.input_tokens += r.input_tokens;
        point.output_tokens += r.output_tokens;
        point.cache_read_tokens += r.cache_read_tokens;
        point.cache_create_tokens += r.cache_create_tokens;
        point.cost += src_cost;
        if tokens > 0 {
            point.by_source.insert(r.source.clone(), tokens);
        }
        let prompt_tokens = r.input_tokens + r.cache_create_tokens.max(0);
        point.sources.insert(
            r.source.clone(),
            TokenCost {
                tokens,
                cost: src_cost,
                tokens_per_sec: weighted_tokens_per_sec(r.speed_output_tokens, Some(r.speed_duration_ms)),
                decode_tokens_per_sec: weighted_tokens_per_sec(
                    r.decode_output_tokens,
                    Some(r.decode_duration_ms),
                ),
                avg_ttft_ms: if r.ttft_count > 0 {
                    Some((r.ttft_sum_ms as f64 / r.ttft_count as f64).round() as i64)
                } else {
                    None
                },
                cache_hit_rate: calc_hit_rate(r.cache_read_tokens, prompt_tokens),
                speed_output_tokens: r.speed_output_tokens,
                speed_duration_ms: r.speed_duration_ms,
                decode_output_tokens: r.decode_output_tokens,
                decode_duration_ms: r.decode_duration_ms,
                flow_tokens_per_sec: None,
                flow_output_tokens: 0,
                flow_active_ms: 0,
                ttft_sum_ms: r.ttft_sum_ms,
                ttft_count: r.ttft_count,
                cache_read_tokens: r.cache_read_tokens,
                prompt_tokens,
            },
        );
        let s = speed.entry(r.bucket.clone()).or_insert((0, 0, 0, 0));
        s.0 += r.speed_output_tokens;
        s.1 += r.speed_duration_ms;
        s.2 += r.decode_output_tokens;
        s.3 += r.decode_duration_ms;
    }

    let points = fill_buckets(buckets.from, buckets.to, buckets.grain, |bucket| {
        let mut point = by_bucket.get(bucket).cloned().unwrap_or_else(|| TrendPoint {
            bucket: bucket.to_string(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_create_tokens: 0,
            tokens_per_sec: None,
            decode_tokens_per_sec: None,
            cost: 0.0,
            by_source: BTreeMap::new(),
            sources: BTreeMap::new(),
            speed_output_tokens: 0,
            speed_duration_ms: 0,
            decode_output_tokens: 0,
            decode_duration_ms: 0,
        });
        if let Some(&(o, d, do_, dd)) = speed.get(bucket) {
            point.tokens_per_sec = weighted_tokens_per_sec(o, Some(d));
            point.decode_tokens_per_sec = weighted_tokens_per_sec(do_, Some(dd));
            point.speed_output_tokens = o;
            point.speed_duration_ms = d;
            point.decode_output_tokens = do_;
            point.decode_duration_ms = dd;
        }
        point
    });
    if points.is_empty() {
        Ok(by_bucket
            .into_iter()
            .map(|(bucket, mut point)| {
                if let Some(&(o, d, do_, dd)) = speed.get(&bucket) {
                    point.tokens_per_sec = weighted_tokens_per_sec(o, Some(d));
                    point.decode_tokens_per_sec = weighted_tokens_per_sec(do_, Some(dd));
                    point.speed_output_tokens = o;
                    point.speed_duration_ms = d;
                    point.decode_output_tokens = do_;
                    point.decode_duration_ms = dd;
                }
                point
            })
            .collect())
    } else {
        Ok(points)
    }
}

pub fn get_trend_by_model(
    conn: &Connection,
    range: &Range,
    pricing_path: &std::path::Path,
    granularity: Option<TrendGranularity>,
) -> rusqlite::Result<Vec<ModelTrendPoint>> {
    let earliest = if range.from.is_some() { None } else { earliest_timestamp(conn)? };
    let buckets = resolve_buckets(range, earliest, granularity);
    let (rows, _params) = bucket_model_rows(conn, range, "", "", buckets.bucket_expr)?;

    let cfg = pricing::load(pricing_path);
    // 逐请求计价后按「桶 × 模型」聚合(组合键用 \x1f 拼接)
    let cost_by_bm = cost_rows(
        conn,
        range,
        &cfg,
        &format!("({}) || char(31) || mu.model_id", buckets.bucket_expr),
        false,
    )?;
    let mut by_bucket: BTreeMap<String, BTreeMap<String, TokenCost>> = BTreeMap::new();
    for r in &rows {
        let models = by_bucket.entry(r.bucket.clone()).or_default();
        // 总 token = 输入 + 输出(zcode provider_total_tokens 口径;缓存读/写是输入子集,不叠加)
        let tokens = r.input_tokens + r.output_tokens;
        let cost = *cost_by_bm
            .cost
            .get(&format!("{}{}{}", r.bucket, KEY_SEP, r.model_id))
            .unwrap_or(&0.0);
        let prompt_tokens = r.input_tokens + r.cache_create_tokens.max(0);
        models.insert(
            r.model_id.clone(),
            TokenCost {
                tokens,
                cost,
                tokens_per_sec: weighted_tokens_per_sec(r.speed_output_tokens, Some(r.speed_duration_ms)),
                decode_tokens_per_sec: weighted_tokens_per_sec(
                    r.decode_output_tokens,
                    Some(r.decode_duration_ms),
                ),
                avg_ttft_ms: if r.ttft_count > 0 {
                    Some((r.ttft_sum_ms as f64 / r.ttft_count as f64).round() as i64)
                } else {
                    None
                },
                cache_hit_rate: calc_hit_rate(r.cache_read_tokens, prompt_tokens),
                speed_output_tokens: r.speed_output_tokens,
                speed_duration_ms: r.speed_duration_ms,
                decode_output_tokens: r.decode_output_tokens,
                decode_duration_ms: r.decode_duration_ms,
                flow_tokens_per_sec: None,
                flow_output_tokens: 0,
                flow_active_ms: 0,
                ttft_sum_ms: r.ttft_sum_ms,
                ttft_count: r.ttft_count,
                cache_read_tokens: r.cache_read_tokens,
                prompt_tokens,
            },
        );
    }

    let points = fill_buckets(buckets.from, buckets.to, buckets.grain, |bucket| ModelTrendPoint {
        bucket: bucket.to_string(),
        models: by_bucket.get(bucket).cloned().unwrap_or_default(),
    });
    if points.is_empty() {
        Ok(by_bucket
            .into_iter()
            .map(|(bucket, models)| ModelTrendPoint { bucket, models })
            .collect())
    } else {
        Ok(points)
    }
}

/// 按供应商拆分的趋势:费用要按模型折算,所以分桶先到模型粒度再归并进供应商
pub fn get_trend_by_provider(
    conn: &Connection,
    range: &Range,
    pricing_path: &std::path::Path,
    granularity: Option<TrendGranularity>,
) -> rusqlite::Result<Vec<ProviderTrendPoint>> {
    let earliest = if range.from.is_some() { None } else { earliest_timestamp(conn)? };
    let buckets = resolve_buckets(range, earliest, granularity);

    // provider 粒度的分桶查询(到模型一级,便于折算费用)
    let (where_sql, params) = build_where(range);
    // 逐请求计价改造后 model_id 等列不再参与本查询计算,保留以维持 SQL 列序
    #[allow(dead_code)]
    struct Row {
        bucket: String,
        provider_id: String,
        model_id: String,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_create_tokens: i64,
        speed_duration_ms: i64,
        speed_output_tokens: i64,
        decode_duration_ms: i64,
        decode_output_tokens: i64,
        ttft_sum_ms: i64,
        ttft_count: i64,
    }
    let rows = query_rows(
        conn,
        &format!(
            "SELECT {} AS bucket,
                    mu.provider_id AS providerId,
                    mu.model_id AS modelId,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    SUM(mu.cache_read_input_tokens) AS cacheReadTokens,
                    SUM(mu.cache_creation_input_tokens) AS cacheCreateTokens,
                    {},
                    {},
                    {}
             {} {}
             GROUP BY bucket, mu.provider_id, mu.model_id",
            buckets.bucket_expr, SPEED_SUMS, DECODE_SUMS, TTFT_SUMS, FROM_CLAUSE, where_sql
        ),
        &params,
        |r| {
            Ok(Row {
                bucket: r.get(0)?,
                provider_id: r.get(1)?,
                model_id: r.get(2)?,
                input_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                cache_read_tokens: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                cache_create_tokens: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                speed_duration_ms: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                speed_output_tokens: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                decode_duration_ms: r.get::<_, i64>(9)?,
                decode_output_tokens: r.get::<_, i64>(10)?,
                ttft_sum_ms: r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                ttft_count: r.get::<_, Option<i64>>(12)?.unwrap_or(0),
            })
        },
    )?;

    let cfg = pricing::load(pricing_path);
    // 逐请求计价后按「桶 × 供应商」聚合
    let cost_by_bp = cost_rows(
        conn,
        range,
        &cfg,
        &format!("({}) || char(31) || mu.provider_id", buckets.bucket_expr),
        false,
    )?;
    let mut by_bucket: BTreeMap<String, BTreeMap<String, TokenCost>> = BTreeMap::new();
    // 桶 × 供应商 累计 Σoutput/Σduration 与解码配对 Σ,用于算两种加权速度
    let mut speed: BTreeMap<String, BTreeMap<String, (i64, i64, i64, i64)>> = BTreeMap::new();
    for r in &rows {
        let providers = by_bucket.entry(r.bucket.clone()).or_default();
        // 总 token = 输入 + 输出(zcode provider_total_tokens 口径;缓存读/写是输入子集,不叠加)
        let tokens = r.input_tokens + r.output_tokens;
        let cost = *cost_by_bp
            .cost
            .get(&format!("{}{}{}", r.bucket, KEY_SEP, r.provider_id))
            .unwrap_or(&0.0);
        let acc = providers.entry(r.provider_id.clone()).or_default();
        acc.tokens += tokens;
        // cost_by_bp 已按 (bucket, provider_id) 聚合，直接赋值而非按模型循环累加
        acc.cost = cost;
        acc.ttft_sum_ms += r.ttft_sum_ms;
        acc.ttft_count += r.ttft_count;
        acc.avg_ttft_ms = if acc.ttft_count > 0 {
            Some((acc.ttft_sum_ms as f64 / acc.ttft_count as f64).round() as i64)
        } else {
            None
        };
        acc.cache_read_tokens += r.cache_read_tokens;
        acc.prompt_tokens += r.input_tokens + r.cache_create_tokens.max(0);
        acc.cache_hit_rate = calc_hit_rate(acc.cache_read_tokens, acc.prompt_tokens);
        let s = speed
            .entry(r.bucket.clone())
            .or_default()
            .entry(r.provider_id.clone())
            .or_insert((0, 0, 0, 0));
        s.0 += r.speed_output_tokens;
        s.1 += r.speed_duration_ms;
        s.2 += r.decode_output_tokens;
        s.3 += r.decode_duration_ms;
    }

    let points = fill_buckets(buckets.from, buckets.to, buckets.grain, |bucket| {
        let mut providers = by_bucket.get(bucket).cloned().unwrap_or_default();
        if let Some(sp) = speed.get(bucket) {
            for (pid, tc) in providers.iter_mut() {
                if let Some(&(o, d, do_, dd)) = sp.get(pid) {
                    tc.tokens_per_sec = weighted_tokens_per_sec(o, Some(d));
                    tc.decode_tokens_per_sec = weighted_tokens_per_sec(do_, Some(dd));
                    tc.speed_output_tokens = o;
                    tc.speed_duration_ms = d;
                    tc.decode_output_tokens = do_;
                    tc.decode_duration_ms = dd;
                }
            }
        }
        ProviderTrendPoint { bucket: bucket.to_string(), providers }
    });
    if points.is_empty() {
        Ok(by_bucket
            .into_iter()
            .map(|(bucket, mut providers)| {
                if let Some(sp) = speed.get(&bucket) {
                    for (pid, tc) in providers.iter_mut() {
                        if let Some(&(o, d, do_, dd)) = sp.get(pid) {
                            tc.tokens_per_sec = weighted_tokens_per_sec(o, Some(d));
                            tc.decode_tokens_per_sec = weighted_tokens_per_sec(do_, Some(dd));
                            tc.speed_output_tokens = o;
                            tc.speed_duration_ms = d;
                            tc.decode_output_tokens = do_;
                            tc.decode_duration_ms = dd;
                        }
                    }
                }
                ProviderTrendPoint { bucket, providers }
            })
            .collect())
    } else {
        Ok(points)
    }
}

/// 将范围内真实工具报错（`tool_usage_with_session.status = 'error'`，不含 `expected_nonzero`）
/// 按同 `(source, session_id)` 最近前置非运行态 `model_usage` 行归属到模型/代理/供应商/项目，
/// 与内存分析引擎 `analytics.rs` 及请求日志保持严格同口径。
#[derive(Default)]
struct ToolErrorAttribution {
    by_model: HashMap<String, i64>,
    by_agent: HashMap<String, i64>,
    by_provider: HashMap<String, i64>,
    by_provider_model: HashMap<String, i64>,
    by_project: HashMap<String, i64>,
}

fn attribute_tool_errors(
    conn: &Connection,
    range: &Range,
) -> rusqlite::Result<ToolErrorAttribution> {
    use rusqlite::types::Value as SqlVal;

    let has_tool_view: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='view' AND name='tool_usage_with_session')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_tool_view {
        return Ok(ToolErrorAttribution::default());
    }

    let mut conds = vec![
        "status = 'error'".to_string(),
        "COALESCE(session_id, '') <> ''".to_string(),
    ];
    let mut vals: Vec<SqlVal> = Vec::new();
    if let Some(f) = range.from {
        conds.push("started_at >= ?".into());
        vals.push(SqlVal::Integer(f));
    }
    if let Some(t) = range.to {
        conds.push("started_at <= ?".into());
        vals.push(SqlVal::Integer(t));
    }
    let tool_sql = format!(
        "SELECT source, session_id, started_at FROM tool_usage_with_session WHERE {}",
        conds.join(" AND ")
    );
    let mut st = conn.prepare(&tool_sql)?;
    let error_rows: Vec<(String, String, i64)> = st
        .query_map(params_from_iter(vals.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    if error_rows.is_empty() {
        return Ok(ToolErrorAttribution::default());
    }

    let distinct_sids: Vec<String> = {
        let set: HashSet<String> = error_rows.iter().map(|(_, sid, _)| sid.clone()).collect();
        set.into_iter().collect()
    };

    struct CandidateRow {
        started_at: i64,
        model_id: String,
        provider_id: String,
        agent: String,
        has_sess: bool,
        project_dir: String,
    }

    let mut by_sess: HashMap<(String, String), Vec<CandidateRow>> = HashMap::new();
    for chunk in distinct_sids.chunks(400) {
        let ph = vec!["?"; chunk.len()].join(",");
        let bind: Vec<SqlVal> = chunk.iter().map(|s| SqlVal::Text(s.clone())).collect();
        let sql = format!(
            "SELECT mu.source, mu.session_id, mu.started_at, mu.model_id, mu.provider_id,
                    COALESCE(mu.agent, ''),
                    CASE WHEN s.id IS NOT NULL THEN 1 ELSE 0 END,
                    COALESCE(p.directory, s.directory, '')
             FROM model_usage mu
             LEFT JOIN session s ON s.id = mu.session_id
             LEFT JOIN session p ON p.id = s.parent_id
             WHERE mu.status <> 'running' AND mu.session_id IN ({ph})"
        );
        let mut mst = conn.prepare(&sql)?;
        let rows = mst.query_map(params_from_iter(bind.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                CandidateRow {
                    started_at: r.get(2)?,
                    model_id: r.get(3)?,
                    provider_id: r.get(4)?,
                    agent: r.get(5)?,
                    has_sess: r.get::<_, i64>(6)? != 0,
                    project_dir: r.get(7)?,
                },
            ))
        })?;
        for row in rows {
            let (src, sid, cand) = row?;
            by_sess.entry((src, sid)).or_default().push(cand);
        }
    }

    for list in by_sess.values_mut() {
        list.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.model_id.cmp(&b.model_id))
                .then_with(|| a.provider_id.cmp(&b.provider_id))
                .then_with(|| a.agent.cmp(&b.agent))
        });
    }

    let mut out = ToolErrorAttribution::default();
    for (src, sid, ts) in error_rows {
        let Some(list) = by_sess.get(&(src.clone(), sid)) else {
            continue;
        };
        if list.is_empty() {
            continue;
        }
        let pos = list.partition_point(|c| c.started_at <= ts);
        let matched = &list[if pos > 0 { pos - 1 } else { 0 }];
        *out.by_model
            .entry(format!("{src}{KEY_SEP}{}", matched.model_id))
            .or_insert(0) += 1;
        *out.by_agent
            .entry(format!("{src}{KEY_SEP}{}", matched.agent))
            .or_insert(0) += 1;
        *out.by_provider
            .entry(format!("{src}{KEY_SEP}{}", matched.provider_id))
            .or_insert(0) += 1;
        *out.by_provider_model
            .entry(format!(
                "{src}{KEY_SEP}{}{KEY_SEP}{}",
                matched.provider_id, matched.model_id
            ))
            .or_insert(0) += 1;
        if matched.has_sess {
            *out.by_project
                .entry(matched.project_dir.clone())
                .or_insert(0) += 1;
        }
    }
    Ok(out)
}

/// 按来源 × 模型汇总:合并模型、供应商、项目的统计口径与请求日志完全对齐
pub fn get_model_stats(conn: &Connection, range: &Range, pricing_path: &std::path::Path) -> rusqlite::Result<Vec<ModelStat>> {
    let (where_sql, params) = build_where(range);
    let rows = query_rows(
        conn,
        &format!(
            "SELECT mu.source AS source,
                    mu.model_id AS modelId,
                    COALESCE(SUM(mu.call_count), 0) AS requests,
                    COUNT(DISTINCT {SESSION_KEY}) AS sessions,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    SUM(mu.cache_read_input_tokens) AS cacheReadTokens,
                    SUM(mu.cache_creation_input_tokens) AS cacheCreateTokens,
                    {SPEED_SUMS},
                    {DECODE_SUMS},
                    AVG(mu.time_to_first_token_ms) AS avgTtftMs,
                    COALESCE(SUM(mu.time_to_first_token_ms), 0) AS ttftSumMs,
                    COUNT(mu.time_to_first_token_ms) AS ttftCount
             {FROM_CLAUSE} {where_sql}
             GROUP BY mu.source, mu.model_id
             ORDER BY requests DESC"
        ),
        &params,
        |r| {
            let output_tokens = r.get::<_, Option<i64>>(5)?.unwrap_or(0);
            let speed_duration_ms = r.get::<_, Option<i64>>(8)?.unwrap_or(0);
            let speed_output_tokens = r.get::<_, Option<i64>>(9)?.unwrap_or(0);
            let decode_duration_ms = r.get::<_, i64>(10)?;
            let decode_output_tokens = r.get::<_, i64>(11)?;
            Ok(ModelStat {
                source: r.get(0)?,
                model_id: r.get(1)?,
                requests: r.get(2)?,
                sessions: r.get(3)?,
                input_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                output_tokens,
                cache_read_tokens: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                cache_create_tokens: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                tokens_per_sec: weighted_tokens_per_sec(speed_output_tokens, Some(speed_duration_ms)),
                decode_tokens_per_sec: weighted_tokens_per_sec(
                    decode_output_tokens,
                    Some(decode_duration_ms),
                ),
                avg_ttft_ms: r.get::<_, Option<f64>>(12)?.map(|v| v.round() as i64),
                cost: 0.0,
                currency: None,
                priced: false,
                errors: 0,
                speed_output_tokens,
                speed_duration_ms,
                decode_output_tokens,
                decode_duration_ms,
                ttft_sum_ms: r.get::<_, i64>(13)?,
                ttft_count: r.get::<_, i64>(14)?,
            })
        },
    )?;

    // 逐请求计价(含峰谷/长上下文),再按 (source, model) 聚合：
    // 同一模型在 zcode / DSH 的速率与费用必须分行，不能混算
    let cfg = pricing::load(pricing_path);
    let agg = cost_rows(conn, range, &cfg, "mu.source || char(31) || mu.model_id", false)?;
    let cost_by_key = agg.cost;
    let unpriced_set = agg.unpriced;

    // 错误数 = 模型请求报错（call_count 口径）+ 归属到该模型的真实工具报错（不含 expected_nonzero）
    let (conds, err_params) = range_conds("mu.started_at", range);
    let err_where = if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    };
    let err_rows = query_rows(
        conn,
        &format!(
            "SELECT mu.source || char(31) || mu.model_id AS k,
                    COALESCE(SUM(CASE WHEN mu.status = 'error' THEN mu.call_count ELSE 0 END), 0) AS errors
             FROM model_usage mu {err_where}
             GROUP BY mu.source, mu.model_id"
        ),
        &err_params,
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
    )?;
    let mut errors_by_key: HashMap<String, i64> = err_rows.into_iter().collect();
    let tool_errs = attribute_tool_errors(conn, range)?;
    for (k, n) in tool_errs.by_model {
        *errors_by_key.entry(k).or_insert(0) += n;
    }

    Ok(rows
        .into_iter()
        .map(|mut s| {
            let key = format!("{}\x1f{}", s.source, s.model_id);
            s.cost = cost_by_key.get(&key).copied().unwrap_or(0.0);
            // 费用符号跟随该模型价格表条目的币种(与「模型单价」逐行显示一致)
            s.currency = cfg.models.get(&s.model_id).and_then(|e| e.currency.clone());
            s.priced = !unpriced_set.contains(&s.model_id);
            s.errors = errors_by_key.get(&key).copied().unwrap_or(0);
            s
        })
        .collect())
}

/// 各来源在区间内的 Token 总量；侧栏用它横向比较，因此调用方必须传**未筛选**的连接
pub fn get_source_totals(conn: &Connection, range: &Range) -> rusqlite::Result<Vec<SourceTotal>> {
    let (where_sql, params) = build_where(range);
    query_rows(
        conn,
        &format!(
            "SELECT mu.source AS source,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    COALESCE(SUM(mu.call_count), 0) AS requests
             {FROM_CLAUSE} {where_sql}
             GROUP BY mu.source
             ORDER BY requests DESC"
        ),
        &params,
        |r| {
            Ok(SourceTotal {
                source: r.get(0)?,
                input_tokens: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                requests: r.get(3)?,
            })
        },
    )
}

/// 按代理(agent 列)汇总;模式同 get_model_stats,但无费用(费用按模型定价,代理维度不折算)
pub fn get_agent_stats(conn: &Connection, range: &Range) -> rusqlite::Result<Vec<AgentStat>> {
    let (where_sql, params) = build_where(range);
    let rows = query_rows(
        conn,
        &format!(
            "SELECT mu.source AS source,
                    mu.agent AS agent,
                    COALESCE(SUM(mu.call_count), 0) AS requests,
                    COUNT(DISTINCT {SESSION_KEY}) AS sessions,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    SUM(mu.cache_read_input_tokens) AS cacheReadTokens,
                    SUM(mu.cache_creation_input_tokens) AS cacheCreateTokens,
                    {SPEED_SUMS},
                    {DECODE_SUMS},
                    AVG(mu.time_to_first_token_ms) AS avgTtftMs
             {FROM_CLAUSE} {where_sql}
             GROUP BY mu.source, mu.agent
             ORDER BY requests DESC"
        ),
        &params,
        |r| {
            let output_tokens = r.get::<_, Option<i64>>(5)?.unwrap_or(0);
            let speed_duration_ms = r.get::<_, Option<i64>>(8)?.unwrap_or(0);
            let speed_output_tokens = r.get::<_, Option<i64>>(9)?.unwrap_or(0);
            Ok(AgentStat {
                source: r.get(0)?,
                agent: r.get(1)?,
                requests: r.get(2)?,
                sessions: r.get(3)?,
                input_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                output_tokens,
                cache_read_tokens: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                cache_create_tokens: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                tokens_per_sec: weighted_tokens_per_sec(speed_output_tokens, Some(speed_duration_ms)),
                decode_tokens_per_sec: weighted_tokens_per_sec(
                    r.get::<_, i64>(11)?,
                    Some(r.get::<_, i64>(10)?),
                ),
                avg_ttft_ms: r.get::<_, Option<f64>>(12)?.map(|v| v.round() as i64),
                errors: 0,
            })
        },
    )?;

    // 错误数 = 模型请求报错 + 归属到该代理的真实工具报错
    let (conds, err_params) = range_conds("mu.started_at", range);
    let err_where = if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    };
    let err_rows = query_rows(
        conn,
        &format!(
            "SELECT mu.source || char(31) || COALESCE(mu.agent, '') AS k,
                    COALESCE(SUM(CASE WHEN mu.status = 'error' THEN mu.call_count ELSE 0 END), 0) AS errors
             FROM model_usage mu {err_where}
             GROUP BY mu.source, mu.agent"
        ),
        &err_params,
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
    )?;
    let mut errors_by_key: HashMap<String, i64> = err_rows.into_iter().collect();
    let tool_errs = attribute_tool_errors(conn, range)?;
    for (k, n) in tool_errs.by_agent {
        *errors_by_key.entry(k).or_insert(0) += n;
    }

    Ok(rows
        .into_iter()
        .map(|mut s| {
            let key = format!("{}\x1f{}", s.source, s.agent.clone().unwrap_or_default());
            s.errors = errors_by_key.get(&key).copied().unwrap_or(0);
            s
        })
        .collect())
}

/// 目录路径取最后一段作为项目名,兼容 `/` 与 Windows `\` 分隔
fn base_name(dir: &str) -> String {
    let trimmed = dir.trim_end_matches(['/', '\\']);
    match trimmed.rsplit(['/', '\\']).next() {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => dir.to_string(),
    }
}

pub fn get_project_stats(conn: &Connection, range: &Range, pricing_path: &std::path::Path) -> rusqlite::Result<Vec<ProjectStat>> {
    let (where_sql, params) = build_where(range);
    let rows = query_rows(
        conn,
        &format!(
            "SELECT {PROJECT_DIR} AS directory,
                    COALESCE(SUM(mu.call_count), 0) AS requests,
                    COUNT(DISTINCT {SESSION_KEY}) AS sessions,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    SUM(mu.cache_read_input_tokens) AS cacheReadTokens,
                    SUM(mu.cache_creation_input_tokens) AS cacheCreateTokens,
                    SUM(mu.input_tokens + mu.output_tokens) AS totalTokens,
                    {SPEED_SUMS},
                    {DECODE_SUMS},
                    AVG(mu.time_to_first_token_ms) AS avgTtftMs
             {FROM_CLAUSE} {where_sql}
             GROUP BY {PROJECT_DIR}
             ORDER BY totalTokens DESC"
        ),
        &params,
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                r.get::<_, Option<i64>>(9)?.unwrap_or(0),
                r.get::<_, i64>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, Option<f64>>(12)?.map(|v| v.round() as i64),
            ))
        },
    )?;

    // 逐请求计价后按项目目录聚合(键与 PROJECT_DIR 一致,子代理行归到父会话目录);
    // 分币种各自留存,目录下混用两种定价时费用列要并排展示
    let cfg = pricing::load(pricing_path);
    let agg = cost_rows(conn, range, &cfg, PROJECT_DIR, true)?;
    let rate = cfg.usd_cny_rate;

    // 错误数 = 模型请求报错 + 归属到该项目的真实工具报错
    let (conds, err_params) = range_conds("mu.started_at", range);
    let err_where = if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    };
    let err_rows = query_rows(
        conn,
        &format!(
            "SELECT {PROJECT_DIR} AS directory,
                    COALESCE(SUM(CASE WHEN mu.status = 'error' THEN mu.call_count ELSE 0 END), 0) AS errors
             {FROM_CLAUSE} {err_where}
             GROUP BY {PROJECT_DIR}"
        ),
        &err_params,
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
    )?;
    let mut errors_by_dir: HashMap<String, i64> = err_rows.into_iter().collect();
    let tool_errs = attribute_tool_errors(conn, range)?;
    for (dir, n) in tool_errs.by_project {
        *errors_by_dir.entry(dir).or_insert(0) += n;
    }

    let src_rows = query_rows(
        conn,
        &format!(
            "SELECT {PROJECT_DIR} AS directory,
                    mu.source AS source,
                    SUM(COALESCE(mu.input_tokens, 0) + COALESCE(mu.output_tokens, 0)) AS tokens
             {FROM_CLAUSE} {where_sql}
             GROUP BY {PROJECT_DIR}, mu.source"
        ),
        &params,
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
            ))
        },
    )?;
    let mut source_by_dir: HashMap<String, BTreeMap<String, i64>> = HashMap::new();
    for (dir, source, tokens) in src_rows {
        if tokens > 0 {
            *source_by_dir.entry(dir).or_default().entry(source).or_insert(0) += tokens;
        }
    }

    let model_rows = query_rows(
        conn,
        &format!(
            "SELECT {PROJECT_DIR} AS directory,
                    mu.model_id AS modelId,
                    SUM(COALESCE(mu.input_tokens, 0) + COALESCE(mu.output_tokens, 0)) AS tokens
             {FROM_CLAUSE} {where_sql}
             GROUP BY {PROJECT_DIR}, mu.model_id"
        ),
        &params,
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
            ))
        },
    )?;
    let mut model_by_dir: HashMap<String, BTreeMap<String, i64>> = HashMap::new();
    for (dir, model_id, tokens) in model_rows {
        if tokens > 0 {
            *model_by_dir.entry(dir).or_default().entry(model_id).or_insert(0) += tokens;
        }
    }

    Ok(rows
        .into_iter()
        .map(|(directory, requests, sessions, input_tokens, output_tokens, cache_read_tokens, cache_create_tokens, total_tokens, speed_duration_ms, speed_output_tokens, decode_duration_ms, decode_output_tokens, avg_ttft_ms)| {
            let (cost_usd, cost_cny) = agg.split(&directory, rate);
            let by_source = source_by_dir.remove(&directory).unwrap_or_default();
            let by_model = model_by_dir.remove(&directory).unwrap_or_default();
            let mut s = ProjectStat {
                name: base_name(&directory),
                cost: cost_usd + cost_cny / rate,
                cost_usd,
                cost_cny,
                directory,
                requests,
                sessions,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_create_tokens,
                total_tokens,
                tokens_per_sec: None,
                decode_tokens_per_sec: None,
                avg_ttft_ms,
                errors: 0,
                by_source,
                by_model,
            };
            s.tokens_per_sec = weighted_tokens_per_sec(speed_output_tokens, Some(speed_duration_ms));
            s.decode_tokens_per_sec = weighted_tokens_per_sec(decode_output_tokens, Some(decode_duration_ms));
            s.errors = errors_by_dir.get(&s.directory).copied().unwrap_or(0);
            s
        })
        .collect())
}

/// 按供应商统计:provider_id 到名称的映射读自 zcode 配置文件
pub fn get_provider_stats(
    conn: &Connection,
    range: &Range,
    pricing_path: &std::path::Path,
    names: &HashMap<String, String>,
) -> rusqlite::Result<Vec<ProviderStat>> {
    let (where_sql, params) = build_where(range);
    struct Agg {
        requests: i64,
        sessions: i64,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_create_tokens: i64,
        speed_duration_ms: i64,
        speed_output_tokens: i64,
        avg_ttft_ms: Option<i64>,
        ttft_sum_ms: i64,
        ttft_count: i64,
    }
    let rows = query_rows(
        conn,
        &format!(
            "SELECT mu.source AS source,
                    mu.provider_id AS providerId,
                    COALESCE(SUM(mu.call_count), 0) AS requests,
                    COUNT(DISTINCT {SESSION_KEY}) AS sessions,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    SUM(mu.cache_read_input_tokens) AS cacheReadTokens,
                    SUM(mu.cache_creation_input_tokens) AS cacheCreateTokens,
                    {SPEED_SUMS},
                    {DECODE_SUMS},
                    AVG(mu.time_to_first_token_ms) AS avgTtftMs,
                    COALESCE(SUM(mu.time_to_first_token_ms), 0) AS ttftSumMs,
                    COUNT(mu.time_to_first_token_ms) AS ttftCount
             {FROM_CLAUSE} {where_sql}
             GROUP BY mu.source, mu.provider_id"
        ),
        &params,
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                Agg {
                    requests: r.get(2)?,
                    sessions: r.get(3)?,
                    input_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    output_tokens: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    cache_read_tokens: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                    cache_create_tokens: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                    speed_duration_ms: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                    speed_output_tokens: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
                    avg_ttft_ms: r.get::<_, Option<f64>>(12)?.map(|v| v.round() as i64),
                    ttft_sum_ms: r.get::<_, i64>(13)?,
                    ttft_count: r.get::<_, i64>(14)?,
                },
                (r.get::<_, i64>(10)?, r.get::<_, i64>(11)?),
            ))
        },
    )?;

    // 来源 × 供应商 × 模型分组:费用折算和展开行的模型明细都用它（避免不同源同名 provider_id 串行）
    struct PerModel {
        source: String,
        provider_id: String,
        model_id: String,
        requests: i64,
        sessions: i64,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_create_tokens: i64,
        speed_duration_ms: i64,
        speed_output_tokens: i64,
        decode_duration_ms: i64,
        decode_output_tokens: i64,
        avg_ttft_ms: Option<i64>,
        ttft_sum_ms: i64,
        ttft_count: i64,
    }
    let per_model = query_rows(
        conn,
        &format!(
            "SELECT mu.source AS source,
                    mu.provider_id AS providerId,
                    mu.model_id AS modelId,
                    COALESCE(SUM(mu.call_count), 0) AS requests,
                    COUNT(DISTINCT {SESSION_KEY}) AS sessions,
                    SUM(mu.input_tokens) AS inputTokens,
                    SUM(mu.output_tokens) AS outputTokens,
                    SUM(mu.cache_read_input_tokens) AS cacheReadTokens,
                    SUM(mu.cache_creation_input_tokens) AS cacheCreateTokens,
                    {SPEED_SUMS},
                    {DECODE_SUMS},
                    AVG(mu.time_to_first_token_ms) AS avgTtftMs,
                    COALESCE(SUM(mu.time_to_first_token_ms), 0) AS ttftSumMs,
                    COUNT(mu.time_to_first_token_ms) AS ttftCount
             {FROM_CLAUSE} {where_sql}
             GROUP BY mu.source, mu.provider_id, mu.model_id"
        ),
        &params,
        |r| {
            Ok(PerModel {
                source: r.get(0)?,
                provider_id: r.get(1)?,
                model_id: r.get(2)?,
                requests: r.get(3)?,
                sessions: r.get(4)?,
                input_tokens: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                cache_read_tokens: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                cache_create_tokens: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                speed_duration_ms: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
                speed_output_tokens: r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                decode_duration_ms: r.get::<_, i64>(11)?,
                decode_output_tokens: r.get::<_, i64>(12)?,
                avg_ttft_ms: r.get::<_, Option<f64>>(13)?.map(|v| v.round() as i64),
                ttft_sum_ms: r.get::<_, i64>(14)?,
                ttft_count: r.get::<_, i64>(15)?,
            })
        },
    )?;

    // 错误数 = 模型请求报错 + 真实工具报错：同时按「来源 × 供应商」与「来源 × 供应商 × 模型」统计
    let (conds, err_params) = range_conds("mu.started_at", range);
    let err_where = if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    };
    let pm_err_rows = query_rows(
        conn,
        &format!(
            "SELECT mu.source || char(31) || mu.provider_id || char(31) || mu.model_id AS k,
                    COALESCE(SUM(CASE WHEN mu.status = 'error' THEN mu.call_count ELSE 0 END), 0) AS errors
             FROM model_usage mu {err_where}
             GROUP BY mu.source, mu.provider_id, mu.model_id"
        ),
        &err_params,
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
    )?;
    let mut errors_by_pm: HashMap<String, i64> = pm_err_rows.into_iter().collect();
    let tool_errs = attribute_tool_errors(conn, range)?;
    for (k, n) in tool_errs.by_provider_model {
        *errors_by_pm.entry(k).or_insert(0) += n;
    }

    // 逐请求计价后按「来源 × 供应商 × 模型」聚合(供应商总额 = 其下模型之和);
    // 同时留一份按供应商的人民币金额,供应商可能同时挂两种币种定价的模型
    let cfg = pricing::load(pricing_path);
    let agg = cost_rows(
        conn,
        range,
        &cfg,
        "mu.source || char(31) || mu.provider_id || char(31) || mu.model_id",
        false,
    )?;
    let cost_by_pm = &agg.cost;
    let rate = cfg.usd_cny_rate;
    let mut cost_by_provider: HashMap<(String, String), f64> = HashMap::new();
    // 供应商侧的人民币金额(美元口径):一个供应商可能同时挂两种币种定价的模型
    let mut cost_cny_by_provider: HashMap<(String, String), f64> = HashMap::new();
    let mut models_by_provider: HashMap<(String, String), Vec<ProviderModelStat>> = HashMap::new();
    for r in &per_model {
        let pm_key = format!("{}{}{}{}{}", r.source, KEY_SEP, r.provider_id, KEY_SEP, r.model_id);
        let sp_key = (r.source.clone(), r.provider_id.clone());
        let cost = *cost_by_pm.get(&pm_key).unwrap_or(&0.0);
        // 币种由模型的价格条目决定:供应商 × 模型 这一格必然单币种,供应商整体可能混用
        let currency = cfg.models.get(&r.model_id).and_then(|e| e.currency.clone());
        *cost_by_provider.entry(sp_key.clone()).or_insert(0.0) += cost;
        if pricing::is_cny_currency(currency.as_deref()) {
            *cost_cny_by_provider.entry(sp_key.clone()).or_insert(0.0) += cost;
        }
        models_by_provider.entry(sp_key).or_default().push(ProviderModelStat {
            model_id: r.model_id.clone(),
            requests: r.requests,
            sessions: r.sessions,
            input_tokens: r.input_tokens,
            output_tokens: r.output_tokens,
            cache_read_tokens: r.cache_read_tokens,
            cache_create_tokens: r.cache_create_tokens,
            total_tokens: r.input_tokens + r.output_tokens,
            tokens_per_sec: weighted_tokens_per_sec(r.speed_output_tokens, Some(r.speed_duration_ms)),
            decode_tokens_per_sec: weighted_tokens_per_sec(
                r.decode_output_tokens,
                Some(r.decode_duration_ms),
            ),
            avg_ttft_ms: r.avg_ttft_ms,
            cost,
            currency,
            priced: !agg.unpriced.contains(&r.model_id),
            errors: errors_by_pm.get(&pm_key).copied().unwrap_or(0),
            speed_output_tokens: r.speed_output_tokens,
            speed_duration_ms: r.speed_duration_ms,
            decode_output_tokens: r.decode_output_tokens,
            decode_duration_ms: r.decode_duration_ms,
            ttft_sum_ms: r.ttft_sum_ms,
            ttft_count: r.ttft_count,
        });
    }
    for models in models_by_provider.values_mut() {
        models.sort_by(|a, b| b.total_tokens.cmp(&a.total_tokens).then_with(|| a.model_id.cmp(&b.model_id)));
    }

    let err_rows = query_rows(
        conn,
        &format!(
            "SELECT mu.source || char(31) || mu.provider_id AS k,
                    COALESCE(SUM(CASE WHEN mu.status = 'error' THEN mu.call_count ELSE 0 END), 0) AS errors
             FROM model_usage mu {err_where}
             GROUP BY mu.source, mu.provider_id"
        ),
        &err_params,
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
    )?;
    let mut errors_by_provider: HashMap<String, i64> = err_rows.into_iter().collect();
    for (k, n) in tool_errs.by_provider {
        *errors_by_provider.entry(k).or_insert(0) += n;
    }

    let mut result: Vec<ProviderStat> = rows
        .into_iter()
        .map(|(source, provider_id, a, (decode_duration_ms, decode_output_tokens))| {
            let total_tokens = a.input_tokens + a.output_tokens;
            let sp_key = (source.clone(), provider_id.clone());
            let err_key = format!("{}{}{}", source, KEY_SEP, provider_id);
            let cost_cny_usd = cost_cny_by_provider.get(&sp_key).copied().unwrap_or(0.0);
            let cost = cost_by_provider.get(&sp_key).copied().unwrap_or(0.0);
            ProviderStat {
                source,
                name: names.get(&provider_id).cloned().unwrap_or_else(|| provider_id.clone()),
                total_tokens,
                tokens_per_sec: weighted_tokens_per_sec(a.speed_output_tokens, Some(a.speed_duration_ms)),
                decode_tokens_per_sec: weighted_tokens_per_sec(decode_output_tokens, Some(decode_duration_ms)),
                avg_ttft_ms: a.avg_ttft_ms,
                cost,
                cost_usd: cost - cost_cny_usd,
                cost_cny: cost_cny_usd * rate,
                errors: errors_by_provider.get(&err_key).copied().unwrap_or(0),
                models: models_by_provider.remove(&sp_key).unwrap_or_default(),
                provider_id,
                requests: a.requests,
                sessions: a.sessions,
                input_tokens: a.input_tokens,
                output_tokens: a.output_tokens,
                cache_read_tokens: a.cache_read_tokens,
                cache_create_tokens: a.cache_create_tokens,
                speed_output_tokens: a.speed_output_tokens,
                speed_duration_ms: a.speed_duration_ms,
                decode_output_tokens,
                decode_duration_ms,
                ttft_sum_ms: a.ttft_sum_ms,
                ttft_count: a.ttft_count,
            }
        })
        .collect();
    result.sort_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });
    Ok(result)
}

/// 请求日志:按根会话分组返回。子代理会话(session.parent_id 指向父会话)的请求
/// 归入父会话组,分页单位是根会话,total 为范围内根会话总数。
pub fn get_request_log(
    conn: &Connection,
    range: &Range,
    page: i64,
    page_size: i64,
    pricing_path: &std::path::Path,
) -> rusqlite::Result<RequestLogResponse> {
    get_request_log_filtered(
        conn,
        range,
        page,
        page_size,
        pricing_path,
        DataScope::All,
        &RequestLogFilters::default(),
        None,
        None,
    )
}

/// 增强版请求日志：
/// - 放行 completed / error / cancelled 与 10 分钟内新鲜 running 行（含 Claude 合成在途）；
/// - 活跃会话置顶（running / L2 宽限优先，其次按最近活动倒序）；
/// - 支持服务端全量筛选（search / status / model / project / sessionId）；
/// - 支持全局数据范围 `data_scope`（全部 / benchmark / 原生）；
/// - 支持传入内存分析引擎预计算的分页 `(total, root_ids)`，并按来源前缀走底层 `idx_*_session`
///   索引点查，全量范围从 ~2.9s 降至 ~15ms；
/// - 仅对本页 ~15 个会话回填逐步骤工具调用摘要（< 2 ms）。
#[allow(clippy::too_many_arguments)]
pub fn get_request_log_filtered(
    conn: &Connection,
    range: &Range,
    page: i64,
    page_size: i64,
    pricing_path: &std::path::Path,
    data_scope: DataScope,
    filters: &RequestLogFilters,
    live_summary: Option<LiveSessionsSummary>,
    precomputed_page: Option<(i64, Vec<String>, RequestLogTotals)>,
) -> rusqlite::Result<RequestLogResponse> {
    use rusqlite::types::Value as SqlVal;

    let now = now_ms();
    let live_floor = now - 600_000;
    let status_filter = filters
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");

    let live_root_ids: Vec<String> = live_summary
        .as_ref()
        .map(|ls| ls.sessions.iter().map(|s| s.root_session_id.clone()).collect())
        .unwrap_or_default();

    // 构造基础时间 + 状态条件（供根会话筛选与明细加载共用）
    // Others 是外部调用账本，不进入主对话列表：请求日志里走同表「外部调用」页签
    // （get_others_bursts / get_others_burst_calls，按自然波次与智能助手会话聚合），避免 4.9 万条
    // 外部调用混进对话分组与分页。
    let mut base_conds: Vec<String> = vec!["mu.source <> 'others'".into()];
    let mut base_vals: Vec<SqlVal> = Vec::new();

    // 全局数据范围：统一视图中 bench 会话带源前缀（如 dsh:bench:...），
    // 因此 benchmark 谓词同时匹配裸 bench: 与带前缀形式；Native 取反。
    let scope_cond = match data_scope {
        DataScope::All => None,
        DataScope::Benchmark => Some(benchmark_scope_cond("mu.session_id")),
        DataScope::Native => Some(format!("NOT {}", benchmark_scope_cond("mu.session_id"))),
    };
    if let Some(cond) = &scope_cond {
        base_conds.push(cond.clone());
    }

    if let Some(from) = range.from {
        base_conds.push("mu.started_at >= ?".into());
        base_vals.push(SqlVal::Integer(from));
    }
    if let Some(to) = range.to {
        base_conds.push("mu.started_at <= ?".into());
        base_vals.push(SqlVal::Integer(to));
    }

    let (total, root_ids, totals): (i64, Vec<String>, RequestLogTotals) = if let Some(pre) = precomputed_page {
        pre
    } else {
        // 根会话发现条件（含 status / search / model / project / sessionId）
        let mut root_conds = base_conds.clone();
        let mut root_vals = base_vals.clone();

        match status_filter {
            Some("completed") => root_conds.push("mu.status = 'completed'".into()),
            Some("error") => root_conds.push("mu.status = 'error'".into()),
            Some("cancelled") => root_conds.push("mu.status = 'cancelled'".into()),
            Some("running") => {
                if live_root_ids.is_empty() {
                    root_conds.push("(mu.status = 'running' AND mu.started_at >= ?)".into());
                    root_vals.push(SqlVal::Integer(live_floor));
                } else {
                    let ph = vec!["?"; live_root_ids.len()].join(",");
                    root_conds.push(format!(
                        "((mu.status = 'running' AND mu.started_at >= ?) OR {SESSION_KEY} IN ({ph}))"
                    ));
                    root_vals.push(SqlVal::Integer(live_floor));
                    for id in &live_root_ids {
                        root_vals.push(SqlVal::Text(id.clone()));
                    }
                }
            }
            _ => {
                root_conds.push(
                    "(mu.status IN ('completed', 'error', 'cancelled') OR (mu.status = 'running' AND mu.started_at >= ?))"
                        .into(),
                );
                root_vals.push(SqlVal::Integer(live_floor));
            }
        }

        if let Some(sid) = filters
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            root_conds.push(format!("({SESSION_KEY} = ? OR mu.session_id = ?)"));
            root_vals.push(SqlVal::Text(sid.to_string()));
            root_vals.push(SqlVal::Text(sid.to_string()));
        }
        let exact_models: Vec<String> = filters
            .models
            .as_ref()
            .map(|list| {
                list.iter()
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if !exact_models.is_empty() {
            let ph = vec!["?"; exact_models.len()].join(",");
            root_conds.push(format!("LOWER(mu.model_id) IN ({ph})"));
            for m in exact_models {
                root_vals.push(SqlVal::Text(m));
            }
        } else if let Some(model) = filters
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let pat = format!("%{}%", model.to_lowercase());
            root_conds.push("LOWER(mu.model_id) LIKE ?".into());
            root_vals.push(SqlVal::Text(pat));
        }
        let exact_providers: Vec<String> = filters
            .providers
            .as_ref()
            .map(|list| {
                list.iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if !exact_providers.is_empty() {
            let ph = vec!["?"; exact_providers.len()].join(",");
            root_conds.push(format!("mu.provider_id IN ({ph})"));
            for p in exact_providers {
                root_vals.push(SqlVal::Text(p));
            }
        }
        if let Some(proj) = filters
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let pat = format!("%{}%", proj.to_lowercase());
            root_conds.push(format!("LOWER(COALESCE({PROJECT_DIR}, '')) LIKE ?"));
            root_vals.push(SqlVal::Text(pat));
        }
        if filters.collab_only.unwrap_or(false) {
            let has_cal: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='cross_agent_links')",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if has_cal {
                root_conds.push(format!(
                    "({SESSION_KEY} IN (SELECT parent_root_key FROM cross_agent_links UNION SELECT child_key FROM cross_agent_links))"
                ));
            } else {
                root_conds.push("1 = 0".into());
            }
        }
        if let Some(q) = filters
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let pat = format!("%{}%", q.to_lowercase());
            root_conds.push(format!(
                "(LOWER(COALESCE(p.title, s.title, '')) LIKE ? \
                  OR LOWER(COALESCE({PROJECT_DIR}, '')) LIKE ? \
                  OR LOWER(mu.model_id) LIKE ? \
                  OR LOWER(COALESCE(mu.agent, '')) LIKE ? \
                  OR LOWER(COALESCE(mu.error_message, '')) LIKE ? \
                  OR LOWER(mu.session_id) LIKE ?)"
            ));
            for _ in 0..6 {
                root_vals.push(SqlVal::Text(pat.clone()));
            }
        }

        let root_where = if root_conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", root_conds.join(" AND "))
        };

        let total: i64 = conn.query_row(
            &format!("SELECT COUNT(DISTINCT {SESSION_KEY}) {FROM_CLAUSE} {root_where}"),
            params_from_iter(root_vals.iter()),
            |r| r.get(0),
        )?;

        let (tot_requests, tot_tokens, tot_model_errors): (i64, i64, i64) = if total > 0 {
            conn.query_row(
                &format!(
                    "SELECT COALESCE(SUM(mu.call_count), 0),
                            COALESCE(SUM(mu.input_tokens + mu.output_tokens), 0),
                            COALESCE(SUM(CASE WHEN mu.status = 'error' THEN mu.call_count ELSE 0 END), 0)
                     {FROM_CLAUSE} {root_where}"
                ),
                params_from_iter(root_vals.iter()),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?
        } else {
            (0, 0, 0)
        };
        let has_tool_view: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='view' AND name='tool_usage_with_session')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        let tot_tool_errors: i64 = if has_tool_view && total > 0 {
            let mut tool_vals = root_vals.clone();
            let mut tc = String::new();
            if let Some(f) = range.from {
                tc.push_str(" AND tu.started_at >= ?");
                tool_vals.push(SqlVal::Integer(f));
            }
            if let Some(t) = range.to {
                tc.push_str(" AND tu.started_at <= ?");
                tool_vals.push(SqlVal::Integer(t));
            }
            conn.query_row(
                &format!(
                    "SELECT COUNT(*)
                     FROM tool_usage_with_session tu
                     WHERE tu.status = 'error'
                       AND tu.session_id IN (
                           SELECT DISTINCT mu.session_id {FROM_CLAUSE} {root_where}
                       ){tc}"
                ),
                params_from_iter(tool_vals.iter()),
                |r| r.get(0),
            )
            .unwrap_or(0)
        } else {
            0
        };
        let totals = RequestLogTotals {
            requests: tot_requests,
            sessions: total,
            tokens: tot_tokens,
            errors: tot_model_errors + tot_tool_errors,
        };

        // 本页的根会话：活跃运行中会话置顶，再按最近活动倒序
        let (live_order_expr, mut order_vals): (String, Vec<SqlVal>) = if live_root_ids.is_empty() {
            (
                "MAX(CASE WHEN mu.status = 'running' AND mu.started_at >= ? THEN 1 ELSE 0 END)"
                    .to_string(),
                vec![SqlVal::Integer(live_floor)],
            )
        } else {
            let ph = vec!["?"; live_root_ids.len()].join(",");
            let mut v = vec![SqlVal::Integer(live_floor)];
            for id in &live_root_ids {
                v.push(SqlVal::Text(id.clone()));
            }
            (
                format!(
                    "MAX(CASE WHEN (mu.status = 'running' AND mu.started_at >= ?) OR {SESSION_KEY} IN ({ph}) THEN 1 ELSE 0 END)"
                ),
                v,
            )
        };

        order_vals.extend(root_vals.iter().cloned());
        order_vals.push(SqlVal::Integer(page_size));
        order_vals.push(SqlVal::Integer((page - 1) * page_size));

        // 列头排序（全文搜索 / sessionId 精确查走此 SQL 路径；常规浏览由内存引擎排序）
        let sort_key_raw = filters.sort.as_deref().map(str::trim);
        let sort_asc = filters.sort_dir.as_deref() == Some("asc");
        let root_ids: Vec<String> = if sort_key_raw == Some("flow") {
            // 流速 = Σ输出 ÷ 请求活跃墙钟并集：SQL 难以直接算每组区间并集，改拉精简列在 Rust 精确排序
            let mut flow_stmt = conn.prepare(&format!(
                "SELECT {SESSION_KEY} AS rootId,
                        mu.started_at,
                        mu.duration_ms,
                        mu.output_tokens,
                        mu.status
                 {FROM_CLAUSE} {root_where}"
            ))?;
            let mut flow_map: HashMap<String, (i64, i64, Vec<(i64, i64)>)> = HashMap::new();
            let mut flow_rows = flow_stmt.query(params_from_iter(root_vals.iter()))?;
            while let Some(row) = flow_rows.next()? {
                let rid: String = row.get(0)?;
                let started_at: i64 = row.get(1)?;
                let duration_ms: Option<i64> = row.get(2)?;
                let output_tokens: i64 = row.get(3)?;
                let status: String = row.get(4)?;
                let entry = flow_map.entry(rid).or_insert((i64::MIN, 0, Vec::new()));
                if started_at > entry.0 {
                    entry.0 = started_at;
                }
                if status == "completed" {
                    if let Some(d) = duration_ms {
                        if d > 0 {
                            entry.1 += output_tokens;
                            entry.2.push((started_at, started_at + d));
                        }
                    }
                }
            }
            let mut ranked: Vec<(String, i64, Option<f64>)> = flow_map
                .into_iter()
                .map(|(rid, (last_active, out_done, mut spans))| {
                    let active_ms = crate::analytics::union_span_ms(&mut spans);
                    let flow = crate::types::weighted_flow_tokens_per_sec(out_done, active_ms);
                    (rid, last_active, flow)
                })
                .collect();
            ranked.sort_by(|a, b| {
                let primary = match (a.2, b.2) {
                    (Some(x), Some(y)) => {
                        let o = x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
                        if sort_asc { o } else { o.reverse() }
                    }
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                };
                primary
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.0.cmp(&b.0))
            });
            let offset = ((page - 1).max(0) * page_size) as usize;
            let limit = page_size.max(1) as usize;
            ranked
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|(rid, _, _)| rid)
                .collect()
        } else {
            let dir = if sort_asc { "ASC" } else { "DESC" };
            let order_clause = match sort_key_raw {
                Some("updated") => format!("lastActive {dir}"),
                Some("started") => format!("MIN(mu.started_at) {dir}, lastActive DESC"),
                Some("calls") => format!("COUNT(*) {dir}, lastActive DESC"),
                Some("errors") => format!(
                    "SUM(CASE WHEN mu.status = 'error' THEN 1 ELSE 0 END) = 0, \
                     SUM(CASE WHEN mu.status = 'error' THEN 1 ELSE 0 END) {dir}, lastActive DESC"
                ),
                Some("tokens") => format!("SUM(mu.input_tokens + mu.output_tokens) {dir}, lastActive DESC"),
                Some("ttft") => format!(
                    "AVG(CASE WHEN mu.status = 'completed' THEN mu.time_to_first_token_ms END) IS NULL, \
                     AVG(CASE WHEN mu.status = 'completed' THEN mu.time_to_first_token_ms END) {dir}, lastActive DESC"
                ),
                Some("hit") => format!(
                    "CAST(SUM(mu.cache_read_input_tokens) AS REAL) / NULLIF(SUM(mu.input_tokens + COALESCE(mu.cache_creation_input_tokens, 0)), 0) IS NULL, \
                     CAST(SUM(mu.cache_read_input_tokens) AS REAL) / NULLIF(SUM(mu.input_tokens + COALESCE(mu.cache_creation_input_tokens, 0)), 0) {dir}, lastActive DESC"
                ),
                Some("speed") => format!(
                    "SUM(CASE WHEN mu.status = 'completed' AND mu.duration_ms > 0 THEN mu.duration_ms END) IS NULL, \
                     CAST(SUM(CASE WHEN mu.status = 'completed' AND mu.duration_ms > 0 THEN mu.output_tokens END) AS REAL) \
                     / NULLIF(SUM(CASE WHEN mu.status = 'completed' AND mu.duration_ms > 0 THEN mu.duration_ms END), 0) {dir}, lastActive DESC"
                ),
                // 费用需逐模型计价，SQL 路径退回默认顺序
                _ => "isLive DESC, lastActive DESC".to_string(),
            };
            let mut page_stmt = conn.prepare(&format!(
                "SELECT {SESSION_KEY} AS rootId,
                        {live_order_expr} AS isLive,
                        MAX(mu.started_at) AS lastActive
                 {FROM_CLAUSE} {root_where}
                 GROUP BY {SESSION_KEY}
                 ORDER BY {order_clause}
                 LIMIT ? OFFSET ?"
            ))?;
            let ids: Vec<String> = page_stmt
                .query_map(params_from_iter(order_vals.iter()), |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids
        };
        (total, root_ids, totals)
    };

    if root_ids.is_empty() {
        return Ok(RequestLogResponse {
            groups: vec![],
            total,
            page,
            page_size,
            live_summary,
            totals: Some(totals),
        });
    }

    // 根会话自身的标题与项目目录(组头展示用)
    let root_ph = vec!["?"; root_ids.len()].join(",");
    let meta_bind: Vec<SqlVal> = root_ids
        .iter()
        .map(|id| SqlVal::Text(id.clone()))
        .collect();
    let mut meta_stmt = conn.prepare(&format!(
        "SELECT id, title, directory, source FROM session WHERE id IN ({root_ph})"
    ))?;
    let mut metas: HashMap<String, (Option<String>, String, String)> = HashMap::new();
    let mut meta_rows = meta_stmt.query_map(params_from_iter(meta_bind.iter()), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    while let Some(row) = meta_rows.next() {
        let (id, title, dir, source) = row?;
        metas.insert(id, (title, dir, source));
    }

    // 组内请求加载：优先按来源前缀直查底层索引表（走 idx_*_session，全量范围 < 5ms）；
    // 旧连接（未建 zcode_live_model_usage 时）自动退回统一视图。
    let raw_rows = if let Some(fast) = fetch_group_rows_indexed(
        conn,
        &root_ids,
        range,
        status_filter,
        filters,
        live_floor,
    )? {
        fast
    } else {
        let mut detail_conds = vec![format!("{SESSION_KEY} IN ({root_ph})")];
        let mut detail_vals: Vec<SqlVal> = root_ids.iter().map(|id| SqlVal::Text(id.clone())).collect();
        detail_conds.extend(base_conds);
        detail_vals.extend(base_vals);
        match status_filter {
            Some("error") => detail_conds.push("mu.status = 'error'".into()),
            Some("cancelled") => detail_conds.push("mu.status = 'cancelled'".into()),
            Some("completed") => detail_conds.push("mu.status = 'completed'".into()),
            _ => {
                detail_conds.push(
                    "(mu.status IN ('completed', 'error', 'cancelled') OR (mu.status = 'running' AND mu.started_at >= ?))"
                        .into(),
                );
                detail_vals.push(SqlVal::Integer(live_floor));
            }
        }
        let exact_models: Vec<String> = filters
            .models
            .as_ref()
            .map(|list| {
                list.iter()
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if !exact_models.is_empty() {
            let ph = vec!["?"; exact_models.len()].join(",");
            detail_conds.push(format!("LOWER(mu.model_id) IN ({ph})"));
            for m in exact_models {
                detail_vals.push(SqlVal::Text(m));
            }
        } else if let Some(model) = filters
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            detail_conds.push("LOWER(mu.model_id) LIKE ?".into());
            detail_vals.push(SqlVal::Text(format!("%{}%", model.to_lowercase())));
        }
        let exact_providers: Vec<String> = filters
            .providers
            .as_ref()
            .map(|list| {
                list.iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if !exact_providers.is_empty() {
            let ph = vec!["?"; exact_providers.len()].join(",");
            detail_conds.push(format!("mu.provider_id IN ({ph})"));
            for p in exact_providers {
                detail_vals.push(SqlVal::Text(p));
            }
        }

        let scoped_where = format!("WHERE {}", detail_conds.join(" AND "));
        let mut stmt = conn.prepare(&format!(
            "SELECT mu.source, mu.id, mu.session_id, mu.started_at, mu.model_id, mu.agent, mu.status,
                    mu.duration_ms, mu.time_to_first_token_ms,
                    mu.input_tokens, mu.output_tokens, mu.reasoning_tokens,
                    mu.cache_read_input_tokens, mu.cache_creation_input_tokens,
                    {PROJECT_DIR}, s.title, s.task_type, {SESSION_KEY}, mu.call_count,
                    mu.retry_count, mu.cancelled_by_user, mu.context_exceeded,
                    mu.error_type, mu.error_code, mu.error_message
             {FROM_CLAUSE} {scoped_where}
             ORDER BY mu.started_at ASC, mu.id ASC"
        ))?;
        let mapped = stmt.query_map(params_from_iter(detail_vals.iter()), |r| {
            Ok(RawReqRow {
                source: r.get(0)?,
                id: r.get(1)?,
                seq: 0,
                session_id: r.get(2)?,
                started_at: r.get(3)?,
                model_id: r.get(4)?,
                agent: r.get(5)?,
                status: r.get(6)?,
                duration_ms: r.get(7)?,
                ttft_ms: r.get(8)?,
                input_tokens: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                reasoning_tokens: r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                cache_read_tokens: r.get::<_, Option<i64>>(12)?.unwrap_or(0),
                cache_create_tokens: r.get::<_, Option<i64>>(13)?.unwrap_or(0),
                project: r.get(14)?,
                title: r.get(15)?,
                task_type: r.get(16)?,
                root_id: r.get(17)?,
                call_count: r.get::<_, Option<i64>>(18)?.unwrap_or(1),
                retry_count: r.get::<_, Option<i64>>(19)?.unwrap_or(0),
                cancelled_by_user: r.get::<_, Option<i64>>(20)?.unwrap_or(0) != 0,
                context_exceeded: r.get::<_, Option<i64>>(21)?.unwrap_or(0) != 0,
                error_type: r.get(22)?,
                error_code: r.get(23)?,
                error_message: r.get(24)?,
            })
        })?;
        let mut rows = mapped.collect::<rusqlite::Result<Vec<_>>>()?;
        let has_sub_filter = range.from.is_some()
            || range.to.is_some()
            || status_filter.is_some()
            || filters
                .models
                .as_ref()
                .is_some_and(|v| v.iter().any(|s| !s.trim().is_empty()))
            || filters
                .model
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || filters
                .providers
                .as_ref()
                .is_some_and(|v| v.iter().any(|s| !s.trim().is_empty()));
        if has_sub_filter && !rows.is_empty() {
            let mut seq_vals: Vec<SqlVal> =
                root_ids.iter().map(|id| SqlVal::Text(id.clone())).collect();
            seq_vals.push(SqlVal::Integer(live_floor));
            let scope_and = scope_cond
                .as_deref()
                .map(|cond| format!(" AND {cond}"))
                .unwrap_or_default();
            let mut seq_stmt = conn.prepare(&format!(
                "SELECT {SESSION_KEY} AS rootId, mu.id
                 {FROM_CLAUSE}
                 WHERE {SESSION_KEY} IN ({root_ph}){scope_and}
                   AND (mu.status IN ('completed', 'error', 'cancelled') OR (mu.status = 'running' AND mu.started_at >= ?))
                 ORDER BY mu.started_at ASC, mu.id ASC"
            ))?;
            let mut counters: HashMap<String, i64> = HashMap::new();
            let mut seq_map: HashMap<(String, String), i64> = HashMap::new();
            let seq_rows = seq_stmt.query_map(params_from_iter(seq_vals.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for sr in seq_rows {
                let (rid, id) = sr?;
                let c = counters.entry(rid.clone()).or_insert(0);
                *c += 1;
                seq_map.insert((rid, id), *c);
            }
            for r in &mut rows {
                r.seq = seq_map
                    .get(&(r.root_id.clone(), r.id.clone()))
                    .copied()
                    .unwrap_or(0);
            }
        } else {
            let mut counters: HashMap<String, i64> = HashMap::new();
            for r in &mut rows {
                let c = counters.entry(r.root_id.clone()).or_insert(0);
                *c += 1;
                r.seq = *c;
            }
        }
        rows
    };

    let cfg = pricing::load(pricing_path);
    let mut groups: Vec<RequestGroup> = root_ids
        .iter()
        .map(|id| {
            let (title, dir, source) = metas
                .get(id)
                .cloned()
                .unwrap_or_else(|| (None, String::new(), String::new()));
            RequestGroup {
                source,
                session_id: id.clone(),
                title,
                project: base_name(&dir),
                benchmark: is_benchmark_session_id(id),
                requests: vec![],
                collab_sources: vec![],
                delegated_from: None,
                delegated_children: vec![],
                worker_summary: None,
                worker_runs: vec![],
                error_breakdown: None,
                row_error_count: 0,
                row_expected_nonzero_count: 0,
            }
        })
        .collect();
    let group_index: HashMap<String, usize> = root_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.clone(), i))
        .collect();

    for r in raw_rows {
        let currency = cfg.models.get(&r.model_id).and_then(|e| e.currency.clone());
        let cost = if r.status == "completed" {
            cfg.row_cost_for_calls(
                &r.model_id,
                r.started_at,
                r.input_tokens,
                r.output_tokens,
                r.cache_read_tokens,
                r.cache_create_tokens,
                r.call_count,
            )
            .cost
        } else {
            0.0
        };
        let benchmark =
            is_benchmark_session_id(&r.root_id) || is_benchmark_session_id(&r.session_id);
        let request_row = RequestRow {
            source: r.source,
            id: r.id,
            seq: r.seq,
            session_id: r.session_id,
            started_at: r.started_at,
            model_id: r.model_id,
            agent: r.agent,
            status: r.status,
            duration_ms: r.duration_ms,
            time_to_first_token_ms: r.ttft_ms,
            input_tokens: r.input_tokens,
            output_tokens: r.output_tokens,
            reasoning_tokens: r.reasoning_tokens,
            cache_read_tokens: r.cache_read_tokens,
            cache_create_tokens: r.cache_create_tokens,
            tokens_per_sec: weighted_tokens_per_sec(r.output_tokens, r.duration_ms),
            decode_tokens_per_sec: weighted_tokens_per_sec(
                r.output_tokens,
                decode_ms_of(r.duration_ms, r.ttft_ms, r.output_tokens),
            ),
            cost,
            project: base_name(&r.project),
            title: r.title,
            task_type: r.task_type,
            currency,
            call_count: r.call_count,
            retry_count: r.retry_count,
            cancelled_by_user: r.cancelled_by_user,
            context_exceeded: r.context_exceeded,
            error_type: r.error_type,
            error_code: r.error_code,
            error_message: r.error_message,
            tools: vec![],
            delegation_role: None,
            delegation_label: None,
            benchmark,
        };
        if let Some(&gi) = group_index.get(&r.root_id) {
            groups[gi].requests.push(request_row);
        }
    }

    // 仅对本页会话回填逐步骤工具调用摘要（查 tool_usage_with_session，若旧连接无此视图则静默跳过）
    enrich_step_tools(conn, &mut groups);
    // 仅对本页 ≤15 个会话回填跨源多 Agent 协作元数据（三态视图一致圆点 + 溯源/只读提示）
    enrich_cross_agent_meta(conn, range, &mut groups);
    // 回填 DSH worker 单次委派退出结果（回执 + 无回执死透推断），与主 Agent 自身报错分开呈现
    enrich_worker_outcomes(conn, range, &mut groups);
    // 主/子智能体对称的报错类型构成（模型按错误类别、工具按工具名，口径在两边严格一致）
    enrich_error_breakdown(conn, range, &mut groups);

    Ok(RequestLogResponse {
        groups,
        total,
        page,
        page_size,
        live_summary,
        totals: Some(totals),
    })
}

struct RawReqRow {
    source: String,
    id: String,
    seq: i64,
    session_id: String,
    started_at: i64,
    model_id: String,
    agent: Option<String>,
    status: String,
    duration_ms: Option<i64>,
    ttft_ms: Option<i64>,
    input_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: i64,
    cache_read_tokens: i64,
    cache_create_tokens: i64,
    project: String,
    title: Option<String>,
    task_type: Option<String>,
    root_id: String,
    call_count: i64,
    retry_count: i64,
    cancelled_by_user: bool,
    context_exceeded: bool,
    error_type: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
}

/// 按本页根会话及其子会话直查各源底层索引表（直接命中 `idx_*_session`，避免扫 44 万行 UNION VIEW）。
/// 若当前连接未具备 `tool_usage_with_session`（即旧 `open_query` 测试连接），返回 `Ok(None)` 走原视图分支。
fn fetch_group_rows_indexed(
    conn: &Connection,
    root_ids: &[String],
    range: &Range,
    status_filter: Option<&str>,
    filters: &RequestLogFilters,
    live_floor: i64,
) -> rusqlite::Result<Option<Vec<RawReqRow>>> {
    use rusqlite::types::Value as SqlVal;

    // bench 行只存在于 bench_model_usage；索引快路径只直查原生 *_model_usage 表，
    // 遇到 benchmark 根会话必须回退统一 model_usage 视图，否则会漏行。
    if root_ids.iter().any(|id| is_benchmark_session_id(id)) {
        return Ok(None);
    }

    // 仅在 open_index_query 连接上启用（该连接一定存在 zcode_live_model_usage 且无 zc ATTACH）
    let has_index_mode: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='view' AND name='tool_usage_with_session')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_index_mode || root_ids.is_empty() {
        return Ok(None);
    }

    // 1. 查出本页 15 个根会话及其所有子会话的元数据（走主键与 idx_session_parent，耗时 < 0.2ms）
    let ph = vec!["?"; root_ids.len()].join(",");
    let mut s_vals: Vec<SqlVal> = root_ids.iter().map(|id| SqlVal::Text(id.clone())).collect();
    s_vals.extend(root_ids.iter().map(|id| SqlVal::Text(id.clone())));

    struct SessMeta {
        root_id: String,
        project: String,
        title: Option<String>,
        task_type: Option<String>,
    }
    let mut sess_meta: HashMap<String, SessMeta> = HashMap::new();
    let mut by_prefix: HashMap<&'static str, Vec<String>> = HashMap::new();

    {
        let mut st = conn.prepare(&format!(
            "SELECT s.id, COALESCE(s.parent_id, s.id) AS rootId,
                    COALESCE(p.directory, s.directory, '') AS dir,
                    s.title, s.task_type
             FROM session s
             LEFT JOIN session p ON p.id = s.parent_id
             WHERE s.id IN ({ph}) OR s.parent_id IN ({ph})"
        ))?;
        let rows = st.query_map(params_from_iter(s_vals.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?;
        for row in rows {
            let (prefixed_id, root_id, project, title, task_type) = row?;
            for pfx in ["zc:", "cx:", "dsh:", "cc:", "ag:", "hm:", "mm:"] {
                if let Some(raw) = prefixed_id.strip_prefix(pfx) {
                    by_prefix.entry(pfx).or_default().push(raw.to_string());
                    break;
                }
            }
            sess_meta.insert(
                prefixed_id,
                SessMeta {
                    root_id,
                    project,
                    title,
                    task_type,
                },
            );
        }
    }

    let exact_models: Vec<String> = filters
        .models
        .as_ref()
        .map(|list| {
            list.iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let model_pat = if exact_models.is_empty() {
        filters
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", s.to_lowercase()))
    } else {
        None
    };
    let exact_providers: Vec<String> = filters
        .providers
        .as_ref()
        .map(|list| {
            list.iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut out: Vec<RawReqRow> = Vec::new();

    // 通用表点查辅助：直接对裸 session_id 走 idx_*_session 索引
    let mut query_table = |table: &str,
                           source: &str,
                           id_prefix: &str,
                           sid_prefix: &str,
                           has_call_count: bool,
                           raw_sids: &[String]|
     -> rusqlite::Result<()> {
        if raw_sids.is_empty() {
            return Ok(());
        }
        // 按来源前缀剥离供应商过滤（底层源表存裸 provider_id）
        let table_providers: Option<Vec<&str>> = if exact_providers.is_empty() {
            None
        } else {
            let matched: Vec<&str> = exact_providers
                .iter()
                .filter_map(|p| p.strip_prefix(sid_prefix))
                .collect();
            if matched.is_empty() {
                return Ok(());
            }
            Some(matched)
        };
        let sph = vec!["?"; raw_sids.len()].join(",");
        let mut conds = vec![format!("session_id IN ({sph})")];
        let mut vals: Vec<SqlVal> = raw_sids.iter().map(|s| SqlVal::Text(s.clone())).collect();
        if let Some(f) = range.from {
            conds.push("started_at >= ?".into());
            vals.push(SqlVal::Integer(f));
        }
        if let Some(t) = range.to {
            conds.push("started_at <= ?".into());
            vals.push(SqlVal::Integer(t));
        }
        match status_filter {
            Some("error") => conds.push("status = 'error'".into()),
            Some("cancelled") => conds.push("status = 'cancelled'".into()),
            Some("completed") => conds.push("status = 'completed'".into()),
            _ => {
                conds.push(
                    "(status IN ('completed','error','cancelled') OR (status = 'running' AND started_at >= ?))"
                        .into(),
                );
                vals.push(SqlVal::Integer(live_floor));
            }
        }
        if !exact_models.is_empty() {
            let mph = vec!["?"; exact_models.len()].join(",");
            conds.push(format!("LOWER(model_id) IN ({mph})"));
            for m in &exact_models {
                vals.push(SqlVal::Text(m.clone()));
            }
        } else if let Some(pat) = &model_pat {
            conds.push("LOWER(model_id) LIKE ?".into());
            vals.push(SqlVal::Text(pat.clone()));
        }
        if let Some(provs) = table_providers {
            let pph = vec!["?"; provs.len()].join(",");
            conds.push(format!("provider_id IN ({pph})"));
            for p in provs {
                vals.push(SqlVal::Text(p.to_string()));
            }
        }
        let call_expr = if has_call_count { "call_count" } else { "1" };
        let sql = format!(
            "SELECT id, session_id, started_at, model_id, agent, status,
                    duration_ms, time_to_first_token_ms,
                    input_tokens, output_tokens, reasoning_tokens,
                    cache_read_input_tokens, cache_creation_input_tokens,
                    {call_expr}, retry_count, cancelled_by_user, context_exceeded,
                    error_type, error_code, error_message
             FROM {table}
             WHERE {}",
            conds.join(" AND ")
        );
        let mut st = conn.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(vals.iter()), |r| {
            let raw_id: String = r.get(0)?;
            let raw_sid: String = r.get(1)?;
            let prefixed_sid = format!("{sid_prefix}{raw_sid}");
            let meta = sess_meta.get(&prefixed_sid);
            Ok(RawReqRow {
                source: source.to_string(),
                id: if id_prefix.is_empty() {
                    raw_id
                } else {
                    format!("{id_prefix}{raw_id}")
                },
                seq: 0,
                session_id: prefixed_sid.clone(),
                started_at: r.get(2)?,
                model_id: r.get(3)?,
                agent: r.get(4)?,
                status: r.get(5)?,
                duration_ms: r.get(6)?,
                ttft_ms: r.get(7)?,
                input_tokens: r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
                reasoning_tokens: r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                cache_read_tokens: r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                cache_create_tokens: r.get::<_, Option<i64>>(12)?.unwrap_or(0),
                project: meta.map(|m| m.project.clone()).unwrap_or_default(),
                title: meta.and_then(|m| m.title.clone()),
                task_type: meta.and_then(|m| m.task_type.clone()),
                root_id: meta
                    .map(|m| m.root_id.clone())
                    .unwrap_or(prefixed_sid),
                call_count: r.get::<_, Option<i64>>(13)?.unwrap_or(1),
                retry_count: r.get::<_, Option<i64>>(14)?.unwrap_or(0),
                cancelled_by_user: r.get::<_, Option<i64>>(15)?.unwrap_or(0) != 0,
                context_exceeded: r.get::<_, Option<i64>>(16)?.unwrap_or(0) != 0,
                error_type: r.get(17)?,
                error_code: r.get(18)?,
                error_message: r.get(19)?,
            })
        })?;
        for r in rows {
            out.push(r?);
        }
        Ok(())
    };

    if let Some(sids) = by_prefix.get("zc:") {
        query_table("zcode_live_model_usage", "zcode", "zc:", "zc:", false, sids)?;
        query_table("zcode_history_model_usage", "zcode", "", "zc:", false, sids)?;
    }
    if let Some(sids) = by_prefix.get("cx:") {
        query_table("codex_model_usage", "codex", "cx:", "cx:", false, sids)?;
    }
    if let Some(sids) = by_prefix.get("dsh:") {
        query_table("dsh_model_usage", "dsh", "dsh:", "dsh:", false, sids)?;
    }
    if let Some(sids) = by_prefix.get("cc:") {
        query_table("claude_model_usage", "claude", "cc:", "cc:", false, sids)?;
    }
    if let Some(sids) = by_prefix.get("ag:") {
        query_table("antigravity_model_usage", "antigravity", "ag:", "ag:", false, sids)?;
    }
    if let Some(sids) = by_prefix.get("hm:") {
        query_table("hermes_model_usage", "hermes", "hm:", "hm:", true, sids)?;
    }
    if let Some(sids) = by_prefix.get("mm:") {
        query_table("mimo_model_usage", "mimo", "mm:", "mm:", false, sids)?;
    }

    // 补入本页 Claude 会话的未匹配在途请求
    let claude_prov_ok =
        exact_providers.is_empty() || exact_providers.iter().any(|p| p == "cc:anthropic");
    if let Some(sids) = by_prefix.get("cc:") {
        if matches!(status_filter, None | Some("running")) && claude_prov_ok {
            let sph = vec!["?"; sids.len()].join(",");
            let mut conds = vec![
                format!("r.session_id IN ({sph})"),
                "r.started_at >= ?".into(),
                "NOT EXISTS (SELECT 1 FROM claude_model_usage m WHERE m.request_ref = r.id OR (m.session_id = r.session_id AND m.started_at >= r.started_at))".into(),
                "r.started_at = (SELECT MAX(r2.started_at) FROM claude_api_request r2 WHERE r2.session_id = r.session_id)".into(),
            ];
            let mut vals: Vec<SqlVal> = sids.iter().map(|s| SqlVal::Text(s.clone())).collect();
            vals.push(SqlVal::Integer(live_floor));
            if let Some(f) = range.from {
                conds.push("r.started_at >= ?".into());
                vals.push(SqlVal::Integer(f));
            }
            if let Some(t) = range.to {
                conds.push("r.started_at <= ?".into());
                vals.push(SqlVal::Integer(t));
            }
            if !exact_models.is_empty() {
                let mph = vec!["?"; exact_models.len()].join(",");
                conds.push(format!("LOWER(COALESCE(r.model, 'unknown')) IN ({mph})"));
                for m in &exact_models {
                    vals.push(SqlVal::Text(m.clone()));
                }
            } else if let Some(pat) = &model_pat {
                conds.push("LOWER(COALESCE(r.model, 'unknown')) LIKE ?".into());
                vals.push(SqlVal::Text(pat.clone()));
            }
            let sql = format!(
                "SELECT r.id, r.session_id, r.started_at, COALESCE(r.model, 'unknown')
                 FROM claude_api_request r WHERE {}",
                conds.join(" AND ")
            );
            let mut st = conn.prepare(&sql)?;
            let rows = st.query_map(params_from_iter(vals.iter()), |r| {
                let raw_id: String = r.get(0)?;
                let raw_sid: String = r.get(1)?;
                let prefixed_sid = format!("cc:{raw_sid}");
                let meta = sess_meta.get(&prefixed_sid);
                Ok(RawReqRow {
                    source: "claude".into(),
                    id: format!("cc:inflight:{raw_id}"),
                    seq: 0,
                    session_id: prefixed_sid.clone(),
                    started_at: r.get(2)?,
                    model_id: r.get(3)?,
                    agent: Some("main".into()),
                    status: "running".into(),
                    duration_ms: None,
                    ttft_ms: None,
                    input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_create_tokens: 0,
                    project: meta.map(|m| m.project.clone()).unwrap_or_default(),
                    title: meta.and_then(|m| m.title.clone()),
                    task_type: meta.and_then(|m| m.task_type.clone()),
                    root_id: meta.map(|m| m.root_id.clone()).unwrap_or(prefixed_sid),
                    call_count: 1,
                    retry_count: 0,
                    cancelled_by_user: false,
                    context_exceeded: false,
                    error_type: None,
                    error_code: None,
                    error_message: None,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
    }

    out.sort_by(|a, b| a.started_at.cmp(&b.started_at).then_with(|| a.id.cmp(&b.id)));

    // 计算每条请求在其所属根会话完整无筛选历史中的真实 1-based 步骤序号：
    // - 无任何范围/状态/模型/供应商子过滤时，out 本身即为完整会话，直接按组计数零额外查询；
    // - 有子过滤时，对本页 ≤15 个根会话走 idx_*_session 轻量查 (id, session_id, started_at) 编号。
    let has_sub_filter = range.from.is_some()
        || range.to.is_some()
        || status_filter.is_some()
        || !exact_models.is_empty()
        || model_pat.is_some()
        || !exact_providers.is_empty();

    if !has_sub_filter || out.is_empty() {
        let mut counters: HashMap<String, i64> = HashMap::new();
        for r in &mut out {
            let c = counters.entry(r.root_id.clone()).or_insert(0);
            *c += 1;
            r.seq = *c;
        }
    } else {
        let mut by_root_all: HashMap<String, Vec<(i64, String)>> = HashMap::new();
        let mut collect_table = |table: &str,
                                 id_prefix: &str,
                                 sid_prefix: &str,
                                 raw_sids: &[String]|
         -> rusqlite::Result<()> {
            if raw_sids.is_empty() {
                return Ok(());
            }
            let sph = vec!["?"; raw_sids.len()].join(",");
            let mut vals: Vec<SqlVal> = raw_sids.iter().map(|s| SqlVal::Text(s.clone())).collect();
            vals.push(SqlVal::Integer(live_floor));
            let sql = format!(
                "SELECT id, session_id, started_at FROM {table}
                 WHERE session_id IN ({sph})
                   AND (status IN ('completed','error','cancelled') OR (status = 'running' AND started_at >= ?))"
            );
            let mut st = conn.prepare(&sql)?;
            let rows = st.query_map(params_from_iter(vals.iter()), |r| {
                let raw_id: String = r.get(0)?;
                let raw_sid: String = r.get(1)?;
                let started_at: i64 = r.get(2)?;
                Ok((raw_id, raw_sid, started_at))
            })?;
            for row in rows {
                let (raw_id, raw_sid, started_at) = row?;
                let prefixed_sid = format!("{sid_prefix}{raw_sid}");
                let root_id = sess_meta
                    .get(&prefixed_sid)
                    .map(|m| m.root_id.clone())
                    .unwrap_or(prefixed_sid);
                let full_id = if id_prefix.is_empty() {
                    raw_id
                } else {
                    format!("{id_prefix}{raw_id}")
                };
                by_root_all
                    .entry(root_id)
                    .or_default()
                    .push((started_at, full_id));
            }
            Ok(())
        };

        if let Some(sids) = by_prefix.get("zc:") {
            collect_table("zcode_live_model_usage", "zc:", "zc:", sids)?;
            collect_table("zcode_history_model_usage", "", "zc:", sids)?;
        }
        if let Some(sids) = by_prefix.get("cx:") {
            collect_table("codex_model_usage", "cx:", "cx:", sids)?;
        }
        if let Some(sids) = by_prefix.get("dsh:") {
            collect_table("dsh_model_usage", "dsh:", "dsh:", sids)?;
        }
        if let Some(sids) = by_prefix.get("cc:") {
            collect_table("claude_model_usage", "cc:", "cc:", sids)?;
        }
        if let Some(sids) = by_prefix.get("ag:") {
            collect_table("antigravity_model_usage", "ag:", "ag:", sids)?;
        }
        if let Some(sids) = by_prefix.get("hm:") {
            collect_table("hermes_model_usage", "hm:", "hm:", sids)?;
        }
        if let Some(sids) = by_prefix.get("mm:") {
            collect_table("mimo_model_usage", "mm:", "mm:", sids)?;
        }

        // 同步并入本页 Claude 新鲜未匹配在途行，确保运行中步骤拿到真实顺延序号
        if let Some(sids) = by_prefix.get("cc:") {
            let sph = vec!["?"; sids.len()].join(",");
            let mut vals: Vec<SqlVal> = sids.iter().map(|s| SqlVal::Text(s.clone())).collect();
            vals.push(SqlVal::Integer(live_floor));
            let sql = format!(
                "SELECT r.id, r.session_id, r.started_at
                 FROM claude_api_request r
                 WHERE r.session_id IN ({sph})
                   AND r.started_at >= ?
                   AND NOT EXISTS (SELECT 1 FROM claude_model_usage m WHERE m.request_ref = r.id OR (m.session_id = r.session_id AND m.started_at >= r.started_at))
                   AND r.started_at = (SELECT MAX(r2.started_at) FROM claude_api_request r2 WHERE r2.session_id = r.session_id)"
            );
            let mut st = conn.prepare(&sql)?;
            let rows = st.query_map(params_from_iter(vals.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (raw_id, raw_sid, started_at) = row?;
                let prefixed_sid = format!("cc:{raw_sid}");
                let root_id = sess_meta
                    .get(&prefixed_sid)
                    .map(|m| m.root_id.clone())
                    .unwrap_or(prefixed_sid);
                by_root_all
                    .entry(root_id)
                    .or_default()
                    .push((started_at, format!("cc:inflight:{raw_id}")));
            }
        }

        let mut seq_map: HashMap<(String, String), i64> = HashMap::new();
        for (rid, mut steps) in by_root_all {
            steps.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            for (idx, (_, id)) in steps.into_iter().enumerate() {
                seq_map.insert((rid.clone(), id), (idx + 1) as i64);
            }
        }
        for r in &mut out {
            r.seq = seq_map
                .get(&(r.root_id.clone(), r.id.clone()))
                .copied()
                .unwrap_or(0);
        }
    }

    Ok(Some(out))
}

fn enrich_step_tools(conn: &Connection, groups: &mut [RequestGroup]) {
    use rusqlite::types::Value as SqlVal;

    let mut session_set: HashSet<String> = HashSet::new();
    let mut min_ts = i64::MAX;
    let mut max_ts = i64::MIN;
    for g in groups.iter() {
        for r in &g.requests {
            if !r.session_id.is_empty() {
                session_set.insert(r.session_id.clone());
            }
            if r.started_at < min_ts {
                min_ts = r.started_at;
            }
            if r.started_at > max_ts {
                max_ts = r.started_at;
            }
        }
    }
    if session_set.is_empty() || min_ts == i64::MAX {
        return;
    }

    let sids: Vec<String> = session_set.into_iter().collect();
    let ph = vec!["?"; sids.len()].join(",");
    let sql = format!(
        "SELECT session_id, tool_name, status, started_at, duration_ms
         FROM tool_usage_with_session
         WHERE session_id IN ({ph}) AND started_at >= ? AND started_at <= ?
         ORDER BY started_at ASC"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return;
    };
    let mut vals: Vec<SqlVal> = sids.into_iter().map(SqlVal::Text).collect();
    vals.push(SqlVal::Integer(min_ts.saturating_sub(2_000)));
    vals.push(SqlVal::Integer(max_ts.saturating_add(600_000)));

    struct ToolEvt {
        name: String,
        status: String,
        started_at: i64,
        duration_ms: Option<i64>,
    }
    let mut by_sid: HashMap<String, Vec<ToolEvt>> = HashMap::new();
    let Ok(rows) = stmt.query_map(params_from_iter(vals.iter()), |r| {
        Ok((
            r.get::<_, String>(0)?,
            ToolEvt {
                name: r.get(1)?,
                status: r.get(2)?,
                started_at: r.get(3)?,
                duration_ms: r.get(4)?,
            },
        ))
    }) else {
        return;
    };
    for row in rows.flatten() {
        by_sid.entry(row.0).or_default().push(row.1);
    }
    if by_sid.is_empty() {
        return;
    }

    for g in groups.iter_mut() {
        let mut sid_row_indices: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, r) in g.requests.iter().enumerate() {
            sid_row_indices
                .entry(r.session_id.clone())
                .or_default()
                .push(idx);
        }
        for (sid, idxs) in sid_row_indices {
            let Some(evts) = by_sid.get(&sid) else {
                continue;
            };
            let mut per_row: Vec<HashMap<&str, (i64, i64, i64, Option<i64>)>> =
                vec![HashMap::new(); idxs.len()];
            for e in evts {
                // 找最后一个 started_at <= e.started_at 的请求步骤（允许 2s 时钟抖动容差）
                let pos = idxs.partition_point(|&ri| g.requests[ri].started_at <= e.started_at + 1_500);
                if pos == 0 {
                    continue;
                }
                let step_slot = pos - 1;
                let step = &g.requests[idxs[step_slot]];
                if step_slot + 1 == idxs.len() {
                    let ceiling = step
                        .started_at
                        .saturating_add(step.duration_ms.unwrap_or(600_000))
                        .saturating_add(300_000);
                    if e.started_at > ceiling {
                        continue;
                    }
                }
                let entry = per_row[step_slot]
                    .entry(e.name.as_str())
                    .or_insert((0, 0, 0, None));
                entry.0 += 1;
                if e.status == "error" {
                    entry.1 += 1;
                } else if e.status == "cancelled" {
                    entry.2 += 1;
                }
                if let Some(d) = e.duration_ms {
                    entry.3 = Some(entry.3.map_or(d, |cur| cur.max(d)));
                }
            }
            for (slot, map) in per_row.into_iter().enumerate() {
                if map.is_empty() {
                    continue;
                }
                let mut list: Vec<StepToolSummary> = map
                    .into_iter()
                    .map(|(name, (count, errors, cancelled, max_ms))| StepToolSummary {
                        name: name.to_string(),
                        count,
                        errors,
                        cancelled,
                        max_ms,
                    })
                    .collect();
                list.sort_by(|a, b| {
                    let a_bad = a.errors + a.cancelled > 0;
                    let b_bad = b.errors + b.cancelled > 0;
                    b_bad
                        .cmp(&a_bad)
                        .then_with(|| b.count.cmp(&a.count))
                        .then_with(|| a.name.cmp(&b.name))
                });
                g.requests[idxs[slot]].tools = list;
            }
        }
    }
}

/// 查底层会话表以获取单源子视图中跨源父会话的标题（主键点查，< 0.05 ms）。
fn lookup_session_title_by_key(conn: &Connection, prefixed_key: &str) -> Option<String> {
    let (table, raw_id) = if let Some(r) = prefixed_key.strip_prefix("ag:") {
        ("antigravity_session", r)
    } else if let Some(r) = prefixed_key.strip_prefix("dsh:") {
        ("dsh_session", r)
    } else if let Some(r) = prefixed_key.strip_prefix("zc:") {
        ("zcode_live_session", r)
    } else if let Some(r) = prefixed_key.strip_prefix("cc:") {
        ("claude_session", r)
    } else if let Some(r) = prefixed_key.strip_prefix("cx:") {
        ("codex_session", r)
    } else if let Some(r) = prefixed_key.strip_prefix("hm:") {
        ("hermes_session", r)
    } else if let Some(r) = prefixed_key.strip_prefix("mm:") {
        ("mimo_session", r)
    } else {
        return None;
    };
    let sql = format!("SELECT title FROM {table} WHERE id = ?1 LIMIT 1");
    conn.query_row(&sql, [raw_id], |r| r.get::<_, Option<String>>(0))
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 为当前页请求日志分组回填 DSH worker 调用结果：
/// - `worker_runs`：本组相关的子 worker（以及组自身为 DSH worker 时的自身）退出结果，供子任务行按 sessionId 精确匹配；
/// - `worker_summary`：仅统计派出的子 worker 调用失败构成（不含组自身），与主 Agent 自身模型报错彻底分开。
/// 数据源为 `dsh_worker_runs`（`metrics.jsonl` 回执 + 无回执死透推断）与 `cross_agent_links` 拓扑；
/// 单源父视图（如「仅 Antigravity」）下即使子行不在本视图，也能拿到子 worker 失败汇总用于提示徽标。
/// 将模型 `error_type` / `error_code` 归一化为稳定的类别键，供主/子智能体两侧用同一套类别映射展示。
fn normalize_model_error_category(
    error_type: Option<&str>,
    error_code: Option<&str>,
    context_exceeded: bool,
    error_message: Option<&str>,
) -> &'static str {
    let et = error_type.unwrap_or("").trim();
    let code = error_code.unwrap_or("").trim();
    let msg = error_message.unwrap_or("");
    match et {
        "worker_timeout" => return "worker_timeout",
        "worker_crash" => return "worker_crash",
        "worker_no_receipt" => return "worker_no_receipt",
        "worker_rule_abort" => return "worker_rule_abort",
        "worker_exit_error" => return "worker_exit_error",
        "session_terminated" => return "session_terminated",
        _ => {}
    }
    if context_exceeded || et.eq_ignore_ascii_case("context_exceeded") {
        return "context_exceeded";
    }
    let hay = format!("{et} {code} {msg}").to_ascii_lowercase();
    if et.eq_ignore_ascii_case("rate_limit")
        || et.eq_ignore_ascii_case("QUOTA")
        || code == "429"
        || hay.contains("rate_limit")
        || hay.contains("ratelimit")
        || hay.contains("quota")
        || hay.contains("resource_exhausted")
        || hay.contains("429")
    {
        return "rate_limit";
    }
    if hay.contains("context")
        && (hay.contains("exceed")
            || hay.contains("length")
            || hay.contains("long")
            || hay.contains("window")
            || hay.contains("max_tokens"))
    {
        return "context_exceeded";
    }
    if et.eq_ignore_ascii_case("auth_error")
        || et.eq_ignore_ascii_case("AUTH")
        || et.eq_ignore_ascii_case("MISSING_CREDENTIAL")
        || code == "401"
        || code == "403"
        || hay.contains("unauthorized")
        || hay.contains("invalid api key")
        || hay.contains("authentication")
    {
        return "auth";
    }
    if et.eq_ignore_ascii_case("TIMEOUT")
        || hay.contains("timed out")
        || hay.contains("timeout")
        || hay.contains("etimedout")
    {
        return "timeout";
    }
    if et.eq_ignore_ascii_case("INVALID_REQUEST") || code == "400" || hay.contains("invalid_request") {
        return "invalid_request";
    }
    if et.eq_ignore_ascii_case("stream_error")
        || et.eq_ignore_ascii_case("STREAM_CLOSED")
        || et.eq_ignore_ascii_case("TRANSPORT")
        || hay.contains("connection")
        || hay.contains("stream")
        || hay.contains("socket")
        || hay.contains("network")
        || hay.contains("econnreset")
    {
        return "network_stream";
    }
    if et.eq_ignore_ascii_case("api_error")
        || et.eq_ignore_ascii_case("SERVER")
        || et.eq_ignore_ascii_case("PI_AI_ERROR")
        || code.starts_with('5')
        || hay.contains("overload")
        || hay.contains("internal server")
        || hay.contains("bad gateway")
    {
        return "server_error";
    }
    "other_model"
}

fn is_group_child_request(g: &RequestGroup, r: &RequestRow) -> bool {
    r.task_type.as_deref() == Some("subagent_child")
        || r.source != g.source
        || (!r.session_id.is_empty() && r.session_id != g.session_id)
}

fn sorted_slices(map: &std::collections::BTreeMap<String, i64>) -> Vec<ErrorTypeSlice> {
    let mut v: Vec<ErrorTypeSlice> = map
        .iter()
        .filter(|(_, c)| **c > 0)
        .map(|(k, c)| ErrorTypeSlice { key: k.clone(), count: *c })
        .collect();
    v.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));
    v
}

fn push_count(map: &mut std::collections::BTreeMap<String, i64>, key: String, n: i64) {
    if n <= 0 {
        return;
    }
    *map.entry(key).or_insert(0) += n;
}

/// 回填主/子智能体对称的报错类型构成，并计算行内红点 `row_error_count` 与预期非零标记
/// `row_expected_nonzero_count`：
/// - 主模型报错与 `g.requests` 中非子行 `status='error'` 同口径（`main_model_errors`）；
/// - 工具报错只统计 `status='error'` 工具行（不再要求 `duration_ms IS NOT NULL`：已返回失败但耗时未知的工具同样计入；
///   用户取消与未返回结果的工具中断在各源索引层已标为 `cancelled`，不会进入工具报错）；
/// - `status='expected_nonzero'` 单列到 `main_expected_nonzero*` / `child_expected_nonzero*`，
///   不进入任何 `*_errors` 字段，也不计入 `row_error_count`；
/// - `error_breakdown` 保留全量子侧外部归属（供悬停卡展示外部协作提示，保持既有结构不变）；
///   只要存在真实报错或预期非零退出就保留，供弹窗展示单列数字；
/// - `row_error_count` 只计当前视图内实际归属到该行的报错，且 Worker 进程失败不与模型/工具错重复相加：
///   - 主侧 = `main_model_errors + main_tool_errors`；
///   - 子 DSH：All / Dsh 视图取全部子 DSH worker，其他单源视图仅取 `g.requests` 中实际出现的 `dsh:` 子会话；
///     若其中 `!w.ok` 失败 worker 数 `dsh_failed > 0` 则取 `dsh_failed`，否则取这些会话的模型错 + 工具错；
///   - 子非 DSH：当前组内实际出现的非 DSH 子行模型错 + 这些非 DSH 子会话工具错；
///   - 若合计为 0 但组自身是失败的 DSH worker，兜底置 1（修复自身失败时徽标数字留空）。
/// - `row_expected_nonzero_count` 只计当前视图内实际归属的预期非零退出（主侧 + 可见子侧），不重复计 Worker 失败。
fn enrich_error_breakdown(conn: &Connection, range: &Range, groups: &mut [RequestGroup]) {
    use rusqlite::types::Value as SqlVal;
    use rusqlite::OptionalExtension;
    use std::collections::{BTreeMap, HashMap, HashSet};

    if groups.is_empty() {
        return;
    }
    let scope: String = conn
        .query_row("SELECT source_filter FROM temp._query_scope LIMIT 1", [], |r| r.get(0))
        .optional()
        .ok()
        .flatten()
        .unwrap_or_else(|| "all".to_string());
    let count_all_dsh_children = scope == "all" || scope == "dsh";

    let has_tool_view: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='view' AND name='tool_usage_with_session')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let has_dsh_model: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='dsh_model_usage')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let has_dsh_tool: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='dsh_tool_usage')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);

    let time_cond = |prefix: &str, vals: &mut Vec<SqlVal>| -> String {
        let mut s = String::new();
        if let Some(f) = range.from {
            s.push_str(&format!(" AND {prefix}started_at >= ?"));
            vals.push(SqlVal::Integer(f));
        }
        if let Some(t) = range.to {
            s.push_str(&format!(" AND {prefix}started_at <= ?"));
            vals.push(SqlVal::Integer(t));
        }
        s
    };

    for g in groups.iter_mut() {
        let mut main_model_map: BTreeMap<String, i64> = BTreeMap::new();
        let mut child_model_map: BTreeMap<String, i64> = BTreeMap::new();
        let mut main_tool_map: BTreeMap<String, i64> = BTreeMap::new();
        let mut child_tool_map: BTreeMap<String, i64> = BTreeMap::new();
        let mut main_expected_nonzero_map: BTreeMap<String, i64> = BTreeMap::new();
        let mut child_expected_nonzero_map: BTreeMap<String, i64> = BTreeMap::new();
        let mut main_model_errors: i64 = 0;
        let mut child_model_errors: i64 = 0;
        let mut main_tool_errors: i64 = 0;
        let mut child_tool_errors: i64 = 0;
        let mut main_expected_nonzero: i64 = 0;
        let mut child_expected_nonzero: i64 = 0;
        let mut nondsh_model_errors: i64 = 0;
        let mut nondsh_tool_errors: i64 = 0;
        let mut nondsh_expected_nonzero: i64 = 0;
        let mut dsh_model_by_sid: HashMap<String, i64> = HashMap::new();
        let mut dsh_tool_by_sid: HashMap<String, i64> = HashMap::new();
        let mut dsh_expected_by_sid: HashMap<String, i64> = HashMap::new();

        let mut non_dsh_child_sids: HashSet<String> = HashSet::new();
        for r in &g.requests {
            if is_group_child_request(g, r) {
                if r.source != "dsh" && !r.session_id.is_empty() {
                    non_dsh_child_sids.insert(r.session_id.clone());
                }
                if r.source != "dsh" && r.status == "error" {
                    let n = r.call_count.max(1);
                    let k = normalize_model_error_category(
                        r.error_type.as_deref(),
                        r.error_code.as_deref(),
                        r.context_exceeded,
                        r.error_message.as_deref(),
                    );
                    push_count(&mut child_model_map, k.to_string(), n);
                    child_model_errors += n;
                    nondsh_model_errors += n;
                }
            } else if r.status == "error" {
                let n = r.call_count.max(1);
                let k = normalize_model_error_category(
                    r.error_type.as_deref(),
                    r.error_code.as_deref(),
                    r.context_exceeded,
                    r.error_message.as_deref(),
                );
                push_count(&mut main_model_map, k.to_string(), n);
                main_model_errors += n;
            }
        }

        // DSH 子 worker 会话集合：复用 enrich_worker_outcomes 已合并好的子会话结果（排除组自身）
        let child_dsh_sids: Vec<String> = g
            .worker_runs
            .iter()
            .filter(|w| w.session_id != g.session_id)
            .map(|w| w.session_id.trim_start_matches("dsh:").to_string())
            .collect();

        // 子 DSH 模型报错构成（与 workerSummary.childModelErrors 同一批会话、同一 status='error' 条件）
        if has_dsh_model && !child_dsh_sids.is_empty() {
            for chunk in child_dsh_sids.chunks(400) {
                let ph = vec!["?"; chunk.len()].join(",");
                let sql = format!(
                    "SELECT session_id, COALESCE(error_type,''), COALESCE(error_code,''), COALESCE(context_exceeded,0), COALESCE(error_message,''), COUNT(*)
                     FROM dsh_model_usage
                     WHERE status='error' AND session_id IN ({ph})
                     GROUP BY session_id, error_type, error_code, context_exceeded, error_message"
                );
                let vals: Vec<SqlVal> = chunk.iter().map(|s| SqlVal::Text(s.clone())).collect();
                if let Ok(mut st) = conn.prepare(&sql) {
                    if let Ok(rows) = st.query_map(params_from_iter(vals.iter()), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, i64>(5)?,
                        ))
                    }) {
                        for row in rows.flatten() {
                            let k = normalize_model_error_category(
                                Some(&row.1),
                                Some(&row.2),
                                row.3 != 0,
                                Some(&row.4),
                            );
                            push_count(&mut child_model_map, k.to_string(), row.5);
                            child_model_errors += row.5;
                            *dsh_model_by_sid.entry(row.0).or_insert(0) += row.5;
                        }
                    }
                }
            }
        }

        // 主工具报错与预期非零退出（tool_usage_with_session 按带前缀 session_id 精确匹配主会话，天然排除子会话）
        if has_tool_view {
            let mut vals: Vec<SqlVal> = vec![SqlVal::Text(g.session_id.clone())];
            let tc = time_cond("", &mut vals);
            let sql = format!(
                "SELECT tool_name,
                        SUM(CASE WHEN status='error' THEN 1 ELSE 0 END),
                        SUM(CASE WHEN status='expected_nonzero' THEN 1 ELSE 0 END)
                 FROM tool_usage_with_session
                 WHERE session_id = ? AND status IN ('error','expected_nonzero'){tc}
                 GROUP BY tool_name"
            );
            if let Ok(mut st) = conn.prepare(&sql) {
                if let Ok(rows) = st.query_map(params_from_iter(vals.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    ))
                }) {
                    for row in rows.flatten() {
                        let key = format!("tool:{}", row.0);
                        push_count(&mut main_tool_map, key.clone(), row.1);
                        main_tool_errors += row.1;
                        push_count(&mut main_expected_nonzero_map, key, row.2);
                        main_expected_nonzero += row.2;
                    }
                }
            }
        }

        // 子工具报错与预期非零退出：DSH 子 worker 查物理表（三态一致），非 DSH 子会话查 tool_usage_with_session
        if has_dsh_tool && !child_dsh_sids.is_empty() {
            for chunk in child_dsh_sids.chunks(400) {
                let ph = vec!["?"; chunk.len()].join(",");
                let mut vals: Vec<SqlVal> = chunk.iter().map(|s| SqlVal::Text(s.clone())).collect();
                let tc = time_cond("", &mut vals);
                let sql = format!(
                    "SELECT session_id, tool_name,
                            SUM(CASE WHEN status='error' THEN 1 ELSE 0 END),
                            SUM(CASE WHEN status='expected_nonzero' THEN 1 ELSE 0 END)
                     FROM dsh_tool_usage
                     WHERE status IN ('error','expected_nonzero') AND session_id IN ({ph}){tc}
                     GROUP BY session_id, tool_name"
                );
                if let Ok(mut st) = conn.prepare(&sql) {
                    if let Ok(rows) = st.query_map(params_from_iter(vals.iter()), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        ))
                    }) {
                        for row in rows.flatten() {
                            let key = format!("tool:{}", row.1);
                            push_count(&mut child_tool_map, key.clone(), row.2);
                            child_tool_errors += row.2;
                            *dsh_tool_by_sid.entry(row.0.clone()).or_insert(0) += row.2;
                            push_count(&mut child_expected_nonzero_map, key, row.3);
                            child_expected_nonzero += row.3;
                            *dsh_expected_by_sid.entry(row.0).or_insert(0) += row.3;
                        }
                    }
                }
            }
        }
        if has_tool_view && !non_dsh_child_sids.is_empty() {
            let sids: Vec<String> = non_dsh_child_sids.iter().cloned().collect();
            for chunk in sids.chunks(400) {
                let ph = vec!["?"; chunk.len()].join(",");
                let mut vals: Vec<SqlVal> = chunk.iter().map(|s| SqlVal::Text(s.clone())).collect();
                let tc = time_cond("", &mut vals);
                let sql = format!(
                    "SELECT tool_name,
                            SUM(CASE WHEN status='error' THEN 1 ELSE 0 END),
                            SUM(CASE WHEN status='expected_nonzero' THEN 1 ELSE 0 END)
                     FROM tool_usage_with_session
                     WHERE status IN ('error','expected_nonzero') AND session_id IN ({ph}){tc}
                     GROUP BY tool_name"
                );
                if let Ok(mut st) = conn.prepare(&sql) {
                    if let Ok(rows) = st.query_map(params_from_iter(vals.iter()), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        ))
                    }) {
                        for row in rows.flatten() {
                            let key = format!("tool:{}", row.0);
                            push_count(&mut child_tool_map, key.clone(), row.1);
                            child_tool_errors += row.1;
                            nondsh_tool_errors += row.1;
                            push_count(&mut child_expected_nonzero_map, key, row.2);
                            child_expected_nonzero += row.2;
                            nondsh_expected_nonzero += row.2;
                        }
                    }
                }
            }
        }

        if main_model_errors == 0
            && main_tool_errors == 0
            && main_expected_nonzero == 0
            && child_model_errors == 0
            && child_tool_errors == 0
            && child_expected_nonzero == 0
        {
            g.error_breakdown = None;
        } else {
            g.error_breakdown = Some(ErrorAttributionBreakdown {
                main_model_errors,
                main_tool_errors,
                main_model_slices: sorted_slices(&main_model_map),
                main_tool_slices: sorted_slices(&main_tool_map),
                main_expected_nonzero,
                main_expected_nonzero_slices: sorted_slices(&main_expected_nonzero_map),
                child_model_errors,
                child_tool_errors,
                child_model_slices: sorted_slices(&child_model_map),
                child_tool_slices: sorted_slices(&child_tool_map),
                child_expected_nonzero,
                child_expected_nonzero_slices: sorted_slices(&child_expected_nonzero_map),
            });
        }

        // 行内红点徽标数字：只计当前视图内归属到该行的报错，避免单源外部归属提示点亮行内红点
        let row_dsh_sids: HashSet<String> = if count_all_dsh_children {
            child_dsh_sids.iter().cloned().collect()
        } else {
            g.requests
                .iter()
                .filter(|r| {
                    r.source == "dsh"
                        && r.session_id != g.session_id
                        && is_group_child_request(g, r)
                })
                .map(|r| r.session_id.trim_start_matches("dsh:").to_string())
                .collect()
        };
        let dsh_failed: i64 = g
            .worker_runs
            .iter()
            .filter(|w| {
                !w.ok
                    && w.session_id != g.session_id
                    && row_dsh_sids.contains(w.session_id.trim_start_matches("dsh:"))
            })
            .count() as i64;
        let dsh_sub_part = if dsh_failed > 0 {
            dsh_failed
        } else {
            row_dsh_sids
                .iter()
                .map(|sid| {
                    dsh_model_by_sid.get(sid).copied().unwrap_or(0)
                        + dsh_tool_by_sid.get(sid).copied().unwrap_or(0)
                })
                .sum::<i64>()
        };
        let nondsh_sub_part = nondsh_model_errors + nondsh_tool_errors;
        let mut row_error_count = main_model_errors + main_tool_errors + dsh_sub_part + nondsh_sub_part;
        let own_worker_failed = g
            .worker_runs
            .iter()
            .any(|w| w.session_id == g.session_id && !w.ok);
        if row_error_count == 0 && own_worker_failed {
            row_error_count = 1;
        }
        g.row_error_count = row_error_count;
        let dsh_expected_visible: i64 = row_dsh_sids
            .iter()
            .map(|sid| dsh_expected_by_sid.get(sid).copied().unwrap_or(0))
            .sum();
        g.row_expected_nonzero_count =
            main_expected_nonzero + dsh_expected_visible + nondsh_expected_nonzero;
    }
}

fn enrich_worker_outcomes(conn: &Connection, range: &Range, groups: &mut [RequestGroup]) {
    use rusqlite::types::Value as SqlVal;

    if groups.is_empty() {
        return;
    }
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='dsh_worker_runs')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_table {
        return;
    }

    // 1. 拉取本页根会话名下已登记的 DSH 子会话关联（覆盖跨源子行未进入当前过滤结果的情况）
    let mut linked_by_root: HashMap<String, Vec<String>> = HashMap::new();
    let has_cal: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='cross_agent_links')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    let group_ids: Vec<String> = groups.iter().map(|g| g.session_id.clone()).collect();
    if has_cal && !group_ids.is_empty() {
        let ph = vec!["?"; group_ids.len()].join(",");
        let sql = format!(
            "SELECT parent_root_key, child_session_id FROM cross_agent_links
             WHERE child_source = 'dsh' AND parent_root_key IN ({ph})"
        );
        if let Ok(mut st) = conn.prepare(&sql) {
            let vals: Vec<SqlVal> = group_ids.iter().map(|s| SqlVal::Text(s.clone())).collect();
            if let Ok(rows) = st.query_map(params_from_iter(vals.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for row in rows.flatten() {
                    linked_by_root
                        .entry(row.0)
                        .or_default()
                        .push(format!("dsh:{}", row.1));
                }
            }
        }
    }

    // 2. 收集所有候选带前缀会话键
    let mut key_set: HashSet<String> = HashSet::new();
    for g in groups.iter() {
        if g.source == "dsh" && g.session_id.starts_with("dsh:") {
            key_set.insert(g.session_id.clone());
        }
        for r in &g.requests {
            if r.session_id.starts_with("dsh:") {
                key_set.insert(r.session_id.clone());
            }
        }
        if let Some(children) = linked_by_root.get(&g.session_id) {
            for c in children {
                key_set.insert(c.clone());
            }
        }
    }
    if key_set.is_empty() {
        return;
    }

    let keys: Vec<String> = key_set.into_iter().collect();
    let mut outcome_by_key: HashMap<String, WorkerRunOutcome> = HashMap::new();
    for chunk in keys.chunks(400) {
        let ph = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT session_id, has_receipt, ok, exit_code, failure_kind, error_message,
                    started_at, ended_at, elapsed_ms, preset
             FROM dsh_worker_runs WHERE session_id IN ({ph})"
        );
        let Ok(mut st) = conn.prepare(&sql) else {
            return;
        };
        let vals: Vec<SqlVal> = chunk
            .iter()
            .map(|k| SqlVal::Text(k.trim_start_matches("dsh:").to_string()))
            .collect();
        let Ok(rows) = st.query_map(params_from_iter(vals.iter()), |r| {
            let raw_sid: String = r.get(0)?;
            Ok((
                format!("dsh:{raw_sid}"),
                WorkerRunOutcome {
                    session_id: format!("dsh:{raw_sid}"),
                    has_receipt: r.get::<_, i64>(1)? != 0,
                    ok: r.get::<_, i64>(2)? != 0,
                    exit_code: r.get(3)?,
                    failure_kind: r.get(4)?,
                    error_message: r.get(5)?,
                    started_at: r.get(6)?,
                    ended_at: r.get(7)?,
                    elapsed_ms: r.get(8)?,
                    preset: r.get(9)?,
                },
            ))
        }) else {
            continue;
        };
        for item in rows.flatten() {
            outcome_by_key.insert(item.0, item.1);
        }
    }
    if outcome_by_key.is_empty() {
        return;
    }

    // 子 worker 模型报错精确计数（一次 GROUP BY 聚合，三态视图一致）
    let mut err_count_by_key: HashMap<String, i64> = HashMap::new();
    for chunk in keys.chunks(400) {
        let ph = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT session_id, COUNT(*) FROM dsh_model_usage
             WHERE status = 'error' AND session_id IN ({ph}) GROUP BY session_id"
        );
        if let Ok(mut st) = conn.prepare(&sql) {
            let vals: Vec<SqlVal> = chunk
                .iter()
                .map(|k| SqlVal::Text(k.trim_start_matches("dsh:").to_string()))
                .collect();
            if let Ok(rows) = st.query_map(params_from_iter(vals.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            }) {
                for row in rows.flatten() {
                    err_count_by_key.insert(format!("dsh:{}", row.0), row.1);
                }
            }
        }
    }

    // 与 enrich_cross_agent_meta 一致的时间容差（±60s）
    let in_time_range = |w: &WorkerRunOutcome| -> bool {
        let ts = if w.started_at > 0 { w.started_at } else { w.ended_at };
        let ok_from = range.from.map_or(true, |f| ts >= f - 60_000);
        let ok_to = range.to.map_or(true, |t| ts <= t + 60_000);
        ok_from && ok_to
    };

    for g in groups.iter_mut() {
        let mut merged: HashMap<String, WorkerRunOutcome> = HashMap::new();

        // 跨源关联子会话：按时间范围过滤（与列表 range 对齐）
        if let Some(children) = linked_by_root.get(&g.session_id) {
            for ckey in children {
                if let Some(w) = outcome_by_key.get(ckey) {
                    if in_time_range(w) {
                        merged.insert(w.session_id.clone(), w.clone());
                    }
                }
            }
        }
        // 组内实际出现的 DSH 子行：已在当前视图过滤结果内，直接纳入（与 effective 回退逻辑一致）
        for r in &g.requests {
            if r.session_id.starts_with("dsh:") && r.session_id != g.session_id {
                if let Some(w) = outcome_by_key.get(&r.session_id) {
                    merged.insert(w.session_id.clone(), w.clone());
                }
            }
        }

        let mut child_runs: Vec<WorkerRunOutcome> = merged.into_values().collect();
        child_runs.sort_by(|a, b| a.started_at.cmp(&b.started_at).then_with(|| a.session_id.cmp(&b.session_id)));

        let mut summary = WorkerFailureSummary::default();
        for w in &child_runs {
            summary.total_runs += 1;
            summary.child_model_errors += err_count_by_key.get(&w.session_id).copied().unwrap_or(0);
            if w.ok {
                continue;
            }
            summary.failed_runs += 1;
            match w.failure_kind.as_deref().unwrap_or("exit_error") {
                "timeout" => summary.timeout_count += 1,
                "crash" => summary.crash_count += 1,
                "no_receipt" => summary.no_receipt_count += 1,
                "rule_abort" => summary.rule_abort_count += 1,
                _ => summary.exit_error_count += 1,
            }
        }

        // 组自身为 DSH worker 时附上自身结果（供「仅 DSH」单源视图直接看到该 worker 成败）
        let mut all_runs = child_runs;
        if g.source == "dsh" {
            if let Some(own) = outcome_by_key.get(&g.session_id) {
                all_runs.push(own.clone());
                all_runs.sort_by(|a, b| {
                    a.started_at.cmp(&b.started_at).then_with(|| a.session_id.cmp(&b.session_id))
                });
            }
        }

        g.worker_summary = if summary.total_runs > 0 {
            Some(summary)
        } else {
            None
        };
        g.worker_runs = all_runs;
    }

}

fn enrich_cross_agent_meta(conn: &Connection, range: &Range, groups: &mut [RequestGroup]) {
    use crate::delegations::source_sort_rank;
    use rusqlite::types::Value as SqlVal;
    use std::collections::BTreeSet;

    if groups.is_empty() {
        return;
    }
    let has_cal: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='cross_agent_links')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_cal {
        return;
    }

    let mut group_ids: Vec<String> = Vec::with_capacity(groups.len());
    let mut all_sids: HashSet<String> = HashSet::new();
    for g in groups.iter() {
        group_ids.push(g.session_id.clone());
        all_sids.insert(g.session_id.clone());
        for r in &g.requests {
            all_sids.insert(r.session_id.clone());
        }
    }

    #[derive(Clone)]
    struct LinkRow {
        child_key: String,
        child_source: String,
        parent_source: String,
        parent_root_key: String,
        framework: Option<String>,
        role: Option<String>,
        task_label: Option<String>,
        created_at: i64,
    }

    let sids_vec: Vec<String> = all_sids.into_iter().collect();
    let ph = vec!["?"; sids_vec.len()].join(",");
    let sql = format!(
        "SELECT child_key, child_source, parent_source, parent_root_key,
                framework, role, task_label, created_at
         FROM cross_agent_links
         WHERE child_key IN ({ph}) OR parent_root_key IN ({ph})"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return;
    };
    let mut vals: Vec<SqlVal> = sids_vec.iter().map(|s| SqlVal::Text(s.clone())).collect();
    vals.extend(sids_vec.iter().map(|s| SqlVal::Text(s.clone())));
    let Ok(mapped) = stmt.query_map(params_from_iter(vals.iter()), |r| {
        Ok(LinkRow {
            child_key: r.get(0)?,
            child_source: r.get(1)?,
            parent_source: r.get(2)?,
            parent_root_key: r.get(3)?,
            framework: r.get(4)?,
            role: r.get(5)?,
            task_label: r.get(6)?,
            created_at: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
        })
    }) else {
        return;
    };

    let mut by_child: HashMap<String, LinkRow> = HashMap::new();
    let mut by_parent_root: HashMap<String, Vec<LinkRow>> = HashMap::new();
    for link in mapped.flatten() {
        by_parent_root
            .entry(link.parent_root_key.clone())
            .or_default()
            .push(link.clone());
        by_child.insert(link.child_key.clone(), link);
    }
    if by_child.is_empty() && by_parent_root.is_empty() {
        return;
    }

    // 查当前 TEMP TABLE session 里实际有哪些子会话（用于精确判断是否为单源父视图）
    let child_keys_all: Vec<String> = by_parent_root
        .values()
        .flatten()
        .map(|l| l.child_key.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut present_in_view: HashSet<String> = HashSet::new();
    if !child_keys_all.is_empty() {
        let cph = vec!["?"; child_keys_all.len()].join(",");
        if let Ok(mut st) = conn.prepare(&format!("SELECT id FROM session WHERE id IN ({cph})")) {
            let cvals: Vec<SqlVal> = child_keys_all.iter().map(|s| SqlVal::Text(s.clone())).collect();
            if let Ok(rows) = st.query_map(params_from_iter(cvals.iter()), |r| r.get::<_, String>(0)) {
                for id in rows.flatten() {
                    present_in_view.insert(id);
                }
            }
        }
    }

    let mut parent_title_cache: HashMap<String, Option<String>> = HashMap::new();
    let build_ordered_sources = |primary: &str, links: &[LinkRow]| -> Vec<String> {
        let mut extras: BTreeSet<(u8, String)> = BTreeSet::new();
        for l in links {
            if l.child_source != primary {
                extras.insert((source_sort_rank(&l.child_source), l.child_source.clone()));
            }
        }
        if extras.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(1 + extras.len());
        out.push(primary.to_string());
        for (_, s) in extras {
            out.push(s);
        }
        out
    };

    for g in groups.iter_mut() {
        // 1. 给组内跨源子行填充角色与任务标题
        for r in g.requests.iter_mut() {
            if let Some(link) = by_child.get(&r.session_id) {
                r.delegation_role = link.role.clone();
                r.delegation_label = link.task_label.clone();
            }
        }

        // 2. 情况 A：本组作为协作父根会话（全部视图 or 单源父视图如「仅 Antigravity」）
        if let Some(children) = by_parent_root.get(&g.session_id) {
            // 先按时间范围过滤相关子会话（有 created_at 时落在 [from-60s, to+60s] 内，未设范围全保留）
            let in_range: Vec<&LinkRow> = children
                .iter()
                .filter(|c| {
                    if c.created_at <= 0 {
                        return true;
                    }
                    let ok_from = range.from.map_or(true, |f| c.created_at >= f - 60_000);
                    let ok_to = range.to.map_or(true, |t| c.created_at <= t + 60_000);
                    ok_from && ok_to
                })
                .collect();
            let effective: Vec<LinkRow> = if in_range.is_empty() {
                // 若组内请求里本身已有跨源行，以实际出现为准
                children
                    .iter()
                    .filter(|c| g.requests.iter().any(|r| r.session_id == c.child_key))
                    .cloned()
                    .collect()
            } else {
                in_range.into_iter().cloned().collect()
            };

            if !effective.is_empty() {
                g.collab_sources = build_ordered_sources(&g.source, &effective);

                // 统计「不在当前视图 session 表中」的异源子会话（即单源父视图下的只读外部协作提示）
                let mut hidden_by_src: HashMap<String, HashSet<String>> = HashMap::new();
                for c in &effective {
                    if c.child_source != g.source && !present_in_view.contains(&c.child_key) {
                        hidden_by_src
                            .entry(c.child_source.clone())
                            .or_default()
                            .insert(c.child_key.clone());
                    }
                }
                if !hidden_by_src.is_empty() {
                    let mut list: Vec<DelegatedSourceCount> = hidden_by_src
                        .into_iter()
                        .map(|(source, set)| DelegatedSourceCount {
                            source,
                            sessions: set.len() as i64,
                        })
                        .collect();
                    list.sort_by_key(|x| source_sort_rank(&x.source));
                    g.delegated_children = list;
                }
            }
            continue;
        }

        // 3. 情况 B：本组自身是跨源被派发子会话（单源子视图如「仅 DSH」或父不在库降级态）
        if let Some(link) = by_child.get(&g.session_id) {
            if link.parent_source != link.child_source {
                // 与父对话保持完全一致的多源圆点顺序（主源在前、协作源在后）
                g.collab_sources = vec![link.parent_source.clone(), link.child_source.clone()];
            }
            let parent_title = parent_title_cache
                .entry(link.parent_root_key.clone())
                .or_insert_with(|| lookup_session_title_by_key(conn, &link.parent_root_key))
                .clone();
            g.delegated_from = Some(DelegationParentInfo {
                source: link.parent_source.clone(),
                session_id: link.parent_root_key.clone(),
                title: parent_title,
                role: link.role.clone(),
                framework: link.framework.clone(),
            });
        }
    }
}

/// 工具调用统计:tool_usage 一行 = 一次工具调用,含错误/取消与耗时
pub fn get_tool_stats(conn: &Connection, range: &Range) -> rusqlite::Result<Vec<ToolStat>> {
    let (conds, params) = range_conds("t.started_at", range);
    let where_sql = if conds.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conds.join(" AND "))
    };
    let rows = query_rows(
        conn,
        &format!(
            "SELECT t.source AS source,
                    t.tool_name AS toolName,
                    COUNT(*) AS calls,
                    SUM(t.status = 'error') AS errors,
                    SUM(t.status = 'cancelled') AS cancelled,
                    AVG(t.duration_ms) AS avgMs,
                    MAX(t.duration_ms) AS maxMs
             FROM tool_usage t {where_sql}
             GROUP BY t.source, t.tool_name
             ORDER BY calls DESC"
        ),
        &params,
        |r| {
            Ok(ToolStat {
                source: r.get(0)?,
                tool_name: r.get(1)?,
                calls: r.get(2)?,
                errors: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                cancelled: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                avg_ms: r.get::<_, Option<f64>>(5)?.map(|v| v.round() as i64),
                max_ms: r.get(6)?,
            })
        },
    )?;
    Ok(rows)
}

/// 错误/取消/重试分析:不过滤状态,按 status 汇总 + 按错误类型分组
pub fn get_error_stats(conn: &Connection, range: &Range) -> rusqlite::Result<ErrorStats> {
    let mut stat = ErrorStats {
        total: 0,
        completed: 0,
        error: 0,
        cancelled: 0,
        cancelled_by_user: 0,
        retried_requests: 0,
        context_exceeded: 0,
        groups: vec![],
    };

    let (mut conds, params) = range_conds("mu.started_at", range);
    conds.push("mu.status != 'running'".into());
    let where_sql = format!("WHERE {}", conds.join(" AND "));
    let status_rows = query_rows(
        conn,
        &format!(
            "SELECT mu.status AS status,
                    COALESCE(SUM(mu.call_count), 0) AS n,
                    SUM(mu.cancelled_by_user) AS byUser,
                    SUM(mu.retry_count > 0) AS retried,
                    SUM(mu.context_exceeded) AS ctxExceeded
             FROM model_usage mu {where_sql}
             GROUP BY mu.status"
        ),
        &params,
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            ))
        },
    )?;
    for (status, n, by_user, retried, ctx_exceeded) in status_rows {
        stat.total += n;
        match status.as_str() {
            "completed" => stat.completed += n,
            "error" => stat.error += n,
            "cancelled" => stat.cancelled += n,
            _ => {}
        }
        stat.cancelled_by_user += by_user;
        stat.retried_requests += retried;
        stat.context_exceeded += ctx_exceeded;
    }

    // 错误明细只看 error/cancelled 两类,按 error_type + error_code 归组
    let mut err_conds = conds.clone();
    err_conds.push("mu.status IN ('error', 'cancelled')".into());
    stat.groups = query_rows(
        conn,
        &format!(
            "SELECT COALESCE(mu.error_type, '') AS errorType,
                    COALESCE(mu.error_code, '') AS errorCode,
                    COALESCE(SUM(mu.call_count), 0) AS count,
                    MAX(mu.error_message) AS sampleMessage
             FROM model_usage mu
             WHERE {}
             GROUP BY mu.error_type, mu.error_code
             ORDER BY count DESC",
            err_conds.join(" AND ")
        ),
        &params,
        |r| {
            Ok(ErrorGroup {
                error_type: r.get(0)?,
                error_code: r.get(1)?,
                count: r.get(2)?,
                sample_message: r.get(3)?,
                sources: vec![],
                models: vec![],
                last_seen_at: None,
            })
        },
    )?;
    Ok(stat)
}

/// 最近秩(percentile rank 取整):p50 即向上取第 50% 位元素
fn percentile(sorted: &[i64], p: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let n = sorted.len();
    let idx = ((p / 100.0) * n as f64).ceil() as i64 - 1;
    let idx = idx.clamp(0, n as i64 - 1) as usize;
    Some(sorted[idx])
}

/// 延迟指标:取原始行在 Rust 里算百分位(SQLite 无原生 PERCENTILE),仅 completed 行
pub fn get_latency_stats(conn: &Connection, range: &Range) -> rusqlite::Result<Vec<LatencyStat>> {
    let (mut conds, params) = range_conds("mu.started_at", range);
    conds.push("mu.status = 'completed'".into());
    // 只对单次请求行（call_count = 1）算单次延迟分位数，避免 Hermes 多请求汇总耗时污染 P50/P95
    conds.push("mu.call_count = 1".into());
    let rows = query_rows(
        conn,
        &format!(
            "SELECT mu.source AS source,
                    mu.model_id AS modelId,
                    mu.duration_ms AS durationMs,
                    mu.time_to_first_token_ms AS ttftMs,
                    mu.output_tokens AS outputTokens
             FROM model_usage mu
             WHERE {}",
            conds.join(" AND ")
        ),
        &params,
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        },
    )?;

    // 生成速度按 (output, duration) 配对:任一缺失或有 duration=0 的请求不参与
    // 解码速度额外要求 TTFT 存在(decode = duration − TTFT),缺 TTFT 的行不参与解码配对
    #[derive(Default)]
    struct LatAcc {
        durations: Vec<i64>,
        ttfts: Vec<i64>,
        output_sum: i64,
        duration_sum: i64,
        decode_output_sum: i64,
        decode_duration_sum: i64,
    }
    let mut by_model: HashMap<(String, String), LatAcc> = HashMap::new();
    for (source, model_id, duration_ms, ttft_ms, output_tokens) in rows {
        let m = by_model.entry((source, model_id)).or_default();
        if let Some(d) = duration_ms {
            m.durations.push(d);
        }
        if let Some(t) = ttft_ms {
            m.ttfts.push(t);
        }
        if let Some(d) = duration_ms {
            if let Some(o) = output_tokens {
                m.output_sum += o;
                m.duration_sum += d;
            }
        }
        if let Some(decode_ms) = decode_ms_of(duration_ms, ttft_ms, output_tokens.unwrap_or(0)) {
            if let Some(o) = output_tokens {
                m.decode_output_sum += o;
                m.decode_duration_sum += decode_ms;
            }
        }
    }

    let mut result: Vec<LatencyStat> = by_model
        .into_iter()
        .map(|((source, model_id), m)| {
            let LatAcc { durations, ttfts, output_sum, duration_sum, decode_output_sum, decode_duration_sum } = m;
            let mut sorted_d = durations.clone();
            sorted_d.sort_unstable();
            let mut sorted_t = ttfts.clone();
            sorted_t.sort_unstable();
            let avg = if durations.is_empty() {
                None
            } else {
                Some((durations.iter().sum::<i64>() as f64 / durations.len() as f64).round() as i64)
            };
            LatencyStat {
                source,
                model_id,
                requests: durations.len() as i64,
                avg_ms: avg,
                p50_ms: percentile(&sorted_d, 50.0),
                p95_ms: percentile(&sorted_d, 95.0),
                ttft_p50_ms: percentile(&sorted_t, 50.0),
                ttft_p95_ms: percentile(&sorted_t, 95.0),
                tokens_per_sec: weighted_tokens_per_sec(output_sum, Some(duration_sum)),
                decode_tokens_per_sec: weighted_tokens_per_sec(decode_output_sum, Some(decode_duration_sum)),
            }
        })
        .collect();
    result.sort_by(|a, b| b.requests.cmp(&a.requests));
    Ok(result)
}

/// 活跃热力图:日期 × 小时的总 Token 与各来源拆分(本地时间,含所有状态——反映活跃度而非成功量)
pub fn get_activity_heatmap(conn: &Connection, range: &Range) -> rusqlite::Result<Vec<HeatCell>> {
    let (mut conds, params) = range_conds("mu.started_at", range);
    conds.push("mu.status != 'running'".into());
    let where_sql = format!("WHERE {}", conds.join(" AND "));
    let rows = query_rows(
        conn,
        &format!(
            "SELECT date(mu.started_at/1000, 'unixepoch', 'localtime') AS day,
                    CAST(strftime('%w', mu.started_at/1000, 'unixepoch', 'localtime') AS INTEGER) AS dow,
                    CAST(strftime('%H', mu.started_at/1000, 'unixepoch', 'localtime') AS INTEGER) AS hour,
                    mu.source AS source,
                    SUM(COALESCE(mu.input_tokens, 0) + COALESCE(mu.output_tokens, 0)) AS tokens
             FROM model_usage mu {where_sql}
             GROUP BY day, hour, mu.source
             ORDER BY day, hour"
        ),
        &params,
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            ))
        },
    )?;
    let mut cells: BTreeMap<(String, i64), HeatCell> = BTreeMap::new();
    for (day, dow, hour, source, tokens) in rows {
        let cell = cells.entry((day.clone(), hour)).or_insert_with(|| HeatCell {
            day,
            dow,
            hour,
            tokens: 0,
            by_source: BTreeMap::new(),
        });
        cell.tokens += tokens;
        if tokens > 0 {
            *cell.by_source.entry(source).or_insert(0) += tokens;
        }
    }
    Ok(cells.into_values().collect())
}

/// 月粒度趋势:月分桶 + 按来源拆分 Token/费用/速度,模式同 get_trend(含全量与分来源两种加权速度)
pub fn get_monthly_trend(conn: &Connection, range: &Range, pricing_path: &std::path::Path) -> rusqlite::Result<Vec<MonthPoint>> {
    let month_expr = "strftime('%Y-%m', mu.started_at/1000, 'unixepoch', 'localtime')";
    let rows = bucket_source_rows(conn, range, month_expr)?;

    // 逐请求计价(含峰谷/长上下文),再按「月桶 × 来源」聚合
    let cfg = pricing::load(pricing_path);
    let cost_by_ms = cost_rows(
        conn,
        range,
        &cfg,
        &format!("({month_expr}) || char(31) || mu.source"),
        false,
    )?;
    let mut by_month: BTreeMap<String, MonthPoint> = BTreeMap::new();
    let mut speed: BTreeMap<String, (i64, i64, i64, i64)> = BTreeMap::new();
    for r in &rows {
        let point = by_month.entry(r.bucket.clone()).or_insert_with(|| MonthPoint {
            bucket: r.bucket.clone(),
            requests: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_create_tokens: 0,
            tokens_per_sec: None,
            decode_tokens_per_sec: None,
            cost: 0.0,
            by_source: BTreeMap::new(),
            sources: BTreeMap::new(),
        });
        let tokens = r.input_tokens + r.output_tokens;
        let src_cost = *cost_by_ms
            .cost
            .get(&format!("{}{}{}", r.bucket, KEY_SEP, r.source))
            .unwrap_or(&0.0);
        point.requests += r.requests;
        point.input_tokens += r.input_tokens;
        point.output_tokens += r.output_tokens;
        point.cache_read_tokens += r.cache_read_tokens;
        point.cache_create_tokens += r.cache_create_tokens;
        point.cost += src_cost;
        if tokens > 0 {
            point.by_source.insert(r.source.clone(), tokens);
        }
        let prompt_tokens = r.input_tokens + r.cache_create_tokens.max(0);
        point.sources.insert(
            r.source.clone(),
            TokenCost {
                tokens,
                cost: src_cost,
                tokens_per_sec: weighted_tokens_per_sec(r.speed_output_tokens, Some(r.speed_duration_ms)),
                decode_tokens_per_sec: weighted_tokens_per_sec(
                    r.decode_output_tokens,
                    Some(r.decode_duration_ms),
                ),
                avg_ttft_ms: if r.ttft_count > 0 {
                    Some((r.ttft_sum_ms as f64 / r.ttft_count as f64).round() as i64)
                } else {
                    None
                },
                cache_hit_rate: calc_hit_rate(r.cache_read_tokens, prompt_tokens),
                speed_output_tokens: r.speed_output_tokens,
                speed_duration_ms: r.speed_duration_ms,
                decode_output_tokens: r.decode_output_tokens,
                decode_duration_ms: r.decode_duration_ms,
                flow_tokens_per_sec: None,
                flow_output_tokens: 0,
                flow_active_ms: 0,
                ttft_sum_ms: r.ttft_sum_ms,
                ttft_count: r.ttft_count,
                cache_read_tokens: r.cache_read_tokens,
                prompt_tokens,
            },
        );
        let s = speed.entry(r.bucket.clone()).or_insert((0, 0, 0, 0));
        s.0 += r.speed_output_tokens;
        s.1 += r.speed_duration_ms;
        s.2 += r.decode_output_tokens;
        s.3 += r.decode_duration_ms;
    }
    for (bucket, s) in &speed {
        if let Some(p) = by_month.get_mut(bucket) {
            p.tokens_per_sec = weighted_tokens_per_sec(s.0, Some(s.1));
            p.decode_tokens_per_sec = weighted_tokens_per_sec(s.2, Some(s.3));
        }
    }
    Ok(by_month.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 自包含的内存查询库：不读取本机 ZCode 数据库，保证 CI/干净机器上结果可复现。
    /// 表结构对齐 `unified::open_query` 产出的统一视图，覆盖两组模型/项目/供应商，
    /// 并带缓存读，供币种分账、请求日志、汇总与跨查询一致性测试共用。
    fn conn() -> Connection {
        let conn = Connection::open_in_memory().expect("打开内存查询库失败");
        conn.execute_batch(
            r#"
            CREATE TABLE session(
                source TEXT, id TEXT PRIMARY KEY, parent_id TEXT,
                directory TEXT, title TEXT, task_type TEXT
            );
            CREATE TABLE model_usage(
                source TEXT, id TEXT, session_id TEXT, model_id TEXT, provider_id TEXT,
                agent TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                reasoning_tokens INTEGER, cache_read_input_tokens INTEGER,
                cache_creation_input_tokens INTEGER, retry_count INTEGER,
                cancelled_by_user INTEGER, context_exceeded INTEGER, error_type TEXT,
                error_code TEXT, error_message TEXT, call_count INTEGER
            );
            INSERT INTO session VALUES
                ('zcode', 'zc:s1', NULL, 'C:\proj-a', '项目 A 会话', 'interactive'),
                ('zcode', 'zc:s2', NULL, 'C:\proj-b', '项目 B 会话', 'interactive');
            INSERT INTO model_usage VALUES
                ('zcode', 'zc:u1', 'zc:s1', 'model-a', 'zc:provider-a', 'zcode', 'completed',
                 1000000, 10000, 2000, 1000000, 100000, 0, 400000, 0, 0, 0, 0,
                 NULL, NULL, NULL, 1),
                ('zcode', 'zc:u2', 'zc:s2', 'model-b', 'zc:provider-b', 'zcode', 'completed',
                 1000000, 10000, 2000, 1000000, 100000, 0, 400000, 0, 0, 0, 0,
                 NULL, NULL, NULL, 1);
            "#,
        )
        .expect("初始化内存查询库失败");
        conn
    }

    fn pricing_path() -> std::path::PathBuf {
        std::env::temp_dir().join("agents-dashboard-test-pricing.json")
    }

    /// 实时速度的摊分口径：输入落在预填充段、输出落在解码段，跨窗口的请求只算重叠部分
    #[test]
    fn token_rate_uses_busy_union_as_denominator() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE model_usage(
                session_id TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                cache_read_input_tokens INTEGER, source TEXT,
                call_count INTEGER NOT NULL DEFAULT 1
            );
            INSERT INTO model_usage(
                session_id, status, started_at, duration_ms, time_to_first_token_ms,
                input_tokens, output_tokens, cache_read_input_tokens, source
            ) VALUES
                -- 完成于 11000：落在窗口 (5000,15000] 内
                ('s1','completed',1000,10000,2000,1000,500,300,'zcode'),
                -- 无耗时：完成时刻 = 开始时刻 12000
                ('s2','completed',12000,0,0,100,0,0,'zcode'),
                -- 完成于 21000：窗口右侧之外
                ('s3','completed',20000,1000,500,999,999,0,'dsh'),
                -- 完成于 3000：窗口左侧之外（早已结束）
                ('s4','completed',0,3000,1000,777,777,0,'claude'),
                -- 完成于 8000：窗口内
                ('s5','completed',4000,4000,2000,1000,800,700,'dsh'),
                -- 非 completed 不参与
                ('s6','error',13000,0,0,500,500,0,'zcode');",
        )
        .unwrap();

        let rate = get_token_rate(&conn, 10, 15000).unwrap();
        assert_eq!(rate.window_sec, 10);
        assert_eq!(rate.window_from, 5000);
        assert_eq!(rate.sampled_at, 15000);
        // 输入：s1=0 + s2=100 + s5=500（缓存读按同一比例摊：s5=350）
        assert_eq!(rate.input_tokens, 600);
        assert_eq!(rate.cache_read_tokens, 350);
        // 输出：s1=500×6000/8000 + s2=0 + s5=800
        assert_eq!(rate.output_tokens, 1175);
        assert_eq!(rate.tokens, 1775);
        assert_eq!(rate.requests, 3);
        assert_eq!(rate.sessions, 3);
        assert!((rate.tokens_per_sec - 177.5).abs() < 1e-9);
        assert!((rate.output_tokens_per_sec - 117.5).abs() < 1e-9);
        // 忙碌并集（含预填充）：s1 [5000,11000] 覆盖 s5 [5000,8000] → 6000ms
        assert_eq!(rate.active_ms, 6000);
        // Σ忙碌时长 6000 + 3000 = 9000ms，平均并发 9000/6000
        assert!((rate.concurrency - 9000.0 / 6000.0).abs() < 1e-9);
        // 总速度 = 1175 ÷ 6s；解码速度 = 1175 ÷ 8s
        assert!((rate.active_tokens_per_sec - 1175.0 / 6.0).abs() < 1e-9);
        assert!((rate.decode_tokens_per_sec - 1175.0 / 8.0).abs() < 1e-9);

        // 按来源拆分：zcode 只有 s1+s2，dsh 只有 s5；claude 的 s4 在窗口外不出现。
        // 分项分母用全体忙碌并集（6s），所以分项之和必须等于总速度。
        assert_eq!(rate.by_source.len(), 2);
        let zc = &rate.by_source[0];
        assert_eq!(zc.source, "zcode");
        assert_eq!(zc.output_tokens, 375);
        assert_eq!(zc.input_tokens, 100);
        assert_eq!(zc.cache_read_tokens, 0);
        assert_eq!(zc.requests, 2);
        assert_eq!(zc.sessions, 2);
        assert!((zc.tokens_per_sec - 375.0 / 6.0).abs() < 1e-9);
        let dsh = &rate.by_source[1];
        assert_eq!(dsh.source, "dsh");
        assert_eq!(dsh.output_tokens, 800);
        assert_eq!(dsh.input_tokens, 500);
        assert_eq!(dsh.cache_read_tokens, 350);
        assert_eq!(dsh.requests, 1);
        assert_eq!(dsh.sessions, 1);
        assert!((dsh.tokens_per_sec - 800.0 / 6.0).abs() < 1e-9);
        let sum: f64 = rate.by_source.iter().map(|s| s.tokens_per_sec).sum();
        assert!((sum - rate.active_tokens_per_sec).abs() < 1e-9);
    }

    /// 空窗口返回 0 而不是 NULL；窗口长度越界时被夹到合法区间
    #[test]
    fn token_rate_handles_empty_and_clamps_window() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE model_usage(
                session_id TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                cache_read_input_tokens INTEGER, source TEXT,
                call_count INTEGER NOT NULL DEFAULT 1
            );",
        )
        .unwrap();
        let rate = get_token_rate(&conn, 0, 10_000).unwrap();
        assert_eq!(rate.window_sec, 1);
        assert_eq!(rate.tokens, 0);
        assert_eq!(rate.input_tokens, 0);
        assert_eq!(rate.output_tokens, 0);
        assert_eq!(rate.cache_read_tokens, 0);
        assert_eq!(rate.requests, 0);
        assert_eq!(rate.sessions, 0);
        assert_eq!(rate.tokens_per_sec, 0.0);
        assert_eq!(rate.output_tokens_per_sec, 0.0);
        assert_eq!(rate.active_ms, 0);
        assert_eq!(rate.active_tokens_per_sec, 0.0);
        assert_eq!(rate.decode_tokens_per_sec, 0.0);
        assert_eq!(rate.concurrency, 0.0);
        assert!(rate.by_source.is_empty());
    }

    /// 无 TTFT 或 TTFT >= duration 的跨窗口请求应按 [start, end] 线性摊分输出，
    /// 不得出现「分母计了忙碌时长、分子输出为 0」的稀释，也不得污染解码速度。
    #[test]
    fn token_rate_linear_fallback_for_missing_or_capped_ttft() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE model_usage(
                session_id TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                cache_read_input_tokens INTEGER, source TEXT,
                call_count INTEGER NOT NULL DEFAULT 1
            );
            INSERT INTO model_usage(
                session_id, status, started_at, duration_ms, time_to_first_token_ms,
                input_tokens, output_tokens, cache_read_input_tokens, source
            ) VALUES
                -- 跨窗口左边界(window=[10000,20000])且 TTFT 为 NULL：[6000,16000] 占窗 6000/10000 = 0.6 -> 600 tok
                ('s1','completed',6000,10000,NULL,100,1000,0,'claude'),
                -- 跨窗口左边界且 TTFT == duration：[8000,18000] 占窗 8000/10000 = 0.8 -> 400 tok
                ('s2','completed',8000,10000,10000,100,500,0,'antigravity');",
        )
        .unwrap();

        let rate = get_token_rate(&conn, 10, 20_000).unwrap();
        assert_eq!(rate.output_tokens, 1000);
        assert_eq!(rate.active_ms, 8000);
        assert!((rate.active_tokens_per_sec - 1000.0 / 8.0).abs() < 1e-9);
        assert_eq!(rate.decode_tokens_per_sec, 0.0);
    }

    /// 直连真实库冒烟:model_usage.id 是 TEXT,行映射类型写错会在这里暴露
    #[test]
    fn request_log_smoke() {
        let resp = get_request_log(&conn(), &Range::default(), 1, 10, &pricing_path())
            .expect("get_request_log");
        assert!(resp.groups.len() <= 10);
        assert_eq!(resp.page, 1);
        // 每组内请求时间升序;子代理行应带 subagent_child 标记
        let mut saw_child = false;
        for g in &resp.groups {
            assert!(!g.session_id.is_empty());
            for pair in g.requests.windows(2) {
                assert!(pair[0].started_at <= pair[1].started_at);
            }
            for row in &g.requests {
                assert!(!row.id.is_empty());
                if row.task_type.as_deref() == Some("subagent_child") {
                    saw_child = true;
                }
            }
        }
        let _ = saw_child;
    }

    /// 构造一个带原生会话 + benchmark 会话的最小查询连接。
    /// 默认不建 `tool_usage_with_session`，用于验证统一视图 fallback；
    /// `with_index_tool_view=true` 时模拟 `open_index_query` 的索引快路径连接。
    fn request_log_scope_conn(with_index_tool_view: bool) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session(
                source TEXT, id TEXT PRIMARY KEY, parent_id TEXT,
                directory TEXT, title TEXT, task_type TEXT
             );
             CREATE TABLE model_usage(
                source TEXT, id TEXT, session_id TEXT, model_id TEXT, provider_id TEXT,
                agent TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                reasoning_tokens INTEGER, cache_read_input_tokens INTEGER,
                cache_creation_input_tokens INTEGER, retry_count INTEGER,
                cancelled_by_user INTEGER, context_exceeded INTEGER,
                error_type TEXT, error_code TEXT, error_message TEXT,
                call_count INTEGER
             );
             INSERT INTO session VALUES
                ('zcode','zc:native-1',NULL,'C:\\work\\native','Native chat','interactive'),
                ('dsh','dsh:bench:r1:slot1',NULL,'D:\\ai-bench\\telemetry\\runs\\r1','AI Bench · r1 · DSH · 12-25 10:00','interactive');
             INSERT INTO model_usage VALUES
                ('zcode','zc:native-1:mu:1','zc:native-1','native-model','zc:native','main','completed',
                 1000,100,10,10,20,0,0,0,0,0,0,NULL,NULL,NULL,1),
                ('dsh','dsh:bench:r1:slot1:mu:1','dsh:bench:r1:slot1','bench-model','dsh:bench','main','completed',
                 2000,100,10,10,20,0,0,0,0,0,0,NULL,NULL,NULL,1);",
        )
        .unwrap();
        if with_index_tool_view {
            conn.execute_batch(
                "CREATE TEMP TABLE tool_usage_fixture(
                    source TEXT, session_id TEXT, tool_name TEXT, status TEXT,
                    started_at INTEGER, duration_ms INTEGER
                 );
                 INSERT INTO tool_usage_fixture VALUES
                    ('dsh','dsh:bench:r1:slot1','read_file','completed',2050,10);
                 CREATE TEMP VIEW tool_usage_with_session AS
                    SELECT source, session_id, tool_name, status, started_at, duration_ms
                    FROM tool_usage_fixture;",
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn request_log_data_scope_filters_and_marks_benchmark() {
        let conn = request_log_scope_conn(false);
        let path = pricing_path();
        let range = Range::default();
        let filters = RequestLogFilters::default();

        let all = get_request_log_filtered(
            &conn, &range, 1, 10, &path, DataScope::All, &filters, None, None,
        )
        .expect("all scope");
        assert_eq!(all.total, 2);
        let native = all
            .groups
            .iter()
            .find(|g| g.session_id == "zc:native-1")
            .expect("native group");
        assert!(!native.benchmark);
        assert_eq!(native.requests.len(), 1);
        assert!(!native.requests[0].benchmark);
        let bench = all
            .groups
            .iter()
            .find(|g| g.session_id == "dsh:bench:r1:slot1")
            .expect("bench group");
        assert!(bench.benchmark);
        assert_eq!(bench.requests.len(), 1);
        assert!(bench.requests[0].benchmark);

        let bench_only = get_request_log_filtered(
            &conn, &range, 1, 10, &path, DataScope::Benchmark, &filters, None, None,
        )
        .expect("benchmark scope");
        assert_eq!(bench_only.total, 1);
        assert_eq!(bench_only.groups.len(), 1);
        assert_eq!(bench_only.groups[0].session_id, "dsh:bench:r1:slot1");
        assert!(bench_only.groups[0].benchmark);
        assert_eq!(bench_only.groups[0].requests.len(), 1);

        // 带范围子筛选时会走 seq_stmt；benchmark scope 条件也必须能正常参与序号计算。
        let narrow = Range { from: Some(2000), to: Some(2000) };
        let bench_narrow = get_request_log_filtered(
            &conn, &narrow, 1, 10, &path, DataScope::Benchmark, &filters, None, None,
        )
        .expect("benchmark scope with range subfilter");
        assert_eq!(bench_narrow.total, 1);
        assert_eq!(bench_narrow.groups[0].requests.len(), 1);
        assert_eq!(bench_narrow.groups[0].requests[0].seq, 1);

        let native_only = get_request_log_filtered(
            &conn, &range, 1, 10, &path, DataScope::Native, &filters, None, None,
        )
        .expect("native scope");
        assert_eq!(native_only.total, 1);
        assert_eq!(native_only.groups.len(), 1);
        assert_eq!(native_only.groups[0].session_id, "zc:native-1");
        assert!(!native_only.groups[0].benchmark);

        // 预计算分页只给根会话 id 时，fallback 明细也必须遵守 scope 并保留分组。
        let pre = Some((
            1,
            vec!["dsh:bench:r1:slot1".to_string()],
            RequestLogTotals::default(),
        ));
        let bench_pre = get_request_log_filtered(
            &conn, &range, 1, 10, &path, DataScope::Benchmark, &filters, None, pre,
        )
        .expect("benchmark precomputed page");
        assert_eq!(bench_pre.groups.len(), 1);
        assert_eq!(bench_pre.groups[0].requests.len(), 1);
        assert_eq!(bench_pre.groups[0].requests[0].id, "dsh:bench:r1:slot1:mu:1");
        assert!(bench_pre.groups[0].benchmark);

        // 即使预计算页意外混入越界根会话，fallback 明细仍必须按 scope 过滤，不能泄露原生行。
        let mixed_pre = Some((
            2,
            vec!["zc:native-1".to_string(), "dsh:bench:r1:slot1".to_string()],
            RequestLogTotals::default(),
        ));
        let mixed = get_request_log_filtered(
            &conn,
            &range,
            1,
            10,
            &path,
            DataScope::Benchmark,
            &filters,
            None,
            mixed_pre,
        )
        .expect("benchmark precomputed page with out-of-scope root");
        let mixed_native = mixed
            .groups
            .iter()
            .find(|g| g.session_id == "zc:native-1")
            .expect("out-of-scope root group");
        assert!(mixed_native.requests.is_empty());
        let mixed_bench = mixed
            .groups
            .iter()
            .find(|g| g.session_id == "dsh:bench:r1:slot1")
            .expect("benchmark root group");
        assert_eq!(mixed_bench.requests.len(), 1);
    }

    #[test]
    fn request_log_indexed_fast_path_falls_back_for_benchmark_roots() {
        let conn = request_log_scope_conn(true);
        let range = Range::default();
        let filters = RequestLogFilters::default();
        let pre = Some((
            1,
            vec!["dsh:bench:r1:slot1".to_string()],
            RequestLogTotals::default(),
        ));
        let resp = get_request_log_filtered(
            &conn,
            &range,
            1,
            10,
            &pricing_path(),
            DataScope::Benchmark,
            &filters,
            None,
            pre,
        )
        .expect("benchmark root should use unified view fallback");
        assert_eq!(resp.groups.len(), 1);
        let group = &resp.groups[0];
        assert_eq!(group.session_id, "dsh:bench:r1:slot1");
        assert!(group.benchmark);
        assert_eq!(group.requests.len(), 1);
        assert_eq!(group.requests[0].seq, 1);
        assert_eq!(group.requests[0].tools.len(), 1);
        assert_eq!(group.requests[0].tools[0].name, "read_file");
    }

    fn entry(input: f64, output: f64, cache_read: f64) -> crate::types::PriceEntry {
        crate::types::PriceEntry {
            input,
            output,
            cache_read,
            cache_write: 0.0,
            currency: None,
            peak: None,
            long_context: None,
            exempt: None,
        }
    }

    /// 计费口径:输入价只作用于未命中部分。zcode 的 input_tokens 含缓存命中(OpenAI usage 口径),
    /// 命中部分已按 cache_read 价计入,若再乘输入价就是重复计费(旧的聚合公式正是这个问题)
    #[test]
    fn cost_input_price_only_on_miss() {
        let mut cfg = PricingConfig::default();
        cfg.models.insert("m".into(), entry(1.0, 4.0, 0.02));
        // 输入 100 万(其中 90 万命中),输出 10 万
        let (cost, priced) = cfg.cost_row("m", 0, 1_000_000, 100_000, 900_000, 0);
        assert!(priced);
        // 未命中 10万×1.0 + 命中 90万×0.02 + 输出 10万×4.0 = 0.1 + 0.018 + 0.4
        assert!((cost - 0.518).abs() < 1e-9, "cost={cost}");
    }

    /// 未配置价格的模型费用为 0 且 priced=false(面板据此提示"未配置价格")
    #[test]
    fn cost_unpriced_model_is_zero() {
        let cfg = PricingConfig::default();
        let (cost, priced) = cfg.cost_row("no-such-model", 0, 1_000_000, 1_000_000, 0, 0);
        assert_eq!(cost, 0.0);
        assert!(!priced);
    }

    /// 峰谷:windows 列的是峰时段,其余自动为谷;谷时按基准价,峰时乘倍率,含窗口端点
    #[test]
    fn cost_peak_multiplier_window_and_edges() {
        use chrono::{Local, TimeZone, Timelike};
        let mut cfg = PricingConfig::default();
        let mut e = entry(2.0, 2.0, 2.0);
        e.peak = Some(crate::types::PeakPricing {
            multiplier: 2.0,
            kind: "peak".into(),
            windows: vec![
                crate::types::PeakWindow { start_min: 8 * 60 + 30, end_min: 1440 },
                crate::types::PeakWindow { start_min: 0, end_min: 30 },
            ],
        });
        cfg.models.insert("m".into(), e);

        // 断言不写死时区:用本机时区把"当天某时某分"换算成时间戳
        let day = 86_400_000i64;
        let base = Local.timestamp_millis_opt(day).single().unwrap_or_else(Local::now);
        let at = |h: u32, mi: u32| {
            let dt = base
                .with_hour(h)
                .and_then(|d| d.with_minute(mi))
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .unwrap();
            cfg.cost_row("m", dt.timestamp_millis(), 1_000_000, 0, 0, 0).0
        };

        assert!((at(10, 0) - 4.0).abs() < 1e-9, "10:00 在峰时段内,应 ×2");
        assert!((at(8, 29) - 2.0).abs() < 1e-9, "08:29 是谷时段(峰窗从 08:30 开始)");
        assert!((at(8, 30) - 4.0).abs() < 1e-9, "08:30 进入峰时段");
        assert!((at(23, 59) - 4.0).abs() < 1e-9, "23:59 仍在峰时段");
        assert!((at(0, 0) - 4.0).abs() < 1e-9, "00:00 在峰时段内(跨日的第二条峰窗)");
        assert!((at(0, 29) - 4.0).abs() < 1e-9, "00:29 仍在峰时段");
        assert!((at(0, 30) - 2.0).abs() < 1e-9, "00:30 起为谷时段");
    }

    /// 峰谷时段可配置:把列表声明为谷时段后判定整体翻转(kind 容忍下划线/驼峰写法)
    #[test]
    fn peak_config_kind_off_peak_inverts() {
        use chrono::{Local, TimeZone, Timelike};
        let mut cfg = PricingConfig::default();
        let mut e = entry(2.0, 2.0, 2.0);
        e.peak = Some(crate::types::PeakPricing {
            multiplier: 2.0,
            kind: "off_peak".into(),
            windows: vec![crate::types::PeakWindow { start_min: 0, end_min: 8 * 60 }],
        });
        cfg.models.insert("m".into(), e);
        let base = Local.timestamp_millis_opt(86_400_000i64).single().unwrap_or_else(Local::now);
        let at = |h: u32| {
            let dt = base.with_hour(h).and_then(|d| d.with_minute(0)).and_then(|d| d.with_second(0)).and_then(|d| d.with_nanosecond(0)).unwrap();
            cfg.cost_row("m", dt.timestamp_millis(), 1_000_000, 0, 0, 0).0
        };
        // 02:00 在列出的谷时段内 → 不加价;12:00 是补集(峰)→ ×2
        assert!((at(2) - 2.0).abs() < 1e-9, "02:00 为谷");
        assert!((at(12) - 4.0).abs() < 1e-9, "12:00 为峰");
    }

    /// 未启用峰谷的模型不参与峰谷判定:同一时刻、同一倍率配置下,不填 peak 就没有加价
    #[test]
    fn peak_absent_skips_peak_pricing() {
        use chrono::{Local, TimeZone, Timelike};
        let base = Local.timestamp_millis_opt(86_400_000i64).single().unwrap_or_else(Local::now);
        let peak_ts = base.with_hour(10).and_then(|d| d.with_minute(0)).and_then(|d| d.with_second(0)).and_then(|d| d.with_nanosecond(0)).unwrap().timestamp_millis();

        let mut off = PricingConfig::default();
        off.models.insert("m".into(), entry(2.0, 2.0, 2.0));
        assert!((off.cost_row("m", peak_ts, 1_000_000, 0, 0, 0).0 - 2.0).abs() < 1e-9);

        let mut on = PricingConfig::default();
        let mut e = entry(2.0, 2.0, 2.0);
        e.peak = Some(crate::types::PeakPricing {
            multiplier: 2.0,
            kind: "peak".into(),
            windows: vec![crate::types::PeakWindow { start_min: 8 * 60, end_min: 12 * 60 }],
        });
        on.models.insert("m".into(), e);
        assert!((on.cost_row("m", peak_ts, 1_000_000, 0, 0, 0).0 - 4.0).abs() < 1e-9);
        // 谷时段(13:00)仍按基准价
        let offpeak_ts = base.with_hour(13).and_then(|d| d.with_minute(0)).and_then(|d| d.with_second(0)).and_then(|d| d.with_nanosecond(0)).unwrap().timestamp_millis();
        assert!((on.cost_row("m", offpeak_ts, 1_000_000, 0, 0, 0).0 - 2.0).abs() < 1e-9);
    }

    /// 默认峰时段为 08:00–12:00 与 14:00–18:00
    #[test]
    fn default_peak_windows_are_two_daytime_slots() {
        let p = crate::types::PeakPricing::default();
        assert_eq!(p.multiplier, 2.0);
        let ws: Vec<(i64, i64)> = p.windows.iter().map(|w| (w.start_min, w.end_min)).collect();
        assert_eq!(ws, vec![(480, 720), (840, 1080)]);
    }

    /// 缓存节省与实际计费同口径:币种折算与长上下文加价都要反映在节省额上。
    /// 修的就是"人民币价差值被当成美元再乘一次汇率"的 7.1 倍虚高
    #[test]
    fn cache_saving_follows_effective_unit_price() {
        let mut cfg = PricingConfig::default();
        cfg.usd_cny_rate = 7.0;
        let mut e = entry(7.0, 70.0, 0.7);
        e.currency = Some("cny".into());
        cfg.models.insert("m".into(), e);
        // 人民币价:输入 7 元 ÷ 7 = 1 美元,缓存读 0.7 ÷ 7 = 0.1 美元,价差 0.9 美元/百万
        let r = cfg.row_cost("m", 0, 1_000_000, 0, 1_000_000, 0);
        assert!((r.cost - 0.1).abs() < 1e-9, "cost={}", r.cost);
        assert!((r.saving - 0.9).abs() < 1e-9, "saving={}", r.saving);

        // 长上下文加价同样作用于节省额
        let mut cfg2 = PricingConfig::default();
        let mut e2 = entry(1.0, 0.0, 0.0);
        e2.long_context = Some(crate::types::LongContextPrice { threshold_tokens: 100, multiplier: 3.0 });
        cfg2.models.insert("m".into(), e2);
        let r2 = cfg2.row_cost("m", 0, 200, 0, 100, 0);
        // 达到阈值,输入价 1×3=3,缓存读价 0 → 节省 100×3/1e6
        assert!((r2.saving - 0.0003).abs() < 1e-12, "saving={}", r2.saving);
    }

    /// 长上下文:输入达到阈值时该请求全部单价乘倍率,阈值以下不受影响
    #[test]
    fn cost_long_context_multiplier() {
        let mut cfg = PricingConfig::default();
        let mut e = entry(1.0, 4.0, 0.02);
        e.long_context = Some(crate::types::LongContextPrice {
            threshold_tokens: 270_000,
            multiplier: 2.0,
        });
        cfg.models.insert("m".into(), e);
        let below = cfg.cost_row("m", 0, 269_999, 100_000, 0, 0).0;
        let at = cfg.cost_row("m", 0, 270_000, 100_000, 0, 0).0;
        // 269,999×1 + 100,000×4 = 0.269999 + 0.4 ;达到阈值后整体翻倍
        assert!((below - 0.669999).abs() < 1e-9, "below={below}");
        assert!((at - (0.27 + 0.4) * 2.0).abs() < 1e-9, "at={at}");
    }

    /// 币种:人民币价按汇率折成美元参与计算(存算统一美元)
    #[test]
    fn cost_cny_entry_converted_to_usd() {
        let mut cfg = PricingConfig::default();
        cfg.usd_cny_rate = 7.0;
        let mut e = entry(7.0, 70.0, 0.7);
        e.currency = Some("cny".into());
        cfg.models.insert("m".into(), e);
        // 输入 7 元/百万 ÷ 7 = 1 美元/百万;输出 70 元/百万 ÷ 7 = 10 美元/百万
        let (cost, _) = cfg.cost_row("m", 0, 1_000_000, 100_000, 0, 0);
        assert!((cost - 2.0).abs() < 1e-9, "cost={cost}");
    }

    /// 跨查询一致性:摘要 / 模型 / 供应商 / 项目 四处的费用必须一致。
    /// 任一处漏改计费口径都会在这里暴露
    #[test]
    fn cost_consistent_across_queries() {
        let conn = conn();
        let path = std::env::temp_dir().join("agents-dashboard-test-pricing-consistency.json");
        let mut cfg = PricingConfig::default();
        // 给范围内出现过的所有模型配同一组价,保证每一处都真正参与计算
        let ids = query_rows(&conn, "SELECT DISTINCT model_id FROM model_usage", &[], |r| {
            r.get::<_, String>(0)
        })
        .expect("distinct model_id");
        for id in ids {
            cfg.models.insert(id, entry(2.0, 6.0, 0.1));
        }
        pricing::save(&path, &cfg).expect("写临时价格表");

        // 固定时间上界(取 1 小时前):本库在测试期间仍被实时写入,而 zcode 是请求结束时
        // 才写行——一条在途的长请求可能在两次查询之间落库,started_at 却落在窗口内,
        // 于是两次查询取数集不同。留 1 小时余量足以把在途请求挡在窗口外
        let range = Range { from: None, to: Some(now_ms() - 3_600_000) };
        let summary = get_summary(&conn, &range, &path).expect("get_summary");
        let models = get_model_stats(&conn, &range, &path).expect("get_model_stats");
        let providers = get_provider_stats(&conn, &range, &path, &std::collections::HashMap::new()).expect("get_provider_stats");
        let projects = get_project_stats(&conn, &range, &path).expect("get_project_stats");
        let trend = get_trend(&conn, &range, &path, None).expect("get_trend");

        let sum_models: f64 = models.iter().map(|m| m.cost).sum();
        let sum_providers: f64 = providers.iter().map(|p| p.cost).sum();
        let sum_projects: f64 = projects.iter().map(|p| p.cost).sum();
        let sum_trend: f64 = trend.iter().map(|t| t.cost).sum();

        let tol = 1e-6 + summary.cost * 1e-12;
        assert!((summary.cost - sum_models).abs() < tol, "summary={} models={}", summary.cost, sum_models);
        assert!((summary.cost - sum_providers).abs() < tol, "summary={} providers={}", summary.cost, sum_providers);
        assert!((summary.cost - sum_projects).abs() < tol, "summary={} projects={}", summary.cost, sum_projects);
        assert!((summary.cost - sum_trend).abs() < tol, "summary={} trend={}", summary.cost, sum_trend);
        let _ = std::fs::remove_file(&path);
    }

    /// 按币种分账:美元定价与人民币定价的模型各自合计,两边相加仍等于总额;
    /// 混配时两边都必须非零,否则说明分账没真正路由
    #[test]
    fn cost_split_by_entry_currency() {
        let conn = conn();
        let range = Range { from: None, to: Some(now_ms() - 3_600_000) };
        let ids = query_rows(&conn, "SELECT DISTINCT model_id FROM model_usage", &[], |r| {
            r.get::<_, String>(0)
        })
        .expect("distinct model_id");
        assert!(ids.len() >= 2, "库里至少要有两个模型才能验证混配分账");

        let path = std::env::temp_dir().join("agents-dashboard-test-pricing-currency-split.json");
        let mut cfg = PricingConfig::default();
        cfg.usd_cny_rate = 7.0;
        for (i, id) in ids.iter().enumerate() {
            // 同为 7 元人民币价 / 1 美元等价价,价格本身不影响分账归属
            let mut e = entry(7.0, 70.0, 0.7);
            if i % 2 == 0 {
                e.currency = Some("cny".into());
            }
            cfg.models.insert(id.clone(), e);
        }
        pricing::save(&path, &cfg).expect("写临时价格表");
        let s = get_summary(&conn, &range, &path).expect("get_summary");

        assert!(s.cost_usd > 0.0, "美元侧合计应为正:{}", s.cost_usd);
        assert!(s.cost_cny > 0.0, "人民币侧合计应为正:{}", s.cost_cny);
        // 分账是拆分而非换算:人民币侧是人民币金额,折算回美元后与总额一致
        let split_total = s.cost_usd + s.cost_cny / cfg.usd_cny_rate;
        assert!(
            (split_total - s.cost).abs() < 1e-6 + s.cost * 1e-12,
            "usd={} cny={} cost={}",
            s.cost_usd,
            s.cost_cny,
            s.cost
        );
        // 缓存节省按同一套币种归属拆分,两边相加仍等于节省总额
        assert!(s.cache_savings_usd > 0.0, "美元侧节省应为正:{}", s.cache_savings_usd);
        assert!(s.cache_savings_cny > 0.0, "人民币侧节省应为正:{}", s.cache_savings_cny);
        let split_saving = s.cache_savings_usd + s.cache_savings_cny / cfg.usd_cny_rate;
        assert!(
            (split_saving - s.cache_savings).abs() < 1e-6 + s.cache_savings * 1e-12,
            "saving usd={} cny={} total={}",
            s.cache_savings_usd,
            s.cache_savings_cny,
            s.cache_savings
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn summary_smoke() {
        let s = get_summary(&conn(), &Range::default(), &pricing_path()).expect("get_summary");
        assert!(s.requests >= 0);
    }

    /// 请求日志与用量明细的费用币种:每行必须带上该模型价格条目的币种,
    /// 否则前端只能按全局展示币种贴符号,混用两种定价时必然有一边是错的
    #[test]
    fn request_and_model_rows_carry_entry_currency() {
        let conn = conn();
        let range = Range { from: None, to: Some(now_ms() - 3_600_000) };
        let ids = query_rows(&conn, "SELECT DISTINCT model_id FROM model_usage", &[], |r| {
            r.get::<_, String>(0)
        })
        .expect("distinct model_id");
        assert!(ids.len() >= 2, "库里至少要有两个模型才能验证币种标注");

        let path = std::env::temp_dir().join("agents-dashboard-test-pricing-row-currency.json");
        let mut cfg = PricingConfig::default();
        for (i, id) in ids.iter().enumerate() {
            let mut e = entry(1.0, 4.0, 0.02);
            e.currency = Some(if i % 2 == 0 { "cny" } else { "usd" }.into());
            cfg.models.insert(id.clone(), e);
        }
        pricing::save(&path, &cfg).expect("写临时价格表");

        let mut saw_cny = false;
        let mut saw_usd = false;
        // 第一页可能整页都是同一个模型；翻几页直到两种币种都出现，
        // 这里验证的是逐行币种标注，不是某一页的模型构成
        for page in 1..=20 {
            let log = get_request_log(&conn, &range, page, 10, &path).expect("get_request_log");
            if log.groups.is_empty() {
                break;
            }
            for g in &log.groups {
                for row in &g.requests {
                    let want = cfg.models[&row.model_id].currency.clone();
                    assert_eq!(row.currency, want, "请求行 {} 的币种应跟随价格表", row.model_id);
                    if pricing::is_cny_currency(row.currency.as_deref()) {
                        saw_cny = true;
                    } else {
                        saw_usd = true;
                    }
                }
            }
            if saw_cny && saw_usd {
                break;
            }
        }
        assert!(saw_cny && saw_usd, "前 20 页内应出现两种币种的请求行");

        let models = get_model_stats(&conn, &range, &path).expect("get_model_stats");
        for m in &models {
            assert_eq!(m.currency, cfg.models[&m.model_id].currency, "模型行 {} 的币种应跟随价格表", m.model_id);
        }

        let _ = std::fs::remove_file(&path);
    }

    /// 分组行的分币种金额:项目/供应商下混用两种定价时,两侧必须都非零且相加等于该行总额。
    /// 只按总额贴一个符号会让另一边显示成错的金额(这正是本次要修的展示问题)
    #[test]
    fn grouped_rows_split_cost_by_currency() {
        let conn = conn();
        let range = Range { from: None, to: Some(now_ms() - 3_600_000) };
        let ids = query_rows(&conn, "SELECT DISTINCT model_id FROM model_usage", &[], |r| {
            r.get::<_, String>(0)
        })
        .expect("distinct model_id");
        assert!(ids.len() >= 2, "库里至少要有两个模型才能验证混配分组");

        let path = std::env::temp_dir().join("agents-dashboard-test-pricing-group-split.json");
        let mut cfg = PricingConfig::default();
        cfg.usd_cny_rate = 7.0;
        for (i, id) in ids.iter().enumerate() {
            // 两侧价格等价(7 元 ÷ 7 = 1 美元),只验证归属与守恒,不验证价格本身
            let mut e = entry(7.0, 70.0, 0.7);
            if i % 2 == 0 {
                e.currency = Some("cny".into());
            }
            cfg.models.insert(id.clone(), e);
        }
        pricing::save(&path, &cfg).expect("写临时价格表");

        let projects = get_project_stats(&conn, &range, &path).expect("get_project_stats");
        let providers = get_provider_stats(&conn, &range, &path, &std::collections::HashMap::new()).expect("get_provider_stats");

        let mut project_split = 0.0;
        for p in &projects {
            assert!(
                (p.cost_usd + p.cost_cny / cfg.usd_cny_rate - p.cost).abs() < 1e-9,
                "项目 {} 两侧相加应等于总额:usd={} cny={} cost={}",
                p.name,
                p.cost_usd,
                p.cost_cny,
                p.cost
            );
            project_split += p.cost_cny;
        }
        let mut provider_split = 0.0;
        for p in &providers {
            assert!(
                (p.cost_usd + p.cost_cny / cfg.usd_cny_rate - p.cost).abs() < 1e-9,
                "供应商 {} 两侧相加应等于总额:usd={} cny={} cost={}",
                p.name,
                p.cost_usd,
                p.cost_cny,
                p.cost
            );
            // 展开行逐模型带币种,且该模型金额归入供应商对应侧
            for m in &p.models {
                assert_eq!(m.currency, cfg.models[&m.model_id].currency, "展开行 {} 的币种应跟随价格表", m.model_id);
            }
            provider_split += p.cost_cny;
        }
        assert!(project_split > 0.0, "项目侧应有人币金额");
        assert!(provider_split > 0.0, "供应商侧应有人币金额");
        // 两侧合计互相对应:同一批请求按不同维度分组,人民币金额总额必须一致
        assert!(
            (project_split - provider_split).abs() < 1e-6 + provider_split * 1e-12,
            "项目侧人币合计 {} 与供应商侧 {} 应一致",
            project_split,
            provider_split
        );

        let _ = std::fs::remove_file(&path);
    }

    /// 活跃时段与趋势分源拆分守恒：同小时/同桶下多个来源的 by_source 之和等于总 tokens
    #[test]
    fn activity_and_trend_by_source_conserve_tokens() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT);
             CREATE TABLE model_usage(
                session_id TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER,
                model_id TEXT, provider_id TEXT, source TEXT,
                call_count INTEGER NOT NULL DEFAULT 1
             );
             INSERT INTO session VALUES ('s1', NULL, '/proj/a');
             INSERT INTO model_usage(
                session_id, status, started_at, duration_ms, time_to_first_token_ms,
                input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens,
                model_id, provider_id, source
             ) VALUES
                ('s1','completed',1764403200000,2000,500,300,200,0,0,'claude-opus','cc:anthropic','claude'),
                ('s1','completed',1764403260000,1500,400,400,100,0,0,'gemini-3-pro','ag:google','antigravity'),
                ('s1','completed',1764403320000,1000,300,200,50,0,0,'deepseek','dsh:ds','dsh');",
        )
        .unwrap();

        let range = Range {
            from: Some(1764403200000),
            to: Some(1764403600000),
        };
        let cells = get_activity_heatmap(&conn, &range).unwrap();
        assert_eq!(cells.len(), 1);
        let c = &cells[0];
        assert_eq!(c.tokens, 1250);
        assert_eq!(c.by_source.get("claude"), Some(&500));
        assert_eq!(c.by_source.get("antigravity"), Some(&500));
        assert_eq!(c.by_source.get("dsh"), Some(&250));
        assert_eq!(c.by_source.values().sum::<i64>(), c.tokens);

        let path = std::env::temp_dir().join("agents-dashboard-test-by-source-pricing.json");
        let trend = get_trend(&conn, &range, &path, None).unwrap();
        assert_eq!(trend.len(), 1);
        assert_eq!(trend[0].by_source.get("claude"), Some(&500));
        assert_eq!(trend[0].by_source.get("antigravity"), Some(&500));
        assert_eq!(trend[0].by_source.values().sum::<i64>(), trend[0].input_tokens + trend[0].output_tokens);
        let claude_src = &trend[0].sources["claude"];
        assert_eq!(claude_src.avg_ttft_ms, Some(500));
        assert_eq!(claude_src.ttft_sum_ms, 500);
        assert_eq!(claude_src.ttft_count, 1);

        let monthly = get_monthly_trend(&conn, &range, &path).unwrap();
        assert_eq!(monthly.len(), 1);
        assert_eq!(monthly[0].by_source.values().sum::<i64>(), monthly[0].input_tokens + monthly[0].output_tokens);
        assert_eq!(monthly[0].sources["antigravity"].avg_ttft_ms, Some(400));

        let by_model = get_trend_by_model(&conn, &range, &path, None).unwrap();
        assert_eq!(by_model[0].models["deepseek"].avg_ttft_ms, Some(300));
        assert_eq!(by_model[0].models["deepseek"].ttft_count, 1);
        assert_eq!(by_model[0].models["deepseek"].cache_hit_rate, Some(0.0));
        assert_eq!(by_model[0].models["deepseek"].prompt_tokens, 200);
        assert_eq!(claude_src.cache_hit_rate, Some(0.0));
        assert_eq!(claude_src.prompt_tokens, 300);

        // 验证带缓存读/写时的命中率口径 = cache_read / (input + cache_create) * 100
        conn.execute_batch(
            "INSERT INTO model_usage(
                session_id, status, started_at, duration_ms, time_to_first_token_ms,
                input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens,
                model_id, provider_id, source
             ) VALUES
                ('s1','completed',1764403380000,1200,350,800,100,600,200,'claude-opus','cc:anthropic','claude'),
                ('s1','completed',1764403440000,1100,250,1000,80,900,0,'deepseek','dsh:ds','dsh');",
        )
        .unwrap();
        let trend2 = get_trend(&conn, &range, &path, None).unwrap();
        // claude: cache_read = 0 + 600 = 600, prompt = (300 + 0) + (800 + 200) = 1300
        let claude2 = &trend2[0].sources["claude"];
        assert_eq!(claude2.cache_read_tokens, 600);
        assert_eq!(claude2.prompt_tokens, 1300);
        assert!((claude2.cache_hit_rate.unwrap() - (600.0 / 1300.0 * 100.0)).abs() < 1e-9);

        let by_model2 = get_trend_by_model(&conn, &range, &path, None).unwrap();
        // deepseek: cache_read = 0 + 900 = 900, prompt = 200 + 1000 = 1200 -> 75.0%
        let ds2 = &by_model2[0].models["deepseek"];
        assert_eq!(ds2.cache_read_tokens, 900);
        assert_eq!(ds2.prompt_tokens, 1200);
        assert!((ds2.cache_hit_rate.unwrap() - 75.0).abs() < 1e-9);

        let projects = get_project_stats(&conn, &range, &path).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].by_source.get("claude"), Some(&1400));
        assert_eq!(projects[0].by_source.get("antigravity"), Some(&500));
        assert_eq!(projects[0].by_source.get("dsh"), Some(&1330));
        assert_eq!(
            projects[0].by_source.values().sum::<i64>(),
            projects[0].input_tokens + projects[0].output_tokens
        );
    }

    /// 显式粒度（hour / day / week / month）与昨天零点半开边界校验
    #[test]
    fn trend_explicit_granularity_and_midnight_boundary() {
        use chrono::{Local, TimeZone};
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT);
             CREATE TABLE model_usage(
                session_id TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER,
                model_id TEXT, provider_id TEXT, source TEXT,
                call_count INTEGER NOT NULL DEFAULT 1
             );
             INSERT INTO session VALUES ('s1', NULL, '/proj/a');",
        )
        .unwrap();

        // 连续 14 天（横跨周一到周日两整周），每天 12:00 放一条请求，核对 SQLite 与 chrono 的周桶完全对齐
        let base_day = Local.with_ymd_and_hms(2026, 11, 16, 0, 0, 0).single().unwrap(); // 周一
        for d in 0..14i64 {
            let ts = base_day.timestamp_millis() + d * 86_400_000 + 12 * 3_600_000;
            conn.execute(
                "INSERT INTO model_usage(session_id,status,started_at,duration_ms,time_to_first_token_ms,input_tokens,output_tokens,cache_read_input_tokens,cache_creation_input_tokens,model_id,provider_id,source) VALUES ('s1','completed',?,1000,200,100,50,0,0,'m1','p1','claude')",
                params![ts],
            )
            .unwrap();
        }
        let path = std::env::temp_dir().join("agents-dashboard-test-grain-pricing.json");

        // 1) 昨天风格半开零点上界：[11-16 00:00, 11-17 00:00] 应恰好 24 个小时桶，不多出 11-17T00
        let y_range = Range {
            from: Some(base_day.timestamp_millis()),
            to: Some(base_day.timestamp_millis() + 86_400_000),
        };
        let y_pts = get_trend(&conn, &y_range, &path, Some(TrendGranularity::Hour)).unwrap();
        assert_eq!(y_pts.len(), 24, "昨天零点边界应为 24 桶，实际 {:?}", y_pts.last().map(|p| &p.bucket));
        assert!(y_pts[0].bucket.starts_with("2026-11-16T00"));
        assert!(y_pts[23].bucket.starts_with("2026-11-16T23"));

        // 2) 7 天显式按小时：恰好 168 桶且总量守恒
        let w_range = Range {
            from: Some(base_day.timestamp_millis()),
            to: Some(base_day.timestamp_millis() + 7 * 86_400_000),
        };
        let h_pts = get_trend(&conn, &w_range, &path, Some(TrendGranularity::Hour)).unwrap();
        assert_eq!(h_pts.len(), 168);
        assert_eq!(h_pts.iter().map(|p| p.input_tokens + p.output_tokens).sum::<i64>(), 7 * 150);

        // 3) 14 天按周：恰好 2 周（W2026-11-16 与 W2026-11-23），每周恰好 7 条 = 1050 tokens
        let two_w_range = Range {
            from: Some(base_day.timestamp_millis()),
            to: Some(base_day.timestamp_millis() + 14 * 86_400_000),
        };
        let wk_pts = get_trend(&conn, &two_w_range, &path, Some(TrendGranularity::Week)).unwrap();
        assert_eq!(wk_pts.len(), 2);
        assert_eq!(wk_pts[0].bucket, "W2026-11-16");
        assert_eq!(wk_pts[1].bucket, "W2026-11-23");
        assert_eq!(wk_pts[0].input_tokens + wk_pts[0].output_tokens, 7 * 150);
        assert_eq!(wk_pts[1].input_tokens + wk_pts[1].output_tokens, 7 * 150);

        // 4) 模型与供应商趋势同样支持按周与按月
        let wk_models = get_trend_by_model(&conn, &two_w_range, &path, Some(TrendGranularity::Week)).unwrap();
        assert_eq!(wk_models.len(), 2);
        assert_eq!(wk_models[0].models.get("m1").map(|v| v.tokens), Some(7 * 150));

        let mo_providers = get_trend_by_provider(&conn, &two_w_range, &path, Some(TrendGranularity::Month)).unwrap();
        assert_eq!(mo_providers.len(), 1);
        assert_eq!(mo_providers[0].bucket, "2026-11");
        assert_eq!(mo_providers[0].providers.get("p1").map(|v| v.tokens), Some(14 * 150));
    }

    /// Agent 趋势分来源拆分：同桶内各 Agent 的 tokens / cost / 总速度 / 解码速度各自独立且总和守恒
    #[test]
    fn trend_sources_split_cost_and_speed() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT);
             CREATE TABLE model_usage(
                session_id TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                cache_read_input_tokens INTEGER, cache_creation_input_tokens INTEGER,
                model_id TEXT, provider_id TEXT, source TEXT,
                call_count INTEGER NOT NULL DEFAULT 1
             );
             INSERT INTO session VALUES ('s1', NULL, '/proj/a');
             -- dsh: 2000ms 总耗时, 500ms TTFT => 解码 1500ms; output=300 => 总速 150, 解码 200
             -- claude: 4000ms 总耗时, TTFT NULL => 总速 50, 解码 None
             -- antigravity: 1000ms 总耗时, 200ms TTFT => 解码 800ms; output=400 => 总速 400, 解码 500
             INSERT INTO model_usage(
                session_id, status, started_at, duration_ms, time_to_first_token_ms,
                input_tokens, output_tokens, cache_read_input_tokens, cache_creation_input_tokens,
                model_id, provider_id, source
             ) VALUES
                ('s1','completed',1764403200000,2000,500,1000000,300,0,0,'m-dsh','p1','dsh'),
                ('s1','completed',1764403260000,4000,NULL,2000000,200,0,0,'m-cc','p2','claude'),
                ('s1','completed',1764403320000,1000,200,500000,400,0,0,'m-ag','p3','antigravity');",
        )
        .unwrap();

        let path = std::env::temp_dir().join("agents-dashboard-test-sources-speed-pricing.json");
        let mut cfg = PricingConfig::default();
        cfg.models.insert("m-dsh".into(), entry(1.0, 0.0, 0.0)); // 1M input => $1.0
        cfg.models.insert("m-cc".into(), entry(3.0, 0.0, 0.0));  // 2M input => $6.0
        cfg.models.insert("m-ag".into(), entry(2.0, 0.0, 0.0));  // 0.5M input => $1.0
        pricing::save(&path, &cfg).unwrap();

        let range = Range {
            from: Some(1764403200000),
            to: Some(1764403600000),
        };
        let trend = get_trend(&conn, &range, &path, None).unwrap();
        assert_eq!(trend.len(), 1);
        let p = &trend[0];

        // 各 Agent 速度独立计算，不互相污染
        let dsh = p.sources.get("dsh").expect("dsh source");
        assert_eq!(dsh.tokens, 1_000_300);
        assert!((dsh.cost - 1.0).abs() < 1e-9);
        assert!((dsh.tokens_per_sec.unwrap() - 150.0).abs() < 1e-9);
        assert!((dsh.decode_tokens_per_sec.unwrap() - 200.0).abs() < 1e-9);

        let cc = p.sources.get("claude").expect("claude source");
        assert_eq!(cc.tokens, 2_000_200);
        assert!((cc.cost - 6.0).abs() < 1e-9);
        assert!((cc.tokens_per_sec.unwrap() - 50.0).abs() < 1e-9);
        assert!(cc.decode_tokens_per_sec.is_none());

        let ag = p.sources.get("antigravity").expect("ag source");
        assert_eq!(ag.tokens, 500_400);
        assert!((ag.cost - 1.0).abs() < 1e-9);
        assert!((ag.tokens_per_sec.unwrap() - 400.0).abs() < 1e-9);
        assert!((ag.decode_tokens_per_sec.unwrap() - 500.0).abs() < 1e-9);

        // 总额守恒，且顶层全量速度仍保留给核心指标卡
        assert!((p.cost - 8.0).abs() < 1e-9);
        assert!((p.sources.values().map(|s| s.cost).sum::<f64>() - p.cost).abs() < 1e-9);
        assert_eq!(p.sources.values().map(|s| s.tokens).sum::<i64>(), p.input_tokens + p.output_tokens);
        assert!((p.tokens_per_sec.unwrap() - (900.0 / 7.0)).abs() < 1e-9);
        assert!((p.decode_tokens_per_sec.unwrap() - (700.0 / 2.3)).abs() < 1e-9);

        // 月粒度同步填充 sources 与真实 requests
        let monthly = get_monthly_trend(&conn, &range, &path).unwrap();
        assert_eq!(monthly.len(), 1);
        assert_eq!(monthly[0].requests, 3);
        assert!((monthly[0].cost - 8.0).abs() < 1e-9);
        assert!((monthly[0].sources["claude"].cost - 6.0).abs() < 1e-9);
        assert!(monthly[0].sources["claude"].decode_tokens_per_sec.is_none());
        assert!((monthly[0].sources["dsh"].decode_tokens_per_sec.unwrap() - 200.0).abs() < 1e-9);

        let _ = std::fs::remove_file(&path);
    }

    /// Hermes 汇总行口径保护：SUM(call_count)、无耗时行不拉偏全局总速度、长上下文按单次均输入判定
    #[test]
    fn hermes_call_count_and_speed_pairing_and_long_context() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT);
             CREATE TABLE model_usage(
                session_id TEXT, status TEXT, started_at INTEGER, duration_ms INTEGER,
                time_to_first_token_ms INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                reasoning_tokens INTEGER, cache_read_input_tokens INTEGER,
                cache_creation_input_tokens INTEGER, model_id TEXT, provider_id TEXT,
                source TEXT, call_count INTEGER NOT NULL DEFAULT 1
             );
             INSERT INTO session VALUES ('s1', NULL, '/proj/a');
             -- 普通单请求行：2000ms / 200 output => 100 tok/s
             INSERT INTO model_usage VALUES
                ('s1','completed',1764403200000,2000,500,100000,200,0,0,0,'m-lc','p1','mimo',1),
             -- Hermes 汇总行：40 次调用、累计 4,000,000 input（均每次 100,000 < 256,000 不触发 2x）、
             -- 10,000 output、duration_ms = NULL（不得拉偏全局总速度）
                ('s1','completed',1764403260000,NULL,NULL,4000000,10000,0,0,0,'m-lc','p2','hermes',40);",
        )
        .unwrap();

        let path = std::env::temp_dir().join("agents-dashboard-test-hermes-guard.json");
        let mut cfg = PricingConfig::default();
        let mut e = entry(1.0, 0.0, 0.0);
        e.long_context = Some(crate::types::LongContextPrice {
            threshold_tokens: 256_000,
            multiplier: 2.0,
        });
        cfg.models.insert("m-lc".into(), e);
        pricing::save(&path, &cfg).unwrap();

        let range = Range { from: Some(1764403200000), to: Some(1764403600000) };
        let summary = get_summary(&conn, &range, &path).unwrap();
        assert_eq!(summary.requests, 41, "请求数应按 call_count 累加为 1 + 40 = 41");
        assert!(
            (summary.tokens_per_sec.unwrap() - 100.0).abs() < 1e-9,
            "无耗时 Hermes 行的 10000 output 不应拉偏全局总速度，实际 {:?}",
            summary.tokens_per_sec
        );
        // 费用应按 1x（(0.1M + 4.0M) * $1 = $4.1），而非被误触发 2x 成 $8.1
        assert!(
            (summary.cost - 4.1).abs() < 1e-9,
            "汇总行单次均输入 100k < 256k 不应触发长上下文加价，实际 {}",
            summary.cost
        );

        let lat = get_latency_stats(&conn, &range).unwrap();
        assert_eq!(lat.len(), 1);
        assert_eq!(lat[0].source, "mimo");

        let _ = std::fs::remove_file(&path);
    }
}


