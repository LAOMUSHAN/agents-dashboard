use crate::types::{PeakPricing, PriceEntry, PricingConfig, PricingMap};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

/// 请求发生时刻在本机时区的当日分钟数(0..1440)
pub fn local_minute(started_at_ms: i64) -> i64 {
    use chrono::{Local, TimeZone, Timelike};
    let dt = Local
        .timestamp_millis_opt(started_at_ms)
        .single()
        .unwrap_or_else(Local::now);
    dt.hour() as i64 * 60 + dt.minute() as i64
}

/// 该分钟数是否落在峰时段:windows 是 kind 指定的那一类时段,另一类即当日补集。
pub(crate) fn is_peak_minute(peak: &PeakPricing, min: i64) -> bool {
    let listed = peak
        .windows
        .iter()
        .any(|w| min >= w.start_min && min < w.end_min);
    if is_off_peak_kind(&peak.kind) {
        !listed
    } else {
        listed
    }
}

/// kind 是否为"列表里列的是谷时段";忽略大小写与分隔符差异
pub fn is_off_peak_kind(kind: &str) -> bool {
    let norm: String = kind
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    norm == "offpeak"
}

/// 内置的是估算价(美元/百万 token),仅供参考,请在界面里按实际价格修改
pub fn default_pricing() -> PricingMap {
    let mut m = PricingMap::new();
    let zero = |i: f64, o: f64, r: f64| PriceEntry {
        input: i,
        output: o,
        cache_read: r,
        cache_write: 0.0,
        currency: None,
        peak: None,
        long_context: None,
        exempt: None,
    };
    m.insert("glm-5.3".into(), zero(0.6, 2.2, 0.11));
    m.insert("kimi-k3".into(), zero(0.6, 2.5, 0.15));
    m.insert("x-preview-f-free".into(), zero(0.0, 0.0, 0.0));
    for (id, entry) in claude_default_pricing() {
        m.insert(id.to_string(), entry);
    }
    for (id, entry) in antigravity_default_pricing() {
        m.entry(id.to_string()).or_insert(entry);
    }
    for (id, entry) in codex_default_pricing() {
        m.entry(id.to_string()).or_insert(entry);
    }
    for (id, entry) in hermes_mimo_default_pricing() {
        m.entry(id.to_string()).or_insert(entry);
    }
    m
}

/// Hermes 与 MiMo 常见模型官方参考单价：
/// - 小米 MiMo 国内按量计费（元/百万 token，取自 mimo.mi.com/docs/zh-CN/price/pay-as-you-go，缓存写限时免费）：
///   Pro 档 ¥3/¥6/¥0.025；Flash/V2.5 档 ¥1/¥2/¥0.02；V2.5 UltraSpeed 3x = ¥9/¥18/¥0.075；V2 Pro 历史价 ¥7/¥21/¥1.4（>256K 2x）
/// - DeepSeek V4 官方国内按量计费（元/百万 token，取自 api-docs.deepseek.com/zh-cn/quick_start/pricing，含高峰 2x）：
///   V4 Flash 空闲 ¥1/¥4/¥0.02；V4 Pro 空闲 ¥4.5/¥13.5/¥0.15；高峰 09:00-12:00 / 14:00-18:00
/// - GLM-5.1 / Grok-4.6 官方标准 API 价（美元/百万 token）
pub fn hermes_mimo_default_pricing() -> Vec<(&'static str, PriceEntry)> {
    use crate::types::{LongContextPrice, PeakWindow};
    let cny = |input: f64, output: f64, cache_read: f64| PriceEntry {
        input,
        output,
        cache_read,
        cache_write: 0.0,
        currency: Some("cny".to_string()),
        peak: None,
        long_context: None,
        exempt: None,
    };
    let usd = |input: f64, output: f64, cache_read: f64| PriceEntry {
        input,
        output,
        cache_read,
        cache_write: 0.0,
        currency: None,
        peak: None,
        long_context: None,
        exempt: None,
    };
    let ds_peak = || {
        Some(PeakPricing {
            multiplier: 2.0,
            kind: "peak".to_string(),
            windows: vec![
                PeakWindow { start_min: 540, end_min: 720 },
                PeakWindow { start_min: 840, end_min: 1080 },
            ],
        })
    };
    let mut mimo_v2_pro = cny(7.0, 21.0, 1.4);
    mimo_v2_pro.long_context = Some(LongContextPrice {
        threshold_tokens: 256_000,
        multiplier: 2.0,
    });
    let mut ds_v4_flash = cny(1.0, 4.0, 0.02);
    ds_v4_flash.peak = ds_peak();
    let mut ds_v4_pro = cny(4.5, 13.5, 0.15);
    ds_v4_pro.peak = ds_peak();
    let mut grok_46 = usd(2.0, 6.0, 0.5);
    grok_46.long_context = Some(LongContextPrice {
        threshold_tokens: 200_000,
        multiplier: 2.0,
    });

    vec![
        ("mimo-v2.5-pro", cny(3.0, 6.0, 0.025)),
        ("mimo-v2.5", cny(1.0, 2.0, 0.02)),
        ("mimo-v2.5-pro-ultraspeed", cny(9.0, 18.0, 0.075)),
        ("mimo-v2-pro", mimo_v2_pro),
        ("mimo-v2.6-pro", cny(3.0, 6.0, 0.025)),
        ("mimo-v2.6-flash", cny(1.0, 2.0, 0.02)),
        ("xiaomi/mimo-v2.6-flash", cny(1.0, 2.0, 0.02)),
        ("mimo-pro", cny(3.0, 6.0, 0.025)),
        ("mimo-x-pro-preview", cny(3.0, 6.0, 0.025)),
        ("mimo-auto", cny(3.0, 6.0, 0.025)),
        ("mimo-flash", cny(1.0, 2.0, 0.02)),
        ("mimo-x-flash-preview", cny(1.0, 2.0, 0.02)),
        ("deepseek-v4-flash", ds_v4_flash),
        ("deepseek-v4-pro", ds_v4_pro),
        ("glm-5.1", usd(1.4, 4.4, 0.26)),
        ("grok-4.6", grok_46),
    ]
}

/// 种子迁移是否应跳过该条目:标了「不计价」的模型不参与补价。
/// 这类条目通常四项单价都是 0,若不跳过会被当成占位条目写进官方价,
/// 连带把 exempt 标记一起抹掉——用户设的开关就在下次启动时丢了。
fn seed_should_skip(entry: &PriceEntry) -> bool {
    entry.exempt == Some(true)
}

/// 已有 pricing.json 的一次性 Hermes / MiMo 官方模型单价种子迁移：
/// 只补缺失或全 0 占位条目，不动用户改过的价。
pub fn ensure_hermes_mimo_seeded(path: &Path) {
    const SEED: &str = "hermes-mimo-v1";
    let mut cfg = load_uncached(path);
    if cfg.seeded_sources.iter().any(|s| s == SEED) {
        return;
    }
    for (id, price) in hermes_mimo_default_pricing() {
        match cfg.models.get_mut(id) {
            Some(existing) if seed_should_skip(existing) => {}
            Some(existing)
                if existing.input == 0.0
                    && existing.output == 0.0
                    && existing.cache_read == 0.0
                    && existing.cache_write == 0.0 =>
            {
                *existing = price;
            }
            Some(_) => {}
            None => {
                cfg.models.insert(id.to_string(), price);
            }
        }
    }
    cfg.seeded_sources.push(SEED.to_string());
    let _ = save(path, &cfg);
}

/// OpenAI / Codex 官方模型参考单价（美元/百万 token，取自 OpenAI API Standard 短上下文官方价）。
pub fn codex_default_pricing() -> Vec<(&'static str, PriceEntry)> {
    let entry = |input: f64, output: f64, cache_read: f64, cache_write: f64| PriceEntry {
        input,
        output,
        cache_read,
        cache_write,
        currency: None,
        peak: None,
        long_context: None,
        exempt: None,
    };
    vec![
        ("gpt-6.2-astra", entry(8.0, 40.0, 0.4, 10.0)),
        ("gpt-6.2-sol", entry(2.0, 10.0, 0.1, 2.5)),
        ("gpt-6-astra", entry(10.0, 50.0, 1.0, 12.5)),
        ("gpt-6.1-sol", entry(2.0, 10.0, 0.1, 2.5)),
        ("gpt-6.1-terra", entry(1.0, 5.0, 0.05, 1.25)),
        ("gpt-6-sol", entry(2.0, 10.0, 0.2, 2.5)),
        ("gpt-6-luna", entry(0.1, 0.5, 0.01, 0.125)),
        ("gpt-5.6-sol", entry(5.0, 30.0, 0.5, 6.25)),
        ("gpt-5.6-terra", entry(2.0, 12.0, 0.2, 2.5)),
        ("gpt-5.6-luna", entry(0.2, 1.2, 0.02, 0.25)),
        ("gpt-5.5", entry(5.0, 30.0, 0.5, 0.0)),
        ("gpt-5.5-pro", entry(30.0, 180.0, 0.0, 0.0)),
        ("gpt-5.4", entry(2.5, 15.0, 0.25, 0.0)),
        ("gpt-5.4-mini", entry(0.75, 4.5, 0.075, 0.0)),
        ("gpt-5.4-nano", entry(0.2, 1.25, 0.02, 0.0)),
        ("gpt-5.3-codex", entry(1.75, 14.0, 0.175, 0.0)),
        ("gpt-5.2", entry(1.75, 14.0, 0.175, 0.0)),
        ("gpt-5.1", entry(1.25, 10.0, 0.125, 0.0)),
        ("gpt-5", entry(1.25, 10.0, 0.125, 0.0)),
        ("gpt-5-mini", entry(0.25, 2.0, 0.025, 0.0)),
        ("gpt-5-nano", entry(0.05, 0.4, 0.005, 0.0)),
        ("codex-auto-review", entry(2.5, 15.0, 0.25, 0.0)),
    ]
}

/// 已有 pricing.json 的一次性 Codex 官方模型单价种子迁移：只补缺失或全 0 占位条目，不动用户改过的价。
pub fn ensure_codex_seeded(path: &Path) {
    const SEED: &str = "codex-v1";
    let mut cfg = load_uncached(path);
    if cfg.seeded_sources.iter().any(|s| s == SEED) {
        return;
    }
    for (id, price) in codex_default_pricing() {
        match cfg.models.get_mut(id) {
            Some(existing) if seed_should_skip(existing) => {}
            Some(existing)
                if existing.input == 0.0
                    && existing.output == 0.0
                    && existing.cache_read == 0.0
                    && existing.cache_write == 0.0 =>
            {
                *existing = price;
            }
            Some(_) => {}
            None => {
                cfg.models.insert(id.to_string(), price);
            }
        }
    }
    cfg.seeded_sources.push(SEED.to_string());
    let _ = save(path, &cfg);
}

/// Antigravity 常见模型参考单价（美元/百万 token，参考标准 API 折算）。
/// 模型名已按看板规范剥离 -tiered / -xhigh / -high 等推理档位后缀。
pub fn antigravity_default_pricing() -> Vec<(&'static str, PriceEntry)> {
    let entry = |input: f64, output: f64, cache_read: f64, cache_write: f64| PriceEntry {
        input,
        output,
        cache_read,
        cache_write,
        currency: None,
        peak: None,
        long_context: None,
        exempt: None,
    };
    vec![
        ("gemini-4-hydrogen", entry(1.5, 7.5, 0.075, 1.5)),
        ("gemini-4-carbon", entry(4.0, 20.0, 0.2, 4.0)),
        ("gemini-4-argon", entry(4.0, 20.0, 0.2, 4.0)),
        ("gemini-4-neon", entry(3.0, 15.0, 0.15, 3.0)),
        ("gemini-3.8-flash", entry(1.5, 7.5, 0.15, 1.5)),
        ("gemini-3.7-flash", entry(0.75, 3.75, 0.075, 0.75)),
        ("gemini-3.6-flash", entry(0.75, 3.75, 0.075, 0.75)),
        ("gemini-3.5-flash", entry(1.5, 9.0, 0.15, 1.5)),
        ("gemini-3.5-flash-lite", entry(0.3, 2.5, 0.03, 0.3)),
        ("gemini-3.1-pro", entry(2.0, 12.0, 0.2, 2.0)),
        ("gemini-3.1-flash-lite", entry(0.25, 1.5, 0.025, 0.25)),
        ("gemini-3-flash-preview", entry(0.5, 3.0, 0.05, 0.5)),
        ("gemini-2.5-pro", entry(1.25, 10.0, 0.125, 1.25)),
        ("gemini-2.5-flash", entry(0.3, 2.5, 0.03, 0.3)),
        ("gemini-2.5-flash-lite", entry(0.1, 0.4, 0.01, 0.1)),
        ("claude-opus-4-6", entry(5.0, 25.0, 0.5, 6.25)),
        ("claude-sonnet-4-6", entry(3.0, 15.0, 0.3, 3.75)),
        ("claude-sonnet-5-5", entry(2.0, 10.0, 0.1, 2.5)),
        ("gpt-oss-120b", entry(0.15, 0.6, 0.15, 0.15)),
    ]
}

/// 已有 pricing.json 的一次性 Antigravity 种子迁移：只补缺失或全 0 占位条目，不动用户改过的价。
pub fn ensure_antigravity_seeded(path: &Path) {
    const SEED: &str = "antigravity-v1";
    let mut cfg = load_uncached(path);
    if cfg.seeded_sources.iter().any(|s| s == SEED) {
        return;
    }
    for (id, price) in antigravity_default_pricing() {
        match cfg.models.get_mut(id) {
            Some(existing) if seed_should_skip(existing) => {}
            Some(existing)
                if existing.input == 0.0
                    && existing.output == 0.0
                    && existing.cache_read == 0.0
                    && existing.cache_write == 0.0 =>
            {
                *existing = price;
            }
            Some(_) => {}
            None => {
                cfg.models.insert(id.to_string(), price);
            }
        }
    }
    cfg.seeded_sources.push(SEED.to_string());
    let _ = save(path, &cfg);
}

/// Claude Code 的估算价（美元/百万 token）。
///
/// Opus 5.5 的四项价格来自本机 `cost-state.modelUsage` 的拟合：
/// input 3.967 / output 19.995 / cache_read 0.2 / cache_write 7.986，
/// 15 个会话的预测误差 MAE ≈ $0.14，基本就是 Claude 自己的计价口径。
/// Sonnet / Fable / Haiku 没有足够的 cost-state 样本，按比例估算，可在设置页改。
pub fn claude_default_pricing() -> Vec<(&'static str, PriceEntry)> {
    let entry = |input: f64, output: f64, cache_read: f64, cache_write: f64| PriceEntry {
        input,
        output,
        cache_read,
        cache_write,
        currency: None,
        peak: None,
        long_context: None,
        exempt: None,
    };
    vec![
        ("claude-opus-5-5", entry(4.0, 20.0, 0.2, 8.0)),
        ("claude-opus-5-5-high", entry(4.0, 20.0, 0.2, 8.0)),
        ("claude-opus-4-8", entry(4.0, 20.0, 0.2, 8.0)),
        ("claude-opus-4-5", entry(4.0, 20.0, 0.2, 8.0)),
        ("claude-opus-4-1", entry(4.0, 20.0, 0.2, 8.0)),
        ("claude-sonnet-5", entry(1.0, 5.0, 0.05, 2.0)),
        ("claude-sonnet-4-5", entry(1.0, 5.0, 0.05, 2.0)),
        ("claude-fable-5", entry(2.0, 10.0, 0.1, 4.0)),
        ("claude-haiku-5-5", entry(0.8, 4.0, 0.04, 1.6)),
        ("claude-haiku-4-5", entry(0.8, 4.0, 0.04, 1.6)),
        ("claude-haiku-4-5-20251001", entry(0.8, 4.0, 0.04, 1.6)),
    ]
}

/// 上一版（2026-11-03 首次接入）写入的估算价。只用于识别“这还是我们种下的默认值”，
/// 不覆盖用户自己改过的价格。
fn old_claude_default(id: &str) -> Option<(f64, f64, f64, f64)> {
    match id {
        "claude-opus-5-5" | "claude-opus-5-5-high" | "claude-opus-4-8"
        | "claude-opus-4-5" | "claude-opus-4-1" => Some((15.0, 75.0, 1.5, 30.0)),
        "claude-sonnet-5" | "claude-sonnet-4-5" => Some((3.0, 15.0, 0.3, 6.0)),
        "claude-fable-5" => Some((5.0, 25.0, 0.5, 10.0)),
        "claude-haiku-5-5" | "claude-haiku-4-5" | "claude-haiku-4-5-20251001" => {
            Some((1.0, 5.0, 0.1, 2.0))
        }
        _ => None,
    }
}

fn price_matches(e: &PriceEntry, input: f64, output: f64, cache_read: f64, cache_write: f64) -> bool {
    // 允许 0.30000000000000004 这类浮点落盘误差
    (e.input - input).abs() < 1e-6
        && (e.output - output).abs() < 1e-6
        && (e.cache_read - cache_read).abs() < 1e-6
        && (e.cache_write - cache_write).abs() < 1e-6
}

/// 已有 pricing.json 的一次性迁移：只补缺失、全 0 或仍是上一版默认值的 Claude 模型，
/// 不动用户改过的价。用 seededSources 的版本标记，避免每次启动覆盖用户配置。
pub fn ensure_claude_seeded(path: &Path) {
    const SEED: &str = "claude-v2";
    let mut cfg = load_uncached(path);
    if cfg.seeded_sources.iter().any(|s| s == SEED) {
        return;
    }
    for (id, price) in claude_default_pricing() {
        let old = old_claude_default(id);
        match cfg.models.get_mut(id) {
            Some(existing) if seed_should_skip(existing) => {}
            Some(existing)
                if (existing.input == 0.0
                    && existing.output == 0.0
                    && existing.cache_read == 0.0
                    && existing.cache_write == 0.0)
                    || old
                        .map(|(i, o, r, w)| price_matches(existing, i, o, r, w))
                        .unwrap_or(false) =>
            {
                *existing = price;
            }
            Some(_) => {}
            None => {
                cfg.models.insert(id.to_string(), price);
            }
        }
    }
    if !cfg.seeded_sources.iter().any(|s| s == "claude") {
        cfg.seeded_sources.push("claude".to_string());
    }
    cfg.seeded_sources.push(SEED.to_string());
    let _ = save(path, &cfg);
}

pub fn default_config() -> PricingConfig {
    PricingConfig {
        models: default_pricing(),
        ..Default::default()
    }
}

/// 首次启动迁移:app 配置目录还没有 pricing.json 时,优先复制 Web 版遗留的
/// data/pricing.json(仅本地开发时存在;release 包不把编译机路径烙进二进制),
/// 否则写入默认价
pub fn ensure_migrated(path: &Path) {
    if path.exists() {
        return;
    }
    #[cfg(debug_assertions)]
    {
        let legacy = Path::new(env!("CARGO_MANIFEST_DIR")).join("../data/pricing.json");
        if legacy.exists() {
            let _ = std::fs::copy(&legacy, path);
            return;
        }
    }
    let _ = save(path, &default_config());
}

/// 读取配置。兼容两种落盘形态:
/// - 旧格式 = 扁平的 { modelId: 价格 }
/// - 新格式 = { displayCurrency, usdCnyRate, models: { modelId: 价格 } }
/// 注意:必须按是否存在顶层 models 键区分——旧格式也能被 serde "成功" 解析成
/// PricingConfig(未知键被忽略、models 取默认空表),那样会把价格静默读空
fn load_uncached(path: &Path) -> PricingConfig {
    if let Some(text) = std::fs::read_to_string(path).ok() {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
            if value.get("models").is_some() {
                if let Ok(cfg) = serde_json::from_value::<PricingConfig>(value) {
                    return cfg;
                }
            } else if let Ok(models) = serde_json::from_value::<PricingMap>(value) {
                // 旧格式迁移:扁平价格表按美元解释。只在内存完成,不主动回写——
                // 否则旧版本客户端读到新格式会解析失败并回退成默认价,覆盖用户配置
                return PricingConfig {
                    models,
                    ..Default::default()
                };
            }
        }
    }
    let d = default_config();
    let _ = save(path, &d);
    d
}

/// 按 (mtime, 文件长度) 缓存的配置读取：一次刷新里 9 个查询共用同一份配置，
/// 只有文件真的变了才重新解析。
struct CacheEntry {
    stamp: (SystemTime, u64),
    cfg: Arc<PricingConfig>,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

pub fn load(path: &Path) -> Arc<PricingConfig> {
    let stamp = file_stamp(path);
    if let Some(stamp) = stamp {
        if let Ok(guard) = cache().lock() {
            if let Some(hit) = guard.get(path) {
                if hit.stamp == stamp {
                    return hit.cfg.clone();
                }
            }
        }
    }
    let cfg = Arc::new(load_uncached(path));
    if let Some(stamp) = stamp {
        if let Ok(mut guard) = cache().lock() {
            guard.insert(path.to_path_buf(), CacheEntry { stamp, cfg: cfg.clone() });
        }
    }
    cfg
}

/// 保存前留一份 .bak,避免写坏配置时丢价格
pub fn save(path: &Path, cfg: &PricingConfig) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if path.exists() {
        let _ = std::fs::copy(path, backup_path(path));
    }
    let mut json = serde_json::to_string_pretty(cfg).unwrap();
    json.push('\n');
    std::fs::write(path, json)
}

fn backup_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_os_string();
    p.push(".bak");
    PathBuf::from(p)
}

/// 非有限值(NaN/Inf)归 0,对齐旧版 `Number(x) || 0` 的清洗
pub fn clean(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

/// 该价格表条目是否以人民币计价(缺省按美元)
pub fn is_cny_currency(currency: Option<&str>) -> bool {
    matches!(
        currency.map(|c| c.trim().to_ascii_lowercase()).as_deref(),
        Some("cny") | Some("rmb") | Some("¥")
    )
}

impl PricingConfig {
    /// 价格表里的数字按其币种折算成美元的系数(人民币价 ÷ 汇率)
    pub(crate) fn currency_ratio(&self, currency: Option<&str>) -> f64 {
        if is_cny_currency(currency) && self.usd_cny_rate > 0.0 {
            1.0 / self.usd_cny_rate
        } else {
            1.0
        }
    }

    /// 命中该请求的单价档(谷时基准价 → 峰时段倍率 → 长上下文系数),单位统一为美元/百万 token。
    /// 峰谷判定直接吃分钟数——批量计价时按分钟缓存时区换算。
    fn price_for_minute(&self, entry: &PriceEntry, minute: i64, input_tokens: i64) -> (f64, f64, f64, f64) {
        let k = self.currency_ratio(entry.currency.as_deref());
        let mut q = (entry.input * k, entry.output * k, entry.cache_read * k, entry.cache_write * k);
        if let Some(p) = &entry.peak {
            if p.multiplier > 0.0 && p.multiplier.is_finite() && is_peak_minute(p, minute) {
                let m = p.multiplier;
                q = (q.0 * m, q.1 * m, q.2 * m, q.3 * m);
            }
        }
        match &entry.long_context {
            Some(lc) if lc.threshold_tokens > 0 && input_tokens >= lc.threshold_tokens => {
                let m = if lc.multiplier > 0.0 && lc.multiplier.is_finite() { lc.multiplier } else { 1.0 };
                (q.0 * m, q.1 * m, q.2 * m, q.3 * m)
            }
            _ => q,
        }
    }

    /// 单请求计费(唯一计费入口),返回 (美元金额, 该模型是否配置了价格)
    ///
    /// 关键口径:zcode 的 input_tokens 是**含缓存命中**的总 prompt(OpenAI usage 口径,
    /// raw_usage_json 里 totalTokens = inputTokens + outputTokens,cacheReadTokens 是 inputTokens 的子集),
    /// 因此输入价只能作用于未命中部分 (input − cache_read),否则命中部分会被计两次。
    #[allow(dead_code)]
    pub fn cost_row(
        &self,
        model_id: &str,
        started_at_ms: i64,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_create_tokens: i64,
    ) -> (f64, bool) {
        let r = self.row_cost(model_id, started_at_ms, input_tokens, output_tokens, cache_read_tokens, cache_create_tokens);
        (r.cost, r.priced)
    }

    /// 单请求的费用与缓存节省,共用同一套实际单价。
    /// 缓存节省 = 缓存读 tokens × (实际输入价 − 实际缓存读价):命中部分若不按缓存读价
    /// 而是按输入价计费本应多花的钱。价格表里的数字币种不同、峰谷/长上下文加价不同
    /// 都会改变这四项单价,因此必须与实际计费走同一个 price_for。
    #[allow(dead_code)]
    pub fn row_cost(
        &self,
        model_id: &str,
        started_at_ms: i64,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_create_tokens: i64,
    ) -> RowCost {
        self.row_cost_at_minute(
            model_id,
            local_minute(started_at_ms),
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_create_tokens,
        )
    }

    /// 与 row_cost 相同，但支持多请求汇总行（如 Hermes 会话/小时桶行）：
    /// 按单次平均输入 `input_tokens / call_count` 判定长上下文加价阈值，防止汇总行被误判为超长上下文。
    pub fn row_cost_for_calls(
        &self,
        model_id: &str,
        started_at_ms: i64,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_create_tokens: i64,
        call_count: i64,
    ) -> RowCost {
        self.row_cost_at_minute_for_calls(
            model_id,
            local_minute(started_at_ms),
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_create_tokens,
            call_count,
        )
    }

    /// 与 row_cost 相同,但峰谷判定直接吃分钟数；批量计价时调用方按分钟缓存换算结果。
    #[allow(dead_code)]
    pub fn row_cost_at_minute(
        &self,
        model_id: &str,
        minute: i64,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_create_tokens: i64,
    ) -> RowCost {
        self.row_cost_at_minute_for_calls(
            model_id,
            minute,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_create_tokens,
            1,
        )
    }

    /// 批量计价入口，支持按 `call_count` 折算单次平均输入后再做长上下文加价判定。
    pub fn row_cost_at_minute_for_calls(
        &self,
        model_id: &str,
        minute: i64,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_create_tokens: i64,
        call_count: i64,
    ) -> RowCost {
        let Some(entry) = self.models.get(model_id) else {
            return RowCost { cost: 0.0, saving: 0.0, priced: false, is_cny: false };
        };
        // 不计价:用户已确认该模型无法按 token 定价。费用恒为 0,但 priced 必须为 true——
        // 否则会被当成「漏配价格」进 unpriced 集合,界面仍显示「未定价」徽标。
        // 必须先于下面的全 0 判定:不计价条目通常四项都是 0。
        if entry.exempt == Some(true) {
            return RowCost {
                cost: 0.0,
                saving: 0.0,
                priced: true,
                is_cny: is_cny_currency(entry.currency.as_deref()),
            };
        }
        // 条目存在但四项单价全 0:导入模型时自动建的占位条目、清空价格后留下的都是全 0,
        // 对用户来说等同于「没配置价格」,费用恒为 0,标成未计价才能提示补价
        if entry.input == 0.0 && entry.output == 0.0 && entry.cache_read == 0.0 && entry.cache_write == 0.0 {
            return RowCost {
                cost: 0.0,
                saving: 0.0,
                priced: false,
                is_cny: is_cny_currency(entry.currency.as_deref()),
            };
        }
        let calls = call_count.max(1);
        let per_call_input = input_tokens / calls;
        let (p_in, p_out, p_read, p_write) = self.price_for_minute(entry, minute, per_call_input);
        let miss = (input_tokens - cache_read_tokens).max(0) as f64;
        let read = cache_read_tokens.max(0) as f64;
        let cost = (miss * p_in
            + output_tokens.max(0) as f64 * p_out
            + read * p_read
            + cache_create_tokens.max(0) as f64 * p_write)
            / 1e6;
        // 缓存读价高于输入价(异常配置)时视为没有节省
        let saving = read * (p_in - p_read).max(0.0) / 1e6;
        RowCost { cost, saving, priced: true, is_cny: is_cny_currency(entry.currency.as_deref()) }
    }
}

/// 单请求计费结果;费用与缓存节省同源,避免两处口径漂移
pub struct RowCost {
    pub cost: f64,
    pub saving: f64,
    pub priced: bool,
    /// 该模型的价格表条目是否以人民币计价(合计要按币种分开统计时用)
    pub is_cny: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(i: f64, o: f64, r: f64) -> PriceEntry {
        PriceEntry {
            input: i,
            output: o,
            cache_read: r,
            cache_write: 0.0,
            currency: None,
            peak: None,
            long_context: None,
            exempt: None,
        }
    }

    /// 新格式落盘后可原样读回(币种/汇率/倍率/加价);
    /// 旧扁平格式按美元解释且**不被读成空表**,也不主动回写
    #[test]
    fn config_roundtrip_and_legacy_format() {
        let dir = std::env::temp_dir();
        let p = dir.join("agents-dashboard-test-pricing-cfg.json");
        let _ = std::fs::remove_file(&p);
        let mut cfg = default_config();
        cfg.display_currency = "cny".into();
        cfg.usd_cny_rate = 7.2;
        let mut e = entry(1.0, 2.0, 0.1);
        e.currency = Some("cny".into());
        e.peak = Some(crate::types::PeakPricing {
            multiplier: 2.0,
            kind: "peak".into(),
            windows: vec![crate::types::PeakWindow { start_min: 8 * 60, end_min: 12 * 60 }],
        });
        e.long_context = Some(crate::types::LongContextPrice { threshold_tokens: 270_000, multiplier: 2.0 });
        cfg.models.insert("m".into(), e);
        save(&p, &cfg).expect("save");

        let back = load(&p);
        assert_eq!(back.display_currency, "cny");
        assert!((back.usd_cny_rate - 7.2).abs() < 1e-9);
        let back_peak = back.models["m"].peak.as_ref().expect("peak 应往返");
        assert_eq!(back_peak.multiplier, 2.0);
        assert_eq!(back_peak.windows.len(), 1);
        assert_eq!(back.models["m"].long_context.as_ref().unwrap().threshold_tokens, 270_000);

        // 旧扁平格式:不得被解析成空价格表
        let legacy = dir.join("agents-dashboard-test-pricing-legacy.json");
        let legacy_text = r#"{"glm-5.3":{"input":0.6,"output":2.2,"cacheRead":0.11,"cacheWrite":0.0}}"#;
        std::fs::write(&legacy, legacy_text).expect("write legacy");
        let l = load(&legacy);
        assert_eq!(l.display_currency, "usd");
        assert_eq!(l.models.len(), 1);
        assert!((l.models["glm-5.3"].input - 0.6).abs() < 1e-9);
        // 迁移不落盘:文件内容保持旧格式,旧客户端仍可读
        assert_eq!(std::fs::read_to_string(&legacy).unwrap().trim(), legacy_text);

        let _ = std::fs::remove_file(&legacy);
        let _ = std::fs::remove_file(&p);
    }

    /// 展示币种折算系数:人民币时按汇率折算,否则为 1
    #[test]
    fn currency_ratio_folds_cny_to_usd() {
        let mut cfg = default_config();
        cfg.usd_cny_rate = 7.0;
        let mut e = entry(7.0, 7.0, 7.0);
        e.currency = Some("cny".into());
        cfg.models.insert("cny-model".into(), e);
        cfg.models.insert("usd-model".into(), entry(1.0, 1.0, 1.0));
        // 人民币价 ÷ 7 与 1 美元价等价
        let (a, _) = cfg.cost_row("cny-model", 0, 1_000_000, 0, 0, 0);
        let (b, _) = cfg.cost_row("usd-model", 0, 1_000_000, 0, 0, 0);
        assert!((a - b).abs() < 1e-9, "cny={a} usd={b}");
        // 缺省(无 currency 字段)按美元解释
        let mut d = default_config();
        d.models.insert("x".into(), entry(1.0, 1.0, 1.0));
        let (c, _) = d.cost_row("x", 0, 1_000_000, 0, 0, 0);
        assert!((c - 1.0).abs() < 1e-9);
    }

    /// 按币种分账靠 is_cny 标记,别名识别必须与折算口径一致(否则合计会归错一边)
    #[test]
    fn row_cost_marks_cny_entry() {
        let mut cfg = default_config();
        let mut cny = entry(7.0, 7.0, 7.0);
        cny.currency = Some(" RMB ".into());
        cfg.models.insert("cny-model".into(), cny);
        cfg.models.insert("usd-model".into(), entry(1.0, 1.0, 1.0));
        assert!(cfg.row_cost("cny-model", 0, 1, 1, 0, 0).is_cny);
        assert!(!cfg.row_cost("usd-model", 0, 1, 1, 0, 0).is_cny);
        // 未配置单价的模型不参与任何一侧的合计
        assert!(!cfg.row_cost("missing", 0, 1, 1, 0, 0).is_cny);

        assert!(is_cny_currency(Some("CNY")));
        assert!(is_cny_currency(Some("¥")));
        assert!(!is_cny_currency(Some("usd")));
        assert!(!is_cny_currency(None));
    }

    /// 全 0 的占位条目(导入模型自动建、清空价格后留下的)视为未配置价格;
    /// 任意一项单价非 0 仍算已配置
    #[test]
    fn all_zero_entry_counts_as_unpriced() {
        let mut cfg = default_config();
        cfg.models.insert("placeholder".into(), entry(0.0, 0.0, 0.0));
        let (cost, priced) = cfg.cost_row("placeholder", 0, 1_000_000, 1_000_000, 0, 0);
        assert_eq!(cost, 0.0);
        assert!(!priced);
        // 只配了缓存读价也算已配置
        cfg.models.insert("cache-only".into(), entry(0.0, 0.0, 0.02));
        let (_, priced) = cfg.cost_row("cache-only", 0, 1_000_000, 0, 1_000_000, 0);
        assert!(priced);
    }

    /// 「不计价」条目费用恒为 0,但 priced 必须为 true——
    /// 否则会被当成漏配价格进 unpriced 集合,界面仍显示「未定价」徽标。
    /// 开关语义优先于单价:即使四项都填了价,标记不计价后也不计费。
    #[test]
    fn exempt_entry_is_zero_cost_but_priced() {
        let mut cfg = default_config();
        // 全 0 + exempt:必须先于全 0 判定命中,否则会被判未定价
        let mut zero_exempt = entry(0.0, 0.0, 0.0);
        zero_exempt.exempt = Some(true);
        cfg.models.insert("local-endpoint".into(), zero_exempt);
        let (cost, priced) = cfg.cost_row("local-endpoint", 0, 1_000_000, 1_000_000, 1_000_000, 0);
        assert_eq!(cost, 0.0);
        assert!(priced, "不计价条目必须算已定价,否则会显示未定价徽标");

        // 有价 + exempt:开关优先,仍为 0
        let mut priced_exempt = entry(5.0, 20.0, 1.0);
        priced_exempt.exempt = Some(true);
        cfg.models.insert("image-model".into(), priced_exempt);
        let (cost, priced) = cfg.cost_row("image-model", 0, 1_000_000, 1_000_000, 0, 0);
        assert_eq!(cost, 0.0);
        assert!(priced);

        // exempt=false 与缺省等价:全 0 仍判未定价,不能被开关误伤
        let mut not_exempt = entry(0.0, 0.0, 0.0);
        not_exempt.exempt = Some(false);
        cfg.models.insert("still-unpriced".into(), not_exempt);
        let (_, priced) = cfg.cost_row("still-unpriced", 0, 1_000_000, 1_000_000, 0, 0);
        assert!(!priced, "exempt=false 不应改变全 0 判未定价的既有语义");
    }

    /// 种子迁移不得覆盖「不计价」条目:这类条目通常四项都是 0,
    /// 若被当成占位条目写进官方价,会连带把 exempt 标记抹掉。
    #[test]
    fn seed_migration_keeps_exempt_entries() {
        let p = std::env::temp_dir().join(format!(
            "agents-dashboard-test-exempt-seed-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        let mut cfg = PricingConfig::default();
        // mimo-v2.5-pro 在 hermes_mimo_default_pricing 里;标成不计价且全 0
        let mut ex = entry(0.0, 0.0, 0.0);
        ex.exempt = Some(true);
        cfg.models.insert("mimo-v2.5-pro".into(), ex);
        save(&p, &cfg).unwrap();

        ensure_hermes_mimo_seeded(&p);
        let migrated = load(&p);
        let got = &migrated.models["mimo-v2.5-pro"];
        assert_eq!(got.exempt, Some(true), "种子迁移不得抹掉 exempt 标记");
        assert_eq!(got.input, 0.0, "不计价条目不应被写入官方价");
        let _ = std::fs::remove_file(&p);
    }

    /// 2026-11-03 首次接入时种下的 Opus 价是 15/75/1.5/30，Claude 自己的
    /// cost-state 拟合结果是 4/20/0.2/8；迁移只替换“仍是旧默认值”的条目。
    #[test]
    fn migrates_old_claude_defaults_without_touching_custom() {
        let p = std::env::temp_dir().join(format!(
            "agents-dashboard-test-claude-seed-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        let mut cfg = default_config();
        cfg.models.insert(
            "claude-opus-5-5".into(),
            PriceEntry {
                input: 15.0,
                output: 75.0,
                cache_read: 1.5,
                cache_write: 30.0,
                currency: None,
                peak: None,
                long_context: None,
                exempt: None,
            },
        );
        cfg.models.insert(
            "claude-sonnet-5".into(),
            PriceEntry {
                input: 3.0,
                output: 15.0,
                cache_read: 0.30000000000000004,
                cache_write: 6.0,
                currency: None,
                peak: None,
                long_context: None,
                exempt: None,
            },
        );
        cfg.models.insert(
            "claude-haiku-5-5".into(),
            PriceEntry {
                input: 9.0,
                output: 9.0,
                cache_read: 9.0,
                cache_write: 9.0,
                currency: None,
                peak: None,
                long_context: None,
                exempt: None,
            },
        );
        cfg.seeded_sources = vec!["claude".into()];
        save(&p, &cfg).unwrap();

        ensure_claude_seeded(&p);
        let migrated = load(&p);
        assert_eq!(migrated.models["claude-opus-5-5"].input, 4.0);
        assert_eq!(migrated.models["claude-opus-5-5"].cache_write, 8.0);
        assert_eq!(migrated.models["claude-sonnet-5"].input, 1.0);
        // 用户自己改过的 9/9/9/9 保持不动
        assert_eq!(migrated.models["claude-haiku-5-5"].input, 9.0);
        assert!(migrated.seeded_sources.iter().any(|s| s == "claude-v2"));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn seeds_codex_official_prices_without_overwriting_custom() {
        let p = std::env::temp_dir().join(format!(
            "agents-dashboard-test-codex-seed-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        let mut cfg = PricingConfig::default();
        cfg.models.insert("gpt-5.6-luna".into(), entry(0.0, 0.0, 0.0));
        cfg.models.insert("gpt-5.6-terra".into(), entry(9.0, 9.0, 9.0));
        save(&p, &cfg).unwrap();

        ensure_codex_seeded(&p);
        let migrated = load(&p);
        // 全 0 占位被补成官方价
        assert!((migrated.models["gpt-5.6-luna"].input - 0.2).abs() < 1e-9);
        assert!((migrated.models["gpt-5.6-luna"].output - 1.2).abs() < 1e-9);
        assert!((migrated.models["gpt-5.6-luna"].cache_read - 0.02).abs() < 1e-9);
        // 缺失模型被补齐
        assert!((migrated.models["gpt-5.6-sol"].input - 5.0).abs() < 1e-9);
        assert!((migrated.models["gpt-6-astra"].output - 50.0).abs() < 1e-9);
        assert!((migrated.models["codex-auto-review"].input - 2.5).abs() < 1e-9);
        // 用户自定义价不动
        assert!((migrated.models["gpt-5.6-terra"].input - 9.0).abs() < 1e-9);
        assert!(migrated.seeded_sources.iter().any(|s| s == "codex-v1"));
        let _ = std::fs::remove_file(&p);
    }
}
