import { useEffect, useState } from "react";
import type { SourceFilter } from "../shared/types";

export type ThemeMode = "dark" | "light" | "auto";
export type ResolvedTheme = "dark" | "light";

const KEY = "theme";
const SOURCE_KEY = "sourceScope";

const media = window.matchMedia("(prefers-color-scheme: dark)");
const listeners = new Set<() => void>();
const sourceListeners = new Set<() => void>();

function readStoredSource(): SourceFilter {
  const v = localStorage.getItem(SOURCE_KEY);
  return v === "all" ||
    v === "zcode" ||
    v === "codex" ||
    v === "dsh" ||
    v === "claude" ||
    v === "antigravity" ||
    v === "hermes" ||
    v === "mimo" ||
    v === "others"
    ? v
    : "all";
}

let currentSource: SourceFilter = readStoredSource();

export function getThemeMode(): ThemeMode {
  const v = localStorage.getItem(KEY);
  return v === "dark" || v === "light" || v === "auto" ? v : "auto";
}

function resolve(mode: ThemeMode): ResolvedTheme {
  if (mode === "auto") return media.matches ? "dark" : "light";
  return mode;
}

function apply() {
  const resolved = resolve(getThemeMode());
  document.documentElement.dataset.theme = resolved;
  document.documentElement.classList.toggle("dark", resolved === "dark");
}

function notify() {
  listeners.forEach((l) => l());
}

export function setThemeMode(mode: ThemeMode) {
  localStorage.setItem(KEY, mode);
  apply();
  notify();
}

/** 同步全局数据源主题：更新 html[data-source] 并通知订阅的图表/色板 */
export function applySourceTheme(source: SourceFilter) {
  if (currentSource === source && document.documentElement.dataset.source === source) return;
  currentSource = source;
  document.documentElement.dataset.source = source;
  sourceListeners.forEach((l) => l());
}

export function getSourceTheme(): SourceFilter {
  return currentSource;
}

function refresh() {
  apply();
  notify();
}

media.addEventListener("change", () => {
  if (getThemeMode() === "auto") {
    refresh();
  }
});

window.addEventListener("storage", (e) => {
  if (e.key === KEY) refresh();
});

apply();
document.documentElement.dataset.source = currentSource;

/** 当前实际生效的主题（深色或浅色），auto 模式下跟随系统并响应系统切换 */
export function useResolvedTheme(): ResolvedTheme {
  const [theme, setTheme] = useState<ResolvedTheme>(() => resolve(getThemeMode()));
  useEffect(() => {
    const update = () => setTheme(resolve(getThemeMode()));
    listeners.add(update);
    return () => {
      listeners.delete(update);
    };
  }, []);
  return theme;
}

/** 订阅当前生效的数据源主题（用于 Canvas 图表与色板即时联动） */
export function useSourceTheme(): SourceFilter {
  const [source, setSource] = useState<SourceFilter>(() => currentSource);
  useEffect(() => {
    const update = () => setSource(currentSource);
    sourceListeners.add(update);
    return () => {
      sourceListeners.delete(update);
    };
  }, []);
  return source;
}
