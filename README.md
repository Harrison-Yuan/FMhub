<p align="center">
  <img src="src-tauri/icons/icon.png" width="120" height="120" alt="FM">
</p>

<h1 align="center">FM</h1>

<p align="center">
  <strong>多源聚合视频搜索与播放客户端</strong>
  <br>
  一次搜索，同时问遍十余家资源站；哪条线路快就播哪条。桌面、电视、手机同一套体验。
</p>

<p align="center">
  <a href="https://github.com/Harrison-Yuan/FMhub/releases">
    <img src="https://img.shields.io/github/v/release/Harrison-Yuan/FMhub?style=flat&label=%E6%9C%80%E6%96%B0%E7%89%88%E6%9C%AC&color=007aff" alt="Release">
  </a>
  <a href="https://github.com/Harrison-Yuan/FMhub/actions/workflows/release.yml">
    <img src="https://img.shields.io/github/actions/workflow/status/Harrison-Yuan/FMhub/release.yml?style=flat&label=%E6%9E%84%E5%BB%BA%E7%8A%B6%E6%80%81&color=34c759" alt="Build">
  </a>
  <a href="https://github.com/Harrison-Yuan/FMhub/blob/main/LICENSE">
    <img src="https://img.shields.io/badge/license-MIT-blue?style=flat&color=ff9500" alt="License">
  </a>
  <img src="https://img.shields.io/badge/tauri-2.0-5856d6?style=flat" alt="Tauri">
  <img src="https://img.shields.io/badge/react-19-007aff?style=flat" alt="React">
  <img src="https://img.shields.io/badge/artplayer-5-ff2d55?style=flat" alt="ArtPlayer">
</p>

<p align="center">
  <a href="#下载">下载</a> ·
  <a href="#截图">截图</a> ·
  <a href="#功能亮点">功能亮点</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#文档">文档</a> ·
  <a href="#免责声明">免责声明</a>
</p>

---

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

## 功能亮点

### 搜得到 — 聚合搜索

- **多源聚合** — 并行查询十余家 Apple CMS 采集源，结果按片名去重分组、按相关性排序
- **增量返回** — 先到先返：首批结果立即展示，后续源通过事件逐步追加，无需等待全部返回
- **分类发现** — 电影、电视剧、综艺、动漫四大类，各源分类表动态构建并落库；同义分类名先归一再翻译，分类浏览按条目自身分类做家族比对
- **短剧频道** — 黄豆 / 91 / 黄果 / 肉视频 4 个 AI 短剧插件源在前，红果短剧官网公开源排后（只公开前几集，详情页会明确提示）
- **热播精选与无限滚动** — 首页按各源热度排出横向榜单条；搜索结果分片渲染、滚动到底自动追加

### 看得爽 — 播放体验

- **ArtPlayer 播放器** — 倍速、画中画、截图、AirPlay、清晰度档位（自动 / 1080P / 720P / 480P / 兼容，HLS 有界降档）；m3u8 走 hls.js，失败自动回退原生；同时支持 MP4 等直链
- **画面呈现** — 适应 / 铺满 / 拉伸 / 氛围铺满 / 保持宽度 5 种铺放模式（按剧记忆），另有画面锐化、关灯模式、播放防休眠
- **弹幕系统** — 自部署 Cloudflare Workers 弹幕源，SQLite 本地缓存 24 小时；按同名 / 前缀 / 别名 / 年份 / 季号打分择优、按集数精确匹配，对不上宁缺不残；支持显示开关、透明度、字号、速度与屏蔽词
- **自动连播** — 播完弹 5 秒「下一集」倒计时浮层；支持上一集 / 下一集与 `Alt + ←/→`；片头片尾可按剧设置秒数自动跳过

### 不断播 — 稳定性

- **自动换源** — 播放失败、首帧超时（12s）或「有声黑屏」时按失败分类自动换线路、再换源，并回到同一集
- **多线路竞速** — 起播前用不到 1 秒的预算并发探测最快可用线路；起播后后台继续竞速，换线时优先切到最快线路；坏主机进入指数退避冷却
- **本地 HTTP 代理** — 内置代理直连 CDN，绕过系统代理；自动注入 Referer 与鉴权头并随分片透传，上游 403/404/410 自动退化策略重试
- **源健康巡检** — 一键巡检全部启用源：延迟 EWMA、连续失败冷却与出片率，四级判定直接标在源列表并参与搜索排序，快照落 SQLite
- **扩展源运行时** — QuickJS 沙箱加载插件脚本，引擎池常驻复用；「能直连就绝不绕代理」双通道试探，国内站开了代理也不绕海外出口
- 内置源、代理通道与健康策略详见 [数据源](docs/sources.md)

### 随时看 — 缓存与离线

- **两级媒体缓存** — 清单 / 分片 / KEY 走整响应缓存，MP4 按 512KB 对齐分块缓存；内存层之上再加磁盘层（配额 LRU、崩溃自愈），来回拖动进度不重复回源
- **离线下载** — 详情页一键下载当前集：队列串行、失败指数退避、暂停 / 取消立即让位；重启后可断点续传，下完可导出成单个 mp4
- **自适应预取** — 按缓冲余量、线路实测延迟与剩余集数决定往后预热几集，主窗口与小窗共用一份结论
- **继续观看** — 首页显示看到第几集与进度时间，重开自动续播；详情页直接落到上次看到的那一集并标记看了一半的剧集

### 全平台 — 大屏与手机

- **悬浮小窗（桌面端）** — 把正在看的一集摘到置顶小窗，主窗口回到列表继续挑片；选集、换线路、换源自动同步，关闭小窗后主窗口按进度接着播，窗口位置与尺寸记忆
- **TV 模式** — 一键切换 10-foot 大屏界面，方向键完成选片、选集与播放，遥控器与键盘等价 → [TV 模式与电视盒子](docs/tv-mode.md)
- **Android TV 盒子** — 电视盒子 APK（arm64 / armv7），首启默认 TV 模式，带 LEANBACK 桌面入口，侧载即用 → [TV 模式与电视盒子](docs/tv-mode.md)
- **Android 手机** — 顶部横滑分类导航；竖屏播放器在上 / 选集在下，横屏播放器铺满 / 选集停靠右侧，按钮收成「⋯」并让开刘海与挖孔 → [Android 手机版](docs/android-phone.md)
- **深色玻璃界面** — 近黑底、玻璃面板、发丝边与靛蓝品牌渐变

## 下载

从 [Releases](https://github.com/Harrison-Yuan/FMhub/releases) 下载最新版本：

| 平台 | 文件 |
|------|------|
| macOS（Apple Silicon） | `FM_<version>_aarch64.dmg` |
| Windows（x64） | `FM_<version>_x64-setup.exe` |
| Android TV（电视盒子） | `FM_<version>_android-tv.apk` |
| Android 手机 | `FM_<version>_android-phone.apk` |

- 每个 Release 附带 `SHA256SUMS-*.txt`，可用 `shasum -a 256 -c` 校验。
- macOS 未做签名与公证，首次打开如提示「已损坏」，执行 `xattr -dr com.apple.quarantine /Applications/FM.app`，或右键 App → 打开 → 仍要打开。
- Windows 安装包为当前用户安装（无需管理员权限）；未做代码签名，SmartScreen 提示时选择「更多信息 → 仍要运行」。
- Android 两个包同包名、同签名，装一个即可，后装的覆盖前一个并保留观看进度与收藏。

### 系统要求

- macOS 12 及以上，Apple Silicon（M 系列）芯片
- Windows 10 / 11（x64），需系统自带 WebView2 运行时
- Android TV 盒子 / 手机：Android 7.0（API 24）及以上，arm64 或 armv7
- 需要能访问视频采集源与视频 CDN 的网络环境

## 快速开始

```bash
git clone https://github.com/Harrison-Yuan/FMhub.git
cd FMhub

corepack enable && pnpm install   # 依赖锁定 pnpm 9

pnpm tauri dev                    # 开发模式
pnpm tauri build                  # 构建生产版本
```

Linux 系统依赖、本地打 Android APK、重新生成图标与发版流程见 [开发指南](docs/development.md)。

## 文档

| 文档 | 内容 |
|------|------|
| [TV 模式与电视盒子](docs/tv-mode.md) | 大屏布局、遥控器 / 键盘映射、Android TV 安装与已知限制 |
| [Android 手机版](docs/android-phone.md) | 手机版式、横竖屏与挖孔 / 刘海适配 |
| [架构与技术栈](docs/architecture.md) | 技术选型、分层架构、数据流、缓存与下载设计 |
| [数据源](docs/sources.md) | 内置采集源、插件短剧源、通道与 TLS / 健康策略 |
| [常见问题](docs/faq.md) | 播放失败、弹幕、离线下载、分类 0 结果、海报缺失等 |
| [开发指南](docs/development.md) | 本地构建、Linux 依赖、Android APK、贡献与发版流程 |
| [API 文档](API.md) | Apple CMS 接口规范与实测验证记录 |

## 免责声明

> 本应用仅供学习和研究用途。应用本身不存储、不托管、不传播任何视频内容，仅作为搜索工具聚合展示来自公开第三方接口的数据。所有视频内容的版权归原始权利人所有。用户应遵守所在地法律法规，仅用于合法目的。如有侵权，请联系相关资源站处理。使用本应用即代表同意上述条款。

## 许可证

[MIT](./LICENSE)

## 致谢

- [Apple CMS / maccms](https://github.com/magicblack/maccms10) — 视频数据标准
- [ArtPlayer](https://artplayer.org) — 优秀的播放器
- [danmu_api](https://github.com/huangxd-/danmu_api) — 弹幕聚合 API
- [TVBox](https://github.com/CatVodTVOfficial/TVBoxOSC) — 资源发现
- [rquickjs](https://github.com/DelSkayn/rquickjs) / [QuickJS](https://bellard.org/quickjs/) — 插件沙箱运行时
