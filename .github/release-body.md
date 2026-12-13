## 下载 / Download

| 平台 | 文件 |
|---|---|
| macOS（Apple Silicon） | `Zhuiju_<version>_aarch64.dmg` |

下载 DMG 后双击打开，把「追剧」拖进 Applications 即可。

## 系统要求

- macOS 12 及以上，Apple Silicon（M 系列）芯片
- 需要能访问视频采集源与视频 CDN 的网络环境

## macOS 首次打开提示

当前构建未做 Apple 签名与公证，首次打开如提示「已损坏」或「无法验证开发者」，执行：

```bash
xattr -dr com.apple.quarantine /Applications/追剧.app
```

或右键 App → 打开 → 仍要打开。

## 说明

- 本项目仅聚合公开的影视采集接口，不托管、不存储任何视频内容，版权归各来源站点所有。
- 播放失败通常是采集源失效或网络不可达，可在应用内切换源重试。
