# Agents Dashboard

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Version](https://img.shields.io/badge/version-0.6.9-blue.svg)](package.json)
[![Tauri](https://img.shields.io/badge/Tauri-2-24C8DB.svg)](https://v2.tauri.app/)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#安装与运行)

Agents Dashboard 是一个本地优先的多 AI 编码代理用量与实时监控看板：把你本机上 7 个主流 AI 编程代理的每一次模型调用、工具调用、实时并发吞吐与费用摊开来看清楚——正在跑几个任务、用了多少 token、花在哪、缓存命中率如何、哪里在产生高额未命中成本。所有源数据均只读访问、不上传，退出或隐藏到托盘后零后台活动。

> **同时接入 7 个本机数据源**：`zcode`、`Codex`、`DSH`、`Claude Code`、`Antigravity`、`Hermes`、`MiMo`。每个来源绑定固定身份色，左侧侧栏实时汇总各源区间 Token 与活跃呼吸灯，点击任意来源即可全局切换主题强调色与统计范围。

## 界面预览

> 以下截图使用本机真实数据，按应用**默认窗口尺寸（`1112 × 790`）**渲染（请求日志中的对话标题已做脱敏处理）。

### 总览

洞察摘要条（多源用量占比、最活跃模型、缓存命中率、双币种费用与缓存节省、未定价快捷入口）+ 4 张主指标卡（带真实上一等长周期环比与迷你折线，支持展开 4 张次指标卡）+ Agent 用量趋势（Canvas OKLab 七色流体融合堆叠柱，支持日/周/月即时归并与 Token / 费用 / 总速度 / 解码速度切换）。

![总览（深色）](docs/images/overview.png)

<details>
<summary>展开浅色主题预览（1112 × 790）</summary>

![总览（浅色）](docs/images/overview-light.png)

</details>

### 请求日志（实时监控）

按根会话分组的实时请求明细：顶栏显示正在运行的对话与并发子智能体总数（`主 / 子`），支持搜索与 `全部 | 运行中` 胶囊切换。运行中的对话标题带 90° 垂直等宽扫光（移速由包含并发子智能体的实时 `tok/s` 驱动）与呼吸圆点，并发子智能体以紧凑 `⑂N` 徽章标注；刷新产生增量时，`速度` 列飞出 `+Δtoken` 左移淡入 `Tokens` 列并触发密码锁式向下翻滚计数。展开子行展示真实工具调用摘要（如 `read_file ×4 · grep_search ×2`）、子智能体标题、思考占比与重试状态；`首字` 列保留紧凑首字延迟，悬停 `首字` 或 `速度` 查看完整端到端耗时与解码瀑布。

![请求日志](docs/images/request-log.png)

### 用量明细

支持 `按模型 / 按供应商 / 按项目` 三种视角，并提供 `不聚合 | 聚合模型`、`不聚合 | 聚合Agent` 跨来源合并模式；点击任意模型、项目或错误徽标可下钻到对应筛选的请求日志，点击 `未定价` 直达单价配置。

![用量明细](docs/images/breakdown.png)

### 模型趋势与上下文构成

按模型 / 供应商的堆叠柱状图与长尾明细（支持原始/聚合与日/周/月即时切换）；上下文构成双环图将 prompt 拆分为互斥的「缓存读 / 未命中输入 / 缓存写 / 输出」及工具调用分类。

![模型趋势与上下文构成](docs/images/models.png)

### 活跃时段与未命中成本排行

活跃时段支持单日 24 小时柱状图、多日日期×小时多源融合热力图（P90 自适应色阶 + 逐日分布条 + `7 → 30 → +30` 分步展开）以及长区间「按天 / 按小时」切换；未命中成本排行按真实未命中输入量排序并给出可执行优化建议，点击项目/模型行可下钻至请求日志。

![活跃时段与未命中成本排行](docs/images/activity.png)

### 健康与性能

包含「错误与取消」（按错误类型分组、展示来源/模型归属，点击展开完整错误栈）、「模型延迟」（紧凑可排序表，支持搜索与 TOP 15 展开）与「工具调用统计」（支持搜索、`仅看异常`、`按来源 | 同名聚合` 分段切换与列头排序）。

![健康与性能](docs/images/health.png)

### 设置与计费规则

**总览模块**：支持拖动排序，也可通过右侧眼睛图标一键切换展示或隐藏（默认展示洞察摘要、核心指标与 Agent 用量趋势，其余 6 个模块按需开启）。

![总览模块设置](docs/images/settings.png)

**模型单价**：支持「当前范围 / 全部模型」分段切换、搜索与「仅看未定价」筛选；逐模型维护币种（`$` / `¥`）、四项单价、峰谷倍率（`峰 | 谷` 时段定义）与长上下文加价；对本地模型或按张计价模型可开启「不计价」免除未定价提醒。

![模型单价](docs/images/pricing.png)

## 核心特性

- **7 大本地数据源聚合**：统一接入 `zcode`、`Codex`、`DSH`、`Claude Code`、`Antigravity`、`Hermes`、`MiMo`，每源独立固定身份色，切换来源时全局强调色同步联动。
- **内存按源分区分析引擎**：启动加载后在内存中按数据源分区聚合，全量 40 万+ 请求下切换范围、日/周/月粒度与请求日志分页均可毫秒级响应。
- **侧栏 02 仪表外壳与时间范围**：200px / 56px 可折叠导航栏、各来源区间总 Token 实时对比、0 用量来源自动折叠；支持今天 / 昨天 / 24 小时滚动窗口 / 近两天 / 本周 / 近 7 天 / 本月 / 近 30 天 / 全部 / 自定义日历区间。
- **顶栏实时 Token 速度环**：三段闭环描边进度环（0→92% 匀速 / 在途渐近 / 到达 120ms 闭合），采样窗口（自动 / 30s / 1m / 2m / 5m）与刷新周期彻底解耦，可选叠加因果加权「含在途估算」，悬停展示分来源堆叠条与四列指标带。
- **请求日志实时监控**：双通道刷新（列表定时同步 + 运行态轻量心跳）、并发子智能体实时吞吐汇总、垂直等宽速度扫光、`+Δtoken` 左飞衔接密码锁滚轮计数、步骤级工具调用归因。
- **全站跨页钻取与 `Ctrl+K` 命令面板**：按 `Ctrl+K`（macOS `Cmd+K`）快速跳转页面、切换数据源、直达运行中对话、未定价模型或任意模型/项目筛选。
- **统一 CDS 桌面设计系统**：深浅双主题（支持跟随系统）、统一胶囊分段切换（`<Segmented>`）、统一工具栏搜索框/筛选开关、全局毛玻璃悬停提示卡（`<Hint>`）。
- **零后台活动与单实例保护**：主窗口关闭收进系统托盘并立即暂停所有轮询与索引，退出进程零残留；无后台服务、无计划任务、无文件监听器；重复启动自动唤回已有窗口。

## 数据源与隐私

应用仅**只读**读取本机已有代理数据库与日志，不修改原文件、不联网、不上传任何数据；增量索引与界面偏好统一存放在应用配置目录：

- Windows：`%APPDATA%\io.github.laomushan.agents-dashboard\`（`dsh-index.sqlite`、`pricing.json`、`ui-prefs.json`）
- macOS：`~/Library/Application Support/io.github.laomushan.agents-dashboard/`

| 数据源 | 默认数据路径 | 接入方式 | 环境变量覆盖 |
| --- | --- | --- | --- |
| **zcode** | `~/.zcode/cli/db/db.sqlite` | 只读同步实时库 + 早期历史消息反推物化 | `ZCODE_DB_PATH`、`ZCODE_PROVIDER_CONFIG_PATH`、`ZCODE_CONFIG_PATH` |
| **Codex** | `~/.codex` | 增量解析会话 JSONL（不限制 model_provider），首 token 取 LLM 输出项开始时间，旧日志回退正文段反推 | `CODEX_HOME` |
| **DSH** | `~/.dsh/sessions` | 流式解压多帧 zstd JSONL 增量索引 | `DSH_SESSIONS_PATH` / `DSH_HOME`、`DSH_PROFILES_DIR` |
| **Claude Code** | `~/.claude/projects` | 追加读 + 尾部指纹增量索引 | `CLAUDE_PROJECTS_PATH` / `CLAUDE_CONFIG_DIR` |
| **Antigravity** | `~/.gemini/antigravity*`（桌面 / CLI / IDE / backup） | 增量解析会话、步骤、工具与子智能体元数据 | `ANTIGRAVITY_HOME` / `GEMINI_HOME` |
| **Hermes** | `%LOCALAPPDATA%\hermes\state.db` + `<配置目录>\archives\hermes\*.db` | 会话级按小时桶守恒拆分与去重归档 | `HERMES_HOME` |
| **MiMo** | `~/.local/share/mimocode/mimocode.db` | 增量索引模型调用、工具与子智能体会话 | `MIMO_DB_PATH` |

**跨源口径说明**：

- 请求数、会话数、Token 与费用直接跨源相加；速度、首字延迟与分位数按原始来源独立计算，避免不同代理的计时定义互相污染（在「用量明细」聚合模式下按输出量/请求数做加权合并）。
- **Antigravity**：首 token 延迟包含思考阶段（与统一口径一致），仅在请求日志对话行「首字」悬停卡首行右侧标注「含思考段」。
- **Hermes**：按会话级小时桶归档，不计入实时 Token 速度与单次请求延迟分位；请求日志运行态由 `state.db` 的 `session_turn_leases` + 最新消息阶段只读快照提供（thinking / tool / 子智能体）。
- **DSH / Codex / MiMo / Claude**：部分来源不记录推理 Token、缓存写或工具取消状态，对应单元与指标副标题会自动标明缺口。

## 费用估算口径

费用采用**逐请求计价后累加**，而非拿汇总 Token 反推，从而精确支持峰谷时段与单次长上下文阈值加价：

1. **不计价豁免**：开启「不计价」的模型费用恒为 `0`，且不再触发「未定价」徽标与统计提醒（适用于本地端点、按张计价图片模型等）。
2. **币种折算**：逐模型独立配置 `$` 或 `¥`，人民币单价按面板汇率折算参与内部统一排序，展示层始终按币种分账。
3. **峰谷与长上下文**：四项基础单价填写谷时价；命中模型配置的峰时段时乘以峰谷倍率；单次请求输入达到阈值时整体乘以长上下文倍率。

单请求费用公式：

```text
(输入 − 缓存读) × 输入价
+ 缓存读 × 缓存读价
+ 输出 × 输出价
+ 缓存写 × 缓存写价
```

- **缓存节省** = `缓存读 × (实际输入价 − 实际缓存读价)`，与计费共用同一套币种、峰谷和长上下文单价。
- **按币种分账**：所有总计（卡片、洞察条、明细表、单价表）分别合计人民币与美元定价模型各自的真实金额（`¥… · $…`），单边为 0 时自动隐藏。
- **失焦重算**：单价与汇率输入框在失焦或回车时才重算估算；点「保存单价」写入 `pricing.json` 并刷新全站。

## 安装与运行

### 直接下载安装包

前往 [GitHub Releases](https://github.com/LAOMUSHAN/agents-dashboard/releases) 下载最新 Windows 安装包（NSIS `*-setup.exe` 或 `*.msi`）。

### 从源码构建

需要 [Node.js](https://nodejs.org) 22.13+（22 LTS / 24 LTS 或 26+）、[Rust 工具链](https://rustup.rs)（`rustup`），以及 Windows 平台内置的 [WebView2](https://developer.microsoft.com/microsoft-edge/webview2/)。

```bash
npm install
npm run dev          # 开发模式：启动 Vite 并打开桌面窗口
npx tauri build      # 打包安装包：产物位于 src-tauri/target/release/bundle/
```

> Windows 打包直接运行 `npm run build`（或 `npx tauri build`）；构建前先从系统托盘退出正在运行的旧进程，避免 `.exe` 被占用。

macOS 未签名包若首次启动提示「已损坏，无法打开」，执行以下隔离属性清除命令即可：

```bash
xattr -cr "/Applications/Agents Dashboard.app"
```

## 发布与自动推送

- 版本号须在 `package.json`、`package-lock.json`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock`、`src-tauri/tauri.conf.json` 中保持一致。
- 推送到 `main` 后，`.github/workflows/release.yml` 自动检测 `package.json` 版本号；若对应 `vX.Y.Z` Release 尚未存在，则在 `windows-latest` 上自动构建并发布 NSIS 与 MSI 安装包。
- 如需本地提交后自动推送 `main`，可运行 `pwsh -ExecutionPolicy Bypass -File scripts/install-autopush.ps1` 安装 `post-commit` 钩子（删除 `.git/hooks/post-commit` 即可停用）。

## 技术栈与目录结构

- **前端**：Vite + React 18 + TypeScript + Tailwind CSS v4 + TanStack Query + Recharts + Radix UI + 自绘 Canvas OKLab 流体图表
- **后端**：Tauri 2 + Rust（`rusqlite` 只读直查与增量索引 + `zstd` 流式解压 + 全内存分区分析引擎），零 HTTP 中间层
- **桌面集成**：单实例保护（`tauri-plugin-single-instance`）、无边框自绘标题栏、系统托盘守护、多显示器窗口位置记忆

```text
src/            前端页面、CDS 设计令牌与通用 UI 组件（components/ui/）
src-tauri/src/  Rust 后端：analytics.rs（内存分析与实时会话引擎）、queries.rs（请求日志索引查询）、
                unified.rs（多源聚合视图）、pricing.rs（逐请求计价）、window_state.rs（窗口状态）、
                以及 zcode / codex / dsh / claude / antigravity / hermes / mimo 7 个数据源索引器
shared/         前后端共享 TypeScript 类型定义（与 Rust types.rs 对应）
docs/           README 界面截图（1112×790）与历史设计文档
```

## 与上游的差异

本项目最初基于 [xyq060101/zcode-dashbord](https://github.com/xyq060101/zcode-dashbord)（MIT）演进而来，保留上游版权声明。当前已全面重构为多 Agent 桌面看板，核心演进包括：

- 从单一 zcode 扩展至 7 个本地 AI 编码代理数据源，并建立全内存分区分析引擎与增量索引架构；
- 全站重构为 CDS 暖色极简深浅双主题桌面端设计系统，含统一侧栏 02 仪表外壳、OKLab 流体堆叠图、实时速度环与 `Ctrl+K` 命令面板；
- 请求日志升级为实时监控视图，支持并发子智能体吞吐汇总、速度驱动扫光、增量飞入与密码锁翻滚动画及步骤级工具归因；
- 重构逐请求计价体系（支持分币种合计、峰谷倍率、长上下文加价、缓存节省与模型「不计价」豁免）。

## 许可证

[MIT](LICENSE)。原始项目版权归 [xyq060101](https://github.com/xyq060101) 所有，本仓库的修改部分版权归 [LAOMUSHAN](https://github.com/LAOMUSHAN) 所有。
