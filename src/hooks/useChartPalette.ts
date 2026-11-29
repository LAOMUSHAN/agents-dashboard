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
  all: { dark: "#df7b59", light: "#c6613f", costDark: "#e0c39a", costLight: "#8a5a3b" },
  claude: { dark: "#df7b59", light: "#d46540", costDark: "#e8be96", costLight: "#8f5130" },
  dsh: { dark: "#679efe", light: "#3b7bf0", costDark: "#b9ccf8", costLight: "#3b5998" },
  antigravity: { dark: "#2dd4bf", light: "#11a593", costDark: "#9de8dc", costLight: "#1f6f65" },
  zcode: { dark: "#a68bf8", light: "#7c4dff", costDark: "#d2c4fa", costLight: "#5b3ea8" },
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
