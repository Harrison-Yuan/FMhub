// ═══════════════════════════════════════════════════════════════════════════════
// HTTP 客户端 & 源健康缓存
// ═══════════════════════════════════════════════════════════════════════════════

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36";

/// 全局 HTTP 客户端（no_proxy 绕过系统代理，直连国内视频源 CDN）
pub static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(15))
        .connect_timeout(std::time::Duration::from_secs(8))
        .http1_only()
        .pool_max_idle_per_host(8)
        .user_agent(UA)
        .danger_accept_invalid_certs(true)
        .build()
        .expect("reqwest::Client init failed")
});

/// 弹幕专用 HTTP 客户端（尊重系统代理，Clash 开启时可访问 Cloudflare Workers）
pub static DANMAKU_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .connect_timeout(std::time::Duration::from_secs(10))
        .http1_only()
        .user_agent(UA)
        .danger_accept_invalid_certs(true)
        .build()
        .expect("danmaku Client init failed")
});

/// Park 插件源专用客户端（尊重系统代理）
///
/// Hentai-Park 的 AI 短剧站均标注 vpnHint，需要走代理；
/// 因此不能用 no_proxy 的 CLIENT，改用与弹幕客户端一致的“尊重系统代理”策略。
pub static PARK_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .connect_timeout(std::time::Duration::from_secs(10))
        .http1_only()
        .pool_max_idle_per_host(8)
        .user_agent(UA)
        .danger_accept_invalid_certs(true);

    // reqwest 只自动读取环境变量代理；macOS「系统代理」模式需显式接上。
    let has_env_proxy = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"]
        .iter()
        .any(|k| std::env::var(k).map(|v| !v.is_empty()).unwrap_or(false));
    if !has_env_proxy {
        if let Some(url) = crate::system_proxy_url() {
            if let Ok(proxy) = reqwest::Proxy::all(&url) {
                builder = builder.proxy(proxy);
            }
        }
    }

    builder.build().expect("park Client init failed")
});

/// 采集源代理客户端：仅在检测到系统代理时创建。
///
/// 背景：部分采集源（量子、索尼、天涯、1080、电影天堂等）在国内被墙，
/// 直连 TCP 直接失败，但经系统代理可正常访问。硬 `.no_proxy()` 会让
/// 有代理的用户也用不上这些源，还要白等 connect 超时。
/// 这里提供独立客户端做「直连失败 → 代理重试」，没有代理时为 None。
static SOURCE_PROXY: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    if !crate::proxy_is_enabled() {
        return None;
    }
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .http1_only()
        .pool_max_idle_per_host(8)
        .user_agent(UA)
        .danger_accept_invalid_certs(true);
    let has_env_proxy = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"]
        .iter()
        .any(|k| std::env::var(k).map(|v| !v.is_empty()).unwrap_or(false));
    if !has_env_proxy {
        if let Some(url) = crate::system_proxy_url() {
            if let Ok(proxy) = reqwest::Proxy::all(&url) {
                builder = builder.proxy(proxy);
            }
        }
    }
    builder.build().ok()
});

fn source_proxy_client() -> Option<&'static reqwest::Client> {
    SOURCE_PROXY.as_ref()
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    resp.text().await.map_err(|e| e.to_string())
}

/// 按源的通道策略取文本。
///
/// - 已知必须走代理的源：直接走代理，省掉一次必然失败的直连等待；
/// - 其余源：先直连（快），失败且检测到系统代理时自动回退代理一次；
/// - 代理回退成功后记住该源，后续直接走代理。
pub async fn get_text(api_base: &str, url: &str) -> Result<String, String> {
    if prefers_proxy(api_base) {
        if let Some(client) = source_proxy_client() {
            if let Ok(text) = fetch_text(client, url).await {
                mark_success(api_base);
                return Ok(text);
            }
        }
    }

    match fetch_text(&CLIENT, url).await {
        Ok(text) => {
            mark_success(api_base);
            // 直连已恢复：清掉此前的代理标记
            if prefers_proxy(api_base) {
                set_source_proxy(api_base, false);
            }
            Ok(text)
        }
        Err(direct_error) => {
            if let Some(client) = source_proxy_client() {
                if let Ok(text) = fetch_text(client, url).await {
                    eprintln!("[connect] {} 直连不可用，已切代理", api_base);
                    set_source_proxy(api_base, true);
                    mark_success(api_base);
                    return Ok(text);
                }
            }
            mark_failure(api_base);
            Err(direct_error)
        }
    }
}

/// 源健康状态
struct SourceHealth {
    fail_count: u32,
    last_attempt: Instant,
    /// 该源直连不可达、必须经系统代理
    via_proxy: bool,
}

const MAX_FAILURES: u32 = 3;
const RETRY_INTERVAL_SECS: u64 = 300; // 5 分钟后重试死源

/// 源健康缓存：连续失败 N 次标记不可用，定期重试恢复
static HEALTH_CACHE: OnceLock<Mutex<HashMap<String, SourceHealth>>> = OnceLock::new();

fn with_health<F, R>(f: F) -> R
where
    F: FnOnce(&mut HashMap<String, SourceHealth>) -> R,
{
    let cache = HEALTH_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().expect("health cache lock");
    f(&mut *guard)
}

/// 判断源是否可查询（连续失败 < 3 或已过重试时间）
pub fn is_source_healthy(url: &str) -> bool {
    with_health(|cache| match cache.get(url) {
        None => true,
        Some(h) => {
            if h.fail_count >= MAX_FAILURES {
                h.last_attempt.elapsed() > Duration::from_secs(RETRY_INTERVAL_SECS)
            } else {
                true
            }
        }
    })
}

/// 该源此前已验证必须经系统代理
pub fn prefers_proxy(url: &str) -> bool {
    with_health(|cache| cache.get(url).map(|h| h.via_proxy).unwrap_or(false))
}

/// 记录该源是否必须走代理
pub fn set_source_proxy(url: &str, via_proxy: bool) {
    with_health(|cache| {
        let entry = cache.entry(url.to_string()).or_insert(SourceHealth {
            fail_count: 0,
            last_attempt: Instant::now(),
            via_proxy,
        });
        entry.via_proxy = via_proxy;
    });
    persist_health_cache();
}

/// 标记源查询成功（重置失败计数，保留代理标记）
pub fn mark_success(url: &str) {
    with_health(|cache| {
        let via_proxy = cache.get(url).map(|h| h.via_proxy).unwrap_or(false);
        cache.insert(
            url.to_string(),
            SourceHealth {
                fail_count: 0,
                last_attempt: Instant::now(),
                via_proxy,
            },
        );
    });
    persist_health_cache();
}

/// 标记源查询失败（递增失败计数）
pub fn mark_failure(url: &str) {
    with_health(|cache| {
        let entry = cache.entry(url.to_string()).or_insert(SourceHealth {
            fail_count: 0,
            last_attempt: Instant::now(),
            via_proxy: false,
        });
        entry.fail_count += 1;
        entry.last_attempt = Instant::now();
        eprintln!("[health] {} fail_count={}", url, entry.fail_count);
    });
    persist_health_cache();
}

/// 获取源的健康评分（0=不可用/3=可用），用于搜索结果排序
pub fn source_health_score(api_url: &str) -> u8 {
    with_health(|cache| match cache.get(api_url) {
        Some(h) if h.fail_count == 0 => 3,
        _ => 0,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
// 健康状态持久化
//
// 采集源失效是常态（域名停用、服务器下线）。如果只在内存里记，每次启动都要
// 重新踩一遍死源——connect 超时 8s，用户感知就是「打开应用半天没反应」。
// 落盘后重启即跳过，配合后台探活实现自愈。
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(serde::Serialize, serde::Deserialize)]
struct HealthSnapshot {
    url: String,
    fail_count: u32,
    /// 距上次尝试的秒数（落盘时换算，避免依赖系统时钟绝对值）
    ago_secs: u64,
    #[serde(default)]
    via_proxy: bool,
}

/// 上次落盘时间（unix 秒），用于节流：源失效时会连续触发，不必每次都写盘
static LAST_PERSIST: AtomicU64 = AtomicU64::new(0);

fn health_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let dir = PathBuf::from(home).join(".awesome-zhuiju");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("source-health.json"))
}

/// 启动时恢复健康状态（仅保留仍处于「失效」的源，正常源无需持久化）
pub fn load_health_cache() {
    let Some(path) = health_path() else {
        return;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(list) = serde_json::from_str::<Vec<HealthSnapshot>>(&text) else {
        return;
    };
    let count = list.len();
    with_health(|cache| {
        for item in list {
            cache.insert(
                item.url,
                SourceHealth {
                    fail_count: item.fail_count,
                    last_attempt: Instant::now()
                        .checked_sub(Duration::from_secs(item.ago_secs))
                        .unwrap_or_else(Instant::now),
                    via_proxy: item.via_proxy,
                },
            );
        }
    });
    eprintln!("[health] 已恢复 {} 条记录", count);
}

/// 把当前失效源写入磁盘（5 秒内最多一次）
fn persist_health_cache() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let last = LAST_PERSIST.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 5 {
        return;
    }
    LAST_PERSIST.store(now, Ordering::Relaxed);

    let Some(path) = health_path() else {
        return;
    };
    let snapshots = with_health(|cache| {
        cache
            .iter()
            .filter(|(_, health)| health.fail_count >= MAX_FAILURES || health.via_proxy)
            .map(|(url, health)| HealthSnapshot {
                url: url.clone(),
                fail_count: health.fail_count,
                ago_secs: health.last_attempt.elapsed().as_secs(),
                via_proxy: health.via_proxy,
            })
            .collect::<Vec<_>>()
    });
    match serde_json::to_string(&snapshots) {
        Ok(text) => {
            if let Err(error) = std::fs::write(&path, text) {
                eprintln!("[health] 写入失败: {}", error);
            }
        }
        Err(error) => eprintln!("[health] 序列化失败: {}", error),
    }
}

/// 后台探活：对失效或代理源做一次轻量请求，恢复可达性判定。
///
/// 先试直连（可能是临时抖动或被墙恢复），失败再试代理；
/// 两边都失败就只刷新时间戳，避免每轮都立刻重试。
pub async fn recheck_unhealthy() {
    let targets: Vec<String> = with_health(|cache| {
        cache
            .iter()
            .filter(|(_, health)| health.fail_count >= MAX_FAILURES || health.via_proxy)
            .map(|(url, _)| url.clone())
            .collect()
    });
    if targets.is_empty() {
        return;
    }
    eprintln!("[health] 探活 {} 个源", targets.len());

    let proxy = source_proxy_client();
    let probes = targets.into_iter().map(|url| {
        let probe = format!(
            "{}{}ac=list&pg=1&pagesize=1",
            url,
            if url.contains('?') { "&" } else { "?" }
        );
        async move {
            // 直连
            if probe_ok(&CLIENT, &probe).await {
                return (url, Some(false));
            }
            // 代理
            if let Some(client) = proxy {
                if probe_ok(client, &probe).await {
                    return (url, Some(true));
                }
            }
            (url, None)
        }
    });
    for (url, result) in futures::future::join_all(probes).await {
        match result {
            Some(via_proxy) => {
                eprintln!(
                    "[health] {} 恢复可用{}",
                    url,
                    if via_proxy { "（经代理）" } else { "" }
                );
                set_source_proxy(&url, via_proxy);
                mark_success(&url);
            }
            None => with_health(|cache| {
                if let Some(health) = cache.get_mut(&url) {
                    health.last_attempt = Instant::now();
                }
            }),
        }
    }
    persist_health_cache();
}

async fn probe_ok(client: &reqwest::Client, url: &str) -> bool {
    matches!(
        client.get(url).timeout(Duration::from_secs(10)).send().await,
        Ok(resp) if resp.status().is_success()
    )
}
