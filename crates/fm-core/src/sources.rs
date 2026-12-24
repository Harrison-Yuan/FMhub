// ═══════════════════════════════════════════════════════════════════════════════
// 视频源定义、发现与优先级查询策略
//
// 源清单以本地数据库为准（内置源初始化时写入，用户可增删/启停自定义源与
// TVBox 配置）；仅在存储不可用时回退到代码内置常量，保证核心层可独立单测。
// ═══════════════════════════════════════════════════════════════════════════════

use crate::client::CLIENT;
use crate::models::SourceDef;
use crate::storage;

use futures::future::join_all;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

// ─── 默认源定义（首次启动时写入数据库）────────────────────────────────────

/// TVBox 配置地址，从中发现 type=1 的视频源
pub const TVBOX_CONFIGS: &[&str] = &[
    "https://raw.liucn.cc/box/m.json",
    "https://file.alexlin1688.top/my_file/tvbox/alexlin_db06/ok_m01.json",
    "https://9280.kstore.vip/wex.json",
];

/// 可直接播放的苹果 CMS 采集源（type=1 JSON API）
///
/// 2026-12 实测：分类接口、详情接口均可用且返回封面。
/// 不可达的源仍会在运行时被健康检查自动剔除。
pub const BUILTIN_SOURCES: &[(&str, &str)] = &[
    ("无尽资源", "https://api.wujinapi.com/api.php/provide/vod/at/json"),
    ("非凡资源", "https://api.ffzyapi.com/api.php/provide/vod/at/json"),
    ("量子资源", "https://lzizy1.com/api.php/provide/vod"),
    ("索尼资源", "https://suoniapi.com/api.php/provide/vod"),
    ("如意资源", "https://cj.rycjapi.com/api.php/provide/vod"),
    ("天涯资源", "https://tyyszy.com/api.php/provide/vod"),
    ("1080资源", "https://api.1080zyku.com/inc/api_mac10.php"),
    ("百度采集", "https://api.apibdzy.com/api.php/provide/vod"),
    ("火狐资源", "https://hhzyapi.com/api.php/provide/vod"),
    ("U酷资源", "https://api.ukuapi88.com/api.php/provide/vod"),
    ("ikun资源", "https://ikunzyapi.com/api.php/provide/vod"),
    ("电影天堂", "https://caiji.dyttzyapi.com/api.php/provide/vod"),
];

// ─── 优先级查询策略 ─────────────────────────────────────────────────────────

/// 判断是否为内置稳定源
pub fn is_builtin_source(name: &str) -> bool {
    BUILTIN_SOURCES.iter().any(|(n, _)| *n == name)
}

/// 按优先级并行收集异步任务结果
///
/// 阶段 1：内置源优先（builtin_timeout 内等待）
/// 阶段 2：其它源次之（tvbox_timeout 内等待）
/// 返回所有成功完成的结果（按完成顺序）
pub async fn collect_priority<T>(
    sources: &[SourceDef],
    build: impl Fn(&SourceDef) -> tokio::task::JoinHandle<T>,
    builtin_timeout: std::time::Duration,
    tvbox_timeout: std::time::Duration,
    cancelled: Option<Arc<AtomicBool>>,
) -> Vec<T> {
    let mut builtin = FuturesUnordered::new();
    let mut tvbox = FuturesUnordered::new();

    for src in sources {
        let task = build(src);
        if is_builtin_source(&src.name) {
            builtin.push(task);
        } else {
            tvbox.push(task);
        }
    }

    let mut results = Vec::new();

    // Phase 1: builtin sources
    if !builtin.is_empty() {
        let deadline = tokio::time::sleep(builtin_timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                result = builtin.next() => {
                    match result {
                        Some(Ok(r)) => results.push(r),
                        Some(_) => {},
                        None => break,
                    }
                }
                _ = &mut deadline => {
                    if let Some(ref flag) = cancelled {
                        flag.store(true, Ordering::Relaxed);
                    }
                    break;
                }
            }
        }
    }

    // Phase 2: 其它来源
    if !tvbox.is_empty() {
        let deadline = tokio::time::sleep(tvbox_timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                result = tvbox.next() => {
                    match result {
                        Some(Ok(r)) => results.push(r),
                        Some(_) => {},
                        None => break,
                    }
                }
                _ = &mut deadline => {
                    if let Some(ref flag) = cancelled {
                        flag.store(true, Ordering::Relaxed);
                    }
                    break;
                }
            }
        }
    }

    results
}

// ─── 源发现 ────────────────────────────────────────────────────────────────

/// 从 TVBox 配置 JSON 提取 type=1 XML API 源
fn extract_type1(text: &str) -> Vec<SourceDef> {
    let mut out = Vec::new();
    let cleaned = strip_comments(text);
    let val: serde_json::Value = match serde_json::from_str(&cleaned) {
        Ok(v) => v,
        Err(_) => return out,
    };
    let sites = val
        .get("sites")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array().map(|a| a));
    let sites = match sites {
        Some(s) => s,
        None => return out,
    };

    for site in sites {
        let obj = match site.as_object() {
            Some(o) => o,
            None => continue,
        };
        let _t = match obj.get("type").and_then(|v| v.as_i64()) {
            Some(1) => 1,
            _ => continue,
        };
        let api = match obj.get("api").and_then(|v| v.as_str()) {
            Some(a) if a.starts_with("http") => a.to_string(),
            _ => continue,
        };
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("未知")
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        out.push(SourceDef { name, url: api });
    }
    out
}

/// 去掉配置里自带的查询串（如 `?ac=list`），只保留 base，
/// 便于与内置源去重，也避免拼出 `...?ac=list/?ac=detail` 这类坏地址。
pub fn normalize_api_url(url: &str) -> String {
    let base = match url.find('?') {
        Some(index) => &url[..index],
        None => url,
    };
    base.trim_end_matches('/').to_string()
}

fn strip_comments(json: &str) -> String {
    let mut r = String::with_capacity(json.len());
    let c: Vec<char> = json.chars().collect();
    let mut i = 0;
    // 去掉 BOM，部分配置以 UTF-8 BOM 开头会让 serde_json 直接解析失败
    if i < c.len() && c[i] == '\u{feff}' {
        i += 1;
    }
    while i < c.len() {
        if c[i] == '"' {
            r.push('"');
            i += 1;
            while i < c.len() {
                // 配置里常见未转义的控制字符（换行/制表），serde_json 会报
                // "invalid control character"；这里统一替换为空格。
                let ch = c[i];
                if ch == '\\' && i + 1 < c.len() {
                    r.push(ch);
                    i += 1;
                    r.push(c[i]);
                } else if ch == '"' {
                    r.push(ch);
                    break;
                } else if ch < ' ' {
                    r.push(' ');
                } else {
                    r.push(ch);
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if c[i] == '/' && i + 1 < c.len() && c[i + 1] == '/' {
            i += 2;
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            if i < c.len() {
                r.push('\n');
                i += 1;
            }
            continue;
        }
        r.push(c[i]);
        i += 1;
    }
    r
}

/// 中文域名转 punycode（reqwest 需要 ASCII 主机名）
pub fn idn_encode(url: &str) -> String {
    use url::Url;
    if let Ok(p) = Url::parse(url) {
        return p.to_string();
    }
    if let Some(pos) = url.find("://") {
        let (s, rest) = url.split_at(pos + 3);
        let host_end = rest
            .find(|c: char| c == '/' || c == ':')
            .unwrap_or(rest.len());
        let host = &rest[..host_end];
        if host.bytes().any(|b| b > 127) {
            if let Ok(p) = Url::parse(&format!("{}{}/", s, host)) {
                if let Some(h) = p.host_str() {
                    return format!("{}{}{}", s, h, &rest[host_end..]);
                }
            }
        }
    }
    url.to_string()
}

static SOURCES_CACHE: OnceLock<Mutex<Option<Vec<SourceDef>>>> = OnceLock::new();

fn cache_cell() -> &'static Mutex<Option<Vec<SourceDef>>> {
    SOURCES_CACHE.get_or_init(|| Mutex::new(None))
}

/// 清空源缓存（源配置变更后调用，下次查询重新读取数据库与 TVBox 配置）
pub fn invalidate_cache() {
    if let Ok(mut guard) = cache_cell().lock() {
        *guard = None;
    }
}

/// 收集所有可用视频源（启用的内置/自定义源 + 启用 TVBox 配置发现的 type=1 源）
pub async fn collect_sources() -> Vec<SourceDef> {
    if let Ok(guard) = cache_cell().lock() {
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
    }

    let mut sources: Vec<SourceDef> = if storage::is_ready() {
        storage::enabled_sources()
    } else {
        BUILTIN_SOURCES
            .iter()
            .map(|(n, u)| SourceDef {
                name: n.to_string(),
                url: u.to_string(),
            })
            .collect()
    };

    let tvbox_configs: Vec<String> = if storage::is_ready() {
        storage::enabled_tvbox_urls()
    } else {
        TVBOX_CONFIGS.iter().map(|s| s.to_string()).collect()
    };

    if !tvbox_configs.is_empty() {
        let mut seen: HashSet<String> = sources.iter().map(|s| s.url.clone()).collect();
        let mut tasks = Vec::new();
        for raw in tvbox_configs {
            let u = idn_encode(&raw);
            tasks.push(tokio::spawn(async move {
                let resp = CLIENT
                    .get(&u)
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                    .ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                resp.bytes()
                    .await
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).to_string())
            }));
        }
        for r in join_all(tasks).await {
            if let Ok(Some(text)) = r {
                for s in extract_type1(&text) {
                    // 部分配置使用中文域名，reqwest 需要 ASCII 主机名，统一转 punycode
                    let url = idn_encode(&normalize_api_url(&s.url));
                    if seen.insert(url.clone()) {
                        let name = s.name.trim().to_string();
                        if !name.is_empty() {
                            sources.push(SourceDef { name, url });
                        }
                    }
                }
            }
        }
    }

    eprintln!("[sources] {} 个采集源（启用中）", sources.len());
    if let Ok(mut guard) = cache_cell().lock() {
        *guard = Some(sources.clone());
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_type1_sites_ignoring_comments_and_bad_entries() {
        let config = r#"{
            // 注释行
            "sites": [
                {"key": "a", "name": "好源", "type": 1, "api": "https://a.example.com/api.php/provide/vod/?ac=list"},
                {"key": "b", "name": "JS源", "type": 3, "api": "csp_JS"},
                {"key": "c", "name": "坏源", "type": 1, "api": "not-a-url"},
                {"key": "d", "name": "", "type": 1, "api": "https://d.example.com/api"}
            ]
        }"#;
        let sites = extract_type1(config);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].name, "好源");
        assert_eq!(
            normalize_api_url(&sites[0].url),
            "https://a.example.com/api.php/provide/vod"
        );
    }

    #[test]
    fn strips_comments_but_keeps_urls_in_strings() {
        let text = r#"{"a": "http://x/y", // tail comment
        "b": 1}"#;
        let cleaned = strip_comments(text);
        let value: serde_json::Value = serde_json::from_str(&cleaned).unwrap();
        assert_eq!(value["a"], "http://x/y");
    }
}
