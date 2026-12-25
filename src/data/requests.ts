import type { DataScope, SourceFilter } from "../../shared/types";
import type { Range } from "../api";

/** 时间范围预设；只决定查询窗口与视图标签，不直接参与渲染 */
export type Preset =
  | "today"
  | "yesterday"
  | "24h"
  | "2d"
  | "thisWeek"
  | "7d"
  | "thisMonth"
  | "30d"
  | "all"
  | "custom";

/**
 * 只影响视图形状/标签的请求部分。
 * 视图组件应依赖它（来自已提交快照），而不是实时的筛选控件。
 */
export interface ViewRequest {
  preset: Preset;
  range: Range;
  customFrom: string;
  customTo: string;
  /** 全局数据范围（全部 / 只看 benchmark / 只看原生），与数据源筛选正交 */
  dataScope: DataScope;
}

/** 仪表盘请求的完整身份：视图描述 + 数据源 + 数据范围 */
export interface DashboardRequest extends ViewRequest {
  source: SourceFilter;
  /**
   * 顶栏实时速度的采样窗口（秒），与刷新间隔解耦。
   * 刻意不进 dashboardViewKey：改采样窗口不该让视图重挂载、重播入场动画。
   */
  rateWindowSec: number;
  /** true 时由后端按近 15 分钟已完成请求时长 p90 自动量化到 30/60/120/180s 阶梯 */
  rateWindowAuto: boolean;
}
