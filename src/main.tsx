import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { hydrateStore } from "./lib/store";

// 先从本地库（SQLite）加载设置 / 进度 / 最近观看 / 收藏，再渲染界面；
// 加载失败时 store 内部自动回退到 localStorage，不会阻塞启动。
void hydrateStore().finally(() => {
  ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
    <React.StrictMode>
      <App />
    </React.StrictMode>,
  );
});
