import { useMemo } from "react";
import { Cell, Pie, PieChart, ResponsiveContainer, Tooltip } from "recharts";
import type { Summary, ToolStat } from "../../shared/types";
import { fmtNumber, fmtPercent, fmtTokens } from "../format";
import { useChartPalette } from "../hooks/useChartPalette";
import { HintCard } from "./ui/hint";
import { Panel } from "./ui/panel";

/** 工具调用按前缀归类;未匹配的归"其他" */
function classifyTool(toolName: string): string {
  if (toolName.startsWith("mcp__") || toolName === "call_mcp_tool" || toolName === "list_resources" || toolName === "read_resource") {
    return "MCP";
  }
  const n = toolName.toLowerCase();
  if (
    n === "bash" ||
    n === "shell" ||
    n.startsWith("terminal") ||
    n === "run_command" ||
    n === "command_status" ||
    n === "send_command_input" ||
    n === "read_terminal"
  ) {
    return "Shell";
  }
  if (
    [
      "read",
      "edit",
      "write",
      "glob",
      "grep",
      "notebookedit",
      "multiedit",
      "read_file",
      "write_file",
      "edit_file",
      "view_file",
      "write_to_file",
      "replace_file_content",
      "multi_replace_file_content",
      "grep_search",
      "find_by_name",
      "list_dir",
      "view_file_outline",
      "view_code_item",
      "view_content_chunk",
    ].includes(n)
  ) {
    return "文件";
  }
  if (n === "skill" || n === "skills" || n.startsWith("skill__")) return "Skill";
  if (
    n === "webfetch" ||
    n === "websearch" ||
    n.startsWith("web_") ||
    n === "search_web" ||
    n === "read_url_content"
  ) {
    return "Web";
  }
  if (
    [
      "agent",
      "task",
      "taskoutput",
      "sendmessage",
      "todocheck",
      "invoke_subagent",
      "manage_subagents",
      "send_message",
      "ask_question",
      "browser_subagent",
    ].includes(n)
  ) {
    return "代理协作";
  }
  if (n === "todowrite" || n === "todoread" || n === "manage_task" || n === "schedule") {
    return "任务清单";
  }
  return "其他";
}

type Slice = { name: string; value: number };

/** 环形图悬浮卡:名称 + 数值 + 占比 */
function PieTip({
  active,
  payload,
  unit,
}: {
  active?: boolean;
  payload?: { name?: string; value?: number; payload?: { name: string; value: number } }[];
  unit: string;
}) {
  if (!active || !payload?.length) return null;
  const p = payload[0].payload ?? { name: "", value: 0 };
  return (
    <HintCard className="min-w-[140px] text-[12px]">
      <div className="font-semibold">{p.name}</div>
      <div className="mt-0.5 tabular-nums text-muted-foreground">
        {unit === "tokens" ? fmtTokens(p.value) : fmtNumber(p.value)} {unit}
      </div>
    </HintCard>
  );
}

export function ContextComposition({ summary, tools }: { summary: Summary | null; tools: ToolStat[] }) {
  const palette = useChartPalette();
  const tokenSlices = useMemo<Slice[]>(() => {
    if (!summary) return [];
    // inputTokens 已包含 cacheReadTokens；拆成互斥的「未命中输入 + 缓存读」，彻底消除 1.9× 重复计数
    const uncachedInput = Math.max(0, summary.inputTokens - summary.cacheReadTokens);
    const s: Slice[] = [
      { name: "缓存读", value: summary.cacheReadTokens },
      { name: "未命中输入", value: uncachedInput },
      { name: "缓存写", value: summary.cacheCreateTokens },
      { name: "输出", value: summary.outputTokens },
    ];
    return s.filter((x) => x.value > 0);
  }, [summary]);

  const toolSlices = useMemo<Slice[]>(() => {
    const byCat = new Map<string, number>();
    for (const t of tools) {
      const cat = classifyTool(t.toolName);
      byCat.set(cat, (byCat.get(cat) ?? 0) + t.calls);
    }
    return [...byCat.entries()]
      .map(([name, value]) => ({ name, value }))
      .sort((a, b) => b.value - a.value);
  }, [tools]);

  const tokenTotal = tokenSlices.reduce((s, x) => s + x.value, 0);
  const toolTotal = toolSlices.reduce((s, x) => s + x.value, 0);
  const hasAny = tokenTotal > 0 || toolTotal > 0;
  if (!hasAny) return null;

  const renderPie = (slices: Slice[], total: number, unit: string) => (
    <div className="flex min-w-0 flex-1 flex-col items-center gap-2">
      <div className="h-44 w-44">
        <ResponsiveContainer width="100%" height="100%">
          <PieChart>
            <Pie
              data={slices}
              dataKey="value"
              nameKey="name"
              innerRadius="58%"
              outerRadius="88%"
              strokeWidth={0}
              paddingAngle={slices.length > 1 ? 1.5 : 0}
              isAnimationActive={false}
            >
              {slices.map((_, i) => (
                <Cell key={i} fill={palette.series[i % palette.series.length]} />
              ))}
            </Pie>
            <Tooltip content={<PieTip unit={unit} />} />
          </PieChart>
        </ResponsiveContainer>
      </div>
      <div className="flex flex-wrap justify-center gap-x-3 gap-y-1 px-2">
        {slices.map((s, i) => (
          <span key={s.name} className="inline-flex items-center gap-1 text-[11px] text-muted-foreground">
            <span className="h-2 w-2 rounded-full" style={{ background: palette.series[i % palette.series.length] }} />
            {s.name}
            <span className="tabular-nums">
              {unit === "tokens" ? fmtTokens(s.value) : fmtNumber(s.value)}
            </span>
            <span className="tabular-nums opacity-70">{fmtPercent(s.value, total)}</span>
          </span>
        ))}
      </div>
    </div>
  );

  return (
    <Panel title="上下文构成" sub="token 构成 · 工具调用分类">
      <div className="flex flex-col gap-4 px-2 py-1 md:flex-row md:items-start">
        {tokenTotal > 0 && renderPie(tokenSlices, tokenTotal, "tokens")}
        {toolTotal > 0 && renderPie(toolSlices, toolTotal, "次")}
      </div>
    </Panel>
  );
}
