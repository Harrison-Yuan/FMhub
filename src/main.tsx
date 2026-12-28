import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { FloatingPlayer } from "./components/FloatingPlayer";
import { hydrateStore } from "./lib/store";
import { syncHandheldAttribute } from "./lib/tv";

/**
 * 是否运行在悬浮小窗里。
 * 优先看窗口标签（Rust 建窗时不带 URL 参数，避免把鉴权头写进地址），
 * 网页预览调试可以用 ?float=1 强制进入。
 */
function isFloatingWindow(): boolean {
  if (typeof window === "undefined") return false;
  if (new URLSearchParams(window.location.search).get("float") === "1") {
    return true;
  }
  const label = (
    window as unknown as {
      __TAURI_INTERNALS__?: {
        metadata?: { currentWindow?: { label?: string } };
      };
    }
  ).__TAURI_INTERNALS__?.metadata?.currentWindow?.label;
  return label === "fm-float";
}

// 首帧之前先打好手机形态标记，免得先闪一下桌面版式再重排
syncHandheldAttribute();

// 先从本地库（SQLite）加载设置 / 进度 / 最近观看 / 收藏，再渲染界面；
// 加载失败时 store 内部自动回退到 localStorage，不会阻塞启动。
void hydrateStore().finally(() => {
  ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
    <React.StrictMode>
      {isFloatingWindow() ? <FloatingPlayer /> : <App />}
    </React.StrictMode>,
  );
});
