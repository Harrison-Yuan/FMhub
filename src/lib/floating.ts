// ═══════════════════════════════════════════════════════════════════════════════
// 悬浮小窗播放器（桌面端）
//
// 把正在看的那一集从详情页摘出来，放进一个置顶小窗，主窗口回到列表继续挑片。
// 两个窗口同进程，共用本地视频代理与 SQLite 进度：小窗里换的线路、存的进度，
// 回到主窗口立刻生效。
//
// 这里只做「编排」：判断能力、开关窗口、跨窗口事件与偏好记忆；
// 命令封装在 api.ts，画面与播控由 FloatingPlayer 复用 VideoPlayer 完成。
// ═══════════════════════════════════════════════════════════════════════════════

import { listen } from "@tauri-apps/api/event";
import {
  floatClose,
  floatOpen,
  floatSetOntop,
  floatTake,
  type FloatRequest,
} from "./api";
import { getSetting, setSetting } from "./store";

/** 小窗已存在时推送新的播放内容 */
export const FLOAT_LOAD_EVENT = "fm-float-load";
/** 小窗关闭 → 主窗口接管回播放（由 Rust 侧在窗口关闭时发出） */
export const FLOAT_CLOSED_EVENT = "fm-float-closed";

export interface FloatClosedPayload {
  title: string;
  episode: string;
}

/** 只有桌面端 Tauri 才有多窗能力（Android TV 上直接隐藏入口） */
export function supportsFloatingPlayer(): boolean {
  if (typeof window === "undefined") return false;
  if (!("__TAURI_INTERNALS__" in window)) return false;
  return !/android/i.test(navigator.userAgent);
}

/** 打开（或复用）悬浮小窗；失败返回 false，调用方保持原样播放 */
export async function openFloatingPlayer(request: FloatRequest): Promise<boolean> {
  if (!request.src) return false;
  const opened = await floatOpen(request);
  if (opened) activeTitle = request.title;
  else activeTitle = null;
  return opened;
}

/** 主窗口内存里记住「小窗正在播哪部剧」，用于换源后继续把小窗接管下去 */
let activeTitle: string | null = null;

/** 小窗是否正在播这部剧 */
export function floatingPlays(title: string): boolean {
  return activeTitle !== null && !!title && activeTitle === title;
}

/** 关闭小窗并把播放收回主窗口 */
export async function closeFloatingPlayer(): Promise<void> {
  activeTitle = null;
  await floatClose();
}

/** 小窗内切换置顶（偏好本地记忆，下次打开沿用） */
export async function toggleFloatingOntop(onTop: boolean): Promise<void> {
  rememberFloatPinned(onTop);
  await floatSetOntop(onTop);
}

/** 小窗首次挂载时取待播内容 */
export async function takeFloatingRequest(): Promise<FloatRequest | null> {
  return floatTake();
}

/** 记住小窗是否置顶 */
export function readFloatPinned(): boolean {
  return getSetting("float_pinned", "1") !== "0";
}

export function rememberFloatPinned(pinned: boolean): void {
  setSetting("float_pinned", pinned ? "1" : "0");
}

/** 主窗口：监听小窗关闭 */
export function onFloatingPlayerClosed(
  handler: (payload: FloatClosedPayload) => void,
): () => void {
  return subscribe<FloatClosedPayload>(FLOAT_CLOSED_EVENT, (payload) => {
    activeTitle = null;
    handler(payload ?? { title: "", episode: "" });
  });
}

/** 小窗：监听主窗口推送的新内容 */
export function onFloatingPlayerLoad(
  handler: (request: FloatRequest) => void,
): () => void {
  return subscribe<FloatRequest>(FLOAT_LOAD_EVENT, (payload) => {
    if (payload?.src) handler(payload);
  });
}

/** 事件订阅的小工具：处理好「监听器还没注册完组件就卸载」的竞态 */
function subscribe<T>(
  event: string,
  handler: (payload: T | null) => void,
): () => void {
  let unlisten: (() => void) | null = null;
  let disposed = false;
  listen<T>(event, (event) => handler(event?.payload ?? null))
    .then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    })
    .catch(() => undefined);
  return () => {
    disposed = true;
    unlisten?.();
  };
}
