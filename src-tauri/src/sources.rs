// ═══════════════════════════════════════════════════════════════════════════════
// 视频源定义、发现与优先级查询策略
// ═══════════════════════════════════════════════════════════════════════════════

use crate::client::CLIENT;
use crate::models::SourceDef;

use futures::future::join_all;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;

// ─── 源定义 ────────────────────────────────────────────────────────────────

/// 调试模式：单源验证
///
/// 设为 `Some("源名称")` 时只使用该源，便于逐平台验证。
/// 设为 `None` 则使用全部源（正式模式）。
pub const DEBUG_SINGLE_SOURCE: Option<&str> = None;

/// 调试模式：仅使用 TVBox 发现源，跳过内置源
/// 设为 `true` 时跳过 BUILTIN_SOURCES，仅从 TVBox 配置中发现源
pub const DEBUG_TVBOX_ONLY: bool = false;

/// TVBox 配置 URL 列表，从中发现 type=1 的视频源
const TVBOX_CONFIGS: &[&str] = &[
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
/// 阶段 2：TVBox 源次之（tvbox_timeout 内等待）
/// 返回所有成功完成的结果（按完成顺序）
///
/// 若 `cancelled` 在某阶段超时后被设为 true，提醒调用方后续可中止相关工作。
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

    // Phase 2: TVBox sources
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
fn normalize_api_url(url: &str) -> String {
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

fn idn_encode(url: &str) -> String {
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

/// 收集所有可用视频源（内置源 + TVBox 发现的 type=1 源）
///
/// 当 `DEBUG_SINGLE_SOURCE` 设为 `Some(name)` 时，仅返回匹配的单个源，
/// 用于逐平台验证。设为 `None` 时返回全部源（正式模式）。
pub async fn collect_sources() -> Vec<SourceDef> {
    // 已有缓存则直接返回
    {
        let cache = SOURCES_CACHE.get_or_init(|| Mutex::new(None));
        let guard = cache.lock().await;
        if let Some(ref cached) = *guard {
            return cached.clone();
        }
    }

    let mut sources: Vec<SourceDef> = if DEBUG_TVBOX_ONLY {
        eprintln!("[sources] debug: 跳过内置源，仅使用 TVBox 发现源");
        Vec::new()
    } else {
        BUILTIN_SOURCES
            .iter()
            .map(|(n, u)| SourceDef {
                name: n.to_string(),
                url: u.to_string(),
            })
            .collect()
    };

    // TVBox 动态发现（除非单源调试模式中使用了已知源名称）
    if DEBUG_SINGLE_SOURCE.is_none() {
        let mut seen: HashSet<String> = sources.iter().map(|s| s.url.clone()).collect();
        let mut tasks = Vec::new();
        for &url in TVBOX_CONFIGS {
            let u = idn_encode(url);
            tasks.push(tokio::spawn(async move {
                if let Ok(resp) = CLIENT.get(&u).send().await {
                    if resp.status().is_success() {
                        if let Ok(bytes) = resp.bytes().await {
                            return Some(String::from_utf8_lossy(&bytes).to_string());
                        }
                    }
                }
                None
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

    // ── 单源调试模式过滤 ──
    if let Some(debug_name) = DEBUG_SINGLE_SOURCE {
        sources.retain(|s| {
            let matched = s.name.contains(debug_name);
            if !matched {
                eprintln!("[sources] debug: 跳过 {}", s.name);
            }
            matched
        });
        eprintln!("[sources] debug: 仅使用 \"{}\" ({} 个源)", debug_name, sources.len());
    } else {
        eprintln!("[sources] {} type=1 XML API 源", sources.len());
    }

    *SOURCES_CACHE.get().unwrap().lock().await = Some(sources.clone());
    sources
}


