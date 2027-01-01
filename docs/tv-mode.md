# TV 模式与电视盒子

同一份应用内置 10-foot 大屏模式：桌面端（macOS / Windows）可手动切换，**Android TV 盒子上默认即为 TV 模式**（手机不会自动进入，见 [Android 手机版](./android-phone.md)）。

## 进入方式

- Android TV（电视盒子）：首启自动进入，无需任何设置
- Android 手机：默认普通触屏界面；把手机投屏到电视想放大控件时，用顶部导航右侧的「TV 模式」切过去
- 桌面端：侧栏底部「TV 模式」按钮，或按 `T` 切换；选择会写入本地，下次启动自动恢复
- 网页预览调试可用 `?tv=1` 强制开启

## 遥控器 / 键盘映射

| 按键 | 作用 |
|------|------|
| 方向键 | 在按钮、卡片、剧集之间移动焦点（按屏幕位置就近选择） |
| Enter / OK | 确认：打开详情、切换分类、选集、播放 / 暂停 |
| Backspace / Esc | 返回上一级 |
| 方向键（播放器聚焦时） | 左右 = 快进 / 快退；上下 = 离开播放器去选集（不会把遥控器困在画面里） |

## 布局

- 侧栏 288px、导航与搜索框 54px 高，卡片按 `minmax(220px, 1fr)` 自适应：1080p 约 6 列，720p 约 4 列
- 详情抽屉加宽到 430px，剧集按钮、分类胶囊同步放大
- 焦点元素带靛蓝描边与外发光，自动滚动到可视区域

## 操作说明

- 进入详情后播放器自动接管焦点，左右键即可快进快退；按上下键走到选集 / 线路列表，按 Backspace / Esc 返回列表
- 输入框内左右键保留光标移动，上下键退出输入框继续导航
- 用鼠标 / 触屏点过某个控件后，焦点高亮会跟过去，方向键从那里继续

## Android TV（电视盒子）

电视盒子专用 APK 与桌面版一起发布，同一个 Release 里下载 `FM_<version>_android-tv.apk`（universal 包，同时包含 arm64 与 armv7）。

### 安装

1. 下载 APK 到 U 盘，或用电脑 / 手机连线：`adb install FM_<version>_android-tv.apk`
2. 盒子上通过文件管理器安装，需在「设置 → 安全」里允许**未知来源 / 安装外部应用**
3. 部分定制桌面（当贝、MBOX 等）需在「我的应用」里找到 FM；原生 Android TV 已注册 LEANBACK 入口，会出现在应用行里

### 要求与已知限制

- Android 7.0（API 24）及以上；Tauri 2 不支持更老的系统，老盒子请用桌面版
- 依赖系统 WebView（Chrome / WebView APK）提供的视频解码能力，极老固件可能缺少 HLS(MSE) 支持
- 遥控器的**物理返回键**由系统处理，会直接退出应用；请用应用内的返回入口或 Esc 映射返回列表
- 电视盒子一般没有可读的系统代理配置，插件源会先试直连、不通再退回代理，海外站点在盒子上仍可能全部不可用；Apple CMS 聚合搜索与红果短剧官网可直连，不受影响

### 构建方式

推 `v*` tag 时由 [release-android.yml](../.github/workflows/release-android.yml) 以 `tv` / `phone` 两个矩阵任务自动交叉编译（Rust → `aarch64-linux-android` / `armv7-linux-androideabi`）并用 Gradle 打包。两个包的代码与包名完全相同，只在生成的 `AndroidManifest` 上有差别（电视版声明 LEANBACK 入口并把触屏标为可选）。签名密钥跑一次 [android-keystore.yml](../.github/workflows/android-keystore.yml) 生成并写入仓库 secrets；未配置时用 debug 临时签名（换正式签名需先卸载旧版）。

本地构建步骤见 [开发指南](./development.md)。
