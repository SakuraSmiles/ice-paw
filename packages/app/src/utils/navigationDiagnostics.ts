import { invoke } from "@tauri-apps/api/core";

export type SettingsPageKey = "general" | "models" | "agents" | "mcp" | "kb" | "tasks" | "logs" | "about";
export type NavigationPage = "settings" | `settings_${SettingsPageKey}`;

/** 只记录封闭词表与耗时，不发送路由参数、错误原文或页面内容。日志失败不影响导航。 */
export function reportNavigation(
  page: NavigationPage,
  phase: "load" | "route",
  outcome: "loaded" | "failed" | "slow",
  durationMs: number,
) {
  void invoke("report_ui_navigation", {
    input: { page, phase, outcome, duration_ms: Math.max(0, Math.min(3_600_000, Math.round(durationMs))) },
  }).catch(() => { /* 浏览器预览或日志通道不可用时，页面继续工作。 */ });
}
