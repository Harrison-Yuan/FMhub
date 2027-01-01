# 架构与技术栈

## 技术栈

| 层级 | 技术 | 用途 |
|------|------|------|
| 桌面框架 | [Tauri 2.0](https://v2.tauri.app) | 跨平台桌面应用 |
| 前端框架 | [React 19](https://react.dev) + TypeScript | UI 渲染 |
| 构建 | [Vite 7](https://vite.dev) + [pnpm](https://pnpm.io) | 前端构建与依赖管理 |
| 样式 | [Tailwind CSS v4](https://tailwindcss.com) | 原子化样式（组件为自绘，无第三方组件库） |
| 播放器 | [ArtPlayer 5](https://artplayer.org) | 播放控制与自定义控件 |
| 弹幕 | [artplayer-plugin-danmuku](https://github.com/zhw2590582/artplayer-plugin-danmuku) + [danmu_api](https://github.com/huangxd-/danmu_api) | 弹幕渲染与自部署数据源 |
| HLS | [hls.js](https://github.com/video-dev/hls.js) | m3u8 多码率自适应 |
| 后端 | [Rust](https://www.rust-lang.org) + [reqwest](https://docs.rs/reqwest) + [tokio](https://tokio.rs) | 并发采集、本地代理、缓存 |
| 插件沙箱 | [rquickjs](https://github.com/DelSkayn/rquickjs) | QuickJS 运行时加载扩展源脚本 |
| 数据格式 | Apple CMS（maccms / TVBox type=1） | 视频数据结构 |

## 整体架构

```
┌───────────────────────────────────────────────────────┐
│                     Tauri Desktop                     │
│  ┌────────────┐   ┌───────────┐   ┌────────────────┐  │
│  │    Rust    │   │  React 19 │   │   ArtPlayer    │  │
│  │   Backend  │◄──┤  Frontend │   │   + hls.js     │  │
│  │            │   │           │   │                │  │
│  │ sources    │   │ 搜索/分组 │   │ 多码率自适应   │  │
│  │ search     │   │ 详情覆盖层│   │ 弹幕渲染       │  │
│  │ categories │   │ 无限滚动  │   │ 窗口全屏       │  │
│  │ park 引擎池│   │ 继续观看  │   │                │  │
│  │ proxy      │   └───────────┘   └────────────────┘  │
│  │ danmaku    │                                       │
│  └─────┬──────┘                                       │
└────────┼──────────────────────────────────────────────┘
         │
    ┌────▼──────────────────┐   ┌───────────────────────┐
    │  Apple CMS 资源站     │   │ QuickJS 插件源        │
    │  无尽 · 非凡 · 量子   │   │ 沙箱内解析站点目录    │
    │  索尼 · 如意 · 天涯…  │   │ 需系统代理可达        │
    │  TVBox 动态发现       │   └───────────┬───────────┘
    └────┬──────────────────┘               │
         │                                  │
    ┌────▼──────────────────┐   ┌───────────▼───────────┐
    │  本地 HTTP 代理       │   │ Cloudflare Workers    │
    │  直连 CDN + 鉴权头    │   │ （自部署 danmu_api）  │
    └───────────────────────┘   └───────────────────────┘
```

## 关键设计

- **API 请求**：Apple CMS 采集源走 `CLIENT` 直连；插件源（扩展源）在 `PARK_DIRECT_*`（强制 `no_proxy`）与 `PARK_CLIENT_*`（尊重系统代理）之间自动分流 —— 没验证过的源先试直连，manifest 标了 `vpnHint` 或本地已知被墙/被劫持的先试代理，成功后把可用通道记在进程内，失败再换另一条；两条通道的严格证书都失败后才允许宽松证书重试。HTTP 403/500 原样交回插件，不算通道问题、不触发切换。
- **视频与海报**：统一经内置代理（`127.0.0.1:<port>/proxy`，带一次性访问令牌）取流，绕过系统 HTTP 代理，避免 Clash 规则把 CDN 绕远。
- **代理内部拆分**：`proxy/cache.rs` 管两级缓存（整响应 + 512KB 对齐分块，Range 由块拼装），`proxy/race.rs` 管多线路并发探测、打分排序与主机 EWMA/冷却，`proxy/download.rs` 只做「取字节 / 落盘」两个接缝的实现；`proxy.rs` 负责协议解析与转发。
- **TUN 模式**：虚拟网卡代理会拦截本地回环，检测到后在播放器顶部提示配置直连规则。
- **核心分层**：数据模型、搜索/详情编排、SQLite 存储、播放决策与诊断都在独立 crate `crates/fm-core`（无 Tauri/UI 依赖，可单测、可复用到移动端）；`src-tauri` 只做命令封装与事件转发。CI 会跑 `cargo test --workspace` 与前端 `tsc + vite build`。
- **通用媒体层 `crates/fm-media`**：分块字节规范（`chunk`）、磁盘块缓存（`disk`）、健康追踪与四级判定（`health`）、预取窗口与退避台账（`prefetch`）、下载队列状态机（`download`）都在这里，**刻意不含任何 HTTP 客户端、站点/协议知识、UI 或框架依赖**，时间一律由调用方注入（单调毫秒），因此全部逻辑可脱离真实时钟单测。换下一个项目时：把整个 crate 目录拷过去，加一条路径依赖，再实现 `download::Fetcher`（取数）与 `download::BlockSink`（落盘）两个 trait 即可；本项目对应的胶水层就是 `src-tauri/src/proxy/download.rs` 那一百来行。
  - 下载队列有两种驱动方式：`drive()` 一口气跑完一个任务；`Pump` 一次只推进一块且**不碰队列**，本项目用后者，于是队列锁只在写进度的一瞬间被持有，暂停 / 取消 / 刷新进度不会被一次网络往返卡住。

## 数据流

### 搜索

```
用户搜索 ──→ search_video ──→ 并行查询全部健康源
                │
        ┌───────┴─────────┐
        │ Channel (mpsc)  │
        └───────┬─────────┘
                │
   ┌────────────┴────────────┐
   │ Phase 1: 等首个源有数据 │
   │ → 排序去重 → 立即返回   │
   ├─────────────────────────┤
   │ Phase 2: 后台继续收     │
   │ → emit("search-update") │
   └──────────┬──────────────┘
              │ 事件
   ┌──────────▼──────────┐
   │ 前端 listen + merge │
   └─────────────────────┘
```

### 离线下载

（状态机在 `fm-media`，IO 在 `src-tauri`）

```
详情页「下载」──→ download_add ──→ DownloadQueue.enqueue（去重 / 容量）
                                          │
                     驱动循环 claim：锁内 begin + Pump::new
                                          │
                ┌─────────────────────────┴────────────────────┐
                │ Pump::step（锁外）                            │
                │  head: GET Range bytes=0-0 → 总长度 / 可否分段 │
                │  跳过盘上已有的块 → 拉缺失块                    │
                └─────────────────────────┬────────────────────┘
                                          │
        队列锁内 set_progress / fail(退避) / complete ──→ emit("download-update")
                                          │
                        下载面板渲染进度、暂停 / 取消 / 导出
```

每下完一块就回到锁里看一眼队列状态，所以用户暂停或取消最迟一块之后生效；
游标 = 第一个未落盘的块，重启后重新入队即从断点接着下。
