// ═══════════════════════════════════════════════════════════════════════════════
// HLS 清单解析：URI 改写与子资源枚举
//
// 纯函数实现（不依赖代理/网络），便于单元测试；实际代理地址由调用方通过
// 闭包注入，核心层不关心代理的 URL 格式与鉴权参数。
// ═══════════════════════════════════════════════════════════════════════════════

use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum M3u8Kind {
    /// 主清单里的媒体清单（#EXT-X-STREAM-INF 后的 URL）
    Playlist,
    /// 备选音轨 / 字幕（#EXT-X-MEDIA）
    Alternate,
    /// 媒体分片
    Segment,
    /// 加密密钥（#EXT-X-KEY / #EXT-X-SESSION-KEY）
    Key,
    /// 初始化段（#EXT-X-MAP）
    Map,
}

#[derive(Debug, Clone)]
pub struct M3u8Child {
    pub uri: String,
    pub kind: M3u8Kind,
}

/// 看起来像 m3u8 地址（忽略查询串）
pub fn looks_like_m3u8(url: &str) -> bool {
    url.split('?')
        .next()
        .is_some_and(|path| path.to_ascii_lowercase().ends_with(".m3u8"))
}

/// 取标签行里的 `URI="..."` 值
pub fn tag_uri(line: &str) -> Option<&str> {
    let start = line.find("URI=")? + 4;
    let rest = &line[start..];
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let inner = &rest[1..];
    let end = inner.find(quote)?;
    Some(&inner[..end])
}

/// 改写 m3u8：把所有 URI（裸 URI 行 + 标签内的 URI="..."）替换为代理地址。
///
/// `wrap` 接收解析后的绝对 URL，返回最终交给播放器的地址。
pub fn rewrite(content: &str, base: &Url, wrap: &dyn Fn(&str) -> String) -> String {
    let text = String::from_utf8_lossy(content.as_bytes());
    let mut out = String::with_capacity(text.len() + 1024);
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            out.push('\n');
            continue;
        }
        if line.trim_start().starts_with('#') {
            out.push_str(&rewrite_tag_uris(line, base, wrap));
        } else {
            let uri = line.trim();
            match base.join(uri) {
                Ok(abs) => out.push_str(&wrap(abs.as_str())),
                Err(_) => out.push_str(line),
            }
        }
        out.push('\n');
    }
    out
}

/// 处理 `#EXT-X-KEY/MAP/MEDIA/PART/...` 里的 `URI="..."` 属性
fn rewrite_tag_uris(line: &str, base: &Url, wrap: &dyn Fn(&str) -> String) -> String {
    if !line.contains("URI=") {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len() + 128);
    let mut rest = line;
    while let Some(pos) = rest.find("URI=") {
        out.push_str(&rest[..pos + 4]);
        let after = &rest[pos + 4..];
        match after.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                out.push(quote);
                let inner = &after[1..];
                if let Some(end) = inner.find(quote) {
                    let uri = &inner[..end];
                    match base.join(uri.trim()) {
                        Ok(abs) => out.push_str(&wrap(abs.as_str())),
                        Err(_) => out.push_str(uri),
                    }
                    out.push(quote);
                    rest = &inner[end + 1..];
                } else {
                    out.push_str(inner);
                    rest = "";
                }
            }
            _ => {
                out.push_str(after);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn push_child(out: &mut Vec<M3u8Child>, base: &Url, uri: &str, kind: M3u8Kind) {
    let Ok(abs) = base.join(uri.trim()) else {
        return;
    };
    let value = abs.to_string();
    if !value.starts_with("http://") && !value.starts_with("https://") {
        return;
    }
    if out.iter().any(|child| child.uri == value) {
        return;
    }
    out.push(M3u8Child { uri: value, kind });
}

/// 枚举清单里的子资源（按出现顺序去重）
pub fn collect_children(content: &str, base: &Url) -> Vec<M3u8Child> {
    let mut out = Vec::new();
    let mut pending_playlist = false;
    for raw in content.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#EXT-X-STREAM-INF") {
            pending_playlist = true;
            continue;
        }
        if line.starts_with("#EXT-X-I-FRAME-STREAM-INF") {
            // I-FRAME 清单只用于拖动预览，不参与正常播放预取
            continue;
        }
        if line.starts_with("#EXT-X-MEDIA") {
            if let Some(uri) = tag_uri(line) {
                push_child(&mut out, base, uri, M3u8Kind::Alternate);
            }
            continue;
        }
        if line.starts_with("#EXT-X-KEY") || line.starts_with("#EXT-X-SESSION-KEY") {
            if let Some(uri) = tag_uri(line) {
                push_child(&mut out, base, uri, M3u8Kind::Key);
            }
            continue;
        }
        if line.starts_with("#EXT-X-MAP") {
            if let Some(uri) = tag_uri(line) {
                push_child(&mut out, base, uri, M3u8Kind::Map);
            }
            continue;
        }
        if line.starts_with("#EXT-X-PART") || line.starts_with("#EXT-X-PRELOAD-HINT") {
            if let Some(uri) = tag_uri(line) {
                push_child(&mut out, base, uri, M3u8Kind::Segment);
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let kind = if pending_playlist {
            M3u8Kind::Playlist
        } else {
            M3u8Kind::Segment
        };
        pending_playlist = false;
        push_child(&mut out, base, line, kind);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.example.com/hls/master.m3u8").unwrap()
    }

    fn wrap(abs: &str) -> String {
        format!("PROXY[{}]", abs)
    }

    #[test]
    fn rewrites_segments_and_relative_uris() {
        let content = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:6
#EXTINF:6.0,
seg-1.ts
#EXTINF:6.0,
../sub/seg-2.ts
#EXTINF:6.0,
https://other.example.com/abs.ts
";
        let out = rewrite(content, &base(), &wrap);
        assert!(out.contains("PROXY[https://cdn.example.com/hls/seg-1.ts]"));
        assert!(out.contains("PROXY[https://cdn.example.com/sub/seg-2.ts]"));
        assert!(out.contains("PROXY[https://other.example.com/abs.ts]"));
    }

    #[test]
    fn rewrites_uri_attributes_in_tags() {
        let content = "\
#EXTM3U
#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x01
#EXT-X-MAP:URI=\"init.mp4\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",URI=\"audio/en.m3u8\"
#EXTINF:4.0,
seg.ts
";
        let out = rewrite(content, &base(), &wrap);
        assert!(out.contains("URI=\"PROXY[https://cdn.example.com/hls/key.bin]\""));
        assert!(out.contains("URI=\"PROXY[https://cdn.example.com/hls/init.mp4]\""));
        assert!(out.contains("URI=\"PROXY[https://cdn.example.com/hls/audio/en.m3u8]\""));
    }

    #[test]
    fn collects_children_with_kinds() {
        let content = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1280000
low/index.m3u8
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",URI=\"subs/zh.m3u8\"
#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"
#EXT-X-MAP:URI=\"init.mp4\"
#EXT-X-PART:DURATION=1.0,URI=\"part1.m4s\"
#EXTINF:4.0,
seg1.ts
";
        let children = collect_children(content, &base());
        let kind_of = |uri: &str| {
            children
                .iter()
                .find(|c| c.uri.ends_with(uri))
                .map(|c| c.kind)
        };
        assert_eq!(kind_of("low/index.m3u8"), Some(M3u8Kind::Playlist));
        assert_eq!(kind_of("subs/zh.m3u8"), Some(M3u8Kind::Alternate));
        assert_eq!(kind_of("key.bin"), Some(M3u8Kind::Key));
        assert_eq!(kind_of("init.mp4"), Some(M3u8Kind::Map));
        assert_eq!(kind_of("part1.m4s"), Some(M3u8Kind::Segment));
        assert_eq!(kind_of("seg1.ts"), Some(M3u8Kind::Segment));
    }

    #[test]
    fn detects_m3u8_by_extension_ignoring_query() {
        assert!(looks_like_m3u8("https://x/a/index.m3u8?token=1"));
        assert!(!looks_like_m3u8("https://x/a/index.mp4"));
    }
}
