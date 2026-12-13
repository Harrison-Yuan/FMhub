// ═══════════════════════════════════════════════════════════════════════════════
// 模块声明 & 轻量命令入口
// ═══════════════════════════════════════════════════════════════════════════════

mod categories;
mod client;
mod danmaku_cache;
mod detail;
mod mapping;
mod models;
mod park;
mod parser;
mod proxy;
mod search;
mod source_handlers;
mod sources;

use client::DANMAKU_CLIENT;
use models::DanmuItem;
use parser::{extract_episode_num, urlencode};
use sources::collect_sources;

// ═══════════════════════════════════════════════════════════════════════════════
// 命令：视频代理端口
// ═══════════════════════════════════════════════════════════════════════════════

#[tauri::command]
async fn get_proxy_port() -> u16 {
    // 代理在 setup 中异步启动，前端可能先于监听就绪发起查询；
    // 这里短暂等待，避免播放器永久拿到 0 而绕过代理。
    for _ in 0..50 {
        if let Some(port) = proxy::get_proxy_port() {
            if port != 0 {
                return port;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    0
}

/// 预取下一集：在后台拉取清单并预热代理分片缓存
#[tauri::command]
async fn prefetch_media(url: String, referer: Option<String>) {
    proxy::prefetch_media(url, referer).await;
}

/// 检测系统代理模式
#[derive(serde::Serialize)]
struct ProxyModeInfo {
    /// true = 检测到虚拟网卡模式代理（如 Clash TUN/Surge/V2Ray TUN）
    pub has_tun: bool,
    /// true = 检测到 HTTP 环境变量代理
    pub has_http_proxy: bool,
}

/// 检测是否存在虚拟网卡模式的代理（Clash TUN / Surge / V2Ray / WireGuard 等）
fn detect_tun_proxy() -> bool {
    #[cfg(target_os = "macos")]
    {
        let Ok(output) = std::process::Command::new("ifconfig").output() else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        // 检测有 IPv4 地址的 utun 接口（代理 TUN 激活的标志）
        // 系统服务创建的 utun 通常只有 IPv6，代理才有 IPv4
        let lines: Vec<&str> = stdout.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if line.starts_with("utun") && line.contains(": flags=") {
                i += 1;
                while i < lines.len() {
                    let next = lines[i];
                    if !next.starts_with(' ') && !next.starts_with('\t') {
                        break; // 下一个接口开始了
                    }
                    if next.trim_start().starts_with("inet ") {
                        return true;
                    }
                    i += 1;
                }
                continue;
            }
            i += 1;
        }
        false
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(output) = std::process::Command::new("ifconfig").output() else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout.lines().filter(|l| l.starts_with("tun")).count() > 0
    }
    #[cfg(target_os = "windows")]
    {
        // ipconfig /all 会列出网卡描述，代理的虚拟网卡通常带有这些关键字
        let Ok(output) = std::process::Command::new("ipconfig").arg("/all").output() else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&output.stdout).to_lowercase();
        [
            "tap-windows",
            "wintun",
            "wireguard",
            "openvpn",
            "clash",
            "tun",
        ]
        .iter()
        .any(|keyword| stdout.contains(keyword))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

#[tauri::command]
fn check_proxy_mode() -> ProxyModeInfo {
    let has_http_proxy = std::env::var("HTTP_PROXY")
        .or_else(|_| std::env::var("HTTPS_PROXY"))
        .or_else(|_| std::env::var("http_proxy"))
        .or_else(|_| std::env::var("https_proxy"))
        .ok()
        .map(|v| !v.is_empty())
        .unwrap_or(false);

    let has_tun = detect_tun_proxy();

    ProxyModeInfo { has_tun, has_http_proxy }
}

// ═══════════════════════════════════════════════════════════════════════════════
// 代理可用性判定（供 Hentai-Park 源门控使用）
//
// AI 短剧站均需代理，故统一判断“用户是否开启了代理”。命中任一即视为开启：
//   1. 环境变量 HTTP(S)_PROXY
//   2. 虚拟网卡 TUN（Clash/Surge/V2Ray 的 TUN 模式）
//   3. macOS 系统代理配置（Clash「系统代理」模式不回写环境变量，需读 scutil）
// ═══════════════════════════════════════════════════════════════════════════════

#[cfg(target_os = "macos")]
fn scutil_proxy_output() -> Option<String> {
    // App 可能以精简 PATH 启动，优先用绝对路径，避免找不到 scutil
    for bin in ["/usr/sbin/scutil", "scutil"] {
        if let Ok(output) = std::process::Command::new(bin).arg("--proxy").output() {
            if output.status.success() {
                return Some(String::from_utf8_lossy(&output.stdout).into_owned());
            }
        }
    }
    None
}

/// 解析系统代理配置：返回（是否启用代理, 可用于 reqwest 的代理地址）。
///
/// 仅 macOS 有系统级代理读取通道（`scutil --proxy`）；其它平台依赖环境变量，
/// reqwest 会自动读取，故返回 (false, None)。
#[cfg(target_os = "macos")]
fn system_proxy_config() -> (bool, Option<String>) {
    let Some(text) = scutil_proxy_output() else {
        return (false, None);
    };
    let field = |key: &str| {
        text.lines().find_map(|line| {
            let line = line.trim();
            if line.starts_with(key) {
                line.split_once(':').map(|(_, v)| v.trim().to_string())
            } else {
                None
            }
        })
    };
    let on = |key: &str| field(key).as_deref() == Some("1");
    let enabled = on("HTTPEnable") || on("HTTPSEnable") || on("SOCKSEnable");
    // reqwest 仅接受 http 代理；优先 HTTPS，其次 HTTP（Clash 两者同时开启）
    let url = if on("HTTPSEnable") {
        match (field("HTTPSProxy"), field("HTTPSPort")) {
            (Some(host), Some(port)) => Some(format!("http://{host}:{port}")),
            _ => None,
        }
    } else if on("HTTPEnable") {
        match (field("HTTPProxy"), field("HTTPPort")) {
            (Some(host), Some(port)) => Some(format!("http://{host}:{port}")),
            _ => None,
        }
    } else {
        None
    };
    (enabled, url)
}

#[cfg(not(target_os = "macos"))]
fn system_proxy_config() -> (bool, Option<String>) {
    (false, None)
}

/// 是否检测到代理（环境变量 / TUN / macOS 系统代理）。
pub(crate) fn proxy_is_enabled() -> bool {
    let has_env = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"]
        .iter()
        .any(|k| std::env::var(k).map(|v| !v.is_empty()).unwrap_or(false));
    let has_tun = detect_tun_proxy();
    let (has_system, url) = system_proxy_config();
    let enabled = has_env || has_tun || has_system;
    eprintln!(
        "[proxy] env={has_env} tun={has_tun} system={has_system} url={url:?} => {enabled}"
    );
    enabled
}

/// 可供 reqwest 直接使用的系统代理地址（无则 None）。
pub(crate) fn system_proxy_url() -> Option<String> {
    system_proxy_config().1
}

// ═══════════════════════════════════════════════════════════════════════════════
// 命令：分类列表
// ═══════════════════════════════════════════════════════════════════════════════

#[tauri::command]
async fn fetch_categories() -> Vec<categories::CatDisplayItem> {
    let sources = collect_sources().await;
    categories::build_mapping(&sources).await
}

/// 获取指定一级分类的二级分类列表（按分类名查询，不请求网络）
#[tauri::command]
async fn fetch_subcategories(category_name: String) -> Vec<categories::SubCategoryItem> {
    categories::get_subcategories(&category_name)
}

// ═══════════════════════════════════════════════════════════════════════════════
// 命令：弹幕
//
// 策略：SQLite 缓存优先 → MISS 时从 Cloudflare Workers 远程拉取 → 写入缓存
// ═══════════════════════════════════════════════════════════════════════════════

/// 自部署的 Cloudflare Workers 弹幕 API 基地址（自定义域名 + Cloudflare CDN）
const DANMAKU_WORKERS_BASE: &str = "https://danmu.cosvast.cn";

#[tauri::command]
async fn fetch_danmaku(title: String, episode_label: String) -> Result<Vec<DanmuItem>, String> {
    // 1. 缓存优先
    let cached = danmaku_cache::get_cached(&title, &episode_label).unwrap_or_default();
    if !cached.is_empty() {
        eprintln!("[danmaku] cache HIT: {} items for '{}'", cached.len(), title);
        return Ok(cached);
    }

    eprintln!("[danmaku] cache MISS, spawning background fetch for '{}'", title);

    // 2. 后台远程拉取（不阻塞播放器初始化）
    let t = title.clone();
    let el = episode_label.clone();
    tokio::spawn(async move {
        let danmu = fetch_danmaku_from_workers(&t, &el).await;
        if let Ok(ref d) = danmu {
            danmaku_cache::set_cache(&t, &el, d);
        }
        let count = danmu.as_ref().map(|d| d.len()).unwrap_or(0);
        eprintln!("[danmaku] background fetch done: {} items for '{}'", count, t);
    });

    // 3. 立即返回空，播放器秒开
    Ok(vec![])
}

/// 从自部署的 Cloudflare Workers 弹幕 API 获取弹幕
///
/// API 协议（huangxd-/danmu_api）：
///   GET /api/v2/search/anime?keyword={title}       → 搜索动漫
///   GET /api/v2/bangumi/{animeId}                   → 获取剧集列表
///   GET /api/v2/comment/{episodeId}?withRelated=true → 获取弹幕
///
/// 注意：该 API 有速率限制（默认 3 次/分钟），且可能返回非 JSON 响应（限流 HTML）。
///       所有错误/缺失弹幕均返回空列表而非 Err。
///       总超时 8 秒，超过则返回空（避免阻塞播放器初始化）。
async fn fetch_danmaku_from_workers(
    title: &str,
    episode_label: &str,
) -> Result<Vec<DanmuItem>, String> {
    use tokio::time::timeout;

    /// 发起 GET 请求，返回 JSON Value（非 200 或非 JSON 时返回 None）
    async fn try_get_json(
        client: &reqwest::Client,
        url: &str,
        timeout_secs: u64,
    ) -> Option<serde_json::Value> {
        let resp = client
            .get(url)
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let text = resp.text().await.ok()?;
        serde_json::from_str(&text).ok()
    }

    async fn inner(
        title: &str,
        episode_label: &str,
    ) -> Result<Vec<DanmuItem>, String> {
        let base = DANMAKU_WORKERS_BASE;
        let label = "workers";

        // ── 1. 搜索动漫 ──
        let encoded_title = urlencode(title);
        let search_url = format!("{}/api/v2/search/anime?keyword={}", base, encoded_title);
        let body = match try_get_json(&DANMAKU_CLIENT, &search_url, 15).await {
            Some(b) => b,
            None => {
                eprintln!("[{}] search failed for '{}'", label, title);
                return Ok(vec![]);
            }
        };
        let animes = match body["animes"].as_array() {
            Some(a) if !a.is_empty() => a,
            _ => {
                eprintln!("[{}] no animes for '{}'", label, title);
                return Ok(vec![]);
            }
        };
        let anime_id = match animes[0]["animeId"].as_i64() {
            Some(id) => id,
            None => {
                eprintln!("[{}] missing animeId for '{}'", label, title);
                return Ok(vec![]);
            }
        };
        eprintln!("[{}] matched anime_id={} for '{}'", label, anime_id, title);

        // 短暂间隔，缓解限流
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // ── 2. 获取剧集列表 ──
        let bangumi_url = format!("{}/api/v2/bangumi/{}", base, anime_id);
        let bg_body = match try_get_json(&DANMAKU_CLIENT, &bangumi_url, 10).await {
            Some(b) => b,
            None => {
                eprintln!("[{}] bangumi failed for anime_id={}", label, anime_id);
                return Ok(vec![]);
            }
        };
        let episodes = match bg_body["bangumi"]["episodes"].as_array() {
            Some(e) => e,
            None => {
                eprintln!("[{}] no episodes in bangumi for anime_id={}", label, anime_id);
                return Ok(vec![]);
            }
        };
        eprintln!(
            "[{}] '{}' → {} episodes in bangumi",
            label, title, episodes.len()
        );

        // 匹配剧集
        let target_num = extract_episode_num(episode_label);
        let matched = if let Some(num) = target_num {
            episodes
                .iter()
                .find(|ep| {
                    // episodeNumber 可能是字符串 "1" 或数字 1
                    ep["episodeNumber"]
                        .as_str()
                        .and_then(|s| s.parse::<i64>().ok())
                        .or_else(|| ep["episodeNumber"].as_i64())
                        == Some(num as i64)
                })
                .or_else(|| episodes.first())
        } else {
            episodes.first()
        };
        let episode = match matched {
            Some(e) => e,
            None => {
                eprintln!("[{}] no matching episode for '{}'", label, episode_label);
                return Ok(vec![]);
            }
        };
        let episode_id = match episode["episodeId"].as_i64() {
            Some(id) => id,
            None => {
                eprintln!("[{}] missing episodeId", label);
                return Ok(vec![]);
            }
        };
        eprintln!(
            "[{}] matched episode_id={} for ep='{}'",
            label, episode_id, episode_label
        );

        // 间隔，缓解限流
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // ── 3. 获取弹幕 ──
        let comment_url = format!(
            "{}/api/v2/comment/{}?withRelated=true",
            base, episode_id
        );
        let cmt_body = match try_get_json(&DANMAKU_CLIENT, &comment_url, 15).await {
            Some(b) => b,
            None => {
                eprintln!(
                    "[{}] comment failed for episode_id={} (rate-limited or no data)",
                    label, episode_id
                );
                return Ok(vec![]);
            }
        };
        let comments = match cmt_body["comments"].as_array() {
            Some(c) => c,
            None => {
                eprintln!("[{}] no comments array", label);
                return Ok(vec![]);
            }
        };

        let danmu: Vec<DanmuItem> = comments
            .iter()
            .filter_map(|c| {
                let text = c["m"].as_str()?;
                if text.trim().is_empty() {
                    return None;
                }
                let p = c["p"].as_str()?;
                let parts: Vec<&str> = p.split(',').collect();
                if parts.len() < 4 {
                    return None;
                }
                let time: f64 = parts[0].parse().ok()?;
                // dandanplay mode → artplayer-plugin-danmuku mode 映射
                //   1(滚动) → 0, 4(底部) → 2, 5(顶部) → 1
                let mode = match parts.get(1).and_then(|s| s.parse::<i32>().ok()) {
                    Some(4) => 2,
                    Some(5) => 1,
                    _ => 0, // 1(滚动)、6(逆向滚动)、未知 → 0(滚动)
                };
                let color_int: u32 = parts.get(3).and_then(|s| s.parse().ok()).unwrap_or(0xFFFFFF);
                let color = format!("#{:06x}", color_int);
                Some(DanmuItem {
                    text: text.to_string(),
                    mode,
                    color,
                    time,
                })
            })
            .collect();

        eprintln!(
            "[{}] '{}' ep='{}' → anime={} episode={} danmu={}",
            label, title, episode_label, anime_id, episode_id, danmu.len()
        );
        Ok(danmu)
    }

    // 总超时 8 秒，超过则返回空（避免阻塞播放器初始化）
    match timeout(std::time::Duration::from_secs(8), inner(title, episode_label)).await {
        Ok(Ok(d)) => Ok(d),
        Ok(Err(_)) => Ok(vec![]),
        Err(_) => {
            eprintln!("[workers] timeout (8s) for '{}' ep='{}'", title, episode_label);
            Ok(vec![])
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// 应用入口
// ═══════════════════════════════════════════════════════════════════════════════

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default().plugin(tauri_plugin_opener::init());

    // 单实例只在桌面端有意义，移动端插件不存在该能力
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|_app, _args, _cwd| {}));
    }

    builder
        .setup(|_app| {
            // 健康状态从磁盘恢复：重启后直接跳过已知死源
            client::load_health_cache();
            // 启动本地视频代理（非阻塞）
            tauri::async_runtime::spawn(async {
                let _ = proxy::start().await;
            });
            // 预热源列表：TVBox 配置拉取放到启动阶段，避免首次搜索额外等待
            tauri::async_runtime::spawn(async {
                let _ = sources::collect_sources().await;
            });
            // 后台探活：已判定失效的源每 5 分钟轻量重试一次，成功即恢复
            tauri::async_runtime::spawn(async {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(300));
                ticker.tick().await; // 跳过立刻触发的那一次
                loop {
                    ticker.tick().await;
                    client::recheck_unhealthy().await;
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            search::search_video,
            detail::get_video_detail,
            get_proxy_port,
            prefetch_media,
            check_proxy_mode,
            fetch_categories,
            fetch_subcategories,
            fetch_danmaku,
            park::park_list_sources,
            park::park_proxy_available,
            park::park_search,
            park::park_feed,
            park::park_detail,
            park::park_videos,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
