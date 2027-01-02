// 前后端共享的类型定义

/** 长上下文加价:单次请求输入超过阈值时,该请求全部单价乘 multiplier */
export interface LongContextPrice {
  thresholdTokens: number;
  multiplier: number;
}

/** 峰谷时段窗口:本机时区的当日分钟数,半开区间 [startMin, endMin) */
export interface PeakWindow {
  startMin: number;
  endMin: number;
}

/**
 * 单个模型的峰谷定价:windows 列出的是 kind 指定的那一类时段,另一类即当日补集。
 * kind="peak" 时 windows 是峰时段、其余为谷时段;"offPeak" 反之。
 * 挂在该模型的价格条目上:没配 peak 的模型完全不参与峰谷计算
 */
export interface PeakPricing {
  /** 峰时段单价 = 谷时价 × multiplier */
  multiplier: number;
  kind: "peak" | "offPeak";
  windows: PeakWindow[];
}

/** 单个模型的价格(每百万 token);数值币种由 currency 决定,计算时统一折成美元 */
export interface PriceEntry {
  /** 谷时段单价;峰时段 = 该价 × peakMultiplier */
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
  /** 价格数字的币种:"usd"(缺省) | "cny";费用展示币种也由价格表的币种推导 */
  currency?: string | null;
  /** 峰谷定价(缺省 = 该模型不区分峰谷,也不参与任何峰谷计算) */
  peak?: PeakPricing | null;
  /** 长上下文加价(缺省 = 不启用) */
  longContext?: LongContextPrice | null;
  /**
   * 不计价:该模型确认无法按 token 定价(本地/内网端点、按张计价的图片模型、官方停用名等)。
   * 置 true 后费用恒为 0 且不再算作「未配置价格」——不显示「未定价」徽标、不计入未定价模型计数。
   */
  exempt?: boolean | null;
}

/** modelId -> 价格;未收录的模型视为"未配置价格",费用按 0 计 */
export type PricingMap = Record<string, PriceEntry>;

/** 定价配置:模型价格表 + 峰谷时段 + 汇率(金额统一以美元存储与计算) */
export interface PricingConfig {
  /** 旧字段:展示币种现在由价格表的币种在前端推导,这里只作兼容 */
  displayCurrency: string;
  /** 1 美元折合的人民币数(手工维护) */
  usdCnyRate: number;
  models: PricingMap;
  /** 已做过一次性默认价迁移的数据源（如 "claude"） */
  seededSources?: string[];
}

export interface Summary {
  requests: number;
  sessions: number;
  inputTokens: number;
  outputTokens: number;
  reasoningTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  /** 加权生成速度(tok/s)=Σ输出tokens ÷ ΣLLM耗时(秒);无耗时数据时为 null */
  tokensPerSec: number | null;
  /** 解码速度(tok/s)=Σ输出tokens ÷ Σ解码时长(秒),解码时长=总耗时−TTFT(DeepSeek harness 口径);无配对数据时为 null */
  decodeTokensPerSec: number | null;
  cost: number;
  /** 按美元定价的模型花掉的费用(美元) */
  costUsd: number;
  /** 按人民币定价的模型花掉的费用(人民币) */
  costCny: number;
  /** 缓存节省(美元):逐请求 Σ缓存读tokens ×(实际输入价 − 实际缓存读价)/1e6 */
  cacheSavings: number;
  /** 缓存节省中按美元定价模型省下的部分(美元) */
  cacheSavingsUsd: number;
  /** 缓存节省中按人民币定价模型省下的部分(人民币) */
  cacheSavingsCny: number;
  /** 出现过但没配置单价的模型列表 */
  unpricedModels: string[];
  /** 区间内发生跨源多 Agent 协作的根会话数（仅「全部」视图非零） */
  collabSessions?: number;
  /** 区间内由跨源外挂/协作子智能体承接的请求数 */
  collabOffloadedRequests?: number;
  /** 区间内由跨源外挂/协作子智能体承接的 Token 数（input + output） */
  collabOffloadedTokens?: number;
}

/** 趋势图分桶粒度；缺省按时间范围跨度自动推导 */
export type TrendGranularity = "hour" | "day" | "week" | "month";

/** 单个系列（Agent / 模型 / 供应商）在时间桶内的统计明细 */
export interface TrendSeriesValue {
  tokens: number;
  cost: number;
  tokensPerSec: number | null;
  decodeTokensPerSec: number | null;
  /** 流速(tok/s)= 输出 tokens ÷ 请求活跃墙钟并集（含并发叠加）；无耗时数据时为 null */
  flowTokensPerSec?: number | null;
  /** 该桶内平均首字延迟(ms)；无 TTFT 数据时为 null */
  avgTtftMs: number | null;
  /** 该桶内缓存命中率(0–100 百分比)；总 prompt 为 0 时为 null */
  cacheHitRate?: number | null;
  /** 原始加权速度累计量，供前端日→周/月即时归并（零后端请求） */
  speedOutputTokens?: number;
  speedDurationMs?: number;
  decodeOutputTokens?: number;
  decodeDurationMs?: number;
  /** 原始流速累计量，供前端日→周/月即时归并与模型同名聚合后重新加权 */
  flowOutputTokens?: number;
  flowActiveMs?: number;
  /** 原始首字累计量，供前端日→周/月即时归并后重新加权平均 */
  ttftSumMs?: number;
  ttftCount?: number;
  /** 原始缓存读与总 prompt 累计量，供前端日→周/月即时归并及模型同名聚合后重新加权计算命中率 */
  cacheReadTokens?: number;
  promptTokens?: number;
}

export interface TrendPoint {
  /** 分桶键：小时 "YYYY-MM-DDTHH:00:00"、日 "YYYY-MM-DD"、周 "WYYYY-MM-DD"、月 "YYYY-MM" */
  bucket: string;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  /** 该桶内加权生成速度(tok/s);无耗时数据时为 null */
  tokensPerSec: number | null;
  /** 该桶内解码速度(tok/s),口径同上;无配对数据时为 null */
  decodeTokensPerSec: number | null;
  cost: number;
  /** 各来源在该桶内的总 Token（input + output），用于按占比融合着色 */
  bySource?: Record<string, number>;
  /** 各 Agent（来源）在该桶内的明细：Token、费用、总速度与解码速度 */
  sources?: Record<string, TrendSeriesValue>;
  /** 原始加权速度累计量，供前端日→周/月即时归并 */
  speedOutputTokens?: number;
  speedDurationMs?: number;
  decodeOutputTokens?: number;
  decodeDurationMs?: number;
}

/** 按模型拆分的趋势点;models 覆盖该桶内出现过的所有模型 */
export interface ModelTrendPoint {
  bucket: string;
  /** modelId -> 该桶内总 token(input+output+缓存)、费用与生成速度 */
  models: Record<string, TrendSeriesValue>;
}

/** 按供应商拆分的趋势点;键为 provider_id,展示名由前端映射 */
export interface ProviderTrendPoint {
  bucket: string;
  /** providerId -> 该桶内总 token(input+output+缓存)、费用与生成速度 */
  providers: Record<string, TrendSeriesValue>;
}

export interface ModelStat {
  /** "zcode" / "dsh"；全部范围下同一模型可能两行（速率/分位数不混算） */
  source: string;
  modelId: string;
  requests: number;
  sessions: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  /** 该模型加权生成速度(tok/s);无耗时数据时为 null */
  tokensPerSec: number | null;
  /** 该模型解码速度(tok/s),口径同上;无配对数据时为 null */
  decodeTokensPerSec: number | null;
  /** 该模型平均首 token 延迟(ms);无 TTFT 数据时为 null */
  avgTtftMs: number | null;
  cost: number;
  /** 该模型价格条目的币种("cny"/"usd";缺省 null 按美元)。费用列据此显示符号,与「模型单价」逐行单位一致 */
  currency?: string | null;
  priced: boolean;
  /** 该时间范围内 status='error' 的请求数(含被主统计过滤掉的非 completed 行);0 时前端显示 "—" */
  errors: number;
  speedOutputTokens?: number;
  speedDurationMs?: number;
  decodeOutputTokens?: number;
  decodeDurationMs?: number;
  ttftSumMs?: number;
  ttftCount?: number;
}

export interface ProjectStat {
  directory: string;
  name: string;
  requests: number;
  sessions: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  totalTokens: number;
  /** 该目录加权生成速度(tok/s);无耗时数据时为 null */
  tokensPerSec: number | null;
  /** 该目录解码速度(tok/s),口径同上;无配对数据时为 null */
  decodeTokensPerSec: number | null;
  /** 该目录平均首 token 延迟(ms);无 TTFT 数据时为 null */
  avgTtftMs: number | null;
  cost: number;
  /** 该目录下按美元定价的模型费用(美元) */
  costUsd: number;
  /** 该目录下按人民币定价的模型费用(人民币)。目录可能混用两种定价,两侧各自是真实金额 */
  costCny: number;
  /** 该时间范围内 status='error' 的请求数(含被主统计过滤掉的非 completed 行);0 时前端显示 "—" */
  errors: number;
  /** 各来源在该项目下的总 Token（input + output） */
  bySource?: Record<string, number>;
  /** 各原始模型在该项目下的总 Token（input + output） */
  byModel?: Record<string, number>;
}

/** 供应商下单个模型的明细(前端展开行用) */
export interface ProviderModelStat {
  modelId: string;
  requests: number;
  sessions: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  totalTokens: number;
  /** 该模型在该供应商下的加权生成速度(tok/s);无耗时数据时为 null */
  tokensPerSec: number | null;
  /** 该模型在该供应商下的解码速度(tok/s),口径同上;无配对数据时为 null */
  decodeTokensPerSec: number | null;
  /** 该模型在该供应商下的平均首 token 延迟(ms);无 TTFT 数据时为 null */
  avgTtftMs: number | null;
  cost: number;
  /** 该模型价格条目的币种;缺省 null 按美元。费用列符号与「模型单价」一致 */
  currency?: string | null;
  /** 该模型是否配置了单价;false 时展开行也显示「未配置价格」 */
  priced: boolean;
  /** 该供应商下该模型的错误请求数 */
  errors: number;
  speedOutputTokens?: number;
  speedDurationMs?: number;
  decodeOutputTokens?: number;
  decodeDurationMs?: number;
  ttftSumMs?: number;
  ttftCount?: number;
}

/** 按供应商(provider_id)汇总的统计;name 来自 zcode 配置文件,未收录时等于 providerId */
export interface ProviderStat {
  source: string;
  providerId: string;
  name: string;
  requests: number;
  sessions: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  totalTokens: number;
  /** 该供应商加权生成速度(tok/s);无耗时数据时为 null */
  tokensPerSec: number | null;
  /** 该供应商解码速度(tok/s),口径同上;无配对数据时为 null */
  decodeTokensPerSec: number | null;
  /** 该供应商平均首 token 延迟(ms);无 TTFT 数据时为 null */
  avgTtftMs: number | null;
  cost: number;
  /** 该供应商下按美元定价的模型费用(美元) */
  costUsd: number;
  /** 该供应商下按人民币定价的模型费用(人民币);同一供应商可能混用两种定价 */
  costCny: number;
  /** 该时间范围内 status='error' 的请求数(含被主统计过滤掉的非 completed 行) */
  errors: number;
  /** 该供应商下各模型的明细,按总 tokens 降序 */
  models: ProviderModelStat[];
  speedOutputTokens?: number;
  speedDurationMs?: number;
  decodeOutputTokens?: number;
  decodeDurationMs?: number;
  ttftSumMs?: number;
  ttftCount?: number;
}

/** 单次请求步骤内的工具调用汇总 */
export interface StepToolSummary {
  name: string;
  count: number;
  errors: number;
  cancelled: number;
  maxMs: number | null;
}

export interface RequestRow {
  source: string;
  /** model_usage.id 在 zcode 库里是 TEXT(如 usage_model_xxx) */
  id: string;
  /** 该条请求在所属根会话（完整无筛选历史，按 startedAt ASC, id ASC）中的真实 1-based 步骤序号 */
  seq?: number;
  /** 该请求实际所属会话 id（含前缀；子智能体行与组头 sessionId 不同） */
  sessionId?: string;
  startedAt: number;
  modelId: string;
  agent: string | null;
  status: string;
  durationMs: number | null;
  timeToFirstTokenMs: number | null;
  inputTokens: number;
  outputTokens: number;
  reasoningTokens?: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  /** 该次请求的生成速度 = 输出tokens ÷ 耗时(秒);无耗时数据时为 null */
  tokensPerSec: number | null;
  /** 该次请求的解码速度 = 输出tokens ÷ (耗时−TTFT)(秒);TTFT 缺失或差值 ≤0 时为 null */
  decodeTokensPerSec: number | null;
  cost: number;
  project: string;
  title: string | null;
  /** session.task_type;'subagent_child' = 该行来自子代理会话(zcode-Explore 等) */
  taskType?: string | null;
  /** 该行对应的 API 调用次数（逐请求源为 1；Hermes 按小时摊分桶可 >1） */
  callCount?: number;
  /** 该行模型价格条目的币种("cny"/"usd";缺省 null 按美元)。费用列据此显示符号,与「模型单价」一致 */
  currency?: string | null;
  retryCount?: number;
  cancelledByUser?: boolean;
  contextExceeded?: boolean;
  errorType?: string | null;
  errorCode?: string | null;
  errorMessage?: string | null;
  tools?: StepToolSummary[];
  /** 跨源委托角色（如 dsh-worker:voice-act） */
  delegationRole?: string | null;
  /** 跨源委托任务摘要标题（如 [worker:voice-act·项目]） */
  delegationLabel?: string | null;
  /** 是否属于 AI Bench（benchmark）隔离评测调用 */
  benchmark: boolean;
}

/** 单个运行中子智能体的实时阶段详情 */
export interface LiveSubagentStatus {
  sessionId: string;
  /** 子智能体真实执行源（跨源协作时与主对话 source 不同） */
  source?: string;
  agent: string | null;
  phase: "generating" | "tool" | "thinking" | "grace";
  toolName: string | null;
  liveTps: number;
  elapsedMs: number;
}

/** 单个活跃根会话及其并发子智能体实时吞吐状态 */
export interface LiveSessionStatus {
  rootSessionId: string;
  source: string;
  /** 此刻正在活跃的参与源列表（主对话或跨源子智能体活跃时均包含） */
  participantSources?: string[];
  mainRunning: boolean;
  /** 当前运行中的子智能体总数（含正在吐字、执行工具、思考等待与宽限期，按会话去重） */
  activeSubagents: number;
  /** 其中此刻正在 LLM 流式生成（吐字在途）的子智能体数 */
  generatingSubagents: number;
  activeSubagentIds: string[];
  /** 主对话当前阶段 */
  mainPhase: "generating" | "tool" | "thinking" | "waiting_subagents" | "grace" | "idle";
  /** 主对话当前正在执行的工具名（若有） */
  mainToolName: string | null;
  /** 各运行中子智能体的实时阶段与吞吐明细 */
  subagents: LiveSubagentStatus[];
  /** 该主对话聚合实时吞吐（tok/s，含所有并发运行中子智能体） */
  liveTps: number;
  /** 各运行中子智能体会话自身的实时吞吐（key = child sessionId） */
  subagentTps: Record<string, number>;
  oldestMs: number;
  /** true 表示仅靠 L2 工具执行间隙宽限期维系 */
  isGrace: boolean;
}

/** 全局实时运行态汇总（含主对话与子智能体） */
export interface LiveSessionsSummary {
  sampledAt: number;
  totalActiveThreads: number;
  activeConversations: number;
  mainActiveCount: number;
  subagentActiveCount: number;
  sessions: LiveSessionStatus[];
}

/** 轻量运行态快照（get_live_state）：实时 Token 速度 + 全局运行态汇总 */
export interface LiveStatePayload {
  tokenRate: TokenRate | null;
  liveSummary: LiveSessionsSummary;
}

/** 请求日志服务端筛选参数 */
export interface RequestLogFilters {
  search?: string;
  status?: "all" | "running" | "completed" | "error" | "cancelled";
  /** 模糊子串匹配（向后兼容） */
  model?: string;
  /** 精确多模型匹配（忽略大小写，非空时优先于 model；用于原始单模型与同名聚合变体集合） */
  models?: string[];
  /** 精确多供应商匹配（带来源前缀的 providerId，如 "zc:anthropic"） */
  providers?: string[];
  project?: string;
  sessionId?: string;
  /** true = 仅显示参与跨源多 Agent 协作的会话 */
  collabOnly?: boolean;
  /** 列头排序键；缺省 = 运行中置顶（按进入运行态先后）+ 其余按最近活动倒序 */
  sort?: RequestLogSortKey;
  /** 缺省 desc */
  sortDir?: "asc" | "desc";
}

/** 请求日志列头排序键：对话 = 最后更新时间、时间 = 开始时间，其余为各指标列 */
export type RequestLogSortKey =
  | "updated"
  | "started"
  | "calls"
  | "errors"
  | "tokens"
  | "ttft"
  | "hit"
  | "speed"
  | "flow"
  | "cost";

/** 单源子视图中跨源被派发会话的派发源信息 */
export interface DelegationParentInfo {
  source: string;
  sessionId: string;
  title?: string | null;
  role?: string | null;
  framework?: string | null;
}

/** 单源父视图中未计入统计的外部协作源会话计数 */
export interface DelegatedSourceCount {
  source: string;
  sessions: number;
}

/** 请求日志的一个分组 = 一个根会话(主会话)及其子代理会话的全部请求 */
export interface RequestGroup {
  source: string;
  sessionId: string;
  title: string | null;
  project: string;
  requests: RequestRow[];
  /** 参与跨源多 Agent 协作的完整有序源列表（主源在前，外挂源在后；三态视图一致） */
  collabSources?: string[];
  /** 单源子视图或降级独立态下的派发父对话溯源信息 */
  delegatedFrom?: DelegationParentInfo | null;
  /** 单源父视图中未计入本视图统计的外部协作源计数 */
  delegatedChildren?: DelegatedSourceCount[];
  /** 该根会话属于 AI Bench（benchmark）隔离评测调用 */
  benchmark: boolean;
  /** 派出的子 worker 调用失败汇总（按外层进程退出回执计调用次数，与主 Agent 模型报错分开） */
  workerSummary?: WorkerFailureSummary | null;
  /** 本组相关 DSH worker 单次调用结果（含跨源子会话与组自身），按 sessionId 匹配子任务 */
  workerRuns?: WorkerRunOutcome[];
  /** 主/子智能体对称的报错类型构成（模型按错误类别、工具按工具名；与进程回执失败分开） */
  errorBreakdown?: ErrorAttributionBreakdown | null;
  /** 行内错误徽标数字（后端统一口径，含工具报错且不重复计 Worker 失败） */
  rowErrorCount: number;
  /** 行内“非零退出”中性标记数字（预期非零退出，不计入红点） */
  rowExpectedNonzeroCount: number;
}

export interface ErrorTypeSlice {
  /** 模型类为归一化错误类别键；工具类为 `tool:<工具名>` */
  key: string;
  count: number;
}

export interface ErrorAttributionBreakdown {
  mainModelErrors: number;
  mainToolErrors: number;
  mainModelSlices: ErrorTypeSlice[];
  mainToolSlices: ErrorTypeSlice[];
  mainExpectedNonzero: number;
  mainExpectedNonzeroSlices: ErrorTypeSlice[];
  childModelErrors: number;
  childToolErrors: number;
  childModelSlices: ErrorTypeSlice[];
  childToolSlices: ErrorTypeSlice[];
  childExpectedNonzero: number;
  childExpectedNonzeroSlices: ErrorTypeSlice[];
}

/** 单次 DSH worker 委派的退出结果（来自 metrics.jsonl 回执或无回执死透推断） */
export interface WorkerRunOutcome {
  /** 带 `dsh:` 前缀的会话键（与 RequestRow.sessionId 对齐） */
  sessionId: string;
  ok: boolean;
  /** true = delegate_dsh.py metrics.jsonl 回执；false = 无回执但无 turn/end 且日志静止超 10 分钟 */
  hasReceipt: boolean;
  exitCode: number | null;
  /** timeout | crash | exit_error | rule_abort | no_receipt */
  failureKind: string | null;
  errorMessage: string | null;
  startedAt: number;
  endedAt: number;
  elapsedMs: number | null;
  preset: string | null;
}

/** 派出的子 worker 调用次数口径汇总 */
export interface WorkerFailureSummary {
  totalRuns: number;
  failedRuns: number;
  timeoutCount: number;
  crashCount: number;
  exitErrorCount: number;
  ruleAbortCount: number;
  noReceiptCount: number;
  /** 子 worker 会话的模型请求报错总数（三态视图一致） */
  childModelErrors: number;
}

export interface RequestLogTotals {
  requests: number;
  sessions: number;
  tokens: number;
  errors: number;
}

export interface RequestLogResponse {
  /** 本页的会话分组,按活跃运行中优先 + 最近活动倒序 */
  groups: RequestGroup[];
  /** 范围内根会话总数(分页单位是根会话) */
  total: number;
  page: number;
  pageSize: number;
  liveSummary?: LiveSessionsSummary | null;
  /** 当前筛选条件下的全量汇总（跨全部页，供请求日志顶部汇总行展示） */
  totals?: RequestLogTotals | null;
}

/** 数据源：zcode / Codex / DSH / Claude Code / Antigravity / Hermes / MiMo / Others；"all" 是查询范围而不是一个源 */
export type SourceId = "zcode" | "codex" | "dsh" | "claude" | "antigravity" | "hermes" | "mimo" | "others";
export type SourceFilter = "all" | SourceId;

/**
 * 全局数据范围：与「数据源」筛选正交。
 * - all：日常原生调用 + benchmark 隔离评测调用合并展示（原生源的日常总量含 benchmark）
 * - benchmark：只看 AI Bench 隔离评测调用
 * - native：只看日常原生调用（排除 benchmark）
 */
export type DataScope = "all" | "benchmark" | "native";

/** 各数据源的可用性 / 新鲜度 */
export interface SourceStatus {
  id: SourceId;
  label: string;
  available: boolean;
  /** 索引最后更新时间(epoch ms)；zcode 是实时库，固定 0 */
  indexedAt: number;
  error: string | null;
}

/**
 * 单个来源对实时总速度的贡献。
 *
 * 分子是该来源在窗口内摊分到的输出，分母是**全体来源**的忙碌墙钟并集；
 * 因此各来源分项之和恒等于总速度（并行时不会重复计算墙钟）。
 */
export interface SourceRate {
  source: string;
  outputTokens: number;
  inputTokens: number;
  /** 其中缓存读（输入的子集，不叠加） */
  cacheReadTokens: number;
  /** 对总速度的贡献（tok/s）；分项之和 = TokenRate.activeTokensPerSec */
  tokensPerSec: number;
  /** 统一实时口径：该来源窗口内全部请求（含在途）归属的输出 tokens */
  liveOutputTokens: number;
  /** 统一实时口径：对 TokenRate.liveTokensPerSec 的贡献，分项之和恒等于主速度 */
  liveTokensPerSec: number;
  requests: number;
  sessions: number;
}

/** 实时速度采样窗口模式：自动（按近 15m p90 量化阶梯）或固定秒数 */
export type RateWindowMode = "auto" | 30 | 60 | 120 | 300;

/** 单个来源当前在途（尚未落库）请求的纯事实统计与因果加权估算贡献 */
export interface SourceInFlight {
  source: string;
  requests: number;
  oldestMs: number;
  estimatedOutputTokens: number;
  estimatedTokensPerSec: number;
}

/**
 * 实时 Token 速度：最近 windowSec 秒内，已完成调用的输出按「解码段与窗口的重叠比例」
 * 摊分，再除以窗口内有调用在跑的墙钟并集。采样窗口与前端刷新间隔已解耦。
 */
export interface TokenRate {
  windowSec: number;
  /** 窗口起点 / 采样时刻（epoch ms） */
  windowFrom: number;
  sampledAt: number;
  /** 窗口内摊分到的 token 总量（输入 + 输出，仅作参考） */
  tokens: number;
  inputTokens: number;
  outputTokens: number;
  /** 其中缓存读（输入的子集，不叠加） */
  cacheReadTokens: number;
  /** 窗口平均（总量 ÷ 窗口秒数），仅作参考 */
  tokensPerSec: number;
  outputTokensPerSec: number;
  /** 窗口内有调用在跑的墙钟并集（毫秒）：从 started_at 到完成，含预填充段 */
  activeMs: number;
  /** 总速度（tok/s）= 窗口内输出 ÷ 忙碌并集秒数；多会话并行时叠加，是顶栏纯实测主数字 */
  activeTokensPerSec: number;
  /** 解码速度 = Σ输出 ÷ Σ解码时长（不含预填充，不叠加并行；DSH 会话底栏同口径） */
  decodeTokensPerSec: number;
  /** 平均并发 = Σ调用耗时 ÷ 忙碌并集时长；1 表示没有并行 */
  concurrency: number;
  /** 窗口内完成的调用数 / 其中的会话数 */
  requests: number;
  sessions: number;
  /** 按来源拆分的贡献；无调用的来源不出现 */
  bySource: SourceRate[];
  /** 当前尚未落库的进行中请求总数（纯事实计数，含 10 分钟防僵死守卫） */
  inFlightRequests: number;
  /** 最早一条进行中请求已持续的毫秒数（纯事实）；无在途请求时为 null */
  inFlightOldestMs: number | null;
  /** 按来源拆分的进行中请求明细 */
  inFlightBySource: SourceInFlight[];
  /** 含在途请求的总体忙碌墙钟并集（毫秒） */
  estimatedActiveMs: number;
  /** 因果时长加权在途估算总速度（tok/s）；与 activeTokensPerSec 严格分列 */
  estimatedActiveTokensPerSec: number | null;
  /** 窗口内纯粹由在途请求贡献的估算输出 tokens */
  estimatedInFlightOutput: number;
  /** 含在途请求的平均并发 */
  estimatedConcurrency: number | null;
  /** 统一实时口径：窗口内全部主/子请求（含在途）归属的输出 tokens */
  liveOutputTokens: number;
  /** 统一实时口径：窗口内全部请求（含在途）的忙碌墙钟并集（毫秒） */
  liveActiveMs: number;
  /** 统一实时 Token 速度（tok/s）= liveOutputTokens ÷ (liveActiveMs/1000)，并发叠加 */
  liveTokensPerSec: number;
  /** 统一实时口径下的平均并发 */
  liveConcurrency: number;
}

/** 单个来源在区间内的总量。不受当前来源筛选影响：侧栏用它横向比较各来源 */
export interface SourceTotal {
  source: string;
  inputTokens: number;
  outputTokens: number;
  requests: number;
}

/** Others 同表页签筛选参数（方案 03） */
export interface OthersBurstFilters {
  client?: string;
  errorsOnly?: boolean;
  search?: string;
  model?: string;
  models?: string[];
  providers?: string[];
  sort?: RequestLogSortKey;
  sortDir?: "asc" | "desc";
}

/** Others 波次/调用方内按模型拆分的完整指标（供 F1 悬停卡矩阵复用） */
export interface OthersModelStats {
  modelId: string;
  calls: number;
  errors: number;
  running: number;
  cancelled: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  costUsd: number;
  costCny: number;
  totalDurationMs: number;
  flowActiveMs: number;
  concurrency: number | null;
  avgTtftMs: number | null;
  ttftSumMs: number;
  ttftCount: number;
  tokensPerSec: number | null;
  decodeTokensPerSec: number | null;
  flowTokensPerSec: number | null;
  /** 其中 token 用量未知（如豆包无 token 账本）的调用数 */
  unknownCalls?: number;
}

/** Others 各调用方在当前范围内的汇总与近 60 分钟脉冲刻度 */
export interface OthersClientSummary {
  client: string;
  calls: number;
  errors: number;
  running: number;
  cancelled: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  costUsd: number;
  costCny: number;
  totalDurationMs: number;
  flowActiveMs: number;
  concurrency: number | null;
  avgTtftMs: number | null;
  ttftSumMs: number;
  ttftCount: number;
  tokensPerSec: number | null;
  decodeTokensPerSec: number | null;
  flowTokensPerSec: number | null;
  primaryCurrency: string | null;
  lastCallAt: number | null;
  /** 近 60 分钟 12 格脉冲计数（每格 5 分钟，index 11 最新） */
  ticks60m: number[];
  models: OthersModelStats[];
  /** 其中 token 用量未知（如豆包无 token 账本）的调用数 */
  unknownCalls?: number;
}

/** Others 请求日志波次行（SayIt 智能助手会话，或静默 >5 分钟自然波次） */
export interface OthersBurst {
  id: string;
  client: string;
  kind: "session" | "burst";
  sessionId: string | null;
  title: string;
  startedAt: number;
  lastStartedAt: number;
  endedAt: number;
  calls: number;
  errors: number;
  running: number;
  cancelled: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  reasoningTokens: number;
  cost: number;
  costUsd: number;
  costCny: number;
  currency: string | null;
  totalDurationMs: number;
  flowActiveMs: number;
  concurrency: number | null;
  avgTtftMs: number | null;
  ttftSumMs: number;
  ttftCount: number;
  tokensPerSec: number | null;
  decodeTokensPerSec: number | null;
  flowTokensPerSec: number | null;
  cacheHitRate: number | null;
  primaryModel: string;
  models: OthersModelStats[];
  sparkline: number[];
  /** 该行是否属于 AI Bench（benchmark）隔离评测调用 */
  benchmark?: boolean;
  /** 其中 token 用量未知（如豆包无 token 账本）的调用数 */
  unknownCalls?: number;
}

export interface OthersBurstsPayload {
  bursts: OthersBurst[];
  total: number;
  page: number;
  pageSize: number;
  totalCalls: number;
  totalErrors: number;
  /** 当前筛选条件下的外部调用汇总（跨全部页，供请求日志顶部汇总行展示） */
  filteredCalls: number;
  filteredTokens: number;
  filteredErrors: number;
  running: number;
  lastCallAt: number | null;
  lastClient: string | null;
  ticks60m: number[];
  clients: OthersClientSummary[];
}

export interface OthersClientTicks {
  client: string;
  calls60m: number;
  ticks60m: number[];
}

export interface OthersSummaryPayload {
  totalCalls: number;
  totalErrors: number;
  running: number;
  lastCallAt: number | null;
  lastClient: string | null;
  ticks60m: number[];
  clientTicks60m: OthersClientTicks[];
}

/** Others 波次展开后的单条调用 */
export interface OthersCall {
  id: string;
  client: string;
  sessionId: string;
  startedAt: number;
  completedAt: number | null;
  durationMs: number | null;
  ttftMs: number | null;
  model: string;
  status: string;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  reasoningTokens: number;
  cost: number;
  costUsd: number;
  costCny: number;
  currency: string | null;
  tokensPerSec: number | null;
  decodeTokensPerSec: number | null;
  cacheHitRate: number | null;
  errorType: string | null;
  errorCode: string | null;
  errorMessage: string | null;
  tools?: StepToolSummary[];
  /** 该调用是否属于 AI Bench（benchmark）隔离评测调用 */
  benchmark?: boolean;
  /** token 用量未知（如豆包无 token 账本），展示时不应按 0 处理 */
  tokensUnknown?: boolean;
}

/** 一次刷新返回的全部面板数据(后端 get_dashboard 合并命令,同一数据库快照) */
export interface DashboardPayload {
  summary: Summary;
  trend: TrendPoint[];
  modelTrend: ModelTrendPoint[];
  providerTrend: ProviderTrendPoint[];
  models: ModelStat[];
  projects: ProjectStat[];
  providers: ProviderStat[];
  tools: ToolStat[];
  agents: AgentStat[];
  errors: ErrorStats;
  latency: LatencyStat[];
  activity: HeatCell[];
  monthlyTrend: MonthPoint[];
  /** 各数据源状态；某源不可用时前端置灰并提示 */
  sources: SourceStatus[];
  /** 各来源在区间内的 Token 总量（不受筛选影响） */
  sourceTotals: SourceTotal[];
  /** 聚合范围下不完整的指标（如 DSH 不提供 reasoning tokens） */
  capabilities: string[];
  /** 实时 Token 速度；调用方没给窗口长度时为 null */
  tokenRate?: TokenRate | null;
  /** 上一等长周期汇总（用于 KPI 卡真实环比；无起点范围如「全部」时为 null） */
  previousSummary?: Summary | null;
  /** 全局实时运行态汇总（含主对话与并发子智能体） */
  liveSummary?: LiveSessionsSummary | null;
}

/** 单个工具的调用统计(tool_usage 表) */
export interface ToolStat {
  source: string;
  toolName: string;
  calls: number;
  errors: number;
  cancelled: number;
  avgMs: number | null;
  maxMs: number | null;
}

/** 按代理(agent 列)汇总的统计;agent 为 null 表示该行未记录代理 */
export interface AgentStat {
  source: string;
  agent: string | null;
  requests: number;
  sessions: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  /** 该代理加权生成速度(tok/s);无耗时数据时为 null */
  tokensPerSec: number | null;
  /** 该代理解码速度(tok/s),口径同上;无配对数据时为 null */
  decodeTokensPerSec: number | null;
  /** 该代理平均首 token 延迟(ms);无 TTFT 数据时为 null */
  avgTtftMs: number | null;
  /** 该时间范围内 status='error' 的请求数;0 时前端显示 "-" */
  errors: number;
}

/** 一组同类型错误(error_type + error_code 相同) */
export interface ErrorGroup {
  errorType: string | null;
  errorCode: string | null;
  count: number;
  sampleMessage: string | null;
  sources?: string[];
  models?: string[];
  lastSeenAt?: number | null;
}

export interface ErrorStats {
  total: number;
  completed: number;
  error: number;
  cancelled: number;
  /** 用户手动取消的次数(包含在 cancelled 内) */
  cancelledByUser: number;
  /** 触发过重试的请求数 */
  retriedRequests: number;
  /** 上下文超限的请求数 */
  contextExceeded: number;
  groups: ErrorGroup[];
}

/** 单个模型的延迟指标(epoch ms) */
export interface LatencyStat {
  source: string;
  modelId: string;
  requests: number;
  avgMs: number | null;
  p50Ms: number | null;
  p95Ms: number | null;
  ttftP50Ms: number | null;
  ttftP95Ms: number | null;
  /** 该模型加权生成速度(tok/s);无耗时数据时为 null */
  tokensPerSec: number | null;
  /** 该模型解码速度(tok/s),口径同上;无配对数据时为 null */
  decodeTokensPerSec: number | null;
}

/** 活跃热力图单元格:本地日期 + 小时 + 总 Token + 各来源拆分 */
export interface HeatCell {
  /** 本地日期 YYYY-MM-DD */
  day: string;
  /** 0=周日…6=周六 */
  dow: number;
  /** 0-23,本地时间 */
  hour: number;
  /** 输入 + 输出(缓存读写是输入子集,不叠加) */
  tokens: number;
  /** 各来源在该小时内的总 Token（仅含非零项） */
  bySource?: Record<string, number>;
}

/** 月粒度趋势点;bucket 格式 "YYYY-MM" */
export interface MonthPoint {
  bucket: string;
  requests: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreateTokens: number;
  tokensPerSec: number | null;
  decodeTokensPerSec: number | null;
  cost: number;
  /** 各来源在该月内的总 Token（input + output） */
  bySource?: Record<string, number>;
  /** 各 Agent（来源）在该月内的明细：Token、费用、总速度与解码速度 */
  sources?: Record<string, TrendSeriesValue>;
}

/** Windows 开机自启动实时状态（直接源自系统注册表 Run + StartupApproved\Run） */
export interface AutostartStatus {
  supported: boolean;
  devMode: boolean;
  enabled: boolean;
  disabledBySystem: boolean;
  silent: boolean;
  registeredPath: string | null;
}

