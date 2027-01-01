<p align="center">
  <img src="src-tauri/icons/icon.png" width="120" height="120" alt="FM">
</p>

<h1 align="center">FM</h1>

<p align="center">
  <strong>多源聚合视频搜索桌面应用</strong>
  <br>
  聚合多家视频资源站，搜你所想，看你想看
</p>

> **⚠️ 免责声明**  
> 本应用仅供学习和研究用途。应用本身不存储、不托管、不传播任何视频内容，仅作为搜索工具聚合展示来自公开第三方接口的数据。所有视频内容的版权归原始权利人所有。用户应遵守所在地法律法规，仅用于合法目的。如有侵权，请联系相关资源站处理。使用本应用即代表同意上述条款。

<p align="center">
  <a href="https://github.com/Harrison-Yuan/FMhub/releases">
    <img src="https://img.shields.io/github/v/release/Harrison-Yuan/FMhub?style=flat&label=最新版本&color=007aff" alt="Release">
  </a>
  <a href="https://github.com/Harrison-Yuan/FMhub/actions/workflows/release.yml">
    <img src="https://img.shields.io/github/actions/workflow/status/Harrison-Yuan/FMhub/release.yml?style=flat&label=构建状态&color=34c759" alt="Build">
  </a>
  <a href="https://github.com/Harrison-Yuan/FMhub/blob/main/LICENSE">
    <img src="https://img.shields.io/badge/license-MIT-blue?style=flat&color=ff9500" alt="License">
  </a>
  <img src="https://img.shields.io/badge/tauri-2.0-5856d6?style=flat" alt="Tauri">
  <img src="https://img.shields.io/badge/react-19-007aff?style=flat" alt="React">
  <img src="https://img.shields.io/badge/artplayer-5-ff2d55?style=flat" alt="ArtPlayer">
</p>

<p align="center">
  <a href="#features">功能</a> ·
  <a href="#screenshots">截图</a> ·
  <a href="#tv-mode">TV 模式</a> ·
  <a href="#android-tv">Android TV</a> ·
  <a href="#android-手机">Android 手机</a> ·
  <a href="#download">下载</a> ·
  <a href="#quick-start">快速开始</a> ·
  <a href="#tech-stack">技术栈</a> ·
  <a href="#architecture">架构</a> ·
  <a href="#sources">数据源</a> ·
  <a href="#faq">常见问题</a>
</p>

---

## 功能

- **多源聚合搜索** — 并行查询十余家 Apple CMS 资源站，结果按片名去重分组、按相关性排序
- **增量返回** — 先到先返，首批结果立即展示，后续源通过事件逐步追加，无需等待全部返回
- **分类发现** — 电影、电视剧、综艺、动漫四大类，各源 `class` 接口动态构建分类表并落 SQLite（跨源 type_id 不通用，静态标准表只做兜底，逐源限时、学到一个存一个）；采集站的片子只挂在叶子分类上，浏览一级分类会被展开成该源自己的叶子分类并按源序与页码轮转，后端一次调用即聚合多源；同义分类名（国产剧 / 内地剧 / 大陆剧）先归一再翻译；分类浏览按条目自己声明的分类做家族比对，源把「香港剧」挂在标准 `t=4` 上时不会再混进动漫
- **短剧频道** — 黄豆 / 91 / 黄果 / 肉视频 4 个 AI 短剧插件源在前，红果短剧官网公开源排最后（官网只公开每部剧前几集，详情页会明确提示）；所有源始终列出，能不能打开取决于网络通道试探结果，不再按代理状态隐藏
- **首页热播精选** — 按各源播放热度排出横向榜单条，海报卡片带排名徽标与更新备注
- **ArtPlayer 播放器** — 倍速、画中画、截图、AirPlay、清晰度档位（自动 / 1080P / 720P / 480P / 兼容，HLS 有界降档）；m3u8 走 hls.js（worker + 大缓冲），失败自动回退原生；解析器同时支持 MP4 等直链
- **画面呈现** — 适应 / 铺满 / 拉伸 / 氛围铺满 / 保持宽度 5 种铺放模式（按剧记忆）、播放画面锐化、关灯模式、播放时防休眠（macOS `caffeinate`、Linux `systemd-inhibit`、Windows `SetThreadExecutionState`，安卓 Wake Lock 兜底）
- **弹幕系统** — 自部署 Cloudflare Workers 弹幕源，SQLite 本地缓存 24 小时；候选作品按「同名 / 前缀包含 / 别名译名 / 年份 / 季号 / 名称长度」打分择优，集数按 `episodeNumber` 与标题双路匹配，对不上就宁缺不残（不会把第 1 集的弹幕套到第 12 集上）；支持显示开关、透明度、字号、滚动速度与屏蔽词设置
- **跨源剧集与自动换源** — 同一部片聚合多个来源，可手动切换；播放失败、首帧超时（12s）或「有声黑屏」时按失败分类自动换线路、再换源，并回到同一集
- **多线路竞速** — 进详情起播前先用不到 1 秒的预算并发探测同一集的其他线路，直接从最快的可用线路起播；起播后继续后台竞速，失败换线时优先切到最快的可用线路；坏主机进入指数退避冷却
- **自动连播** — 播完先弹 5 秒「下一集」倒计时浮层，可立即播放或取消；支持上一集/下一集按钮与 `Alt + ←/→`，开关状态本地记忆；片头/片尾可按剧设置秒数自动跳过（最多 600s，保留安全区）
- **悬浮小窗**（桌面端）— 把正在看的一集摘到置顶小窗，主窗口回到列表继续挑片；选集、换线路、换源自动同步到小窗，小窗内可连播；关闭小窗后主窗口按小窗写下的进度接着播，窗口位置与尺寸记忆
- **继续观看** — 记录最近观看与每集播放进度，首页卡片显示看到第几集与进度时间，重开自动续播；同时记住每部剧上次看到的集，重开详情页直接落到那一集而不是第一集；详情页选集标记看了一半的剧集并提示已续播
- **本地视频代理** — 内置 HTTP 代理直连 CDN，绕过系统代理；自动注入 Referer 与 CDN 鉴权头，m3u8 改写时随分片透传；上游 403/404/410 时自动退化 Referer 策略重试并按主机记忆 30 分钟
- **两级媒体缓存** — 清单/分片/KEY 走整响应缓存；MP4 直链按 512KB 对齐分块缓存，任意 Range 由块拼装，来回拖动进度不再重复回源；内存层之上再加磁盘层（配额 LRU、崩溃后扫描自愈），看过的窗口重启还在
- **离线下载** — 同一套分块磁盘缓存直接当下载存储：详情页一键下载当前集，队列串行占带宽、失败指数退避、暂停/取消立即让位；重启后重新入队会从已落盘的块接着下（断点续传），下完可导出成单个 mp4
- **预取窗口自适应** — 按「当前位置还剩多少缓冲 + 线路实测延迟 + 后面还剩几集」决定往后预热几集：快见底时不预取，缓冲充裕才探两集；已预取与退避台账收在后端，主窗口和小窗共用一份结论
- **源健康巡检** — 源管理一键巡检全部启用源（并发受限、单源限时）：连通性 EWMA 延迟、连续失败退避冷却、以及「连得上但搜不出东西」的出片率，四级判定（正常 / 偏慢 / 失效 / 未测）直接标在源列表上并用于搜索排序；快照落 SQLite，重启不白观测
- **代理模式检测** — 识别环境变量 / TUN 虚拟网卡 / macOS 系统代理（`scutil`），只用于底部状态提示和「先试哪条通道」，不再决定哪些源可见
- **扩展源运行时** — 以 QuickJS 沙箱加载插件脚本接入额外视频源，常驻引擎池复用（冷启动 4.8s → 复用 409ms）；请求走「能直连就绝不绕代理」的双通道试探，用户开了代理时国内站也不会被绕到海外出口，验证可用的通道按插件记忆
- **无限滚动** — 分组卡片按页分片渲染，滚动到底自动追加，进入详情时暂停后台翻页
- **TV 模式** — 一键切换 10-foot 大屏界面，控件放大、卡片自适应栅格；方向键即可完成选片、选集与播放，遥控器按键与键盘等价
- **Android TV 版** — 电视盒子 APK（arm64 / armv7），首启默认 TV 模式，带 LEANBACK 桌面入口，侧载即用
- **Android 手机版** — 同一份代码的手机 APK：顶部横滑分类导航，竖屏播放器在上 / 选集在下、横屏播放器铺满整屏 / 选集变右侧浮层，播放器顶部按钮自动收成一颗「⋯」并让开刘海与挖孔，按触屏与窄屏自动切换，不会默认套上 10-foot 界面
- **深色玻璃界面** — 视觉基线对齐 meetra 官网：近黑底、玻璃面板、发丝边与靛蓝品牌渐变

## 截图

<p align="center">
  <img src="screenshots/discover.png" width="100%" alt="首页">
  <br>
  <em>首页 — 分类浏览与搜索入口</em>
</p>

<p align="center">
  <img src="screenshots/search-results.png" width="100%" alt="搜索结果页">
  <br>
  <em>搜索结果 — 多源聚合、同名去重分组</em>
</p>

<p align="center">
  <img src="screenshots/detail.png" width="100%" alt="详情与播放">
  <br>
  <em>详情页 — 播放器、剧集列表与来源切换</em>
</p>

## TV 模式

同一份应用内置大屏模式：桌面端（macOS / Windows）可手动切换，**Android TV 盒子上默认即为 TV 模式**（手机不会自动进入，见下）。

**进入方式**

- Android TV（电视盒子）：首启自动进入，无需任何设置
- Android 手机：默认普通触屏界面；把手机投屏到电视想放大控件时，用顶部导航右侧的「TV 模式」切过去
- 桌面端：侧栏底部「TV 模式」按钮，或按 `T` 切换；选择会写入本地，下次启动自动恢复
- 网页预览调试可用 `?tv=1` 强制开启

**遥控器 / 键盘映射**

| 按键 | 作用 |
|------|------|
| 方向键 | 在按钮、卡片、剧集之间移动焦点（按屏幕位置就近选择） |
| Enter / OK | 确认：打开详情、切换分类、选集、播放 / 暂停 |
| Backspace / Esc | 返回上一级 |
| 方向键（播放器聚焦时） | 左右 = 快进 / 快退；上下 = 离开播放器去选集（不会把遥控器困在画面里） |

**布局**

- 侧栏 288px、导航与搜索框 54px 高，卡片按 `minmax(220px, 1fr)` 自适应：1080p 约 6 列，720p 约 4 列
- 详情抽屉加宽到 430px，剧集按钮、分类胶囊同步放大
- 焦点元素带靛蓝描边与外发光，自动滚动到可视区域

**说明**

- 进入详情后播放器自动接管焦点，左右键即可快进快退；按上下键走到选集 / 线路列表，按 Backspace / Esc 返回列表
- 输入框内左右键保留光标移动，上下键退出输入框继续导航
- 用鼠标 / 触屏点过某个控件后，焦点高亮会跟过去，方向键从那里继续

### Android TV（电视盒子）

电视盒子专用 APK 与桌面版一起发布，同一个 Release 里下载 `FM_<version>_android-tv.apk`（universal 包，同时包含 arm64 与 armv7）。

**安装**

1. 下载 APK 到 U 盘，或用电脑 / 手机连线：`adb install FM_<version>_android-tv.apk`
2. 盒子上通过文件管理器安装，需在「设置 → 安全」里允许**未知来源 / 安装外部应用**
3. 部分定制桌面（当贝、MBOX 等）需在「我的应用」里找到 FM；原生 Android TV 已注册 LEANBACK 入口，会出现在应用行里

**要求与已知限制**

- Android 7.0（API 24）及以上；Tauri 2 不支持更老的系统，老盒子请用桌面版
- 依赖系统 WebView（Chrome / WebView APK）提供的视频解码能力，极老固件可能缺少 HLS(MSE) 支持
- 遥控器的**物理返回键**由系统处理，会直接退出应用；请用应用内的返回入口或 Esc 映射返回列表
- 电视盒子一般没有可读的系统代理配置，插件源会先试直连、不通再退回代理，海外站点在盒子上仍可能全部不可用；Apple CMS 聚合搜索与红果短剧官网可直连，不受影响

**构建方式**：推 `v*` tag 时由 [release-android.yml](.github/workflows/release-android.yml) 以 `tv` / `phone` 两个矩阵任务自动交叉编译（Rust → `aarch64-linux-android` / `armv7-linux-androideabi`）并用 Gradle 打包。两个包的代码与包名完全相同，只在生成的 `AndroidManifest` 上有差别（电视版声明 LEANBACK 入口并把触屏标为可选）。签名密钥跑一次 [android-keystore.yml](.github/workflows/android-keystore.yml) 生成并写入仓库 secrets；未配置时用 debug 临时签名（换正式签名需先卸载旧版）。

### Android 手机

手机版 APK 为 `FM_<version>_android-phone.apk`，与电视版同包名（`com.bqyuan.fm`）、同签名，**装一个即可**，后装的会覆盖前一个并保留观看进度与收藏。

**安装**

1. 手机浏览器打开 Releases 下载 APK，或用电脑连线：`adb install FM_<version>_android-phone.apk`
2. 系统提示「未知来源」时按引导允许该来源安装即可

**手机版式说明**

- 侧栏变成顶部横滑导航条（分类、短剧、源管理都是胶囊按钮），228px 固定侧栏不再吃掉半个屏幕
- 竖屏详情页上下堆叠：播放器按屏宽排 16:9 在上、选集与线路占满宽度在下
- 横屏详情页播放器吃满整屏高度，选集**停靠**在右侧（默认收起，点画面右缘带「选集」字样的把手展开），不覆盖画面；顶部导航压成一条薄带
- 横竖屏下播放器都完整落在可视区内：竖屏按屏宽排 16:9 且上限取 `48dvh`（`vh` 含已被系统 UI 收走的高度，会把画面底边顶出去），横屏抽屉停靠而非浮层，实测遮挡面积为 0
- 横屏主题单独设 `windowLayoutInDisplayCutoutMode=shortEdges`（`values-land-v27`），画面能伸进挖孔区真正贴边；竖屏保持系统避让，不让刘海横切 16:9 画面
- 触屏命中区按 44px 下限（导航胶囊、抽屉把手、⋯ 按钮），并关掉 WebView 默认的点击高亮与长按选中
- 播放器顶部那排按钮（清晰度 / 画面 / 增强 / 跳过 / 弹幕 / 竞速 / 小窗 / 下载 / 防休眠 / 关灯）在手机上默认收成一颗「⋯」，展开是右上角滚动面板，不再压住画面顶部；返回键同步只留图标
- 上述浮层与按钮都按 `env(safe-area-inset-*)` 让开状态栏与挖孔，并带 24px 下限兜底（内核不上报 insets 时也不会钻到摄像头底下）；`100dvh` 适配浏览器地址栏
- 判定口径是「有触屏且短边 ≤ 500px」，标记打在 `<html data-handheld>` 上，折叠屏外屏、转屏与分屏都会重算；平板更想要大屏界面时手动切 TV 模式即可

## 下载

从 [Releases](https://github.com/Harrison-Yuan/FMhub/releases) 下载最新版本：

| 平台 | 文件 |
|------|------|
| macOS（Apple Silicon） | `FM_<version>_aarch64.dmg` |
| Windows（x64） | `FM_<version>_x64-setup.exe` |
| Android TV（电视盒子） | `FM_<version>_android-tv.apk` |
| Android 手机 | `FM_<version>_android-phone.apk` |

- 每个 Release 附带 `SHA256SUMS-macos.txt` / `SHA256SUMS-windows.txt` / `SHA256SUMS-android-tv.txt` / `SHA256SUMS-android-phone.txt`，可用 `shasum -a 256 -c` 校验。
- macOS 未做签名与公证，首次打开如提示「已损坏」，执行：

  ```bash
  xattr -dr com.apple.quarantine /Applications/FM.app
  ```

  或右键 App → 打开 → 仍要打开。
- Windows 安装包为当前用户安装（无需管理员权限）；未做代码签名，SmartScreen 提示时选择「更多信息 → 仍要运行」。

### 系统要求

- macOS 12 及以上，Apple Silicon（M 系列）芯片
- Windows 10 / 11（x64），需系统自带 WebView2 运行时（Win11 自带，Win10 通常随 Edge 安装）
- Android TV 盒子 / 手机：Android 7.0（API 24）及以上，arm64 或 armv7
- 需要能访问视频采集源与视频 CDN 的网络环境

## 快速开始

```bash
# 1. 克隆仓库
git clone https://github.com/Harrison-Yuan/FMhub.git
cd FMhub

# 2. 安装依赖（packageManager 锁定 pnpm 9）
corepack enable && pnpm install

# 3. 开发模式（自动起 Vite + 编译 Rust + 打开窗口）
pnpm tauri dev

# 4. 构建生产版本
pnpm tauri build
```

仅调试前端可用 `pnpm dev:web`（无 Tauri 后端，接口调用会失败）。

**重新生成品牌图标**（零第三方依赖，产出 icns / ico / 各尺寸 PNG / favicon）：

```bash
python3 tools/gen_icon.py
```

**系统依赖**（Linux）：

```bash
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev build-essential curl wget file \
  libxdo-dev libssl-dev libayatana-appindicator3-dev \
  librsvg2-dev libgtk-3-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev
```

> Release 工作流产出 macOS（aarch64）、Windows（x64）与 Android TV（APK），Linux 需自行构建。

**本地打 Android TV APK**（需要 JDK 17、Android SDK + NDK、`ANDROID_HOME` / `NDK_HOME` / `JAVA_HOME`）：

```bash
rustup target add aarch64-linux-android armv7-linux-androideabi i686-linux-android x86_64-linux-android
pnpm build
pnpm tauri android init --apk        # 首次会生成 src-tauri/gen/android
pnpm tauri android build --apk --target arm64-v8a,armeabi-v7a
# 产物：src-tauri/gen/android/app/build/outputs/apk/universal/release/*.apk
```

`tauri android init` 不接受带连字符的 identifier，本仓库桌面端标识沿用历史值，因此本地构建需自行覆盖：
`--config '{"identifier":"com.bqyuan.fm"}'`（CI 已自动处理，含明文流量与 LEANBACK 补丁）。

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

## 架构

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

- **API 请求**：Apple CMS 采集源走 `CLIENT` 直连；插件源（扩展源）在 `PARK_DIRECT_*`（强制 `no_proxy`）与 `PARK_CLIENT_*`（尊重系统代理）之间自动分流 —— 没验证过的源先试直连，manifest 标了 `vpnHint` 或本地已知被墙/被劫持的先试代理，成功后把可用通道记在进程内，失败再换另一条；两条通道的严格证书都失败后才允许宽松证书重试。HTTP 403/500 原样交回插件，不算通道问题、不触发切换。
- **视频与海报**：统一经内置代理（`127.0.0.1:<port>/proxy`，带一次性访问令牌）取流，绕过系统 HTTP 代理，避免 Clash 规则把 CDN 绕远。
- **代理内部拆分**：`proxy/cache.rs` 管两级缓存（整响应 + 512KB 对齐分块，Range 由块拼装），`proxy/race.rs` 管多线路并发探测、打分排序与主机 EWMA/冷却，`proxy/download.rs` 只做「取字节 / 落盘」两个接缝的实现；`proxy.rs` 负责协议解析与转发。
- **TUN 模式**：虚拟网卡代理会拦截本地回环，检测到后在播放器顶部提示配置直连规则。
- **核心分层**：数据模型、搜索/详情编排、SQLite 存储、播放决策与诊断都在独立 crate `crates/fm-core`（无 Tauri/UI 依赖，可单测、可复用到移动端）；`src-tauri` 只做命令封装与事件转发。CI 会跑 `cargo test --workspace` 与前端 `tsc + vite build`。
- **通用媒体层 `crates/fm-media`**：分块字节规范（`chunk`）、磁盘块缓存（`disk`）、健康追踪与四级判定（`health`）、预取窗口与退避台账（`prefetch`）、下载队列状态机（`download`）都在这里，**刻意不含任何 HTTP 客户端、站点/协议知识、UI 或框架依赖**，时间一律由调用方注入（单调毫秒），因此全部逻辑可脱离真实时钟单测。换下一个项目时：把整个 crate 目录拷过去，加一条路径依赖，再实现 `download::Fetcher`（取数）与 `download::BlockSink`（落盘）两个 trait 即可；本项目对应的胶水层就是 `src-tauri/src/proxy/download.rs` 那一百来行。
  - 下载队列有两种驱动方式：`drive()` 一口气跑完一个任务；`Pump` 一次只推进一块且**不碰队列**，本项目用后者，于是队列锁只在写进度的一瞬间被持有，暂停 / 取消 / 刷新进度不会被一次网络往返卡住。

### 数据流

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

离线下载（状态机在 `fm-media`，IO 在 `src-tauri`）：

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

## 数据源

内置 12 个 Apple CMS（maccms）采集接口：

| 数据源 | 类型 | 说明 |
|--------|------|------|
| 无尽资源 / 非凡资源 / 量子资源 | 内置 | 内容全、稳定性好，优先参与首批返回 |
| 索尼资源 / 如意资源 / 天涯资源 | 内置 | 电影与剧集覆盖互补 |
| 1080资源 / 百度采集 / 火狐资源 | 内置 | 补充同名影片的可播线路 |
| U酷资源 / ikun资源 / 电影天堂 | 内置 | 多码率与短剧补充 |
| 用户自定义源 | 手动 | 侧栏「源管理」添加任意 Apple CMS 接口，可停用/删除 |
| TVBox 发现源 | 动态 | 从 TVBox 配置中自动发现 `type=1` 接口，配置可在「源管理」增删/启停 |
| AI 短剧（插件源） | 插件 | QuickJS 沙箱加载插件脚本，黄豆 / 91 / 黄果 / 肉视频 4 站；始终列出，国内直连普遍被劫持或不可达，由插件自动挑可用通道 |
| 红果短剧（官网公开源） | 插件 | 直连 hongguoduanju.com，支持分类、热播榜与官网公开分集（前几集）播放；内嵌片单索引搜索；排在短剧源最后 |

> 所有数据均来自公开的采集接口，应用仅做聚合展示，不存储任何视频内容。
>
> 网络通道：每个源都是「能直连就绝不绕代理」，直连不通才退回系统代理；可用通道分别按源（采集源，
> 健康状态持久化在本地 SQLite）与按插件（进程内记忆）保留，下次直接按已验证的通道访问。
> 因此用户开不开代理都能看国内直连资源，需要代理的源在有代理时也能正常工作。
> 试探顺序是「所有通道的严格证书校验都失败，才允许宽松证书」——国内直连被运营商劫持时返回的是
> 自签证书假页面，严格优先可以避免把劫持页当成可用通道记下来。
>
> 源健康策略：连续失败 3 次的源进入指数退避冷却（15s → 30s → 60s 封顶），冷却期内不参与查询；
> 冷却一结束就重新纳入候选，只是按健康分排到最后，不会一次抖动就把源雪藏几分钟。
>
> TLS 策略：默认先用系统证书链严格校验，只有证书配置不规范的源/CDN 在校验失败时才回退宽松
> 模式并记录日志；可在「源管理」关闭该回退以强制严格校验。
>
> 本地片库：搜索结果与详情会写入本地 SQLite 索引，离线/弱网时关键词搜索自动回退到本地缓存。

新增内置数据源：在 `crates/fm-core/src/sources.rs` 的 `BUILTIN_SOURCES` 中添加条目（首次启动会写入数据库），
接口格式见 [API.md](./API.md)；终端用户可直接在「源管理」里添加自定义源。

## 常见问题

<details>
<summary><strong>视频播放失败？</strong></summary>

应用按以下顺序自动兜底，无需手动干预：

1. hls.js 播放（多码率自适应）→ 失败回退原生 HLS
2. 首帧 12 秒未出画或报错 → 自动切换到同片的**其他播放线路**
3. 线路穷尽 → 自动切换到**其他来源**，并回到当前这一集
4. 全部失败 → 显示错误遮罩，可点「重新播放」重来，或在详情右侧手动选源

仍然失败时通常是网络问题：
- 关闭系统代理 / VPN，或在代理客户端把视频 CDN 域名加入直连/绕过规则
- 检测到 TUN 虚拟网卡模式时播放器顶部会有提示，按提示配置直连规则
</details>

<details>
<summary><strong>TV 模式怎么用？需要专门的遥控器吗？</strong></summary>

- 桌面端：侧栏底部「TV 模式」按钮或按 `T` 切换，选择会记住，下次启动自动恢复；Android TV 版首启默认就是 TV 模式
- 不需要专用遥控器：电视盒子 / 智能电视的遥控器发出的方向键、确认、返回都是标准键盘事件，应用直接识别；蓝牙遥控器、无线键盘同理
- 播放器聚焦时左右键快进快退，上下键走到选集 / 线路，Backspace 或 Esc 返回列表
- 窗口较小时建议最大化或全屏使用，栅格会随宽度自动增减列数
- 电视盒子直接用 Release 里的 `FM_<version>_android.apk` 侧载，见 [Android TV](#android-tv)
</details>

<details>
<summary><strong>侧栏「短剧」入口里有哪些源？红果怎么只显示前几集？</strong></summary>

短剧频道列出全部插件源：黄豆、91、黄果、肉视频 4 个 AI 短剧站排在前面，红果短剧官网排在最后——官网只对访客公开每部剧的前几集，不算完整资源，所以不再当作首选入口。所有源始终可见，不会被代理状态隐藏；源 chip 上的「·需代理」只是提示该站通常需要代理（黄豆、91、黄果、肉视频都是），红果官网国内可直连，「·不可用」表示插件脚本本身没加载成功（检测顺序：环境变量 `HTTP(S)_PROXY` → TUN 虚拟网卡 → macOS 系统代理 `scutil --proxy`）。

请求会先把「证书严格可信」的通道试完（未验证过的源先试直连，已知需要代理的先试代理，成功后按插件记忆），两条通道都不通才回退宽松证书 —— 因为国内直连被运营商劫持时会返回一张自签证书的反诈提示页，若把它当成可用通道记下来，站点就永久打不开了。

红果官网的完整剧集在红果 App 内，需要客户端签名接口；因此详情页会写明「官网仅公开前 N 集」，并列出所有可播放分集。红果官网搜索接口带浏览器签名校验，插件内改为在已浏览/已自动抓取的片单索引里搜索。
</details>

<details>
<summary><strong>搜索不到结果怎么办？</strong></summary>

- 尝试更短的关键词（部分源不支持多词精确匹配）
- 检查网络连接：应用对每个源先直连、被墙时自动切系统代理，无需手动配置
- 用左侧分类浏览代替关键词搜索，分类树按各源实际返回构建
- 连续失败的源会进入冷却（15s 起指数翻倍、最长 60s），冷却结束自动重新参与
</details>

<details>
<summary><strong>分类页（电影 / 电视剧…）为什么有时是 0 资源？</strong></summary>

采集源的一级分类大多不直接挂片子，分类页靠并发各二级分类聚合而来，一次点击就是
「子分类数 × 参与源数」个请求；再叠上被劫持的源要绕系统代理（单源实测 4–6s），
只要并发互相挤兑或等待窗口比源延迟短，整页就会返回 0 条，看起来像源全挂了。

应用侧的处理：

- 上游请求全局共用一把在飞闸门（默认 16），一次点击不会把源站和本地代理同时打爆
- 分类浏览的等待窗口按最慢可用源放宽到 8s（关键词搜索仍走增量事件早退）
- 前端「全部」视图只并发 4 个子分类，到一批画一批，不等全部返齐
- 分类首屏做 5 分钟短期缓存，切走再回来直接吃缓存，不会因为一次抖动刷成空白
- 失败源只在冷却期内不参与（最长 60s），冷却结束重新排队，按健康分排到最后
</details>

<details>
<summary><strong>为什么详情页只有少数几个源？</strong></summary>

详情页会聚合所有可用源的同名视频。源较少时：
- 跨源标题匹配已做归一化（去空格、去标点、全角转半角），仍要求片名基本一致
- 只保留可播放的 m3u8 线路，HTML 分享页源会被过滤
- 各源返回需要时间，后台聚合仍在进行，稍等即可
</details>

<details>
<summary><strong>无限滚动不加载新内容？</strong></summary>

搜索结果一次性拉取后按每页 20 组分片展示：
- 后端每页最多请求 99 条，尽量拉满
- 滚动到底部自动追加下一批；增量推送的数据到达后继续滚动即可见
- 进入详情页时后台翻页会暂停，返回后继续
</details>

<details>
<summary><strong>弹幕不显示 / 加载失败？</strong></summary>

弹幕数据通过自部署的 Cloudflare Workers 获取：
1. 部署 [huangxd-/danmu_api](https://github.com/huangxd-/danmu_api) 到 Cloudflare Workers
2. 改 `crates/fm-core/src/danmaku.rs` 里的 `DANMAKU_WORKERS_BASE` 常量，或用环境变量 `FM_DANMAKU_BASE` 覆盖（无需重新构建界面）
3. 建议绑定自定义域名（`*.workers.dev` 在国内可能被限速）
4. 开启系统代理时，弹幕客户端会自动走代理访问 Workers（与视频源直连互不干扰）

弹幕有 SQLite 本地缓存（24 小时过期），第二次播放同一集不再远程请求。
若某集一直没有弹幕，多半是弹幕库里对不上：匹配按「同名 / 前缀 / 别名 / 年份 / 季号」打分，
低于置信阈值就宁缺不残，日志里会打出 `[danmaku] 候选 N 个里没有与「片名」对得上的作品`。
</details>

<details>
<summary><strong>离线下载存在哪里？怎么改配额？</strong></summary>

下载与「边看边缓存」共用同一套分块磁盘缓存，目录为应用数据目录下的 `media-cache/`
（macOS：`~/Library/Application Support/<应用Id>/media-cache`），按流分目录存放
`meta.json` + 若干 `<块号>.bin`，总配额按整条流 LRU 淘汰。

- 配额用设置项 `disk_cache_mb` 调（单位 MB，默认 4096，范围 256–65536），改完重启生效：
  `sqlite3 <数据目录>/fm.db "INSERT OR REPLACE INTO settings(key,value) VALUES('disk_cache_mb','8192')"`
- 单条流最多占配额的 1/4，避免一部 4K 片把别的节目全挤掉
- 下完的集在下载面板点「导出」，会合并成单个 mp4 写到 `<数据目录>/downloads/`
- 目录不可用时自动退回纯内存缓存，只记一条日志，不影响播放
</details>

<details>
<summary><strong>海报/封面不显示？</strong></summary>

海报统一经本地代理加载并绕过系统代理。若仍不显示：
- 查看控制台 `[fetch] '源名' item 'xxx' has NO poster` — 出现说明接口本身没有返回封面字段
- 列表页无封面多为采集源列表接口未带 `vod_pic`，改用分类浏览或换源即可
- 不同源的海报域名可达性不同，切换来源通常能解决
</details>

<details>
<summary><strong>如何重置播放进度与「继续观看」？</strong></summary>

观看进度、最近观看、收藏与设置都存在本地 SQLite 数据库（应用数据目录 `fm.db`；旧版 `localStorage` 数据首次启动会自动导入）。悬停「继续观看 / 我的收藏」卡片右上角的删除按钮可逐条移除；收藏也可在详情页取消。删除数据库文件可整体重置（会同时清空源配置）。
</details>

## 贡献

欢迎贡献！请查看 [API 文档](./API.md) 了解接口规范。

1. Fork 本仓库
2. 创建特性分支：`git checkout -b feat/amazing-feature`
3. 提交更改：`git commit -m 'feat: add amazing feature'`（提交类型前缀会直接进入 Release 更新说明）
4. 推送分支：`git push origin feat/amazing-feature`
5. 提交 Pull Request

发版流程：合并到 `main` 后打 `v*` tag 推送，GitHub Actions 会自动构建 macOS 与 Windows 安装包并发布 Release。

## 许可证

[MIT](./LICENSE)

## 致谢

- [Apple CMS / maccms](https://github.com/magicblack/maccms10) — 视频数据标准
- [ArtPlayer](https://artplayer.org) — 优秀的播放器
- [danmu_api](https://github.com/huangxd-/danmu_api) — 弹幕聚合 API
- [TVBox](https://github.com/CatVodTVOfficial/TVBoxOSC) — 资源发现
- [rquickjs](https://github.com/DelSkayn/rquickjs) / [QuickJS](https://bellard.org/quickjs/) — 插件沙箱运行时
