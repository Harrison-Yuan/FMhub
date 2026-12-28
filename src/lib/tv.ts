// ═══════════════════════════════════════════════════════════════════════════════
// TV 模式
//
// 大屏 10-foot UI 只负责放大视觉（见 App.css 中的 [data-tv="1"]），
// 这里解决两件事：记住用户的选择、把方向键变成空间焦点导航。
// 遥控器发出的按键与键盘一致（方向键 / 确认 / 返回），无需额外硬件支持。
// ═══════════════════════════════════════════════════════════════════════════════

import { useEffect } from "react";
import { getSetting, setSetting } from "./store";

const SETTING_KEY = "tv_mode";
const FOCUS_CLASS = "tv-focused";

/**
 * 是不是「拿在手里的手机」形态。
 *
 * 只靠 UA 判断不行：电视盒子同样是 Android，而手机 WebView 的 UA 里也有 Android。
 * 手机的稳定特征是触屏 + 短边很小（含横竖屏互换），盒子则是大屏且通常没有触屏。
 */
function isHandheld(): boolean {
  const mobileFlag =
    (navigator as { userAgentData?: { mobile?: boolean } }).userAgentData?.mobile === true;
  if (mobileFlag) return true;
  const touch = "ontouchstart" in window || (navigator.maxTouchPoints ?? 0) > 0;
  if (!touch) return false;
  return Math.min(window.innerWidth, window.innerHeight) <= 500;
}

/**
 * 把「手机形态」写到 `<html data-handheld="1">` 上，供手机版式（含横屏）取用。
 *
 * 单靠媒体查询不够：手机横屏时短边仍是几百 px，但桌面窗口也能被拖到同样尺寸，
 * 用 max-height 划界会顺手改掉桌面版式。短边 + 触屏才是手机的稳定特征，
 * 方向交给 `@media (orientation)` 区分，横竖屏共用同一个标记。
 */
export function syncHandheldAttribute(): boolean {
  const root = document.documentElement;
  const on = isHandheld();
  if (on) root.dataset.handheld = "1";
  else delete root.dataset.handheld;
  return on;
}

/** 手机横屏：播放器优先铺满，选集抽屉默认改成右侧浮层而不是上下堆叠 */
export function isHandheldLandscape(): boolean {
  try {
    return isHandheld() && window.matchMedia("(orientation: landscape)").matches;
  } catch {
    return false;
  }
}

export function prefersTvMode(): boolean {
  try {
    // 调试/网页预览可用 ?tv=1 强制进入 TV 模式
    if (new URLSearchParams(window.location.search).get("tv") === "1") {
      return true;
    }
    const saved = getSetting(SETTING_KEY, "");
    if (saved !== "") return saved === "1";
    // 电视盒子天然是 10-foot 场景，遥控器用户未必找得到侧栏开关，默认进 TV 模式；
    // 手机不是——把 10-foot UI 套到手机上只剩一列超大控件，反而更难用
    return /Android/i.test(navigator.userAgent) && !isHandheld();
  } catch {
    return false;
  }
}

export function isTvMode(): boolean {
  return document.documentElement.dataset.tv === "1";
}

/** 把模式标记到 <html> 上，样式与播放器都能以同一口径判断 */
export function syncTvAttribute(on: boolean) {
  const root = document.documentElement;
  if (on) root.dataset.tv = "1";
  else delete root.dataset.tv;
}

export function setTvModePreference(on: boolean) {
  setSetting(SETTING_KEY, on ? "1" : "0");
}

type Direction = "left" | "right" | "up" | "down";

const FOCUSABLE_SELECTOR = [
  "button:not([disabled])",
  "a[href]",
  "input:not([disabled])",
  "select:not([disabled])",
  "textarea:not([disabled])",
  "[tabindex]:not([tabindex='-1'])",
].join(",");

type Candidate = { el: HTMLElement; rect: DOMRect };

/** 当前 TV 焦点元素（模块级，播放器等子组件也能主动接管） */
let focusedEl: HTMLElement | null = null;

function applyFocus(el: HTMLElement | null) {
  document
    .querySelectorAll(`.${FOCUS_CLASS}`)
    .forEach((node) => node.classList.remove(FOCUS_CLASS));
  focusedEl = el;
  if (!el) return;
  el.classList.add(FOCUS_CLASS);
  // 真正聚焦，遥控器/Enter 才和视觉高亮保持一致
  el.focus?.({ preventScroll: true });
  el.scrollIntoView({ block: "nearest", inline: "nearest", behavior: "smooth" });
}

/** 子组件（如播放器）主动把 TV 焦点抢过去 */
export function claimTvFocus(el: HTMLElement | null) {
  if (!isTvMode() || !el) return;
  applyFocus(el);
}

/** 播放器是否持有 TV 焦点：左右键归它做快进快退 */
export function isPlayerFocused(): boolean {
  const active = document.activeElement as HTMLElement | null;
  const holder = active?.closest?.("[data-tv-player]")
    ? active
    : focusedEl?.closest("[data-tv-player]")
      ? focusedEl
      : null;
  return !!holder;
}

/**
 * 当前可见、可聚焦的控件，并缓存几何位置。
 * 一次遍历同时取 rect，避免方向键导航时反复触发强制布局。
 */
function collectFocusables(): Candidate[] {
  const list: Candidate[] = [];
  document.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR).forEach((el) => {
    if (el.closest("[data-tv-ignore]")) return;
    if (el.offsetParent === null) return;
    // 被 visibility: hidden 隐藏的视图（例如详情打开时的列表）不可聚焦
    if (window.getComputedStyle(el).visibility === "hidden") return;
    const rect = el.getBoundingClientRect();
    if (rect.width < 2 || rect.height < 2) return;
    list.push({ el, rect });
  });
  return list;
}

function centerOf(rect: DOMRect) {
  return { x: rect.left + rect.width / 2, y: rect.top + rect.height / 2 };
}

/** 在指定方向上找几何距离最近的控件（网格布局下比 DOM 顺序自然得多） */
function pickInDirection(
  from: Candidate,
  dir: Direction,
  list: Candidate[],
): HTMLElement | null {
  const origin = centerOf(from.rect);
  let best: { el: HTMLElement; score: number } | null = null;

  for (const item of list) {
    if (item.el === from.el) continue;
    const point = centerOf(item.rect);
    const dx = point.x - origin.x;
    const dy = point.y - origin.y;
    const primary =
      dir === "left" ? -dx : dir === "right" ? dx : dir === "up" ? -dy : dy;
    // 目标必须在方向上（留 4px 容差，避免同行/同列的轻微偏差）
    if (primary <= 4) continue;
    const secondary =
      dir === "left" || dir === "right" ? Math.abs(dy) : Math.abs(dx);
    // 次要轴偏移权重更高，避免斜向乱跳
    const score = primary + secondary * 2.4;
    if (!best || score < best.score) best = { el: item.el, score };
  }
  return best?.el ?? null;
}

export function useTvModeNavigation(enabled: boolean) {
  useEffect(() => {
    if (!enabled) {
      applyFocus(null);
      return;
    }

    // 进入 TV 模式时收回输入框焦点，让方向键用于导航
    const active = document.activeElement as HTMLElement | null;
    if (active && typeof active.blur === "function") active.blur();

    /** 焦点元素仍存在就沿用，否则落到第一个可见控件 */
    const ensure = (): HTMLElement | null => {
      const current = focusedEl;
      if (current && document.contains(current) && current.offsetParent !== null) {
        return current;
      }
      const fallback = collectFocusables()[0]?.el ?? null;
      applyFocus(fallback);
      return fallback;
    };

    const move = (dir: Direction) => {
      const current = ensure();
      if (!current) return;
      const list = collectFocusables();
      const from = list.find((item) => item.el === current) ?? null;
      // 当前元素已不在可见集合里（列表被替换等），重新定位一次
      const base = from ?? { el: current, rect: current.getBoundingClientRect() };
      const next = pickInDirection(base, dir, list);
      if (next) applyFocus(next);
    };

    // 进入 TV 模式时给一个初始焦点，方便遥控器立刻可用
    const timer = window.setTimeout(() => {
      if (!focusedEl) applyFocus(collectFocusables()[0]?.el ?? null);
    }, 350);

    // 用鼠标/触屏点了某个控件后，高亮跟过去，方向键从那里继续
    const onFocusIn = (event: FocusEvent) => {
      const el = event.target as HTMLElement | null;
      if (!el || el === focusedEl) return;
      const holder = (el.closest("[data-tv-player]") ?? el) as HTMLElement;
      if (!holder.matches(FOCUSABLE_SELECTOR)) return;
      document
        .querySelectorAll(`.${FOCUS_CLASS}`)
        .forEach((node) => node.classList.remove(FOCUS_CLASS));
      focusedEl = holder;
      holder.classList.add(FOCUS_CLASS);
    };

    /**
     * 播放器聚焦时，上下键必须留给页面导航：
     * Artplayer 会把 ArrowUp/ArrowDown 吃掉当作音量，遥控器就会被困在播放器里。
     * 捕获阶段先于它在 document 上的冒泡监听，直接拦下。
     */
    const onCapture = (event: KeyboardEvent) => {
      if (event.defaultPrevented || !isPlayerFocused()) return;
      if (event.metaKey || event.ctrlKey || event.altKey) return;
      const dir: Direction | null =
        event.key === "ArrowUp" ? "up" : event.key === "ArrowDown" ? "down" : null;
      if (!dir) return;
      event.preventDefault();
      event.stopPropagation();
      move(dir);
    };

    const onKey = (event: KeyboardEvent) => {
      // 播放器（左右键快进快退）等已消费掉的按键直接让路
      if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) {
        return;
      }
      const target = event.target as HTMLElement | null;
      const typing =
        !!target &&
        (target.tagName === "INPUT" ||
          target.tagName === "TEXTAREA" ||
          target.tagName === "SELECT");

      // 遥控器「返回」键：Backspace 等价于 Esc
      if (event.key === "Backspace" && !typing) {
        event.preventDefault();
        window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
        return;
      }

      const direction: Direction | null =
        event.key === "ArrowLeft"
          ? "left"
          : event.key === "ArrowRight"
            ? "right"
            : event.key === "ArrowUp"
              ? "up"
              : event.key === "ArrowDown"
                ? "down"
                : null;

      if (direction) {
        // 输入框里左右键留给光标，上下键退出输入框继续导航
        if (typing) {
          if (event.key === "ArrowLeft" || event.key === "ArrowRight") return;
          target?.blur();
        }
        event.preventDefault();
        move(direction);
        return;
      }

      if (event.key === "Enter") {
        if (typing) return; // 输入框自己处理 Enter
        const current = focusedEl ?? ensure();
        if (!current) return;
        const tag = current.tagName;
        if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") {
          event.preventDefault();
          current.focus();
          return;
        }
        // 原生已聚焦的按钮/链接交给浏览器默认行为，避免触发两次
        const nativeTarget =
          document.activeElement === current && (tag === "BUTTON" || tag === "A");
        if (nativeTarget) return;
        event.preventDefault();
        current.click();
      }
    };

    window.addEventListener("keydown", onCapture, true);
    window.addEventListener("keydown", onKey);
    window.addEventListener("focusin", onFocusIn);
    return () => {
      window.clearTimeout(timer);
      window.removeEventListener("keydown", onCapture, true);
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("focusin", onFocusIn);
    };
  }, [enabled]);
}
