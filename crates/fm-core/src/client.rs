// ═══════════════════════════════════════════════════════════════════════════════
// HTTP 客户端 & 源健康缓存
//
// TLS 策略：默认「严格优先，失败后按设置回落宽松模式」。
// 国内采集源/CDN 证书配置不规范很常见，直接全局关闭校验等于对所有请求裸奔；
// 这里先用系统信任链校验，只有校验失败时才退到宽松客户端，并记录日志。
// 用户可在「源管理」里关闭回落（allow_insecure_tls=0），此时始终严格校验。
// ═══════════════════════════════════════════════════════════════════════════════

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36";

/// 证书校验失败时是否允许退回宽松客户端（默认开启，兼容证书异常的采集源）
static ALLOW_INSECURE_TLS: AtomicBool = AtomicBool::new(true);

pub fn set_allow_insecure_tls(allow: bool) {
    ALLOW_INSECURE_TLS.store(allow, Ordering::Relaxed);
}

pub fn allow_insecure_tls() -> bool {
    ALLOW_INSECURE_TLS.load(Ordering::Relaxed)
}

/// 从存储加载 TLS 设置（storage::init 末尾调用）
pub fn sync_tls_setting_from_storage() {
    let allow = crate::storage::setting_bool("allow_insecure_tls", true);
    set_allow_insecure_tls(allow);
}

fn direct_builder(permissive: bool) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(8))
        .http1_only()
        .pool_max_idle_per_host(8)
        .user_agent(UA);
    if permissive {
        builder.danger_accept_invalid_certs(true)
    } else {
        builder
    }
}

/// 直连（no_proxy）严格校验客户端——采集源 API 默认走这个
pub static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    direct_builder(false)
        .build()
        .expect("reqwest::Client init failed")
});

/// 直连宽松客户端：仅在证书校验失败且允许回落时使用
static CLIENT_INSECURE: LazyLock<reqwest::Client> = LazyLock::new(|| {
    direct_builder(true)
        .build()
        .expect("reqwest permissive Client init failed")
});

fn proxy_aware_builder(permissive: bool, timeout_secs: u64) -> reqwest::ClientBuilder {
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(10))
        .http1_only()
        .pool_max_idle_per_host(8)
        .user_agent(UA);
    if permissive {
        builder = builder.danger_accept_invalid_certs(true);
    }
    // reqwest 只自动读取环境变量代理；macOS「系统代理」模式需显式接上。
    if !crate::net::has_env_proxy() {
        if let Some(url) = crate::net::system_proxy_url() {
            if let Ok(proxy) = reqwest::Proxy::all(&url) {
                builder = builder.proxy(proxy);
            }
        }
    }
    builder
}

/// 弹幕专用客户端（尊重系统代理；Workers 域名通常证书正常，保留宽松兜底）
pub static DANMAKU_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    proxy_aware_builder(true, 20)
        .build()
        .expect("danmaku Client init failed")
});

/// 插件源专用客户端（严格 / 宽松），由 ParkHost 按证书结果依次尝试
pub static PARK_CLIENT_STRICT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    proxy_aware_builder(false, 20)
        .build()
        .expect("park strict Client init failed")
});
pub static PARK_CLIENT_INSECURE: LazyLock<reqwest::Client> = LazyLock::new(|| {
    proxy_aware_builder(true, 20)
        .build()
        .expect("park permissive Client init failed")
});

/// 采集源代理客户端（严格 + 宽松）：仅在检测到系统代理时创建。
struct ProxyClients {
    strict: reqwest::Client,
    insecure: reqwest::Client,
}

static SOURCE_PROXY: LazyLock<Option<ProxyClients>> = LazyLock::new(|| {
    if !crate::net::proxy_is_enabled() {
        return None;
    }
    let strict = proxy_aware_builder(false, 20).build().ok()?;
    let insecure = proxy_aware_builder(true, 20).build().ok()?;
    Some(ProxyClients { strict, insecure })
});

fn source_proxy_clients() -> Option<&'static ProxyClients> {
    SOURCE_PROXY.as_ref()
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    resp.text().await.map_err(|e| e.to_string())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    Direct,
    Proxy,
}

/// 按源的通道策略取文本。
///
/// - 已知必须走代理的源：先代理后直连；
/// - 其余源：先直连后代理；
/// - 每条通道都先严格校验证书，失败且设置允许时再用宽松客户端重试一次；
/// - 结果记入健康缓存，下次直接用已验证的通道。
pub async fn get_text(api_base: &str, url: &str) -> Result<String, String> {
    let prefer_proxy = prefers_proxy(api_base);
    let proxy = source_proxy_clients();
    let allow_insecure = allow_insecure_tls();

    let mut attempts: Vec<(&reqwest::Client, Channel, bool)> = Vec::with_capacity(4);
    let push_direct = |list: &mut Vec<(&reqwest::Client, Channel, bool)>| {
        list.push((&CLIENT, Channel::Direct, false));
        if allow_insecure {
            list.push((&CLIENT_INSECURE, Channel::Direct, true));
        }
    };
    let push_proxy = |list: &mut Vec<(&reqwest::Client, Channel, bool)>| {
        if let Some(p) = proxy {
            list.push((&p.strict, Channel::Proxy, false));
            if allow_insecure {
                list.push((&p.insecure, Channel::Proxy, true));
            }
        }
    };
    if prefer_proxy {
        push_proxy(&mut attempts);
        push_direct(&mut attempts);
    } else {
        push_direct(&mut attempts);
        push_proxy(&mut attempts);
    }

    let mut last_error = String::from("无可用请求通道");
    for (client, channel, permissive) in attempts {
        match fetch_text(client, url).await {
            Ok(text) => {
                let via_proxy = channel == Channel::Proxy;
                if via_proxy && !prefer_proxy {
                    eprintln!("[connect] {} 直连不可用，已切代理", api_base);
                }
                if permissive {
                    eprintln!("[tls] {} 证书校验失败，已用宽松模式重试成功", api_base);
                }
                set_source_proxy(api_base, via_proxy);
                mark_success(api_base);
                return Ok(text);
            }
            Err(error) => last_error = error,
        }
    }
    mark_failure(api_base);
    Err(last_error)
}

// ═══════════════════════════════════════════════════════════════════════════════
// 源健康状态
// ═══════════════════════════════════════════════════════════════════════════════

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

/// 记录该源是否必须走代理（状态变化时才落盘）
pub fn set_source_proxy(url: &str, via_proxy: bool) {
    let changed = with_health(|cache| {
        let entry = cache.entry(url.to_string()).or_insert(SourceHealth {
            fail_count: 0,
            last_attempt: Instant::now(),
            via_proxy,
        });
        let changed = entry.via_proxy != via_proxy;
        entry.via_proxy = via_proxy;
        changed
    });
    if changed {
        persist_health_cache();
    }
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
// 健康状态持久化（SQLite）
// ═══════════════════════════════════════════════════════════════════════════════

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 上次落盘时间（unix 秒），用于节流：源失效时会连续触发，不必每次都写盘
static LAST_PERSIST: AtomicU64 = AtomicU64::new(0);

/// 旧版 JSON 健康快照的文件路径（仅用于首次导入迁移）
fn legacy_health_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".awesome-zhuiju")
            .join("source-health.json"),
    )
}

#[derive(serde::Deserialize)]
struct LegacyHealthSnapshot {
    url: String,
    fail_count: u32,
    ago_secs: u64,
    #[serde(default)]
    via_proxy: bool,
}

/// 启动时恢复健康状态（从 SQLite；首次运行时尝试导入旧 JSON）
pub fn load_health_cache() {
    let stored = crate::storage::health_load();
    let mut count = stored.len();
    let now = now_secs();
    with_health(|cache| {
        for row in &stored {
            let age = now.saturating_sub(row.updated_at).max(0) as u64;
            cache.insert(
                row.url.clone(),
                SourceHealth {
                    fail_count: row.fail_count,
                    last_attempt: Instant::now()
                        .checked_sub(Duration::from_secs(age))
                        .unwrap_or_else(Instant::now),
                    via_proxy: row.via_proxy,
                },
            );
        }
    });

    // 旧版 JSON 一次性导入
    if count == 0 {
        if let Some(path) = legacy_health_path() {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(list) = serde_json::from_str::<Vec<LegacyHealthSnapshot>>(&text) {
                    count = list.len();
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
                    if count > 0 {
                        persist_health_cache();
                        eprintln!("[health] 已从旧版 JSON 导入 {} 条记录", count);
                    }
                }
            }
        }
    }
    eprintln!("[health] 已恢复 {} 条记录", count);
}

/// 把当前失效/需代理的源写入数据库（5 秒内最多一次）
fn persist_health_cache() {
    let now = now_secs() as u64;
    let last = LAST_PERSIST.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 5 {
        return;
    }
    LAST_PERSIST.store(now, Ordering::Relaxed);
    if !crate::storage::is_ready() {
        return;
    }

    let rows = with_health(|cache| {
        cache
            .iter()
            .filter(|(_, health)| health.fail_count >= MAX_FAILURES || health.via_proxy)
            .map(|(url, health)| crate::storage::HealthRow {
                url: url.clone(),
                fail_count: health.fail_count,
                via_proxy: health.via_proxy,
                updated_at: now as i64 - health.last_attempt.elapsed().as_secs() as i64,
            })
            .collect::<Vec<_>>()
    });
    crate::storage::health_save(&rows);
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

    let allow_insecure = allow_insecure_tls();
    let probes = targets.into_iter().map(|url| {
        let probe = format!(
            "{}{}ac=list&pg=1&pagesize=1",
            url,
            if url.contains('?') { "&" } else { "?" }
        );
        async move {
            // 直连（严格 → 宽松）
            if probe_ok(&CLIENT, &probe).await {
                return (url, Some(false));
            }
            if allow_insecure && probe_ok(&CLIENT_INSECURE, &probe).await {
                return (url, Some(false));
            }
            // 代理（严格 → 宽松）
            if let Some(proxy) = source_proxy_clients() {
                if probe_ok(&proxy.strict, &probe).await {
                    return (url, Some(true));
                }
                if allow_insecure && probe_ok(&proxy.insecure, &probe).await {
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
