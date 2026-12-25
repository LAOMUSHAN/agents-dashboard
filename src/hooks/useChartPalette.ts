import { useMemo } from "react";
import type { SourceFilter } from "../../shared/types";
import { useResolvedTheme, useSourceTheme, type ResolvedTheme } from "../theme";

export interface ChartPalette {
  /** 网格线 */
  grid: string;
  /** 坐标轴刻度文字 */
  tick: string;
  /** 分类系列色（TOP 实体轮转），随明暗与当前数据源主题自适应 */
  series: string[];
  /** 面积图填充透明度 */
  areaOpacity: number;
  /** 费用线色 */
  cost: string;
}

const PRIMARY_BY_SOURCE: Record<SourceFilter, { dark: string; light: string; costDark: string; costLight: string }> = {
  all: { dark: "#9e9b93", light: "#68665f", costDark: "#e0c39a", costLight: "#8a5a3b" },
  claude: { dark: "#e6984d", light: "#cb7522", costDark: "#f2cb9b", costLight: "#8d5218" },
  dsh: { dark: "#5a9cf8", light: "#3574e2", costDark: "#b9ccf8", costLight: "#33589c" },
  antigravity: { dark: "#f26152", light: "#e04a3d", costDark: "#f7b5ac", costLight: "#9c342b" },
  zcode: { dark: "#ecebe6", light: "#2c2d31", costDark: "#c7c5bd", costLight: "#5c5d63" },
  codex: { dark: "#8ba4a7", light: "#4e6467", costDark: "#c0cfd1", costLight: "#395054" },
  hermes: { dark: "#a78bfa", light: "#7c5ce0", costDark: "#d8ccfe", costLight: "#543aa8" },
  mimo: { dark: "#ec6fa9", light: "#c94484", costDark: "#f7bfd8", costLight: "#8c2658" },
  others: { dark: "#94a3b8", light: "#64748b", costDark: "#c7d2e0", costLight: "#3f4c5e" },
};

const SECONDARY_DARK = [
  "#9e9c95",
  "#c9a27f",
  "#84a89d",
  "#8ea4c9",
  "#b89fc9",
  "#b4b3a8",
  "#c58a6e",
  "#7db2b8",
  "#d9b795",
  "#b3a4ae",
  "#a98a77",
  "#8c8a84",
];

const SECONDARY_LIGHT = [
  "#7f7d76",
  "#b08968",
  "#5a8076",
  "#5d78a6",
  "#876fa6",
  "#5f5e5a",
  "#a3714f",
  "#4c848a",
  "#c2966d",
  "#8e7e8c",
  "#8b6f5e",
  "#7b7974",
];

function buildPalette(theme: ResolvedTheme, source: SourceFilter): ChartPalette {
  const dark = theme === "dark";
  const accent = PRIMARY_BY_SOURCE[source] ?? PRIMARY_BY_SOURCE.all;
  return {
    grid: dark ? "rgba(255,255,255,0.08)" : "rgba(21,21,21,0.08)",
    tick: dark ? "#8a8a8a" : "#6d6b67",
    series: [dark ? accent.dark : accent.light, ...(dark ? SECONDARY_DARK : SECONDARY_LIGHT)],
    areaOpacity: dark ? 0.28 : 0.24,
    cost: dark ? accent.costDark : accent.costLight,
  };
}

/** 图表统一调色：明暗主题与当前数据源主题双自适应 */
export function useChartPalette(): ChartPalette {
  const theme = useResolvedTheme();
  const source = useSourceTheme();
  return useMemo(() => buildPalette(theme, source), [theme, source]);
}
