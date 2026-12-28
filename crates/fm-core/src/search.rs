// ═══════════════════════════════════════════════════════════════════════════════
// 搜索：并发查询 + 事件推送增量结果
//
// 会话隔离：每次搜索带 search_id，新一轮搜索会取消上一轮（令牌 + 旧会话
// 事件丢弃），避免用户改词后旧源的慢结果混进新结果。
// 并发控制：全局信号量限制同时在飞的源请求数，避免 12+ 源同时打满连接。
// 本地索引：结果边返回边写入本地片库，供离线/弱网兜底搜索。
// ═══════════════════════════════════════════════════════════════════════════════

use crate::categories;
use crate::client::{is_source_cooling, source_health_score};
use crate::mapping;
use crate::models::{
    AppleCmsResponse, RssResponse, SearchResult, SourceDef, SourceInfo, VideoItem,
};
use crate::parser::{parse_episodes, parse_source_groups, resolve_poster};
use crate::source_handlers;
use crate::sources::is_builtin_source;
use crate::storage;

use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

/// 同时在飞的源请求上限（全局共用一把闸）
const MAX_CONCURRENT_FETCHES: usize = 16;

/// 在飞请求闸门（所有搜索会话共用）
///
/// 分类浏览的「全部」会一次并发多个子分类查询，每个查询又要打 8 个源。
/// 闸门若按调用各建一把，10 × 8 = 80 个请求互相挤兑，谁都挤不进等待窗口，
/// 页面就整片 0 资源；共用一把才能真正做到「同一时刻最多 N 个上游请求」，
/// 也让一次点击不会把本地代理和源站同时打爆。
static FETCH_GATE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_FETCHES)));

/// 搜索结果增量更新事件 payload
#[derive(serde::Serialize, Clone)]
pub struct SearchUpdateEvent {
    pub search_id: String,
    pub items: Vec<VideoItem>,
    pub sources_responding: u32,
    pub elapsed_ms: u64,
}

/// 增量结果回调（由宿主层转发为 Tauri 事件 / 其他通道）
pub type SearchSink = Arc<dyn Fn(SearchUpdateEvent) + Send + Sync>;

// ─── 搜索会话 ────────────────────────────────────────────────────────────────

struct ActiveSession {
    id: String,
    token: CancellationToken,
}

static SESSION: LazyLock<Mutex<Option<ActiveSession>>> = LazyLock::new(|| Mutex::new(None));

/// 开启新会话并取消旧会话。
/// 同一个 search_id 的并发请求共享同一会话（例如分类浏览一次聚合多个子分类），
/// 不会互相取消。
fn begin_session(search_id: &str) -> CancellationToken {
    if let Ok(mut guard) = SESSION.lock() {
        if let Some(current) = guard.as_ref() {
            if current.id == search_id {
                return current.token.clone();
            }
        }
        if let Some(prev) = guard.take() {
            prev.token.cancel();
        }
        let token = CancellationToken::new();
        *guard = Some(ActiveSession {
            id: search_id.to_string(),
            token: token.clone(),
        });
        return token;
    }
    CancellationToken::new()
}

fn is_current_session(search_id: &str) -> bool {
    SESSION
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|s| s.id == search_id))
        .unwrap_or(false)
}

/// 取消搜索：传 search_id 只取消对应会话，传 None 取消当前会话
pub fn cancel_search(search_id: Option<&str>) {
    if let Ok(mut guard) = SESSION.lock() {
        let matched = match (guard.as_ref(), search_id) {
            (Some(session), Some(id)) => session.id == id,
            (Some(_), None) => true,
            _ => false,
        };
        if matched {
            if let Some(session) = guard.take() {
                session.token.cancel();
            }
        }
    }
}

/// 搜索视频（主命令）
///
/// Phase 1: 最快源有数据即返回（最多等 6s）
/// Phase 2: 后台持续收集慢源结果，通过事件推送
#[allow(clippy::too_many_arguments)]
pub async fn search_video(
    search_id: String,
    keyword: String,
    type_id: Option<i32>,
    page: Option<i32>,
    area: Option<String>,
    year: Option<i32>,
    category_name: Option<String>,
    collect_all: Option<bool>,
    on_update: SearchSink,
) -> Result<SearchResult, String> {
    let kw = keyword.trim().to_string();
    let start = Instant::now();
    // 分类浏览需要尽量收全各源；关键词搜索优先快出结果
    let collect_all = collect_all.unwrap_or(false);
    let token = begin_session(&search_id);

    eprintln!(
        "[search] ENTER: id='{}' keyword='{}'(len={}), type_id={:?}, category={:?}, page={:?}",
        search_id,
        kw,
        kw.len(),
        type_id,
        category_name,
        page
    );

    let all_sources = crate::sources::collect_sources().await;
    // 只跳过「正在冷却」的源；分数低的源排到最后由 truncate 处理，
    // 否则一次抖动就能把候选集筛空，接下来几分钟全是 0 资源
    let mut sources: Vec<&SourceDef> = all_sources
        .iter()
        .filter(|s| !is_source_cooling(&s.url))
        .collect();

    eprintln!(
        "[search] sources: {} total, {} 未在冷却",
        all_sources.len(),
        sources.len()
    );

    // 分类筛选：优先使用前端传的分类名，再退回 type_id 反查
    let cat_name = category_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| type_id.and_then(categories::lookup_cat_name));
    if let Some(ref name) = cat_name {
        let mut filtered: Vec<&SourceDef> = Vec::new();
        for s in &sources {
            if categories::source_supports_category(&s.url, name) {
                filtered.push(*s);
            }
        }
        sources = filtered;
    }

    // 分类浏览一次要拉多个子分类，参与源过多会导致请求量爆炸；
    // 只取前面的内置优质源，关键词搜索仍然用全部源。
    // 先按健康度排序：曾成功过的源优先，避免「前 8 个里一半是死的」。
    if collect_all && sources.len() > 8 {
        sources.sort_by_key(|s| std::cmp::Reverse(source_health_score(&s.url)));
        sources.truncate(8);
    }

    let total_sources = sources.len() as u32;
    if total_sources == 0 {
        return Ok(SearchResult {
            items: vec![],
            elapsed_ms: 0,
            local: false,
            sources_total: 0,
            sources_responding: 0,
        });
    }

    let pg = page.unwrap_or(1);

    // 构建搜索 URL 列表
    let build_urls = |year_val: Option<i32>| -> Vec<(String, String, String)> {
        sources
            .iter()
            .map(|src| {
                let actual_tid = cat_name
                    .as_ref()
                    .and_then(|name| categories::get_type_id_for_source(name, &src.url))
                    .or_else(|| cat_name.as_ref().and_then(|n| categories::static_type_id_for_name(n)))
                    .or(type_id);
                let params = mapping::SearchUrlParams {
                    keyword: kw.clone(),
                    type_id: actual_tid,
                    page: pg,
                    area: area.clone(),
                    year: year_val,
                    // 首页/分类浏览用 detail 拿封面；关键词搜索走 list 再补封面
                    full: kw.is_empty(),
                };
                let handler = source_handlers::get_handler(&src.url);
                let config = mapping::get_source_config(&src.url);
                let url = handler.build_list_url(&src.url, config, &params);

                eprintln!("[search] URL '{}': {}", src.name, url);

                (src.name.clone(), src.url.clone(), url)
            })
            .collect()
    };

    let search_urls = build_urls(year);
    eprintln!("[search] built {} search URLs", search_urls.len());

    // ── Channel: 所有源查询结果汇集于此 ──
    let (tx, mut rx) = mpsc::unbounded_channel::<(String, Vec<VideoItem>)>();
    let semaphore = Arc::clone(&FETCH_GATE);

    for (name, api_base, search_url) in &search_urls {
        let tx = tx.clone();
        let name = name.clone();
        let api_base = api_base.clone();
        let search_url = search_url.clone();
        let keyword = kw.clone();
        let category = cat_name.clone();
        let token = token.clone();
        let semaphore = semaphore.clone();
        tokio::spawn(async move {
            if token.is_cancelled() {
                return;
            }
            let Ok(_permit) = semaphore.acquire().await else {
                return;
            };
            if token.is_cancelled() {
                return;
            }
            let mut result =
                fetch_source(&name, &search_url, &api_base, &keyword, category.as_deref()).await;
            // 兜底：个别源不支持 ac=detail 列表，退回 ac=list
            let need_fallback = match &result {
                Ok(items) => items.is_empty(),
                Err(_) => true,
            };
            if need_fallback && search_url.contains("ac=detail") && !token.is_cancelled() {
                let list_url = search_url.replace("ac=detail", "ac=list");
                result =
                    fetch_source(&name, &list_url, &api_base, &keyword, category.as_deref()).await;
            }
            if token.is_cancelled() {
                return;
            }
            // 出片率样本：连得上却什么都搜不出来的源，对玩家就是坏源。
            // 只看 HTTP 状态码的话，这种空壳源会永远排在前面占着首轮窗口
            crate::client::mark_yield(
                &api_base,
                result.as_ref().map(|list| !list.is_empty()).unwrap_or(false),
            );
            // 空结果也要回报，便于「收全所有源」模式及时结束
            let _ = tx.send((name, result.unwrap_or_default()));
        });
    }
    drop(tx);

    // ── Phase 1: 收集首批结果 ──
    let mut items = Vec::new();
    let mut source_count = 0u32;
    // 等待窗口必须盖过最慢的可用源：被运营商劫持的采集站要绕系统代理，单源实测 4–6s。
    // 关键词搜索有 search-update 增量事件补齐，首批可以早退；
    // 分类浏览由调用方 await 直接取结果（该视图不消费增量事件），
    // 窗口比源延迟短就会整页返回 0 条，看起来像「所有源都失效了」。
    // 收全所有源即提前结束，网络健康时仍然是 1–2s 出结果。
    let deadline_secs = if collect_all { 8 } else { 6 };
    let initial_deadline = tokio::time::sleep(std::time::Duration::from_secs(deadline_secs));
    tokio::pin!(initial_deadline);

    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            result = rx.recv() => {
                match result {
                    Some((_, mut v)) => {
                        source_count += 1;
                        let had_items = !v.is_empty();
                        items.append(&mut v);
                        // 关键词搜索：第一个有结果的源即可返回
                        // 分类浏览（collect_all）：等所有源都回报或到超时
                        if collect_all {
                            if source_count >= total_sources { break; }
                        } else if had_items {
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = &mut initial_deadline => break,
        }
    }

    // 超时后把已到达的都收进来（已取消则丢弃残留结果）
    if !token.is_cancelled() {
        loop {
            match rx.try_recv() {
                Ok((_, mut v)) => {
                    source_count += 1;
                    items.append(&mut v);
                }
                Err(_) => break,
            }
        }
    } else {
        items.clear();
    }

    sort_and_dedup(&mut items, &kw);
    persist_catalog(&items);

    let initial_items = items.clone();
    let elapsed = start.elapsed().as_millis() as u64;

    let result = SearchResult {
        items: initial_items,
        elapsed_ms: elapsed,
        local: false,
        sources_total: total_sources,
        sources_responding: source_count,
    };

    eprintln!(
        "[search] '{}'(t={:?},pg={}): {} 条(首批), {}个源, {}ms",
        kw,
        type_id,
        pg,
        result.items.len(),
        source_count,
        elapsed
    );

    if token.is_cancelled() {
        return Ok(result);
    }

    // ── Phase 2: 后台收集 + 事件推送 ──
    // 只推送「之前没发过」的条目（按 源+id 判断），前端按标题聚合展示
    let kw_owned = kw.clone();
    let tid = type_id;
    let pg2 = pg;
    let sid = search_id.clone();
    let token2 = token.clone();
    tokio::spawn(async move {
        let mut all_items = items;
        let mut count = source_count;
        let start2 = Instant::now();
        let mut emitted: std::collections::HashSet<String> = all_items
            .iter()
            .map(|i| format!("{}|{}", i.source.api_url, i.id))
            .collect();

        loop {
            let message = tokio::select! {
                _ = token2.cancelled() => break,
                msg = rx.recv() => msg,
            };
            let Some((_, mut v)) = message else {
                break;
            };
            count += 1;
            all_items.append(&mut v);
            sort_and_dedup(&mut all_items, &kw_owned);

            let mut fresh: Vec<VideoItem> = Vec::new();
            for item in &all_items {
                let key = format!("{}|{}", item.source.api_url, item.id);
                if emitted.insert(key) {
                    fresh.push(item.clone());
                }
            }
            if !fresh.is_empty() {
                persist_catalog(&fresh);
                if is_current_session(&sid) && !token2.is_cancelled() {
                    on_update(SearchUpdateEvent {
                        search_id: sid.clone(),
                        items: fresh,
                        sources_responding: count,
                        elapsed_ms: start2.elapsed().as_millis() as u64,
                    });
                }
            }
        }

        if !token2.is_cancelled() {
            eprintln!(
                "[search] '{}'(t={:?},pg={}): 全部完成, {}个源, {}条",
                kw_owned,
                tid,
                pg2,
                count,
                all_items.len()
            );
        }
    });

    Ok(result)
}

/// 异步批量写入本地片库（不阻塞搜索主链路）
fn persist_catalog(items: &[VideoItem]) {
    if items.is_empty() || !storage::is_ready() {
        return;
    }
    let snapshot = items.to_vec();
    tokio::task::spawn_blocking(move || storage::catalog_upsert(&snapshot));
}

/// 从单个源获取搜索结果
async fn fetch_source(
    name: &str,
    url: &str,
    api_base: &str,
    keyword: &str,
    category: Option<&str>,
) -> Result<Vec<VideoItem>, String> {
    let enrich = !keyword.is_empty();
    // 由 client 统一处理通道与健康状态：直连优先，被墙的源自动回退系统代理
    let text = crate::client::get_text(api_base, url)
        .await
        .map_err(|e| format!("[{}] {}", name, e))?;
    if text.trim().is_empty() {
        return Err(format!("[{}] empty", name));
    }

    eprintln!("[fetch] '{}' response: {}B", name, text.len());

    // 先验证是否为有效 JSON
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(_) => eprintln!("[fetch] '{}' raw JSON is valid", name),
        Err(e) => {
            eprintln!("[fetch] '{}' raw JSON INVALID: {}", name, e);
            eprintln!("[fetch] first 500 chars: {}", &text[..text.len().min(500)]);
        }
    }

    if let Ok(ac) = serde_json::from_str::<AppleCmsResponse>(&text) {
        let list_len = ac.list.as_ref().map(|l| l.len()).unwrap_or(0);
        eprintln!("[fetch] '{}' JSON OK, list items: {}", name, list_len);
        if let Some(list) = ac.list {
            // 分类浏览时剔除源自己标成别的分类的条目：type_id 各家自定义，
            // 静态兜底猜错就会把「香港剧」当成「动漫」显示出来
            let named: Vec<_> = list
                .into_iter()
                .filter(|i| i.vod_name.as_deref().is_some_and(|n| !n.is_empty()))
                .collect();
            let off_category = named.iter().filter(|i| {
                category.is_some_and(|cat| categories::category_mismatch(cat, i.type_name.as_deref()))
            }).count();
            if off_category > 0 {
                eprintln!(
                    "[fetch] '{}' 剔除 {} 条不属于「{}」分类的结果",
                    name,
                    off_category,
                    category.unwrap_or("")
                );
            }
            let mut out: Vec<VideoItem> = named
                .into_iter()
                .filter(|i| {
                    !category
                        .is_some_and(|cat| categories::category_mismatch(cat, i.type_name.as_deref()))
                })
                .map(|i| {
                    let from = i.vod_play_from.unwrap_or_default();
                    let urls = i.vod_play_url.unwrap_or_default();
                    let episodes = parse_episodes(&from, &urls);
                    let source_groups = parse_source_groups(&from, &urls);
                    let poster = resolve_poster(&i.vod_pic.unwrap_or_default(), api_base);
                    if poster.is_empty() {
                        eprintln!(
                            "[fetch] '{}' item '{}' has NO poster",
                            name,
                            i.vod_name.as_deref().unwrap_or("?")
                        );
                    }
                    VideoItem {
                        id: i.vod_id.unwrap_or_default(),
                        title: i.vod_name.unwrap_or_default(),
                        poster,
                        remark: i.vod_remarks.unwrap_or_default(),
                        description: i.vod_content.unwrap_or_default(),
                        source: SourceInfo {
                            name: name.into(),
                            api_url: api_base.to_string(),
                        },
                        episodes,
                        source_groups,
                        hits: i.vod_hits.unwrap_or(0),
                        score: i.vod_score.unwrap_or(0.0),
                        year: i.vod_year.unwrap_or_default(),
                        area: i.vod_area.unwrap_or_default(),
                    }
                })
                .collect();
            if !out.is_empty() {
                // 关键词搜索的 list 接口不含封面，批量补齐一次
                if enrich {
                    enrich_posters(api_base, &mut out).await;
                } else {
                    // 浏览模式的 ac=detail 会带回完整体/播放地址，列表页用不到，
                    // 丢掉以减小 IPC 体积
                    for item in out.iter_mut() {
                        item.episodes.clear();
                        item.source_groups.clear();
                        item.description.clear();
                    }
                }
                // 关键词搜索：与关键词无关的结果一律丢弃
                if enrich {
                    let k = crate::parser::normalize_title(keyword);
                    out.retain(|item| is_related(&item.title, &k));
                }
                eprintln!("[fetch] '{}' → {} VideoItems", name, out.len());
                return Ok(out);
            }
            eprintln!(
                "[fetch] '{}' JSON: list present but all items filtered out or empty",
                name
            );
        }
    } else if let Err(err) = serde_json::from_str::<AppleCmsResponse>(&text) {
        eprintln!("[fetch] '{}' AppleCmsResponse parse error: {}", name, err);
        eprintln!("[fetch] trying XML...");
    }
    if text.trim().starts_with('<') {
        if let Ok(rss) = quick_xml::de::from_str::<RssResponse>(&text) {
            if let Some(list) = rss.rss.and_then(|r| r.list) {
                let xml = match list.video {
                    Some(v) => v.into_vec(),
                    None => vec![],
                };
                let mut out: Vec<VideoItem> = xml
                    .into_iter()
                    .filter(|v| v.name.as_deref().is_some_and(|n| !n.is_empty()))
                    .map(|v| VideoItem {
                        id: v.id.unwrap_or_default(),
                        title: v.name.unwrap_or_default(),
                        poster: resolve_poster(&v.pic.unwrap_or_default(), api_base),
                        remark: v.note.unwrap_or_default(),
                        description: String::new(),
                        source: SourceInfo {
                            name: name.into(),
                            api_url: api_base.to_string(),
                        },
                        episodes: vec![],
                        source_groups: vec![],
                        hits: 0,
                        score: 0.0,
                        year: String::new(),
                        area: String::new(),
                    })
                    .collect();
                if enrich {
                    let k = crate::parser::normalize_title(keyword);
                    out.retain(|item| is_related(&item.title, &k));
                }
                if !out.is_empty() {
                    return Ok(out);
                }
            }
            eprintln!("[fetch] '{}' XML parse also failed", name);
        }
    }
    Err(format!("[{}] unparseable {}B", name, text.len()))
}

/// 关键词搜索补封面：ac=list 不返回 vod_pic，
/// 用一次批量详情（ac=detail&ids=）把封面/年份/地区补到列表项上。
async fn enrich_posters(api_base: &str, items: &mut [VideoItem]) {
    let ids: Vec<String> = items
        .iter()
        .filter(|item| item.poster.is_empty())
        .map(|item| item.id.clone())
        .take(20)
        .collect();
    if ids.is_empty() {
        return;
    }
    let url = mapping::build_api_url(
        api_base,
        &[("ac", "detail".to_string()), ("ids", ids.join(","))],
    );
    let text = match crate::client::get_text(api_base, &url).await {
        Ok(text) => text,
        Err(_) => return,
    };
    let Ok(ac) = serde_json::from_str::<AppleCmsResponse>(&text) else {
        return;
    };
    let Some(list) = ac.list else {
        return;
    };

    let mut extra: std::collections::HashMap<String, (String, String, String, String)> =
        std::collections::HashMap::new();
    for item in list {
        let id = item.vod_id.unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        extra.insert(
            id,
            (
                resolve_poster(&item.vod_pic.unwrap_or_default(), api_base),
                item.vod_year.unwrap_or_default(),
                item.vod_area.unwrap_or_default(),
                item.vod_content.unwrap_or_default(),
            ),
        );
    }

    for item in items.iter_mut() {
        if let Some((poster, year, area, description)) = extra.get(&item.id) {
            if item.poster.is_empty() {
                item.poster = poster.clone();
            }
            if item.year.is_empty() {
                item.year = year.clone();
            }
            if item.area.is_empty() {
                item.area = area.clone();
            }
            if item.description.is_empty() {
                item.description = description.clone();
            }
        }
    }
}

/// 是否与关键词相关：标题包含关键词，或关键词包含标题
/// （后者用于用户多打了年份/别名的情况，避免把正常结果误杀）
fn is_related(title: &str, kw_norm: &str) -> bool {
    if kw_norm.is_empty() {
        return true;
    }
    let t = crate::parser::normalize_title(title);
    if t.is_empty() {
        return false;
    }
    t.contains(kw_norm) || (t.chars().count() >= 2 && kw_norm.contains(&t))
}

/// 关键词相关性：0=完全匹配，1=前缀匹配，2=包含，3=不相关
/// 同时返回标题比关键词多出的字数（越接近越靠前）
fn relevance_rank(title: &str, kw_norm: &str) -> (u8, usize) {
    let t = crate::parser::normalize_title(title);
    let rank = if t == kw_norm {
        0
    } else if t.starts_with(kw_norm) {
        1
    } else if t.contains(kw_norm) {
        2
    } else {
        3
    };
    (rank, t.chars().count().saturating_sub(kw_norm.chars().count()))
}

/// 排序：关键词搜索优先按相关性（完全匹配 > 前缀 > 包含 > 无关），
/// 再按播放量 > 评分 > 有封面 > 内置源。
/// 去重：同「源 + id」只保留一条；同一部片的不同源全部保留，交给前端按标题聚合
fn sort_and_dedup(items: &mut Vec<VideoItem>, keyword: &str) {
    let kw_norm = crate::parser::normalize_title(keyword);
    items.sort_by(|a, b| {
        if !kw_norm.is_empty() {
            let rel = relevance_rank(&a.title, &kw_norm)
                .cmp(&relevance_rank(&b.title, &kw_norm));
            if rel != std::cmp::Ordering::Equal {
                return rel;
            }
        }
        let a_score = source_health_score(&a.source.api_url);
        let b_score = source_health_score(&b.source.api_url);
        let a_pic = !a.poster.is_empty();
        let b_pic = !b.poster.is_empty();
        let a_builtin = is_builtin_source(&a.source.name);
        let b_builtin = is_builtin_source(&b.source.name);
        b.hits
            .cmp(&a.hits)
            .then_with(|| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| b_score.cmp(&a_score))
            .then_with(|| b_pic.cmp(&a_pic))
            .then_with(|| b_builtin.cmp(&a_builtin))
            .then_with(|| a.title.len().cmp(&b.title.len()))
            .then_with(|| a.title.cmp(&b.title))
    });
    let mut seen = std::collections::HashSet::new();
    items.retain(|item| {
        // 关键词搜索时二次兜底：无关条目直接丢弃
        if !kw_norm.is_empty() && !is_related(&item.title, &kw_norm) {
            return false;
        }
        seen.insert(format!("{}|{}", item.source.api_url, item.id))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(source: &str, id: &str, title: &str, hits: i64) -> VideoItem {
        VideoItem {
            id: id.to_string(),
            title: title.to_string(),
            poster: String::new(),
            remark: String::new(),
            description: String::new(),
            source: SourceInfo {
                name: source.to_string(),
                api_url: format!("https://{source}.example.com/api"),
            },
            episodes: vec![],
            source_groups: vec![],
            hits,
            score: 0.0,
            year: String::new(),
            area: String::new(),
        }
    }

    #[test]
    fn relevance_and_dedup_order() {
        let mut items = vec![
            item("A", "1", "星辰变第五季", 500),
            item("B", "2", "星辰变", 10),
            item("C", "3", "星辰", 999),
            item("B", "2", "星辰变", 10), // 重复的 源+id
            item("D", "4", "完全无关的片子", 9999),
        ];
        sort_and_dedup(&mut items, "星辰变");
        assert_eq!(items.len(), 3, "无关与重复应被剔除: {items:?}");
        assert_eq!(items[0].title, "星辰变");
        assert_eq!(items[1].title, "星辰变第五季");
        assert_eq!(items[2].title, "星辰");
    }

    #[test]
    fn related_matches_title_or_query_contains_title() {
        let kw = crate::parser::normalize_title("庆余年2");
        assert!(is_related("庆余年2", &kw));
        assert!(is_related("庆余年", &kw));
        assert!(!is_related("狂飙", &kw));
        assert!(is_related("任意", "")); // 无关键词时不过滤
    }

    #[test]
    fn session_switch_cancels_previous() {
        let first = begin_session("test-session-1");
        let second = begin_session("test-session-2");
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        // 同一会话的并发请求共享 token，不会互相取消
        let same = begin_session("test-session-2");
        assert!(!second.is_cancelled());
        assert!(!same.is_cancelled());
        assert!(is_current_session("test-session-2"));
        cancel_search(Some("test-session-2"));
        assert!(second.is_cancelled());
        assert!(same.is_cancelled());
        assert!(!is_current_session("test-session-2"));
    }

    #[test]
    fn items_carry_declared_category_for_browsing_filter() {
        // 火狐的 ac=list：type_id 4 在它那儿是「香港剧」，动漫浏览时必须剔除
        let text = r#"{"list":[
            {"vod_name":"飞常日志2","type_id":4,"type_name":"香港剧"},
            {"vod_name":"仙逆","type_id":17,"type_name":"动漫"},
            {"vod_name":"无名条目"}
        ]}"#;
        let ac: AppleCmsResponse = serde_json::from_str(text).expect("分类字段不该影响解析");
        let list = ac.list.unwrap();
        let dropped = |i: &crate::models::AppleCmsItem| {
            categories::category_mismatch("动漫", i.type_name.as_deref())
        };
        assert!(dropped(&list[0]), "香港剧不该出现在动漫分类里");
        assert!(!dropped(&list[1]));
        assert!(!dropped(&list[2]), "源没回报分类时保留");
    }
}
