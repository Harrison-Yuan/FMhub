// ═══════════════════════════════════════════════════════════════════════════════
// Hentai-Park 官方运行时接入（只读视频源 · 可降级）
//
// 设计原则（对应“分阶段、可降级接入”）：
//   1. 直接复用 Hentai-Park 官方 JS 运行时（park_runtime.js）+ 原样插件脚本，
//      站点改版只需替换插件文件，无需改 Rust。
//   2. 与现有 Apple CMS 源完全隔离：独立命令、独立 HTTP 客户端；
//      站点不可达 / 解析失败时返回错误，由前端展示重试，绝不干扰主搜索链路。
//   3. 不引入 park-net / park-storage（rusqlite）等重依赖，仅保留
//      rquickjs + 精简 engine + 自定义 Capabilities 宿主。
//   4. 每个源一个常驻引擎线程（对齐官方 WarmPool 思路）：
//      QuickJS 实例只创建一次，避免每次调用重新解析 530KB polyfills 与插件脚本。
// ═══════════════════════════════════════════════════════════════════════════════

pub mod engine;
mod host;
mod pool;

use fm_core::models::{EpisodeItem, SourceInfo, VideoDetail, VideoItem};
use engine::{Invocation, SourceRuntime};
use host::ParkHost;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// 官方运行时 polyfills（URL / URLSearchParams / DOMParser），由 linkedom + core-js 构建。
const POLYFILLS: &str = include_str!("park_polyfills.js");

/// 引擎空闲超过该时长后回收（长期运行时避免常驻内存累积）
const ENGINE_IDLE_TTL: Duration = Duration::from_secs(600);

struct PluginDef {
    key: &'static str,
    name: &'static str,
    script: &'static str,
    /// 该站**通常**需要代理/VPN，只作为「先试哪条通道」的提示。
    ///
    /// 不再用来隐藏源：实际能不能直连是网络事实，由 ParkHost 逐次试探并记住。
    /// 以前这里是硬过滤，代理检测一误判（只认环境变量 / TUN / macOS 系统代理），
    /// 整个短剧频道就只剩一个源，看起来像资源被删了。
    prefers_proxy: bool,
}

/// 已接入的短剧源：4 个 AI 短剧站（来自 Hentai-Park / assets/sources）为主，
/// 红果官网公开源排最后 —— 它只公开每部剧前几集，不是完整资源。
///
/// `prefers_proxy` 是本地接入经验（与 manifest 的 vpnHint 取并集）：
/// 黄果的 manifest 没标 vpnHint，但 huangguoai.com 在国内直连会被运营商
/// 重定向到「国家反诈中心」提示页（自签证书），必须走代理才拿得到真站点。
const PLUGINS: &[PluginDef] = &[
    PluginDef { key: "huangdou", name: "黄豆短剧", script: include_str!("../../park-sources/huangdou.js"), prefers_proxy: true },
    PluginDef { key: "drama91", name: "91短剧", script: include_str!("../../park-sources/drama91.js"), prefers_proxy: true },
    PluginDef { key: "huangguo", name: "黄果短剧", script: include_str!("../../park-sources/huangguo.js"), prefers_proxy: true },
    PluginDef { key: "rouvideo-drama", name: "肉视频短剧", script: include_str!("../../park-sources/rouvideo-drama.js"), prefers_proxy: true },
    PluginDef { key: "hongguo", name: "红果短剧", script: include_str!("../../park-sources/hongguo.js"), prefers_proxy: false },
];

fn find_plugin(key: &str) -> Option<&'static PluginDef> {
    PLUGINS.iter().find(|p| p.key == key)
}

/// 源键合法性校验（与官方 source_key 一致）。
pub(crate) fn source_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 100
        && key != "_app"
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

// ─── 常驻引擎池 ───────────────────────────────────────────────────────────────

enum Job {
    Invoke {
        method: String,
        args: Vec<Value>,
        timeout: Duration,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    },
}

/// 引擎发送端：Sender 本身非 Sync，用 Mutex 包裹后可跨线程共享
type EngineHandle = std::sync::Arc<Mutex<Sender<Job>>>;

struct EngineEntry {
    tx: EngineHandle,
    manifest: Value,
    last_used: Instant,
}

static ENGINES: LazyLock<Mutex<HashMap<String, EngineEntry>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn engines() -> std::sync::MutexGuard<'static, HashMap<String, EngineEntry>> {
    ENGINES.lock().unwrap_or_else(|e| e.into_inner())
}

/// 回收长时间未使用的引擎（调用方持有锁时不要回调本函数）。
fn prune_idle(guard: &mut HashMap<String, EngineEntry>) {
    let now = Instant::now();
    guard.retain(|_, entry| now.duration_since(entry.last_used) < ENGINE_IDLE_TTL);
}

/// `Park.invoke` 返回 `{ok:true,value}` / `{ok:false,error}`，这里解包。
fn unwrap_invoke(wrapped: Value) -> Result<Value, String> {
    if wrapped.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(wrapped.get("value").cloned().unwrap_or(Value::Null));
    }
    let error = &wrapped["error"];
    let code = error["code"].as_str().unwrap_or("ERROR");
    let message = error["message"].as_str().unwrap_or("");
    Err(format!("{code}: {message}"))
}

/// 启动某个源的常驻引擎，返回（发送端，manifest）。
fn start_engine(plugin: &'static PluginDef) -> Result<(EngineHandle, Value), String> {
    let (tx, rx): (Sender<Job>, Receiver<Job>) = std::sync::mpsc::channel();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<Value, String>>();
    let key = plugin.key.to_string();
    let script = plugin.script;

    std::thread::Builder::new()
        .name(format!("park-{key}"))
        .spawn(move || {
            // 引擎与 polyfills 只在这里初始化一次
            let opened = (|| -> Result<(SourceRuntime, Value), String> {
                let host_impl = Rc::new(
                    ParkHost::new(&key).map_err(|e| format!("宿主初始化失败: {e}"))?,
                );
                // 恢复上次持久化的插件状态；结构不合法时回退到空状态
                let state = host_impl
                    .persisted_state()
                    .filter(|v| v.get("data").is_some() && v.get("settings").is_some())
                    .unwrap_or_else(|| json!({ "data": {}, "settings": {} }));
                let host: Rc<dyn engine::Capabilities> = host_impl;
                let runtime = SourceRuntime::open(
                    &key,
                    script,
                    POLYFILLS,
                    &state,
                    host,
                    Invocation::new(Duration::from_secs(30)),
                    false,
                )
                .map_err(|e| format!("插件加载失败: {e}"))?;
                let manifest = runtime.manifest().clone();
                Ok((runtime, manifest))
            })();

            let (mut runtime, manifest) = match opened {
                Ok(pair) => pair,
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(manifest));

            // 串行处理该源的所有调用；Sender 全部释放后线程自然退出
            while let Ok(job) = rx.recv() {
                let Job::Invoke {
                    method,
                    args,
                    timeout,
                    reply,
                } = job;
                let call = Invocation::new(timeout);
                let outcome = runtime
                    .invoke(&method, &args, call)
                    .map_err(|e| e.to_string())
                    .and_then(unwrap_invoke);
                let _ = reply.send(outcome);
            }
            let _ = runtime.close(Invocation::new(Duration::from_secs(2)));
        })
        .map_err(|e| format!("启动 park 引擎失败: {e}"))?;

    let manifest = ready_rx
        .recv_timeout(Duration::from_secs(40))
        .map_err(|_| "引擎初始化超时".to_string())??;
    Ok((std::sync::Arc::new(Mutex::new(tx)), manifest))
}

/// 取得（或按需创建）某源的常驻引擎。可在阻塞线程中调用。
fn engine_for(key: &str) -> Result<(EngineHandle, Value), String> {
    let Some(plugin) = find_plugin(key) else {
        return Err(format!("未知 park 源: {key}"));
    };
    if !source_key(key) {
        return Err("非法 park 源键".to_string());
    }
    {
        let mut guard = engines();
        prune_idle(&mut guard);
        if let Some(entry) = guard.get_mut(key) {
            entry.last_used = Instant::now();
            return Ok((entry.tx.clone(), entry.manifest.clone()));
        }
    }
    // 不持锁初始化，保证多个源可并行预热
    let (tx, manifest) = start_engine(plugin)?;
    let mut guard = engines();
    if let Some(entry) = guard.get_mut(key) {
        // 并发下另一线程已建好，本线程随 Sender 释放自行退出
        entry.last_used = Instant::now();
        return Ok((entry.tx.clone(), entry.manifest.clone()));
    }
    guard.insert(
        key.to_string(),
        EngineEntry {
            tx: tx.clone(),
            manifest: manifest.clone(),
            last_used: Instant::now(),
        },
    );
    Ok((tx, manifest))
}

/// 调用异常（超时 / 引擎退出）后丢弃实例，避免脏状态排队。
fn drop_engine(key: &str) {
    engines().remove(key);
}

/// 在常驻引擎中执行一次插件方法调用。
async fn invoke_async(
    key: &str,
    method: &str,
    args: Vec<Value>,
    timeout: Duration,
) -> Result<Value, String> {
    let lookup_key = key.to_string();
    let tx = tokio::task::spawn_blocking(move || engine_for(&lookup_key).map(|pair| pair.0))
        .await
        .map_err(|e| e.to_string())??;

    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let send_result = tx
        .lock()
        .map_err(|_| "park 引擎锁异常".to_string())?
        .send(Job::Invoke {
            method: method.to_string(),
            args,
            timeout,
            reply: reply_tx,
        });
    if send_result.is_err() {
        drop_engine(key);
        return Err("park 引擎已退出".to_string());
    }

    match tokio::time::timeout(timeout + Duration::from_secs(2), reply_rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => {
            drop_engine(key);
            Err("park 引擎已退出".to_string())
        }
        Err(_) => {
            drop_engine(key);
            Err("TIMEOUT: 请求超时".to_string())
        }
    }
}

// ─── 数据映射 ───────────────────────────────────────────────────────────────

fn map_list_item(plugin: &PluginDef, value: &Value) -> VideoItem {
    let remote_id = value["id"].as_str().unwrap_or("");
    VideoItem {
        id: format!("park:{}:{}", plugin.key, remote_id),
        title: value["title"].as_str().unwrap_or("").to_string(),
        poster: value["cover"].as_str().unwrap_or("").to_string(),
        remark: value["subtitle"].as_str().unwrap_or("").to_string(),
        description: String::new(),
        source: SourceInfo {
            name: plugin.name.to_string(),
            api_url: format!("park://{}", plugin.key),
        },
        episodes: Vec::new(),
        source_groups: Vec::new(),
        hits: 0,
        score: value["rating"].as_f64().unwrap_or(0.0),
        year: String::new(),
        area: String::new(),
    }
}

fn map_items(plugin: &PluginDef, result: &Value) -> Vec<VideoItem> {
    result["items"]
        .as_array()
        .map(|arr| arr.iter().map(|v| map_list_item(plugin, v)).collect())
        .unwrap_or_default()
}

fn map_detail(plugin: &PluginDef, remote_id: &str, result: &Value) -> VideoDetail {
    let episodes: Vec<EpisodeItem> = result["chapters"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let cid = c["id"].as_str()?;
                    Some(EpisodeItem {
                        label: c["title"].as_str().unwrap_or(cid).to_string(),
                        url: format!("park://{}/{}/{}", plugin.key, remote_id, cid),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    VideoDetail {
        id: format!("park:{}:{}", plugin.key, remote_id),
        title: result["title"].as_str().unwrap_or("").to_string(),
        poster: result["cover"].as_str().unwrap_or("").to_string(),
        description: result["description"].as_str().unwrap_or("").to_string(),
        source_name: plugin.name.to_string(),
        episodes,
        source_groups: Vec::new(),
    }
}

// ─── Tauri 命令 ─────────────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
pub struct ParkFeedInfo {
    pub key: String,
    pub label: String,
}

#[derive(Serialize)]
pub struct ParkSourceInfo {
    pub key: String,
    pub name: String,
    pub homepage: String,
    pub description: String,
    /// 是否标注需要代理/VPN（vpnHint）
    pub vpn_hint: bool,
    /// 运行时能否加载该插件并取得 manifest
    pub ready: bool,
    pub error: Option<String>,
    /// 插件声明的列表（推荐 / 最新 / 分类 / 排行榜等）
    pub feeds: Vec<ParkFeedInfo>,
    pub default_feed: String,
}

/// 是否检测到代理。仅用于前端展示代理状态；**不再决定哪些源可用** ——
/// 通道由 ParkHost 按「直连优先、不通再代理」自动选，用户开不开代理都能看到资源。
#[tauri::command]
pub fn park_proxy_available() -> bool {
    fm_core::net::proxy_is_enabled()
}

/// 列出全部短剧源并并行预热各自引擎（不再按代理状态隐藏任何源）。
#[tauri::command]
pub async fn park_list_sources() -> Vec<ParkSourceInfo> {
    let proxy_on = fm_core::net::proxy_is_enabled();
    let tasks: Vec<_> = PLUGINS
        .iter()
        .map(|p| {
            let key = p.key.to_string();
            let label = p.name;
            let prefers_proxy = p.prefers_proxy;
            tokio::task::spawn_blocking(move || {
                let result = engine_for(&key);
                (key, label, prefers_proxy, result)
            })
        })
        .collect();

    let mut out = Vec::new();
    for task in tasks {
        let Ok((key, label, prefers_proxy, result)) = task.await else {
            continue;
        };
        match result {
            Ok((_, manifest)) => {
                let feeds: Vec<ParkFeedInfo> = manifest["feeds"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|f| {
                                let key = f["key"].as_str()?.to_string();
                                let label = f["label"]
                                    .as_str()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| key.clone());
                                Some(ParkFeedInfo { key, label })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(ParkSourceInfo {
                    key,
                    name: manifest["name"].as_str().unwrap_or(label).to_string(),
                    homepage: manifest["homepage"].as_str().unwrap_or("").to_string(),
                    description: manifest["description"].as_str().unwrap_or("").to_string(),
                    // 只在「该站通常需要代理，而当前没检测到代理」时提示；
                    // 请求仍会自动试直连，所以这不是禁用条件
                    vpn_hint: prefers_proxy && !proxy_on,
                    ready: true,
                    error: None,
                    feeds,
                    default_feed: manifest["defaultFeed"].as_str().unwrap_or("").to_string(),
                });
            }
            Err(error) => out.push(ParkSourceInfo {
                key,
                name: label.to_string(),
                homepage: String::new(),
                description: String::new(),
                vpn_hint: prefers_proxy && !proxy_on,
                ready: false,
                error: Some(error),
                feeds: Vec::new(),
                default_feed: String::new(),
            }),
        }
    }
    out
}

/// 搜索某个 Park 源（失败返回错误，由前端提示重试）。
#[tauri::command]
pub async fn park_search(
    key: String,
    keyword: String,
    page: Option<i64>,
) -> Result<Vec<VideoItem>, String> {
    let plugin = find_plugin(&key).ok_or_else(|| format!("未知 park 源: {key}"))?;
    let args = vec![json!({ "keyword": keyword, "page": page.unwrap_or(1) })];
    let value = invoke_async(&key, "search", args, Duration::from_secs(20)).await?;
    Ok(map_items(plugin, &value))
}

/// 列表分页结果：插件自身声明的 hasNext 优先，缺失时按整页推断
#[derive(Serialize)]
pub struct ParkPage {
    pub items: Vec<VideoItem>,
    pub has_more: bool,
}

fn map_page(plugin: &PluginDef, result: &Value) -> ParkPage {
    let items = map_items(plugin, result);
    let has_more = match result["hasNext"].as_bool() {
        Some(flag) => flag,
        None => items.len() >= 20,
    };
    ParkPage { items, has_more }
}

/// 拉取某个 Park 源的列表（feed）。
#[tauri::command]
pub async fn park_feed(
    key: String,
    feed: String,
    page: Option<i64>,
    options: Option<Value>,
) -> Result<ParkPage, String> {
    let plugin = find_plugin(&key).ok_or_else(|| format!("未知 park 源: {key}"))?;
    let req = json!({ "page": page.unwrap_or(1), "options": options.unwrap_or(json!({})) });
    let value = invoke_async(&key, "feed", vec![json!(feed), req], Duration::from_secs(20)).await?;
    Ok(map_page(plugin, &value))
}

/// 获取某个 Park 源的作品详情。
#[tauri::command]
pub async fn park_detail(key: String, id: String) -> Result<VideoDetail, String> {
    let plugin = find_plugin(&key).ok_or_else(|| format!("未知 park 源: {key}"))?;
    let value = invoke_async(&key, "detail", vec![json!(id)], Duration::from_secs(20)).await?;
    Ok(map_detail(plugin, &id, &value))
}

/// 获取某个作品某集的播放地址（原始结构，包含 headers / format）。
#[tauri::command]
pub async fn park_videos(
    key: String,
    id: String,
    episode: Option<String>,
) -> Result<Vec<Value>, String> {
    let Some(plugin) = find_plugin(&key) else {
        return Err(format!("未知 park 源: {key}"));
    };
    let args = vec![json!(id), json!(episode.unwrap_or_else(|| "_".to_string()))];
    let value = invoke_async(&key, "videos", args, Duration::from_secs(20)).await?;
    let list = value.as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        return Err(format!("PARSE: {} 未解析到播放地址", plugin.name));
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 离线自检：不发起任何网络请求，验证官方运行时 + polyfills 能加载 4 个插件
    /// 并取回 manifest。这是“可降级接入”的核心可用性证据。
    #[test]
    fn inspects_all_plugins_offline() {
        for p in PLUGINS {
            let manifest = SourceRuntime::inspect(
                p.key,
                p.script,
                POLYFILLS,
                Invocation::new(Duration::from_secs(8)),
            )
            .unwrap_or_else(|e| panic!("inspect {} 失败: {e:?}", p.key));
            assert_eq!(manifest["key"].as_str(), Some(p.key), "key 不一致: {}", p.key);
            assert!(
                manifest["name"].as_str().is_some_and(|n| !n.is_empty()),
                "{} 缺少 name",
                p.key
            );
        }
    }

    /// 红果官网插件实网冒烟（需网络，默认不随 CI 运行）：
    ///   cargo test -p awesome-zhuiju-desktop --lib hongguo_live_smoke -- --ignored --nocapture
    #[test]
    #[ignore]
    fn hongguo_live_smoke() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let page = invoke_async(
                "hongguo",
                "feed",
                vec![json!("real-drama"), json!({ "page": 1, "options": {} })],
                Duration::from_secs(30),
            )
            .await
            .expect("红果分类列表失败");
            let items = page["items"].as_array().cloned().unwrap_or_default();
            assert!(!items.is_empty(), "红果分类列表为空");
            let id = items[0]["id"].as_str().unwrap().to_string();

            let detail = invoke_async("hongguo", "detail", vec![json!(id)], Duration::from_secs(30))
                .await
                .expect("红果详情失败");
            let chapters = detail["chapters"].as_array().cloned().unwrap_or_default();
            assert!(!chapters.is_empty(), "红果详情没有公开分集");
            let episode = chapters[0]["id"].as_str().unwrap().to_string();

            let videos = invoke_async(
                "hongguo",
                "videos",
                vec![json!(id), json!(episode)],
                Duration::from_secs(30),
            )
            .await
            .expect("红果播放地址失败");
            let url = videos[0]["url"].as_str().unwrap_or_default();
            assert!(url.starts_with("https://"), "播放地址异常: {url}");
            eprintln!("[hongguo] live smoke ok: {} → {}", id, url);
        });
    }

    /// 冷启动 vs 引擎复用耗时对比。需要网络与代理，默认不随 CI 运行：
    ///   cargo test park_engine_reuse -- --ignored --nocapture
    #[test]
    #[ignore]
    fn park_engine_reuse() {
        let key = "huangdou";
        let call = |label: &str, started: Instant| {
            let (tx, _) = engine_for(key).expect("引擎不可用");
            let (reply, rx) = tokio::sync::oneshot::channel();
            tx.lock()
                .unwrap()
                .send(Job::Invoke {
                    method: "feed".into(),
                    args: vec![json!("recommend"), json!({ "page": 1, "options": {} })],
                    timeout: Duration::from_secs(40),
                    reply,
                })
                .unwrap();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            // 引擎线程已完成解包，这里直接取结果
            let items = rt.block_on(rx).expect("引擎无响应").expect("feed 调用失败");
            eprintln!(
                "[perf] {label}: {:.1?} items={}",
                started.elapsed(),
                items["items"].as_array().map(|a| a.len()).unwrap_or(0)
            );
        };
        let t0 = Instant::now();
        call("冷启动", t0);
        let t1 = Instant::now();
        call("复用引擎", t1);
        assert!(
            t1.elapsed() < t0.elapsed(),
            "复用引擎应快于冷启动"
        );
    }
}
