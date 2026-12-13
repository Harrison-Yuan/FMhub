## 下载 / Download

| 平台 | 文件 |
|---|---|
| macOS（Apple Silicon） | `Zhuiju_<version>_aarch64.dmg` |
| Windows（x64） | `Zhuiju_<version>_x64-setup.exe` |

- macOS：双击 DMG，把「追剧」拖进 Applications。
- Windows：双击 `x64-setup.exe` 安装，默认装到当前用户目录，无需管理员权限。

## 系统要求

- macOS 12 及以上，Apple Silicon（M 系列）芯片
- Windows 10 / 11（x64），需要系统自带 WebView2 运行时（Win11 自带，Win10 一般已随 Edge 安装）
- 需要能访问视频采集源与视频 CDN 的网络环境

## macOS 首次打开提示

当前构建未做 Apple 签名与公证，首次打开如提示「已损坏」或「无法验证开发者」，执行：

```bash
xattr -dr com.apple.quarantine /Applications/追剧.app
```

或右键 App → 打开 → 仍要打开。

## Windows 首次运行提示

安装包未做代码签名，SmartScreen 可能提示「Windows 已保护你的电脑」。点击「更多信息」→「仍要运行」即可。

## 说明

- 本项目仅聚合公开的影视采集接口，不托管、不存储任何视频内容，版权归各来源站点所有。
- 播放失败会自动切换备用线路与来源；全部失败时可手动点「重新播放」或在详情右侧换源。
- 「AI 短剧」分类依赖外部代理：检测到系统代理 / TUN / 代理环境变量后入口才会点亮。
