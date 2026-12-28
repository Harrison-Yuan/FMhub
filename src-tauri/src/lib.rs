// ═══════════════════════════════════════════════════════════════════════════════
// Tauri 命令层：参数转换、事件转发、存储初始化
//
// 业务逻辑全部在 fm-core（跨端可复用、可单测）；这里只做薄封装。
// ═══════════════════════════════════════════════════════════════════════════════

mod float;
mod keep_awake;
mod park;
mod proxy;

use std::collections::HashMap;
use std::sync::Arc;

use fm_core::models::{DanmuItem, SearchResult, VideoDetail, VideoItem};
use fm_core::{categories, client, danmaku, detail, diagnostics, playback, quality, search, sources, storage};
use tauri::{Emitter, Manager};

// ═══════════════════════════════════════════════════════════════════════════════
// 搜索
// ═══════════════════════════════════════════════════════════════════════════════

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn search_video(
    app: tauri::AppHandle,
    search_id: String,
    keyword: String,
    type_id: Option<i32>,
    page: Option<i32>,
    area: Option<String>,
    year: Option<i32>,
    category_name: Option<String>,
    collect_all: Option<bool>,
) -> Result<SearchResult, String> {
    let sink: search::SearchSink = Arc::new(move |event| {
        let _ = app.emit("search-update", &event);
    });
    search::search_video(
        search_id,
        keyword,
        type_id,
        page,
        area,
        year,
        category_name,
        collect_all,
        sink,
    )
    .await
}

/// 取消进行中的搜索（旧会话会在下一轮搜索时自动取消，这里用于显式取消）
#[tauri::command]
fn cancel_search(search_id: Option<String>) {
    search::cancel_search(search_id.as_deref());
}

#[derive(serde::Serialize)]
pub struct LocalSearchPage {
    pub items: Vec<VideoItem>,
    pub total: usize,
}

/// 搜索本地片库（离线 / 弱网兜底）
#[tauri::command]
async fn search_local(
    keyword: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
) -> LocalSearchPage {
    let (items, total) = storage::catalog_search(
        keyword.as_deref(),
        limit.unwrap_or(60) as usize,
        offset.unwrap_or(0) as usize,
    );
    LocalSearchPage { items, total }
}

// ═══════════════════════════════════════════════════════════════════════════════
// 详情与自动换源（播放决策在 fm-core::playback）
// ═══════════════════════════════════════════════════════════════════════════════

#[tauri::command]
async fn get_video_detail(
    source_name: String,
    api_url: String,
    video_id: String,
) -> Result<VideoDetail, String> {
    detail::get_video_detail(source_name, api_url, video_id).await
}

/// 解析候选源的详情（插件源走 park 命令，采集源走核心详情接口）
async fn load_detail_for_item(item: &VideoItem) -> Result<VideoDetail, String> {
    if item.source.api_url.starts_with("park://") {
        let key = item.source.api_url.trim_start_matches("park://").to_string();
        let prefix = format!("park:{key}:");
        let remote_id = item
            .id
            .strip_prefix(&prefix)
            .unwrap_or(item.id.as_str())
            .to_string();
        return park::park_detail(key, remote_id).await;
    }
    detail::get_video_detail(
        item.source.name.clone(),
        item.source.api_url.clone(),
        item.id.clone(),
    )
    .await
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FallbackOutcome {
    pub tried: Vec<String>,
    pub active: Option<VideoItem>,
    pub detail: Option<VideoDetail>,
    /// 换源后与当前集对应的剧集标签（按标签 / 集数匹配）
    pub resume_episode: Option<String>,
}

/// 按 core 的候选顺序依次尝试下一个来源，成功后返回详情与对应集数。
/// 打开详情时的首选源探测与播放失败后的自动换源共用这一条路径。
/// `failure` 为播放器上报的失败类型：用户主动取消时不再自动换源。
#[tauri::command]
async fn playback_fallback(
    candidates: Vec<VideoItem>,
    tried: Vec<String>,
    episode_label: String,
    limit: Option<usize>,
    failure: Option<String>,
) -> FallbackOutcome {
    let failure = failure.as_deref().map(playback::FailureKind::parse);
    let mut tracker = playback::FallbackTracker::new(tried);
    let pool = tracker.take_next(&candidates, limit.unwrap_or(2), failure);
    for candidate in pool {
        tracker.mark_tried(candidate);
        match load_detail_for_item(candidate).await {
            Ok(detail)
                if !detail.episodes.is_empty() || !detail.source_groups.is_empty() =>
            {
                let resume_episode =
                    playback::resolve_resume_label(&detail, &episode_label);
                return FallbackOutcome {
                    tried: tracker.tried().to_vec(),
                    active: Some(candidate.clone()),
                    detail: Some(detail),
                    resume_episode,
                };
            }
            _ => continue,
        }
    }
    FallbackOutcome {
        tried: tracker.tried().to_vec(),
        active: None,
        detail: None,
        resume_episode: None,
    }
}

#[derive(serde::Serialize)]
pub struct LinePlan {
    pub index: Option<usize>,
}

/// 同源多线路兜底决策：由 core 统一计算下一条未尝试的线路。
/// `prefer` 为竞速得到的线路顺序（越靠前越优），为空时按循环顺序。
#[tauri::command]
fn playback_line_plan(
    active: usize,
    total: usize,
    tried: Vec<usize>,
    failure: Option<String>,
    prefer: Option<Vec<usize>>,
) -> LinePlan {
    let failure = failure.as_deref().map(playback::FailureKind::parse);
    LinePlan {
        index: playback::next_line_index_pref(
            &prefer.unwrap_or_default(),
            active,
            total,
            &tried,
            failure,
        ),
    }
}

/// 清晰度档位选择：按用户偏好从 hls.js 的 level 列表挑一档。
/// 返回 None 表示保持 ABR 自动码率。
#[tauri::command]
fn quality_pick_level(
    levels: Vec<quality::LevelInfo>,
    quality: String,
) -> Option<usize> {
    quality::pick_level(&levels, quality::Quality::parse(&quality))
}

/// 按剧片头/片尾跳过：返回起播位置与「播完」判定点。
#[tauri::command]
fn series_skip_plan(resume: f64, duration: f64, intro: i64, outro: i64) -> playback::SkipPlan {
    playback::skip_plan(resume, duration, intro, outro)
}

// ═══════════════════════════════════════════════════════════════════════════════
// 分类 / 弹幕 / 代理
// ═══════════════════════════════════════════════════════════════════════════════

#[tauri::command]
async fn fetch_categories() -> Vec<categories::CatDisplayItem> {
    let list = sources::collect_sources().await;
    categories::build_mapping(&list).await
}

/// 分类浏览：后端一次调用完成「该分类 × 各源自己的叶子分类 id」的聚合
#[tauri::command]
async fn browse_category(
    app: tauri::AppHandle,
    search_id: String,
    category_name: String,
    page: Option<i32>,
) -> Result<SearchResult, String> {
    let sink: search::SearchSink = Arc::new(move |event| {
        let _ = app.emit("search-update", &event);
    });
    search::browse_category(search_id, category_name, page, sink).await
}

#[tauri::command]
async fn fetch_subcategories(category_name: String) -> Vec<categories::SubCategoryItem> {
    categories::get_subcategories(&category_name)
}

#[tauri::command]
async fn fetch_danmaku(title: String, episode_label: String) -> Vec<DanmuItem> {
    danmaku::get_danmaku(title, episode_label).await
}

#[derive(serde::Serialize)]
struct ProxyModeInfo {
    pub has_tun: bool,
    pub has_http_proxy: bool,
}

#[tauri::command]
fn check_proxy_mode() -> ProxyModeInfo {
    ProxyModeInfo {
        has_tun: fm_core::net::detect_tun_proxy(),
        has_http_proxy: fm_core::net::has_env_proxy(),
    }
}

#[tauri::command]
async fn get_proxy_port() -> u16 {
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

#[derive(serde::Serialize)]
struct ProxyInfo {
    pub port: u16,
    pub token: String,
}

/// 本地代理端口 + 访问令牌（代理只接受带正确 token 的请求）
#[tauri::command]
async fn get_proxy_info() -> ProxyInfo {
    for _ in 0..50 {
        if let (Some(port), Some(token)) = (proxy::get_proxy_port(), proxy::get_token()) {
            if port != 0 && !token.is_empty() {
                return ProxyInfo { port, token };
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    ProxyInfo {
        port: 0,
        token: String::new(),
    }
}

/// 预取下一集：在后台拉取清单并预热代理分片缓存（返回是否预热到内容）
#[tauri::command]
async fn prefetch_media(
    url: String,
    referer: Option<String>,
    hdr: Option<String>,
) -> bool {
    proxy::prefetch_media(url, referer, hdr).await
}

/// 预取窗口：给定剩余缓冲、线路延迟与后面还剩几集，返回该往后预取的集数偏移。
/// 策略在 `fm_media::prefetch`，前端只按结果决定预取几集
#[tauri::command]
fn prefetch_plan(
    buffer_ms: u64,
    latency_ms: Option<u64>,
    remaining: usize,
) -> Vec<usize> {
    proxy::prefetch_plan(buffer_ms, latency_ms, remaining)
}

/// 多线路竞速：并发探测同一集的候选线路，返回按可用性/延迟排序的下标
#[tauri::command]
async fn race_media_lines(
    lines: Vec<proxy::LineSpec>,
    budget_ms: Option<u64>,
) -> Vec<proxy::LineRank> {
    let budget = budget_ms.map(std::time::Duration::from_millis);
    proxy::race_lines(lines, budget).await
}

/// 代理缓存与线路健康统计（诊断面板用）
#[tauri::command]
fn proxy_stats() -> proxy::ProxyStats {
    proxy::stats()
}

/// 播放期间防休眠（桌面端系统级；Android 由前端 Wake Lock 兜底）
#[tauri::command]
fn set_keep_awake(active: bool) {
    keep_awake::set_active(active);
}

// ═══════════════════════════════════════════════════════════════════════════════
// 本地存储（设置 / 进度 / 最近观看 / 收藏）
// ═══════════════════════════════════════════════════════════════════════════════

#[tauri::command]
fn settings_get_all() -> HashMap<String, String> {
    storage::settings_all()
}

#[tauri::command]
fn setting_set(key: String, value: String) -> Result<(), String> {
    storage::setting_set(&key, &value)?;
    if key == "allow_insecure_tls" {
        client::set_allow_insecure_tls(matches!(value.as_str(), "1" | "true" | "TRUE"));
    }
    Ok(())
}

#[tauri::command]
fn progress_list() -> Vec<storage::ProgressRow> {
    storage::progress_list()
}

/// 单集进度（悬浮小窗关闭后，主窗口从库里取回最新位置）
#[tauri::command]
fn progress_get(title: String, episode: String) -> f64 {
    storage::progress_get(&title, &episode)
}

#[tauri::command]
fn progress_set(title: String, episode: String, seconds: f64) {
    storage::progress_set(&title, &episode, seconds);
}

#[tauri::command]
fn progress_clear(title: String, episode: String) {
    storage::progress_clear(&title, &episode);
}

#[tauri::command]
fn recent_list(limit: Option<u32>) -> Vec<storage::RecentRow> {
    storage::recent_list(limit.unwrap_or(20) as usize)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn recent_record(
    title: String,
    poster: String,
    id: String,
    api_url: String,
    source_name: String,
    episode: String,
) {
    storage::recent_record(&title, &poster, &id, &api_url, &source_name, &episode);
}

#[tauri::command]
fn recent_remove(api_url: String, id: String) {
    storage::recent_remove(&api_url, &id);
}

#[tauri::command]
fn favorites_list() -> Vec<storage::FavoriteRow> {
    storage::favorites_list()
}

#[tauri::command]
fn favorite_add(
    title: String,
    poster: String,
    id: String,
    api_url: String,
    source_name: String,
) {
    storage::favorite_add(&title, &poster, &id, &api_url, &source_name);
}

#[tauri::command]
fn favorite_remove(api_url: String, id: String) {
    storage::favorite_remove(&api_url, &id);
}

// ═══════════════════════════════════════════════════════════════════════════════
// 源配置（内置源 + 用户自定义源 + TVBox 配置）
// ═══════════════════════════════════════════════════════════════════════════════

#[tauri::command]
fn source_list() -> Vec<storage::SourceRow> {
    storage::source_list()
}

#[tauri::command]
fn source_add(name: String, url: String) -> Result<storage::SourceRow, String> {
    let row = storage::source_add(&name, &url)?;
    sources::invalidate_cache();
    categories::invalidate_cache();
    Ok(row)
}

#[tauri::command]
fn source_remove(url: String) -> Result<(), String> {
    storage::source_remove(&url)?;
    sources::invalidate_cache();
    categories::invalidate_cache();
    Ok(())
}

#[tauri::command]
fn source_set_enabled(url: String, enabled: bool) -> Result<(), String> {
    storage::source_set_enabled(&url, enabled)?;
    sources::invalidate_cache();
    categories::invalidate_cache();
    Ok(())
}

#[tauri::command]
fn tvbox_list() -> Vec<storage::TvboxRow> {
    storage::tvbox_list()
}

#[tauri::command]
fn tvbox_add(url: String) -> Result<storage::TvboxRow, String> {
    let row = storage::tvbox_add(&url)?;
    sources::invalidate_cache();
    Ok(row)
}

#[tauri::command]
fn tvbox_remove(url: String) -> Result<(), String> {
    storage::tvbox_remove(&url)?;
    sources::invalidate_cache();
    Ok(())
}

#[tauri::command]
fn tvbox_set_enabled(url: String, enabled: bool) -> Result<(), String> {
    storage::tvbox_set_enabled(&url, enabled)?;
    sources::invalidate_cache();
    Ok(())
}

/// 源配置变更后重新收集（触发 TVBox 配置重新拉取）
#[tauri::command]
async fn sources_reload() -> usize {
    sources::invalidate_cache();
    categories::invalidate_cache();
    sources::collect_sources().await.len()
}

/// 当前健康快照：判定分级、延迟 EWMA、出片率。
/// 判定口径全在 `fm_media::health`，这里只是把快照丢给前端画徽标
#[tauri::command]
fn source_health_report() -> Vec<fm_media::health::HealthSnapshot> {
    client::health_snapshot()
}

/// 巡检源：不传 urls 就试一遍全部启用源。并发与超时都在核心层兜住，
/// 前端只管点一下、等结果
#[tauri::command]
async fn source_inspect(urls: Option<Vec<String>>) -> Vec<client::SourceProbe> {
    let targets = match urls {
        Some(list) if !list.is_empty() => list,
        _ => sources::collect_sources()
            .await
            .iter()
            .map(|source| source.url.clone())
            .collect(),
    };
    client::inspect_sources(&targets).await
}

// ═══════════════════════════════════════════════════════════════════════════════
// 诊断日志
// ═══════════════════════════════════════════════════════════════════════════════

#[tauri::command]
fn diag_log(category: String, message: String) {
    diagnostics::record(&category, &message);
}

#[tauri::command]
fn export_diagnostics(app: tauri::AppHandle) -> Result<String, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("获取数据目录失败: {e}"))?;
    diagnostics::export(&dir, env!("CARGO_PKG_VERSION"))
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
        .setup(|app| {
            // 本地存储（SQLite）：设置 / 进度 / 最近观看 / 收藏 / 片库 / 源配置
            let db_path = app
                .path()
                .app_data_dir()
                .ok()
                .map(|dir| dir.join("fm.db"));
            if let Err(error) = storage::init(db_path.as_deref()) {
                eprintln!("[storage] 初始化失败（{error}），回退到内存存储");
                if let Err(fallback) = storage::init(None) {
                    eprintln!("[storage] 内存存储也失败: {fallback}");
                }
            }
            // 健康状态从磁盘恢复：重启后直接跳过已知死源
            client::load_health_cache();
            // 分块磁盘缓存：看完的窗口重启还在，也是离线下载的存储底座。
            // 配额可在设置里调（disk_cache_mb，默认 4 GiB），失败只降级不报错
            let cache_dir = db_path.clone().map(|path| path.with_file_name("media-cache"));
            tauri::async_runtime::spawn(async move {
                let Some(root) = cache_dir else { return };
                let mb = storage::settings_all()
                    .get("disk_cache_mb")
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .unwrap_or(4096)
                    .clamp(256, 65_536);
                if proxy::init_disk_cache(root, mb * 1024 * 1024).await {
                    eprintln!("[cache] 磁盘分块缓存已启用（配额 {mb} MB）");
                }
            });
            // 启动本地视频代理（非阻塞）
            tauri::async_runtime::spawn(async {
                let _ = proxy::start().await;
            });
            // 预热源列表与分类目录：TVBox 配置、各源 class 接口都放到启动阶段，
            // 分类浏览要用「各源自己的叶子分类 id」，不能等用户点开分类才开始学
            tauri::async_runtime::spawn(async {
                let list = sources::collect_sources().await;
                categories::discover(&list).await;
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
            search_video,
            cancel_search,
            search_local,
            get_video_detail,
            playback_fallback,
            playback_line_plan,
            quality_pick_level,
            series_skip_plan,
            fetch_categories,
            fetch_subcategories,
            browse_category,
            fetch_danmaku,
            check_proxy_mode,
            get_proxy_port,
            get_proxy_info,
            prefetch_media,
            prefetch_plan,
            race_media_lines,
            proxy_stats,
            proxy::download::download_add,
            proxy::download::download_list,
            proxy::download::download_control,
            proxy::download::download_clear,
            proxy::download::download_export,
            set_keep_awake,
            float::float_open,
            float::float_close,
            float::float_set_ontop,
            float::float_take,
            settings_get_all,
            setting_set,
            progress_list,
            progress_get,
            progress_set,
            progress_clear,
            recent_list,
            recent_record,
            recent_remove,
            favorites_list,
            favorite_add,
            favorite_remove,
            source_list,
            source_add,
            source_remove,
            source_set_enabled,
            tvbox_list,
            tvbox_add,
            tvbox_remove,
            tvbox_set_enabled,
            sources_reload,
            source_health_report,
            source_inspect,
            diag_log,
            export_diagnostics,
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
