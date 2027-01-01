use crate::sources::SourceStatus;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 长上下文加价:单次请求输入超过 threshold_tokens 时,该请求全部单价乘 multiplier
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LongContextPrice {
    pub threshold_tokens: i64,
    pub multiplier: f64,
}

/// 峰谷时段窗口:本机时区的当日分钟数(0..=1440),半开区间 [start, end)。
/// 跨天请拆成两条(如 22:00–06:00 写成 22:00–24:00 与 00:00–06:00)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PeakWindow {
    pub start_min: i64,
    pub end_min: i64,
}

/// 单个模型的峰谷定价。windows 列出的是 kind 指定的那一类时段,另一类自动取当日补集:
/// kind = "peak" 时 windows 为峰时段、其余为谷时段;"offPeak" 反之。
/// 它挂在 PriceEntry 上,只有启用了的模型才进入峰谷判定——未启用的模型连时段都不算
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeakPricing {
    /// 峰时段单价 = 谷时价 × multiplier
    pub multiplier: f64,
    #[serde(default = "default_peak_kind")]
    pub kind: String,
    #[serde(default = "default_peak_windows")]
    pub windows: Vec<PeakWindow>,
}

impl Default for PeakPricing {
    fn default() -> Self {
        PeakPricing {
            multiplier: 2.0,
            kind: default_peak_kind(),
            windows: default_peak_windows(),
        }
    }
}

fn default_peak_kind() -> String {
    "peak".to_string()
}

/// 默认峰时段:08:00–12:00 与 14:00–18:00,其余为谷时段
fn default_peak_windows() -> Vec<PeakWindow> {
    vec![
        PeakWindow { start_min: 8 * 60, end_min: 12 * 60 },
        PeakWindow { start_min: 14 * 60, end_min: 18 * 60 },
    ]
}

/// 单个模型的价格(每百万 token)。数值币种由 currency 决定("usd" 缺省/"cny"),计算时统一折成美元
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceEntry {
    /// 谷时段的四项单价;峰时段 = 该价 × peak.multiplier
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// 价格数字的币种;缺省按美元。仅影响该项折算,不改展示币种
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// 峰谷定价(缺省 = 该模型不区分峰谷,也不参与任何峰谷计算)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak: Option<PeakPricing>,
    /// 长上下文加价(缺省 = 不启用)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<LongContextPrice>,
    /// 不计价:该模型确认无法按 token 定价(本地/内网端点、按张计价的图片模型、官方停用名等)。
    /// 置 true 后费用恒为 0 且**不再算作「未配置价格」**——四项单价、币种、峰谷与长上下文都不参与计算,
    /// 界面也不显示「未定价」徽标、不计入未定价模型计数。缺省(None)= 正常计价。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exempt: Option<bool>,
}

/// modelId -> 价格;未收录的模型视为"未配置价格",费用按 0 计
pub type PricingMap = BTreeMap<String, PriceEntry>;

fn default_currency() -> String {
    "usd".to_string()
}

fn default_rate() -> f64 {
    7.1
}

/// 定价配置:模型价格表 + 汇率。价格一律以美元参与计算
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PricingConfig {
    /// 展示币种:由价格表的币种在前端推导,本字段仅作旧配置兼容
    #[serde(default = "default_currency")]
    pub display_currency: String,
    /// 1 美元折合的人民币数(手工维护)
    #[serde(default = "default_rate")]
    pub usd_cny_rate: f64,
    #[serde(default)]
    pub models: PricingMap,
    /// 已经做过一次性默认价迁移的数据源（如 "claude"）；避免每次启动覆盖用户改价
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seeded_sources: Vec<String>,
}

impl Default for PricingConfig {
    fn default() -> Self {
        PricingConfig {
            display_currency: default_currency(),
            usd_cny_rate: default_rate(),
            models: PricingMap::new(),
            seeded_sources: Vec::new(),
        }
    }
}

/// 加权生成速度(tok/s)= Σ输出tokens ÷ ΣLLM耗时(秒);耗时缺失或 ≤0 时为 None
pub fn weighted_tokens_per_sec(output_tokens: i64, duration_ms: Option<i64>) -> Option<f64> {
    match duration_ms {
        Some(d) if d > 0 => Some(output_tokens as f64 / (d as f64 / 1000.0)),
        _ => None,
    }
}

/// 流速(tok/s)= Σ输出tokens ÷ 请求活跃墙钟并集(毫秒);活跃并集 ≤0 时为 None。
/// 与总速度同口径（含首字等待），区别只在分母：并行请求重叠的墙钟只算一次，因此并发会叠加。
pub fn weighted_flow_tokens_per_sec(output_tokens: i64, active_ms: i64) -> Option<f64> {
    if active_ms > 0 {
        Some(output_tokens as f64 / (active_ms as f64 / 1000.0))
    } else {
        None
    }
}

/// 单请求解码时长(deepseek harness 口径)= 总耗时 − TTFT;任一缺失或差值 ≤0 时为 None。
/// 另设流式门禁:解码时长 < 输出tokens(ms) 等价于隐含速度 > 1000 tok/s,判定为整包缓冲的
/// 非流式响应(整段输出随首 chunk 一次到达,decode 段只剩网络传输),同样返回 None
pub fn decode_ms_of(duration_ms: Option<i64>, ttft_ms: Option<i64>, output_tokens: i64) -> Option<i64> {
    match (duration_ms, ttft_ms) {
        (Some(d), Some(t)) if d - t > 0 && d - t >= output_tokens && output_tokens > 0 => Some(d - t),
        _ => None,
    }
}

/// 数据范围：全部（原生 + benchmark）/ 只看 benchmark / 只看原生调用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DataScope {
    #[default]
    All,
    Benchmark,
    Native,
}

impl DataScope {
    pub fn includes_benchmark(self) -> bool {
        !matches!(self, DataScope::Native)
    }
    pub fn includes_native(self) -> bool {
        !matches!(self, DataScope::Benchmark)
    }
}

/// 时间范围(epoch ms,闭区间),来自前端筛选
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize)]
pub struct Range {
    pub from: Option<i64>,
    pub to: Option<i64>,
}

/// 趋势图分桶粒度；缺省按时间范围跨度自动推导（≤24h 按小时，否则按天）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrendGranularity {
    Hour,
    Day,
    Week,
    Month,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub requests: i64,
    pub sessions: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    /// 加权生成速度(tok/s)=Σ输出tokens ÷ ΣLLM耗时(秒);无耗时数据时为 None
    pub tokens_per_sec: Option<f64>,
    /// 解码速度(tok/s)=Σ输出tokens ÷ Σ解码时长(秒),解码时长=总耗时−TTFT(deepseek harness 口径);无配对数据时为 None
    pub decode_tokens_per_sec: Option<f64>,
    pub cost: f64,
    /// 按美元定价的模型花掉的费用(美元);与 cost_cny 是两个独立金额,不是同一总额的两种换算
    pub cost_usd: f64,
    /// 按人民币定价的模型花掉的费用(人民币,已按汇率从美元口径折算)
    pub cost_cny: f64,
    /// 缓存节省(美元):逐请求 Σ 缓存读tokens × (实际输入价 − 实际缓存读价)/1e6,
    /// 与实际计费同口径(含币种折算、峰谷与长上下文加价),负值截断为 0
    pub cache_savings: f64,
    /// 缓存节省中按美元定价模型省下的部分(美元)
    pub cache_savings_usd: f64,
    /// 缓存节省中按人民币定价模型省下的部分(人民币,已按汇率从美元口径折算)
    pub cache_savings_cny: f64,
    /// 出现过但没配置单价的模型列表
    pub unpriced_models: Vec<String>,
    /// 区间内发生跨源多 Agent 协作的根会话数（仅「全部」视图非零）
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub collab_sessions: i64,
    /// 区间内由跨源外挂/协作子智能体承接的请求数（仅「全部」视图非零）
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub collab_offloaded_requests: i64,
    /// 区间内由跨源外挂/协作子智能体承接的 Token 数（input + output，仅「全部」视图非零）
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub collab_offloaded_tokens: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrendPoint {
    pub bucket: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    /// 该桶内加权生成速度(tok/s);无耗时数据时为 None
    pub tokens_per_sec: Option<f64>,
    /// 该桶内解码速度(tok/s),口径同上;无配对数据时为 None
    pub decode_tokens_per_sec: Option<f64>,
    pub cost: f64,
    /// 各来源在该桶内的总 Token（input + output），用于按占比融合着色
    #[serde(default)]
    pub by_source: BTreeMap<String, i64>,
    /// 各 Agent（来源）在该桶内的完整明细：Token、费用、总速度、解码速度
    #[serde(default)]
    pub sources: BTreeMap<String, TokenCost>,
    /// 原始加权速度累计量，供前端日→周/月即时归并（零后端请求）
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_duration_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_duration_ms: i64,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TokenCost {
    pub tokens: i64,
    pub cost: f64,
    /// 该模型/供应商加权生成速度(tok/s);无耗时数据时为 None
    pub tokens_per_sec: Option<f64>,
    /// 该模型/供应商解码速度(tok/s),口径同上;无配对数据时为 None
    pub decode_tokens_per_sec: Option<f64>,
    /// 流速(tok/s)= 输出 tokens ÷ 请求活跃墙钟并集（含主/子智能体并发叠加）；无有效耗时数据时为 None
    #[serde(default)]
    pub flow_tokens_per_sec: Option<f64>,
    /// 该桶内平均首字延迟(ms);无 TTFT 数据时为 None
    pub avg_ttft_ms: Option<i64>,
    /// 该桶内缓存命中率(0–100 百分比),口径 = cache_read / (input + max(cache_create, 0)) * 100;总 prompt 为 0 时为 None
    pub cache_hit_rate: Option<f64>,
    /// 原始加权速度累计量，供前端日→周/月即时归并
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_duration_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_duration_ms: i64,
    /// 原始流速累计量，供前端日→周/月即时归并：输出 tokens 与活跃墙钟并集(ms)
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub flow_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub flow_active_ms: i64,
    /// 原始首字累计量，供前端日→周/月即时归并后重新加权平均
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttft_sum_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttft_count: i64,
    /// 原始缓存读与总 prompt 累计量，供前端日→周/月即时归并及模型同名聚合后重新加权计算命中率
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub cache_read_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub prompt_tokens: i64,
}

/// 按模型拆分的趋势点;models 覆盖该桶内出现过的所有模型
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTrendPoint {
    pub bucket: String,
    pub models: BTreeMap<String, TokenCost>,
}

/// 按供应商拆分的趋势点;键为 provider_id,展示名由前端映射
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTrendPoint {
    pub bucket: String,
    pub providers: BTreeMap<String, TokenCost>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStat {
    /// "zcode" / "dsh"；全部范围下同一模型可能两行（速率/分位数不能混算）
    pub source: String,
    pub model_id: String,
    pub requests: i64,
    pub sessions: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    /// 该模型加权生成速度(tok/s);无耗时数据时为 None
    pub tokens_per_sec: Option<f64>,
    /// 该模型解码速度(tok/s),口径同上;无配对数据时为 None
    pub decode_tokens_per_sec: Option<f64>,
    /// 该模型平均首 token 延迟(ms);无 TTFT 数据时为 None
    pub avg_ttft_ms: Option<i64>,
    pub cost: f64,
    /// 该模型价格表条目的币种("cny"/"usd";缺省 None 按美元)。费用列据此决定展示符号,
    /// 与「模型单价」面板逐行显示的币种一致
    pub currency: Option<String>,
    pub priced: bool,
    /// 该时间范围内 status='error' 的请求数(含被主统计过滤掉的非 completed 行)
    pub errors: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_duration_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_duration_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttft_sum_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttft_count: i64,
}

/// 按代理(agent 列)汇总的统计;agent 为 None 表示该行未记录代理
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStat {
    pub source: String,
    pub agent: Option<String>,
    pub requests: i64,
    pub sessions: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    /// 该代理加权生成速度(tok/s);无耗时数据时为 None
    pub tokens_per_sec: Option<f64>,
    /// 该代理解码速度(tok/s),口径同上;无配对数据时为 None
    pub decode_tokens_per_sec: Option<f64>,
    /// 该代理平均首 token 延迟(ms);无 TTFT 数据时为 None
    pub avg_ttft_ms: Option<i64>,
    /// 该时间范围内 status='error' 的请求数(含被主统计过滤掉的非 completed 行)
    pub errors: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectStat {
    pub directory: String,
    pub name: String,
    pub requests: i64,
    pub sessions: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    pub total_tokens: i64,
    /// 该目录加权生成速度(tok/s);无耗时数据时为 None
    pub tokens_per_sec: Option<f64>,
    /// 该目录解码速度(tok/s),口径同上;无配对数据时为 None
    pub decode_tokens_per_sec: Option<f64>,
    /// 该目录平均首 token 延迟(ms);无 TTFT 数据时为 None
    pub avg_ttft_ms: Option<i64>,
    pub cost: f64,
    /// 分币种合计:该目录下按人民币定价的模型费用(人民币)与按美元定价的费用(美元)。
    /// 两者各自是真实金额,不是同一个总额的两种换算——目录下可能混用两种定价
    pub cost_usd: f64,
    pub cost_cny: f64,
    /// 该时间范围内 status='error' 的请求数(含被主统计过滤掉的非 completed 行)
    pub errors: i64,
    /// 各来源在该项目下的总 Token（input + output）
    #[serde(default)]
    pub by_source: BTreeMap<String, i64>,
    /// 各原始模型在该项目下的总 Token（input + output），供前端同名聚合展示
    #[serde(default)]
    pub by_model: BTreeMap<String, i64>,
}

/// 供应商下单个模型的明细(前端展开行用)
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelStat {
    pub model_id: String,
    pub requests: i64,
    pub sessions: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    pub total_tokens: i64,
    /// 该模型在该供应商下的加权生成速度(tok/s);无耗时数据时为 None
    pub tokens_per_sec: Option<f64>,
    /// 该模型在该供应商下的解码速度(tok/s),口径同上;无配对数据时为 None
    pub decode_tokens_per_sec: Option<f64>,
    /// 该模型在该供应商下的平均首 token 延迟(ms);无 TTFT 数据时为 None
    pub avg_ttft_ms: Option<i64>,
    pub cost: f64,
    /// 该模型价格表条目的币种;缺省 None 按美元。费用列展示符号与「模型单价」一致
    pub currency: Option<String>,
    /// 该模型是否在价格表里配置了单价(与按模型视图同一口径,false 时显示「未配置价格」)
    pub priced: bool,
    /// 该供应商下该模型的错误请求数
    pub errors: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_duration_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_duration_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttft_sum_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttft_count: i64,
}

/// 按供应商(provider_id)汇总的统计;name 来自 zcode 配置文件,未收录时等于 provider_id
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStat {
    pub source: String,
    pub provider_id: String,
    pub name: String,
    pub requests: i64,
    pub sessions: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    pub total_tokens: i64,
    /// 该供应商加权生成速度(tok/s);无耗时数据时为 null
    pub tokens_per_sec: Option<f64>,
    /// 该供应商解码速度(tok/s),口径同上;无耗时数据时为 null
    pub decode_tokens_per_sec: Option<f64>,
    /// 该供应商平均首 token 延迟(ms);无 TTFT 数据时为 null
    pub avg_ttft_ms: Option<i64>,
    pub cost: f64,
    /// 分币种合计:该供应商下人民币定价模型费用(人民币)与美元定价模型费用(美元),
    /// 各自是真实金额(一个供应商可能同时提供两种币种定价的模型)
    pub cost_usd: f64,
    pub cost_cny: f64,
    /// 该时间范围内 status='error' 的请求数(含被主统计过滤掉的非 completed 行)
    pub errors: i64,
    /// 该供应商下各模型的明细,按总 tokens 降序
    pub models: Vec<ProviderModelStat>,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub speed_duration_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_output_tokens: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub decode_duration_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttft_sum_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub ttft_count: i64,
}

/// 请求步骤内发生的工具调用摘要（按工具名聚合）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepToolSummary {
    pub name: String,
    pub count: i64,
    pub errors: i64,
    pub cancelled: i64,
    pub max_ms: Option<i64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestRow {
    /// "zcode" / "dsh"；请求日志组头与行首徽章用
    pub source: String,
    /// model_usage.id 在 zcode 库里是 TEXT(如 usage_model_xxx),不是整数
    pub id: String,
    /// 该请求在所属根会话（完整无筛选历史，按 started_at ASC, id ASC）中的真实 1-based 步骤序号
    pub seq: i64,
    /// 该请求实际所属的会话 id（含命名空间前缀，子智能体行与组头 session_id 不同）
    pub session_id: String,
    pub started_at: i64,
    pub model_id: String,
    pub agent: Option<String>,
    pub status: String,
    pub duration_ms: Option<i64>,
    pub time_to_first_token_ms: Option<i64>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    /// 该次请求的生成速度 = 输出tokens ÷ 耗时(秒);无耗时数据时为 None
    pub tokens_per_sec: Option<f64>,
    /// 该次请求的解码速度 = 输出tokens ÷ (耗时−TTFT)(秒);TTFT 缺失或差值 ≤0 时为 None
    pub decode_tokens_per_sec: Option<f64>,
    pub cost: f64,
    pub project: String,
    pub title: Option<String>,
    /// session.task_type;'subagent_child' 表示该行来自子代理会话(zcode-Explore 等)
    pub task_type: Option<String>,
    /// 该行模型价格条目的币种("cny"/"usd";缺省 None 按美元)。
    /// 费用列据此决定符号,与「模型单价」面板同一模型显示的单位一致
    pub currency: Option<String>,
    /// 该行代表的真实调用次数：逐请求源恒为 1，Hermes 汇总/小时桶行 > 1
    pub call_count: i64,
    pub retry_count: i64,
    pub cancelled_by_user: bool,
    pub context_exceeded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<StepToolSummary>,
    /// 跨源委托角色（如 `dsh-worker:voice-act`），仅跨源子行填充
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_role: Option<String>,
    /// 跨源委托任务摘要标题（如 `[worker:voice-act·项目]`），仅跨源子行填充
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_label: Option<String>,
    /// 该请求是否属于 AI Bench（benchmark）隔离评测调用
    pub benchmark: bool,
}

/// 单个运行中子智能体的实时阶段详情
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSubagentStatus {
    pub session_id: String,
    /// 子智能体真实执行数据源（跨源协作时可与主对话 source 不同）
    pub source: String,
    pub agent: Option<String>,
    /// "generating" | "tool" | "thinking" | "grace"
    pub phase: String,
    pub tool_name: Option<String>,
    pub live_tps: f64,
    pub elapsed_ms: i64,
}

/// 单个正在运行的根对话及其并发子智能体实时吞吐汇总
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSessionStatus {
    pub root_session_id: String,
    pub source: String,
    /// 此刻正在活跃的参与源列表（主对话或跨源子智能体活跃时均包含，用于双点独立呼吸）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub participant_sources: Vec<String>,
    pub main_running: bool,
    /// 当前运行中的子智能体总数（含正在吐字、执行工具、思考等待与宽限期，按会话去重）
    pub active_subagents: i64,
    /// 其中此刻正在 LLM 流式生成（吐字在途）的子智能体数
    pub generating_subagents: i64,
    pub active_subagent_ids: Vec<String>,
    /// 主对话当前阶段："generating" | "tool" | "thinking" | "waiting_subagents" | "grace" | "idle"
    pub main_phase: String,
    /// 主对话当前正在执行的工具名（若有）
    pub main_tool_name: Option<String>,
    /// 各运行中子智能体的实时阶段与吞吐明细
    pub subagents: Vec<LiveSubagentStatus>,
    /// 主对话实时吞吐（tok/s，已汇总所有并发子智能体）
    pub live_tps: f64,
    /// 各运行中子智能体会话自身的实时吞吐（key = child session_id）
    pub subagent_tps: BTreeMap<String, f64>,
    /// 最早一条运行中请求已持续的毫秒数
    pub oldest_ms: i64,
    /// true 表示仅靠 L2 工具执行间隙宽限期维系（无权威运行态/严格在途/运行中工具）
    pub is_grace: bool,
}

/// 全局实时运行态汇总（含主对话与子智能体）
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSessionsSummary {
    pub sampled_at: i64,
    /// 运行中的对话/线程总数（主运行数 + 子智能体运行数）
    pub total_active_threads: i64,
    /// 有活跃线程的根对话数
    pub active_conversations: i64,
    pub main_active_count: i64,
    pub subagent_active_count: i64,
    pub sessions: Vec<LiveSessionStatus>,
}

/// 请求日志筛选参数（服务端全量过滤，保证分页总数准确）
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogFilters {
    pub search: Option<String>,
    pub status: Option<String>,
    pub model: Option<String>,
    /// 精确多模型匹配（忽略大小写；非空时优先于 `model`，支持单模型精确查与同名聚合变体集合）
    #[serde(default)]
    pub models: Option<Vec<String>>,
    /// 精确多供应商匹配（带来源前缀的 `provider_id`，如 `"zc:anthropic"`）
    #[serde(default)]
    pub providers: Option<Vec<String>>,
    pub project: Option<String>,
    pub session_id: Option<String>,
    /// true = 仅保留参与跨源多 Agent 协作的会话
    #[serde(default)]
    pub collab_only: Option<bool>,
    /// 排序键：缺省 = 运行中置顶（按进入运行态先后）+ 其余按最近活动倒序；
    /// "updated" | "started" | "calls" | "errors" | "tokens" | "ttft" | "hit" | "speed" | "flow" | "cost"
    #[serde(default)]
    pub sort: Option<String>,
    /// "asc" | "desc"（缺省 desc）
    #[serde(default)]
    pub sort_dir: Option<String>,
}

/// 单源子视图（如「仅 DSH」）中跨源外挂会话的派发源溯源信息
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegationParentInfo {
    pub source: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub framework: Option<String>,
}

/// 单源父视图（如「仅 Antigravity」）中未计入统计的外部协作子会话计数
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegatedSourceCount {
    pub source: String,
    pub sessions: i64,
}

/// 请求日志分组 = 一个根会话及其子代理会话的全部请求
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestGroup {
    pub source: String,
    pub session_id: String,
    pub title: Option<String>,
    pub project: String,
    /// true = 该根会话来自 AI Bench 隔离评测（session id 带 :bench:）
    #[serde(default)]
    pub benchmark: bool,
    pub requests: Vec<RequestRow>,
    /// 参与跨源多 Agent 协作的完整有序源列表（主源在前，外部协作源在后；三态视图保持一致）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collab_sources: Vec<String>,
    /// 若本组自身是跨源被派发会话（单源子视图或父会话未入库降级态），记录派发父对话信息
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_from: Option<DelegationParentInfo>,
    /// 单源父视图中派发出去的外部源计数（只读提示，0 混入本视图统计）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegated_children: Vec<DelegatedSourceCount>,
    /// 本组派出的 DSH worker 调用失败汇总（按 worker 调用次数计，区别于模型请求报错）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_summary: Option<WorkerFailureSummary>,
    /// 本组相关（含跨源子会话及自身）的 DSH worker 单次调用结果明细，key = 带前缀 sessionId
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_runs: Vec<WorkerRunOutcome>,
    /// 主/子智能体报错类型构成（模型报错按错误类别、工具报错按工具名；预期非零退出单列；不含进程回执失败次数，避免与模型步中断重复计）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_breakdown: Option<ErrorAttributionBreakdown>,
    /// 行内红点徽标数字（后端统一口径：主模型+主工具+计入行内的子侧报错，Worker 失败不重复计）
    #[serde(default)]
    pub row_error_count: i64,
    /// 行内“非零退出”中性标记数字（仅统计当前视图内预期非零退出，不计入红点）
    #[serde(default)]
    pub row_expected_nonzero_count: i64,
}

/// 报错类型构成中的一类（模型类 key 为归一化错误类别；工具类 key 为 `tool:<工具名>`）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorTypeSlice {
    pub key: String,
    pub count: i64,
}

/// 主智能体与子智能体对称的报错类型构成（模型报错与工具报错分开，两边同口径对齐；
/// `*_expected_nonzero*` 单列预期非零退出，不进入任何 `*_errors` 字段）
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorAttributionBreakdown {
    pub main_model_errors: i64,
    pub main_tool_errors: i64,
    pub main_model_slices: Vec<ErrorTypeSlice>,
    pub main_tool_slices: Vec<ErrorTypeSlice>,
    pub main_expected_nonzero: i64,
    pub main_expected_nonzero_slices: Vec<ErrorTypeSlice>,
    pub child_model_errors: i64,
    pub child_tool_errors: i64,
    pub child_model_slices: Vec<ErrorTypeSlice>,
    pub child_tool_slices: Vec<ErrorTypeSlice>,
    pub child_expected_nonzero: i64,
    pub child_expected_nonzero_slices: Vec<ErrorTypeSlice>,
}

/// 单次 DSH worker 委派的退出结果（来自 delegate_dsh.py `metrics.jsonl` 回执或无回执死透推断）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRunOutcome {
    /// 带 `dsh:` 前缀的会话键（与 `RequestRow.session_id` 对齐）
    pub session_id: String,
    pub ok: bool,
    /// true = 有 `delegate_dsh.py` metrics 回执；false = 无回执但无 turn/end 且日志静止死透
    pub has_receipt: bool,
    pub exit_code: Option<i64>,
    /// timeout | crash | exit_error | rule_abort | no_receipt（ok=true 时为 None）
    pub failure_kind: Option<String>,
    pub error_message: Option<String>,
    pub started_at: i64,
    pub ended_at: i64,
    pub elapsed_ms: Option<i64>,
    pub preset: Option<String>,
}

/// 派出的子 worker 调用次数口径汇总（重试算新的一次调用，不混入主 Agent 自身报错）
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerFailureSummary {
    pub total_runs: i64,
    pub failed_runs: i64,
    pub timeout_count: i64,
    pub crash_count: i64,
    pub exit_error_count: i64,
    pub rule_abort_count: i64,
    pub no_receipt_count: i64,
    /// 这些子 worker 会话名下的模型 `status='error'` 请求总数（三态视图一致，不受子行是否混入当前视图影响）
    pub child_model_errors: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogTotals {
    pub requests: i64,
    pub sessions: i64,
    pub tokens: i64,
    pub errors: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogResponse {
    pub groups: Vec<RequestGroup>,
    /// 范围内根会话总数(分页单位是根会话)
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_summary: Option<LiveSessionsSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub totals: Option<RequestLogTotals>,
}

/// 单个工具的调用统计(tool_usage 表)
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStat {
    pub source: String,
    pub tool_name: String,
    pub calls: i64,
    pub errors: i64,
    pub cancelled: i64,
    pub avg_ms: Option<i64>,
    pub max_ms: Option<i64>,
}

/// 一组同类型错误(error_type + error_code 相同);空串与 null 的区分沿用了旧版口径(COALESCE 为空串)
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorGroup {
    pub error_type: String,
    pub error_code: String,
    pub count: i64,
    pub sample_message: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorStats {
    pub total: i64,
    pub completed: i64,
    pub error: i64,
    pub cancelled: i64,
    /// 用户手动取消的次数(包含在 cancelled 内)
    pub cancelled_by_user: i64,
    /// 触发过重试的请求数
    pub retried_requests: i64,
    /// 上下文超限的请求数
    pub context_exceeded: i64,
    pub groups: Vec<ErrorGroup>,
}

/// 单个模型的延迟指标(epoch ms)
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyStat {
    pub source: String,
    pub model_id: String,
    pub requests: i64,
    pub avg_ms: Option<i64>,
    pub p50_ms: Option<i64>,
    pub p95_ms: Option<i64>,
    pub ttft_p50_ms: Option<i64>,
    pub ttft_p95_ms: Option<i64>,
    /// 该模型加权生成速度(tok/s);无耗时数据时为 None
    pub tokens_per_sec: Option<f64>,
    /// 该模型解码速度(tok/s),口径同上;无配对数据时为 None
    pub decode_tokens_per_sec: Option<f64>,
}

/// 活跃热力图单元格:本地日期 + 小时 + 总 Token + 各来源拆分
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeatCell {
    /// 本地日期 YYYY-MM-DD
    pub day: String,
    /// 0=周日…6=周六
    pub dow: i64,
    /// 0-23,本地时间
    pub hour: i64,
    /// 输入 + 输出(缓存读写是输入子集,不叠加)
    pub tokens: i64,
    /// 各来源在该小时内的总 Token（仅含非零项）
    #[serde(default)]
    pub by_source: BTreeMap<String, i64>,
}

/// 月粒度趋势点;bucket 格式 "YYYY-MM"
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonthPoint {
    pub bucket: String,
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_create_tokens: i64,
    pub tokens_per_sec: Option<f64>,
    pub decode_tokens_per_sec: Option<f64>,
    pub cost: f64,
    /// 各来源在该月内的总 Token（input + output）
    #[serde(default)]
    pub by_source: BTreeMap<String, i64>,
    /// 各 Agent（来源）在该月内的完整明细：Token、费用、总速度、解码速度
    #[serde(default)]
    pub sources: BTreeMap<String, TokenCost>,
}

/// 单个来源对实时总速度的贡献。
///
/// 分子是该来源在窗口内摊分到的输出，分母是**全体来源**的忙碌墙钟并集——
/// 这样各来源分项之和恒等于总速度（并行时不会重复计算墙钟）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceRate {
    pub source: String,
    pub output_tokens: i64,
    pub input_tokens: i64,
    /// 其中缓存读（输入的子集，不叠加）
    pub cache_read_tokens: i64,
    /// 对总速度的贡献（tok/s）；分项之和 = `TokenRate::active_tokens_per_sec`
    pub tokens_per_sec: f64,
    /// 统一实时口径：该来源窗口内全部请求（含在途）归属的输出 tokens
    pub live_output_tokens: i64,
    /// 统一实时口径：该来源对 `TokenRate::live_tokens_per_sec` 的贡献（分项之和恒等于主速度）
    pub live_tokens_per_sec: f64,
    pub requests: i64,
    pub sessions: i64,
}

/// 单个来源当前在途（尚未落库）请求的纯事实统计与因果加权估算贡献。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceInFlight {
    pub source: String,
    pub requests: i64,
    /// 该来源最早一条进行中请求已持续的毫秒数
    pub oldest_ms: i64,
    /// 窗口内由该来源在途请求贡献的估算输出 tokens（不含已落库实测值）
    pub estimated_output_tokens: i64,
    /// 窗口内该来源在途估算速率贡献（tok/s），分母为含在途请求的全体忙碌并集
    pub estimated_tokens_per_sec: f64,
}

/// 实时 Token 速度：最近 `window_sec` 秒内，已完成调用的输出按「解码段与窗口的重叠
/// 比例」摊分，再除以窗口内有调用在跑的墙钟并集。采样窗口与前端刷新间隔已解耦。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenRate {
    /// 实际生效的采样窗口长度（秒）
    pub window_sec: i64,
    /// 窗口起点 / 采样时刻（epoch ms）
    pub window_from: i64,
    pub sampled_at: i64,
    /// 窗口内摊分到的 token 总量（输入 + 输出，仅作参考）
    pub tokens: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// 其中缓存读（输入的子集，不叠加）
    pub cache_read_tokens: i64,
    /// 窗口平均（总量 ÷ 窗口秒数），仅作参考
    pub tokens_per_sec: f64,
    pub output_tokens_per_sec: f64,
    /// 窗口内有调用在跑的墙钟并集（毫秒）：从 started_at 到完成，含预填充段
    pub active_ms: i64,
    /// 总速度（tok/s）= 窗口内输出 ÷ 忙碌并集秒数，与总览「总速度」同口径，
    /// 多会话并行时叠加，是顶栏纯实测主数字
    pub active_tokens_per_sec: f64,
    /// 解码速度 = Σ输出 ÷ Σ解码时长（不含预填充，不叠加并行；DSH 会话底栏同口径）
    pub decode_tokens_per_sec: f64,
    /// 平均并发 = Σ调用耗时 ÷ 忙碌并集时长；1 表示没有并行
    pub concurrency: f64,
    /// 窗口内完成的调用数 / 其中的会话数
    pub requests: i64,
    pub sessions: i64,
    /// 按来源拆分的贡献；顺序固定为 zcode → Codex → DSH → Claude → Antigravity → Hermes → MiMo。
    /// 没有调用的来源不会出现（前端按数据源范围补 0）。
    pub by_source: Vec<SourceRate>,
    /// 当前尚未落库的进行中请求总数（纯事实计数，带 10 分钟防僵死守卫）
    pub in_flight_requests: i64,
    /// 最早一条进行中请求已持续的毫秒数（纯事实）；无在途请求时为 None
    pub in_flight_oldest_ms: Option<i64>,
    /// 按来源拆分的进行中请求明细（仅含 requests > 0 的来源）
    pub in_flight_by_source: Vec<SourceInFlight>,
    /// 含在途请求的总体忙碌墙钟并集（毫秒）；无在途请求时等于 `active_ms`
    pub estimated_active_ms: i64,
    /// 因果时长加权在途估算总速度（tok/s）= (实测输出 + 在途估算输出) ÷ 含在途忙碌并集；
    /// 与 `active_tokens_per_sec`（100% 纯实测）严格分列。无在途请求时为 None。
    pub estimated_active_tokens_per_sec: Option<f64>,
    /// 窗口内纯粹由在途请求贡献的估算输出 tokens（不含已落库实测值）
    pub estimated_in_flight_output: i64,
    /// 含在途请求的平均并发；无在途请求时为 None
    pub estimated_concurrency: Option<f64>,
    /// 统一实时口径主字段：窗口内全部主/子请求（含在途）归属的输出 tokens
    pub live_output_tokens: i64,
    /// 统一实时口径：窗口内全部请求（含在途）的忙碌墙钟并集（毫秒）
    pub live_active_ms: i64,
    /// 统一实时 Token 速度（tok/s）= live_output_tokens ÷ (live_active_ms/1000)，并发叠加；
    /// 顶栏主数字、来源分项、请求日志实时吞吐统一消费这一口径
    pub live_tokens_per_sec: f64,
    /// 统一实时口径下的平均并发 = Σ窗口内活跃时长 ÷ live_active_ms
    pub live_concurrency: f64,
}

/// 单个来源在区间内的总量。**不受当前来源筛选影响**：侧栏用它横向比较各来源，
/// 切到单一来源时其余来源的数字仍然真实。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceTotal {
    pub source: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub requests: i64,
}

/// 轻量运行态快照（get_live_state）：只含实时 Token 速度与全局运行态汇总。
/// 与 get_dashboard 的完整聚合解耦，供 2 秒自适应心跳使用，不触发面板重算。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveStatePayload {
    /// 实时 Token 速度；调用方没有给窗口长度时为 None
    pub token_rate: Option<TokenRate>,
    /// 全局实时运行态汇总（含主对话与并发子智能体）
    pub live_summary: LiveSessionsSummary,
}

/// 仪表盘一次性返回的全部数据：一次 IPC、一个数据库快照，
/// 避免 13 个命令各查一遍导致同一屏里的数字来自不同时刻。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DashboardPayload {
    pub summary: Summary,
    pub trend: Vec<TrendPoint>,
    pub model_trend: Vec<ModelTrendPoint>,
    pub provider_trend: Vec<ProviderTrendPoint>,
    pub models: Vec<ModelStat>,
    pub projects: Vec<ProjectStat>,
    pub providers: Vec<ProviderStat>,
    pub tools: Vec<ToolStat>,
    pub agents: Vec<AgentStat>,
    pub errors: ErrorStats,
    pub latency: Vec<LatencyStat>,
    pub activity: Vec<HeatCell>,
    pub monthly_trend: Vec<MonthPoint>,
    /// 各数据源的可用性 / 新鲜度；某个源不可用时前端置灰并提示
    pub sources: Vec<SourceStatus>,
    /// 各来源在区间内的 Token 总量（不受筛选影响，供侧栏比较）
    pub source_totals: Vec<SourceTotal>,
    /// 聚合范围下不完整的指标（如 DSH 不提供 reasoning tokens）；
    /// 前端据此显示「仅 zcode」而不是把 0 当总数
    pub capabilities: Vec<String>,
    /// 实时 Token 速度；调用方没有给窗口长度时为 None（旧调用方兼容）
    pub token_rate: Option<TokenRate>,
    /// 上一等长周期汇总（用于 KPI 卡真实环比；范围无起点如「全部」时为 None）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_summary: Option<Summary>,
    /// 全局实时运行态汇总（供侧栏角标与请求日志复用）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_summary: Option<LiveSessionsSummary>,
}
