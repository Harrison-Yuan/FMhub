// ═══════════════════════════════════════════════════════════════════════════════
// 播放诊断日志：前端只负责上报事件，后端环形缓冲 + 一键导出文件
// ═══════════════════════════════════════════════════════════════════════════════

import { invoke } from "@tauri-apps/api/core";

/** 是否跑在桌面端 Tauri 里（浏览器构建下为 false） */
export function isTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

/** 记录一条诊断事件（不阻塞、失败静默） */
export function diag(category: string, message: string): void {
  if (!isTauri()) return;
  invoke("diag_log", { category, message }).catch(() => undefined);
}

/** 导出诊断日志，返回文件路径 */
export async function exportDiagnostics(): Promise<string> {
  if (!isTauri()) {
    throw new Error("仅在桌面端/电视端可导出诊断日志");
  }
  return invoke<string>("export_diagnostics");
}

/** 只保留 scheme + host + path，避免把鉴权参数写进日志 */
export function safeUrl(raw: string | undefined): string {
  if (!raw) return "";
  try {
    const url = new URL(raw);
    return `${url.origin}${url.pathname}`;
  } catch {
    return raw.length > 120 ? `${raw.slice(0, 120)}…` : raw;
  }
}
