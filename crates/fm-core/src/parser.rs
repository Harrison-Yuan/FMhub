// ═══════════════════════════════════════════════════════════════════════════════
// 数据解析工具函数
// ═══════════════════════════════════════════════════════════════════════════════

use crate::models::{EpisodeItem, SourceGroup, VideoXml};

/// 解析剧集列表（扁平结构）
pub fn parse_episodes(from: &str, urls: &str) -> Vec<EpisodeItem> {
    let urls = urls.replace("$$$", "$$");
    let from = from.replace("$$$", "$$");
    if urls.is_empty() {
        return vec![];
    }
    if urls.contains("$$") {
        let fs: Vec<&str> = from.split("$$").collect();
        let us: Vec<&str> = urls.split("$$").collect();
        let mut r = Vec::new();
        for (i, u) in us.iter().enumerate() {
            r.extend(parse_eps(u, fs.get(i).copied().unwrap_or("")));
        }
        r
    } else {
        parse_eps(&urls, "")
    }
}

/// 解析按来源分组的剧集列表
///
/// 只保留「能直接播」的线路：m3u8 或已知媒体扩展名（mp4/mkv/mov/webm/flv/ts）。
/// 分享页、player.php?url= 这类需要先解析的 HTML 地址会被过滤掉，
/// 否则它们会占掉一个分组并在自动换线时白白消耗一次超时。
pub fn parse_source_groups(from: &str, urls: &str) -> Vec<SourceGroup> {
    let urls = urls.replace("$$$", "$$");
    let from = from.replace("$$$", "$$");
    if urls.is_empty() {
        return vec![];
    }
    if !urls.contains("$$") {
        // 单一来源
        if !group_is_playable(&urls) {
            return vec![];
        }
        let eps = parse_episodes(&from, &urls);
        let label = if from.is_empty() {
            "默认".to_string()
        } else {
            from.clone()
        };
        return vec![SourceGroup {
            source_name: label,
            episodes: eps,
        }];
    }
    let fs: Vec<&str> = from.split("$$").collect();
    let us: Vec<&str> = urls.split("$$").collect();
    let mut m3u8_groups = Vec::new();
    for (i, u) in us.iter().enumerate() {
        let name = fs.get(i).copied().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        if !group_is_playable(u) {
            continue;
        }
        let eps = parse_eps(u, name);
        if !eps.is_empty() {
            m3u8_groups.push(SourceGroup {
                source_name: name.to_string(),
                episodes: eps,
            });
        }
    }
    m3u8_groups
}

/// 该分组的剧集里是否存在可直接播放的地址
fn group_is_playable(urls: &str) -> bool {
    urls.split('#')
        .filter_map(|part| part.split_once('$').map(|(_, url)| url).or(Some(part)))
        .any(|url| is_playable_url(url.trim()))
}

/// 判断单个地址是否为可直接播放的媒体地址
pub fn is_playable_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    // 清单地址常把 .m3u8 放在 query 里（?url=x.m3u8），先整体匹配
    if trimmed.contains(".m3u8") {
        return true;
    }
    // 去掉 query / hash 后看路径末段的扩展名
    let path = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let last = path.rsplit('/').next().unwrap_or("");
    if last.is_empty() {
        return false;
    }
    const PLAYABLE: [&str; 6] = ["mp4", "mkv", "mov", "webm", "flv", "ts"];
    match last.rsplit_once('.') {
        Some((stem, ext)) => {
            !stem.is_empty() && PLAYABLE.contains(&ext.to_ascii_lowercase().as_str())
        }
        None => false,
    }
}

fn parse_eps(s: &str, prefix: &str) -> Vec<EpisodeItem> {
    s.split('#')
        .filter_map(|part| {
            let p = part.trim();
            if p.is_empty() {
                return None;
            }
            let (l, u) = p.split_once('$').unwrap_or(("播放", p));
            Some(EpisodeItem {
                label: if prefix.is_empty() {
                    l.trim().into()
                } else {
                    format!("{}·{}", prefix, l.trim())
                },
                url: u.trim().into(),
            })
        })
        .collect()
}

/// 从 XML 格式的剧集数据中提取剧集列表
pub fn extract_xml_episodes(v: &VideoXml) -> Vec<EpisodeItem> {
    if let Some(ref dl) = v.dl {
        if let Some(ref dd) = dl.dd {
            return dd
                .clone()
                .extract()
                .into_iter()
                .filter_map(|d| d.value)
                .flat_map(|val| {
                    val.trim()
                        .split('#')
                        .filter_map(|part| {
                            let p = part.trim();
                            if p.is_empty() {
                                return None;
                            }
                            let (l, u) = p.split_once('$').unwrap_or(("播放", p));
                            Some(EpisodeItem {
                                label: l.trim().into(),
                                url: u.trim().into(),
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
        }
    }
    if let Some(ref url) = v.url {
        if !url.is_empty() {
            return vec![EpisodeItem {
                label: "播放".into(),
                url: url.clone(),
            }];
        }
    }
    vec![]
}

/// 标准化标题用于去重和跨源匹配
///
/// 移除所有空白字符、全角字符转半角、常见标点符号移除，
/// 确保 "星辰变第五季" == "星辰变 第五季" == "星辰变·第五季"。
pub fn normalize_title(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            'ａ'..='ｚ' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            'Ａ'..='Ｚ' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '０'..='９' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '（' => '(',
            '）' => ')',
            '《' | '》' | '·' | '•' | '、' | '，' | '。' | '：' | '＂' | '「' | '」' | '『' | '』' => ' ',
            '\u{3000}' => ' ',
            _ => c,
        })
        .collect::<String>()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

/// 修复 poster URL：相对路径补全为绝对路径
pub fn resolve_poster(poster: &str, api_base: &str) -> String {
    let p = poster.trim();
    if p.is_empty() {
        return String::new();
    }
    if p.starts_with('/') {
        let base = api_base.trim_end_matches('/');
        if let Some(pos) = base.find("://") {
            let after_scheme = &base[pos + 3..];
            if let Some(slash) = after_scheme.find('/') {
                let domain = &base[..pos + 3 + slash];
                return format!("{}{}", domain, p);
            }
            return format!("{}{}", base, p);
        }
        return p.to_string();
    }
    p.to_string()
}

/// 从剧集标签中提取数字序号
pub fn extract_episode_num(label: &str) -> Option<i32> {
    if let Ok(n) = label.trim().parse::<i32>() {
        return Some(n);
    }
    let re = regex::Regex::new(r"(\d+)").ok()?;
    re.captures(label)
        .and_then(|c| c.get(1)?.as_str().parse::<i32>().ok())
}

/// URL 编码
pub fn urlencode(s: &str) -> String {
    let mut r = String::with_capacity(s.len() * 3);
    for c in s.chars() {
        match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => r.push(c),
            ' ' => r.push_str("%20"),
            _ => {
                for b in c.to_string().bytes() {
                    r.push_str(&format!("%{:02X}", b));
                }
            }
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_group_episodes_with_prefix() {
        let from = "量子源$$非凡源";
        let urls = "第1集$https://a/1.m3u8#第2集$https://a/2.m3u8$$第1集$https://b/1.m3u8";
        let eps = parse_episodes(from, urls);
        assert_eq!(eps.len(), 3);
        assert_eq!(eps[0].label, "量子源·第1集");
        assert_eq!(eps[0].url, "https://a/1.m3u8");
        assert_eq!(eps[2].label, "非凡源·第1集");
    }

    #[test]
    fn source_groups_skip_non_m3u8_lines() {
        let from = "分享页$$量子源$$红牛";
        let urls = "https://share/page$$第1集$https://a/1.m3u8$$第1集$https://b/1.m3u8";
        let groups = parse_source_groups(from, urls);
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|g| g.source_name != "分享页"));
        assert_eq!(groups[0].source_name, "量子源");

        // 完全没有可播地址的源整体过滤
        let groups = parse_source_groups("干源", "第1集$https://x/share.html");
        assert!(groups.is_empty());
    }

    #[test]
    fn accepts_direct_media_links_and_query_embedded_playlists() {
        // MP4 直链（红果官网、部分 TVBox 配置）不再被当作不可播而丢掉
        let from = "红果$$量子";
        let urls = "第1集$https://v.example.com/a/b.mp4#第2集$https://v.example.com/c.mp4$$第1集$https://a/1.m3u8";
        let groups = parse_source_groups(from, urls);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].source_name, "红果");
        assert_eq!(groups[0].episodes.len(), 2);

        // .m3u8 出现在 query 里也算可播
        assert!(is_playable_url("https://x/play?url=%2Fa%2Fb.m3u8"));
        assert!(is_playable_url("https://x/1.MP4?sign=abc"));
        assert!(is_playable_url("https://x/seg-1.ts"));
        // HTML 页面与无扩展名路径不可播
        assert!(!is_playable_url("https://x/player.php?id=1"));
        assert!(!is_playable_url("https://x/detail/"));
        assert!(!is_playable_url(""));
        // 点只在目录名里出现时不算扩展名
        assert!(!is_playable_url("https://x/v1.2/clip"));
    }

    #[test]
    fn normalizes_title_and_episode_numbers() {
        assert_eq!(normalize_title(" 星辰变 · 第五季 "), "星辰变第五季");
        assert_eq!(normalize_title("ＡＢＣ（一）"), "abc(一)");
        assert_eq!(extract_episode_num("第12集"), Some(12));
        assert_eq!(extract_episode_num("12"), Some(12));
        assert_eq!(extract_episode_num("全集"), None);
        assert_eq!(urlencode("庆余年 2"), "%E5%BA%86%E4%BD%99%E5%B9%B4%202");
    }

    #[test]
    fn resolves_relative_poster_against_api_domain() {
        assert_eq!(
            resolve_poster("/upload/p.jpg", "https://cdn.example.com/api.php/provide/vod"),
            "https://cdn.example.com/upload/p.jpg"
        );
        assert_eq!(
            resolve_poster("https://img.example.com/p.jpg", "https://x/api"),
            "https://img.example.com/p.jpg"
        );
        assert_eq!(resolve_poster("  ", "https://x/api"), "");
    }
}
