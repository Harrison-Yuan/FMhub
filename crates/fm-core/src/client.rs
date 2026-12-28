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

use fm_media::health::{HealthConfig, HealthRecord, HealthSnapshot, HealthTracker, Verdict};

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
    direct_builder_with_timeout(permissive, 15)
}

fn direct_builder_with_timeout(permissive: bool, timeout_secs: u64) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(timeout_secs))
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

/// 插件源的**直连**（no_proxy）客户端。
///
/// 有了它，用户开代理时红果这类国内站才不会被迫绕到海外出口 —— 绕过去往往
/// 更慢、更易被风控，甚至直接打不开，表现为「开了代理反而看不到直连资源」。
/// ParkHost 按「直连 → 代理」依次尝试并记住有效通道。
pub static PARK_DIRECT_STRICT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    direct_builder_with_timeout(false, 20)
        .build()
        .expect("park direct Client init failed")
});
pub static PARK_DIRECT_INSECURE: LazyLock<reqwest::Client> = LazyLock::new(|| {
    direct_builder_with_timeout(true, 20)
        .build()
        .expect("park direct permissive Client init failed")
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
    let began = Instant::now();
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
                // 耗时按「用户等了多久」算（含前面失败的通道），这才是真体验
                mark_success(api_base, began.elapsed().as_millis() as u64);
                return Ok(text);
            }
            Err(error) => last_error = error,
        }
    }
    mark_failure(api_base, began.elapsed().as_millis() as u64);
    Err(last_error)
}

// ═══════════════════════════════════════════════════════════════════════════════
// 源健康状态
//
// 判定本身不在这里：延迟 EWMA、连续失败冷却、出片率与四级判定都由
// `fm_media::health::HealthTracker` 负责（纯逻辑、可单测、换项目直接搬走）。
// 本模块只做三件本项目特有的事：喂样本、记「该源必须走系统代理」、
// 把追踪器快照落进 SQLite 让重启不白观测。
// ═══════════════════════════════════════════════════════════════════════════════

/// 连续失败几次算不可用
const MAX_FAILURES: u32 = 3;
/// 多久没有新样本就重新纳入候选（旧版「5 分钟后重试死源」的等价物）
const RETRY_INTERVAL_SECS: u64 = 300;

fn health_config() -> HealthConfig {
    HealthConfig {
        down_after: MAX_FAILURES,
        stale_ms: RETRY_INTERVAL_SECS * 1_000,
        ..HealthConfig::default()
    }
}

struct HealthState {
    tracker: HealthTracker,
    /// 直连不可达、已验证必须经系统代理的源
    via_proxy: HashMap<String, bool>,
}

/// 源健康缓存：连通性、延迟、出片率与代理偏好
static HEALTH_CACHE: OnceLock<Mutex<HealthState>> = OnceLock::new();

fn with_health<F, R>(f: F) -> R
where
    F: FnOnce(&mut HealthState) -> R,
{
    let cache = HEALTH_CACHE.get_or_init(|| {
        Mutex::new(HealthState {
            tracker: HealthTracker::new(health_config()),
            via_proxy: HashMap::new(),
        })
    });
    let mut guard = cache.lock().expect("health cache lock");
    f(&mut guard)
}

/// 该源是否仍在失败冷却期内（15s 起指数翻倍，上限 60s）。
///
/// 搜索候选只排除「正在冷却」的源。连续失败但冷却已结束的源靠
/// [`source_health_score`] 排到最后即可：若按四级判定直接筛掉，一次网络抖动
/// 会让它缺席整个 stale 窗口（5 分钟），分类浏览就是一片 0 资源。
pub fn is_source_cooling(url: &str) -> bool {
    with_health(|state| state.tracker.cooling(url, fm_media::mono_now()))
}

/// 该源此前已验证必须经系统代理
pub fn prefers_proxy(url: &str) -> bool {
    with_health(|state| *state.via_proxy.get(url).unwrap_or(&false))
}

/// 记录该源是否必须走代理（状态变化时才落盘）
pub fn set_source_proxy(url: &str, via_proxy: bool) {
    let changed = with_health(|state| {
        let current = state.via_proxy.get(url).copied().unwrap_or(false);
        if current == via_proxy {
            return false;
        }
        state.via_proxy.insert(url.to_string(), via_proxy);
        true
    });
    if changed {
        persist_health_cache();
    }
}

/// 标记源查询成功（附带这次请求的真实耗时，用于延迟 EWMA）
pub fn mark_success(url: &str, latency_ms: u64) {
    with_health(|state| {
        state.tracker.record_probe(url, true, latency_ms, fm_media::mono_now());
    });
    persist_health_cache();
}

/// 标记源查询失败（`latency_ms` 是「放弃这一轮之前总共花了多久」，
/// 慢到超时的源与秒回的源对用户体验完全不同，必须区分开）
pub fn mark_failure(url: &str, latency_ms: u64) {
    with_health(|state| {
        let at = fm_media::mono_now();
        state.tracker.record_probe(url, false, latency_ms, at);
        eprintln!("[health] {} 失败（本次耗时 {latency_ms}ms）", url);
    });
    persist_health_cache();
}

/// 记一次「连通之后有没有真拿到内容」。
///
/// 空结果在协议层是 200 OK，对用户却是「这个源搜不出东西」——
/// 只看连通性就会把这种空壳源一直当好源用，所以出片率必须单独记账。
pub fn mark_yield(url: &str, produced: bool) {
    with_health(|state| state.tracker.record_yield(url, produced, fm_media::mono_now()));
    persist_health_cache();
}

/// 源的健康评分（0=不可用 … 3=明确可用），用于搜索结果排序。
/// 口径就是 `Verdict::rank`，与巡检面板上看到的分级同源。
pub fn source_health_score(api_url: &str) -> u8 {
    with_health(|state| state.tracker.score(api_url, fm_media::mono_now()))
}

/// 某个源的延迟中位口径（EWMA 毫秒）；没样本时 None
pub fn source_latency_ms(api_url: &str) -> Option<u64> {
    with_health(|state| state.tracker.ewma(api_url))
}

/// 全量健康快照（按择优等级排序），巡检面板直接渲染
pub fn health_snapshot() -> Vec<HealthSnapshot> {
    with_health(|state| state.tracker.snapshot(fm_media::mono_now()))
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
    let count = stored.len();
    let at = fm_media::mono_now();
    with_health(|state| {
        for row in &stored {
            // via_proxy 独立于追踪器：它记的是「这个源只能走代理」，不是好坏判定
            if row.via_proxy {
                state.via_proxy.insert(row.url.clone(), true);
            }
            match row.stats.as_deref().and_then(|raw| serde_json::from_str::<HealthRecord>(raw).ok()) {
                Some(record) => state.tracker.restore(std::slice::from_ref(&record), at),
                // 旧版本只存了失败次数：还没过重试窗口的话按次数补几条样本，
                // 别把已知死源当新源立刻又去撞；过期了就当没证据，重新给机会
                None => {
                    let age_secs = now_secs().saturating_sub(row.updated_at).max(0) as u64;
                    if age_secs < RETRY_INTERVAL_SECS {
                        for _ in 0..row.fail_count.min(MAX_FAILURES) {
                            state.tracker.record_probe(&row.url, false, 0, at);
                        }
                    }
                }
            }
        }
    });

    // 旧版 JSON 一次性导入
    if count == 0 {
        if let Some(path) = legacy_health_path() {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(list) = serde_json::from_str::<Vec<LegacyHealthSnapshot>>(&text) {
                    let imported = list.len();
                    let at = fm_media::mono_now();
                    with_health(|state| {
                        for item in list {
                            if item.via_proxy {
                                state.via_proxy.insert(item.url.clone(), true);
                            }
                            // 太久以前的失败已经不作数了（与 SQLite 分支同一口径）
                            if item.ago_secs >= RETRY_INTERVAL_SECS {
                                continue;
                            }
                            for _ in 0..item.fail_count.min(MAX_FAILURES) {
                                state.tracker.record_probe(&item.url, false, 0, at);
                            }
                        }
                    });
                    if imported > 0 {
                        persist_health_cache();
                        eprintln!("[health] 已从旧版 JSON 导入 {imported} 条记录");
                    }
                }
            }
        }
    }
    eprintln!("[health] 已恢复 {} 条记录", count);
}

/// 把当前的健康快照写入数据库（5 秒内最多一次）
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

    let at = fm_media::mono_now();
    let rows = with_health(|state| {
        let HealthState { tracker, via_proxy } = state;
        let mut rows: Vec<crate::storage::HealthRow> = tracker
            .dump(at)
            .into_iter()
            .map(|record| crate::storage::HealthRow {
                fail_count: record.consecutive_fails,
                via_proxy: *via_proxy.get(&record.key).unwrap_or(&false),
                // age_ms 是「距上次观测过了多久」，换算成 Unix 秒就是这行的时间戳
                updated_at: now as i64 - (record.age_ms / 1_000) as i64,
                stats: serde_json::to_string(&record).ok(),
                url: record.key,
            })
            .collect();
        // 只学到「必须走代理」、还没留下探测记录的源也要保住这个结论
        for (url, _) in via_proxy.iter().filter(|(_, via)| **via) {
            if !rows.iter().any(|row| row.url == *url) {
                rows.push(crate::storage::HealthRow {
                    url: url.clone(),
                    fail_count: 0,
                    via_proxy: true,
                    updated_at: now as i64,
                    stats: None,
                });
            }
        }
        rows
    });
    crate::storage::health_save(&rows);
}

// ── 源巡检 ────────────────────────────────────────────────────────────────────

/// 一次巡检最多同时问几个源。源是几十个 HTTP 请求一起发的量，不设上限会
/// 把上行瞬间占满，正在播放的那路跟着卡；也不设成一个一个来，那样几十源要跑几分钟
const INSPECT_CONCURRENCY: usize = 6;
/// 单个源的探测预算：超时即算不可达，不再等它后面的通道
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// 一个源的一轮巡检结果
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceProbe {
    pub url: String,
    /// 能不能连通并拿到合法响应
    pub reachable: bool,
    /// 是否只有经系统代理才通
    pub via_proxy: bool,
    /// 这一轮的往返耗时（失败时为放弃前的总耗时）
    pub latency_ms: u64,
    /// 连通之后有没有真给出条目 —— 出片率的样本
    pub produced: bool,
    pub error: Option<String>,
}

/// 轻量清单地址：只要第一页几条，够判断连通性与出片即可
fn probe_url(api_base: &str) -> String {
    format!(
        "{api_base}{}ac=list&pg=1&pagesize=8",
        if api_base.contains('?') { "&" } else { "?" }
    )
}

/// 清单里有没有真条目。
///
/// 注意「HTTP 200 但 list 为空」在采集源里非常常见（源还活着但该片库下架了），
/// 光看状态码会一直把这种空壳源当好源，所以出片必须单独判。
fn list_is_populated(text: &str) -> bool {
    serde_json::from_str::<crate::models::AppleCmsResponse>(text)
        .ok()
        .and_then(|parsed| parsed.list)
        .is_some_and(|items| !items.is_empty())
}

/// 巡检一批源：并发受限，结果直接喂回健康追踪器。
///
/// 每个源依次试「直连严格 → 直连宽松 → 代理严格 → 代理宽松」，
/// 通到哪一路就记下通道，供后续请求直接用已验证的通道。
pub async fn inspect_sources(urls: &[String]) -> Vec<SourceProbe> {
    use futures::StreamExt;
    if urls.is_empty() {
        return Vec::new();
    }
    let allow_insecure = allow_insecure_tls();
    let proxy = source_proxy_clients();
    let mut candidates: Vec<(&reqwest::Client, bool)> = vec![(&CLIENT, false)];
    if allow_insecure {
        candidates.push((&CLIENT_INSECURE, false));
    }
    if let Some(p) = proxy {
        candidates.push((&p.strict, true));
        if allow_insecure {
            candidates.push((&p.insecure, true));
        }
    }

    let outcomes = futures::stream::iter(urls.iter().cloned().map(|url| {
        let clients = candidates
            .iter()
            .map(|(client, via)| (*client as &reqwest::Client, *via))
            .collect::<Vec<_>>();
        async move {
            let began = Instant::now();
            let probe = probe_url(&url);
            let mut last_error = None;
            for (client, via_proxy) in clients {
                match client.get(&probe).timeout(PROBE_TIMEOUT).send().await {
                    Ok(resp) if resp.status().is_success() => {
                        let text = resp.text().await.unwrap_or_default();
                        return SourceProbe {
                            url,
                            reachable: true,
                            via_proxy,
                            latency_ms: began.elapsed().as_millis() as u64,
                            produced: list_is_populated(&text),
                            error: None,
                        };
                    }
                    Ok(resp) => last_error = Some(format!("HTTP {}", resp.status())),
                    Err(error) => last_error = Some(error.to_string()),
                }
            }
            SourceProbe {
                reachable: false,
                via_proxy: false,
                latency_ms: began.elapsed().as_millis() as u64,
                produced: false,
                error: last_error,
                url,
            }
        }
    }))
    .buffer_unordered(INSPECT_CONCURRENCY)
    .collect::<Vec<SourceProbe>>()
    .await;

    // 异步期间不持锁：跑完再统一回填，避免几十个源的往返把健康锁按住不放
    for probe in &outcomes {
        if probe.reachable {
            set_source_proxy(&probe.url, probe.via_proxy);
            mark_success(&probe.url, probe.latency_ms);
            mark_yield(&probe.url, probe.produced);
        } else {
            mark_failure(&probe.url, probe.latency_ms);
        }
    }
    persist_health_cache();
    outcomes
}

/// 该巡检哪些源：判定失效的、以及学到必须走代理的
pub fn unhealthy_targets() -> Vec<String> {
    let at = fm_media::mono_now();
    with_health(|state| {
        let HealthState { tracker, via_proxy } = state;
        let mut targets: Vec<String> = tracker
            .snapshot(at)
            .into_iter()
            .filter(|row| row.verdict == Verdict::Down)
            .map(|row| row.key)
            .collect();
        for url in via_proxy.keys() {
            if !targets.iter().any(|known| known == url) {
                targets.push(url.clone());
            }
        }
        targets
    })
}

/// 后台探活：只巡检已知失效或必须走代理的源，恢复可达性判定
pub async fn recheck_unhealthy() {
    let targets = unhealthy_targets();
    if targets.is_empty() {
        return;
    }
    eprintln!("[health] 探活 {} 个源", targets.len());
    let outcomes = inspect_sources(&targets).await;
    let back = outcomes.iter().filter(|probe| probe.reachable).count();
    eprintln!("[health] 探活完成：{back}/{} 恢复可用", outcomes.len());
}
