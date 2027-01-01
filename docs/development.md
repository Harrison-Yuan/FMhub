# 开发指南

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

## 系统依赖（Linux）

```bash
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev build-essential curl wget file \
  libxdo-dev libssl-dev libayatana-appindicator3-dev \
  librsvg2-dev libgtk-3-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev
```

> Release 工作流产出 macOS（aarch64）、Windows（x64）与 Android APK，Linux 需自行构建。

## 重新生成品牌图标

零第三方依赖，产出 icns / ico / 各尺寸 PNG / favicon：

```bash
python3 tools/gen_icon.py
```

## Android APK

本地打 Android TV / 手机 APK（需要 JDK 17、Android SDK + NDK、`ANDROID_HOME` / `NDK_HOME` / `JAVA_HOME`）：

```bash
rustup target add aarch64-linux-android armv7-linux-androideabi i686-linux-android x86_64-linux-android
pnpm build
pnpm tauri android init --apk        # 首次会生成 src-tauri/gen/android
pnpm tauri android build --apk --target arm64-v8a,armeabi-v7a
# 产物：src-tauri/gen/android/app/build/outputs/apk/universal/release/*.apk
```

`tauri android init` 不接受带连字符的 identifier，本仓库桌面端标识沿用历史值，因此本地构建需自行覆盖：
`--config '{"identifier":"com.bqyuan.fm"}'`（CI 已自动处理，含明文流量与 LEANBACK 补丁）。

## 贡献

欢迎贡献！请查看 [API 文档](../API.md) 了解接口规范。

1. Fork 本仓库
2. 创建特性分支：`git checkout -b feat/amazing-feature`
3. 提交更改：`git commit -m 'feat: add amazing feature'`（提交类型前缀会直接进入 Release 更新说明）
4. 推送分支：`git push origin feat/amazing-feature`
5. 提交 Pull Request

发版流程：合并到 `main` 后打 `v*` tag 推送，GitHub Actions 会自动构建 macOS 与 Windows 安装包并发布 Release。
