// ═══════════════════════════════════════════════════════════════════════════════
// 分类-源映射管理
//
// # 为什么必须「按源」记分类
//   1. 各源 type_id 自定义：火狐 1=电视剧、2=电影，标准映射正好相反；
//      同一个「国产剧」在非凡是 13、在百度是 13、在火狐叫「内地剧」是 20。
//   2. 采集站的片子只挂在**叶子分类**上：用一级分类（电影=1）的 id 查，
//      各家源一律返回 `total=0`。这是分类浏览曾经整片 0 资源的根因，
//      所以浏览一级分类必须展开成该源自己的叶子分类（见 `browse_ids_for`）。
//
// # 目录怎么来
//   `discover()` 逐源拉 class 接口，**每个源各自限时、学到一个存一个**，
//   并存进 SQLite（`source_class`）。旧实现是「全部源一起等 6s，超时整批作废」，
//   一个被墙的死源就能把整张分类表拖没，然后所有分类都退回猜标准 id。
//
// # 别名与同义名
//   源返回「连续剧」我们显示「电视剧」（CATEGORY_ALIASES）；
//   「国产剧 / 内地剧 / 大陆剧」是同一个分类的不同叫法（CATEGORY_SYNONYMS），
//   界面只出现规范名，发请求时再翻译回各源自己的分类名。
// ═══════════════════════════════════════════════════════════════════════════════

use crate::mapping;
use crate::models::{AppleCmsResponse, SourceDef};
use crate::source_handlers;
use crate::storage;

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 某个源自己声明的分类节点（`name` 已归一成界面显示名）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassNode {
    pub id: i32,
    pub name: String,
    pub pid: i32,
}

/// 按源分类目录：source_url → 该源 class 接口声明的全部分类
static CLASS_CATALOG: OnceLock<Mutex<HashMap<String, Vec<ClassNode>>>> = OnceLock::new();
/// 每个源最近一次发起 class 请求的时间（Unix 秒），含失败的，避免反复撞死源
static CLASS_TRIED_AT: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
/// 磁盘里的目录是否已恢复进内存
static CATALOG_LOADED: AtomicBool = AtomicBool::new(false);

/// 单源 class 请求的时间预算。超时只影响这一个源，不再拖累全部分类。
const CLASS_FETCH_BUDGET: Duration = Duration::from_secs(6);
/// 同时拉几个源的分类表
const CLASS_CONCURRENCY: usize = 6;
/// 首屏最多为分类发现等多久（到点就用已到结果，学到的不会丢）
const BUILD_WAIT_BUDGET: Duration = Duration::from_secs(5);
/// 分类表多久重新学一次
const CLASS_TTL_SECS: i64 = 6 * 3600;
/// 拉取失败后隔多久才允许再试，免得每翻一页都去撞同一个死源
const CLASS_RETRY_SECS: i64 = 1800;

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn catalog_cell() -> &'static Mutex<HashMap<String, Vec<ClassNode>>> {
    CLASS_CATALOG.get_or_init(|| Mutex::new(HashMap::new()))
}

fn tried_cell() -> &'static Mutex<HashMap<String, i64>> {
    CLASS_TRIED_AT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 把磁盘上学到的分类表恢复进内存（进程内只做一次）
pub fn load_catalog() {
    if CATALOG_LOADED.load(Ordering::Relaxed) {
        return;
    }
    CATALOG_LOADED.store(true, Ordering::Relaxed);
    let rows = storage::class_load_all();
    if rows.is_empty() {
        return;
    }
    let mut grouped: HashMap<String, Vec<ClassNode>> = HashMap::new();
    for row in rows {
        grouped.entry(row.source_url).or_default().push(ClassNode {
            id: row.type_id,
            name: row.type_name,
            pid: row.type_pid,
        });
    }
    let total = grouped.len();
    if let Ok(mut guard) = catalog_cell().lock() {
        for (url, nodes) in grouped {
            guard.entry(url).or_insert(nodes);
        }
    }
    eprintln!("[categories] 已从本地恢复 {total} 个源的分类表");
}

/// 该源的分类表；None = 还没学到过（与「学到了但没有这个分类」是两件事）
pub fn catalog_of(source_url: &str) -> Option<Vec<ClassNode>> {
    load_catalog();
    catalog_cell().lock().ok()?.get(source_url).cloned()
}

fn all_catalogs() -> Vec<Vec<ClassNode>> {
    load_catalog();
    catalog_cell()
        .lock()
        .map(|guard| guard.values().cloned().collect())
        .unwrap_or_default()
}

/// 存入内存并落库：下次冷启动不必重新学
fn store_catalog(source_url: &str, nodes: &[ClassNode]) {
    if let Ok(mut guard) = catalog_cell().lock() {
        guard.insert(source_url.to_string(), nodes.to_vec());
    }
    let rows: Vec<(i32, &str, i32)> = nodes
        .iter()
        .map(|n| (n.id, n.name.as_str(), n.pid))
        .collect();
    storage::class_replace(source_url, &rows);
}

/// 清空「已尝试」记录（源配置变更后调用，让新源/改址的源立刻重学）。
/// 已学到的分类表保留：改一次源不该把分类页打回 0 资源。
pub fn invalidate_cache() {
    if let Ok(mut guard) = tried_cell().lock() {
        guard.clear();
    }
}

fn needs_discovery(source_url: &str) -> bool {
    let now = unix_now();
    let tried = tried_cell()
        .lock()
        .ok()
        .and_then(|guard| guard.get(source_url).copied());
    match (catalog_of(source_url), tried) {
        (Some(_), Some(ts)) => now - ts >= CLASS_TTL_SECS,
        (None, Some(ts)) => now - ts >= CLASS_RETRY_SECS,
        _ => true,
    }
}

fn mark_tried(source_url: &str) {
    if let Ok(mut guard) = tried_cell().lock() {
        guard.insert(source_url.to_string(), unix_now());
    }
}

/// 拉一个源的 class 表；单源限时，慢源只影响它自己
async fn fetch_class_nodes(source_url: &str) -> Option<Vec<ClassNode>> {
    let url = mapping::build_api_url(
        source_url,
        &[
            ("ac", "list".to_string()),
            ("t", "1".to_string()),
            ("pg", "1".to_string()),
            ("pagesize", "1".to_string()),
        ],
    );
    let text = tokio::time::timeout(CLASS_FETCH_BUDGET, crate::client::get_text(source_url, &url))
        .await
        .ok()?
        .ok()?;
    let class = serde_json::from_str::<AppleCmsResponse>(&text).ok()?.class?;
    let mut nodes = Vec::with_capacity(class.len());
    for c in class {
        let raw = c.type_name.trim();
        if raw.is_empty() {
            continue;
        }
        nodes.push(ClassNode {
            id: c.type_id,
            name: mapping::resolve_display_name(raw).to_string(),
            pid: c.type_pid,
        });
    }
    if nodes.is_empty() {
        None
    } else {
        Some(nodes)
    }
}

/// 增量学习各源分类表：各源各跑各的、各自限时，**学到一个立刻存一个**。
///
/// 绝不能「全部跑完再统一写入」：调用方（首屏）是限时等的，超时会把整个 future
/// 丢掉，攒完再写就等于把所有已学到的结果一起扔掉——这正是旧实现整片 0 资源的成因。
/// 返回这一轮新学到的源数量。
pub async fn discover(sources: &[SourceDef]) -> usize {
    use futures::StreamExt;
    load_catalog();
    let pending: Vec<String> = sources
        .iter()
        .map(|s| s.url.clone())
        .filter(|url| needs_discovery(url))
        .collect();
    if pending.is_empty() {
        return 0;
    }
    let learned = Arc::new(AtomicUsize::new(0));
    futures::stream::iter(pending.into_iter().map(|url| {
        let learned = learned.clone();
        async move {
            // 真的开始问这一路才记账：还没轮到的源被上层超时打断时，
            // 下次浏览还得有机会学它
            mark_tried(&url);
            match fetch_class_nodes(&url).await {
                Some(nodes) => {
                    eprintln!("[categories] {url} 学到 {} 个分类", nodes.len());
                    store_catalog(&url, &nodes);
                    learned.fetch_add(1, Ordering::Relaxed);
                }
                None => eprintln!("[categories] {url} 分类表没拿到，暂用标准 id"),
            }
        }
    }))
    .buffer_unordered(CLASS_CONCURRENCY)
    .for_each(|_| async {})
    .await;
    learned.load(Ordering::Relaxed)
}
// ─── 名称解析 ─────────────────────────────────────────────────────────────

/// 在该源的分类表里找到与 `cat_name` 对应的节点（同名 > 同义名）
fn find_node<'a>(nodes: &'a [ClassNode], cat_name: &str) -> Option<&'a ClassNode> {
    let want = mapping::resolve_display_name(cat_name.trim());
    if want.is_empty() {
        return None;
    }
    nodes
        .iter()
        .find(|n| n.name == want)
        .or_else(|| nodes.iter().find(|n| mapping::name_equivalent(&n.name, want)))
}

/// 浏览某分类时该源该用的 type_id 列表：**叶子在前，一级分类自己垫底**。
///
/// 优先叶子是因为采集站用一级分类 id 查恒返回 0 条；父分类 id 留在最后，
/// 只为「片子直接挂在一级分类上」的少数源兜底。
/// 父子关系缺失（不少源的 class 不带 type_pid）时改按标准叶子名认领。
pub fn browse_ids_for(nodes: &[ClassNode], cat_name: &str) -> Vec<i32> {
    let Some(target) = find_node(nodes, cat_name) else {
        return Vec::new();
    };
    let mut leaves: Vec<i32> = Vec::new();
    let mut frontier = vec![target.id];
    let mut visited: HashSet<i32> = HashSet::new();
    visited.insert(target.id);
    while let Some(pid) = frontier.pop() {
        for node in nodes.iter().filter(|n| n.pid == pid && visited.insert(n.id)) {
            let has_children = nodes.iter().any(|c| c.pid == node.id);
            if has_children {
                frontier.push(node.id);
            } else {
                leaves.push(node.id);
            }
        }
    }
    if leaves.is_empty() {
        for name in mapping::standard_children(&target.name) {
            for node in nodes
                .iter()
                .filter(|n| n.id != target.id && mapping::name_equivalent(&n.name, name))
            {
                if visited.insert(node.id) {
                    leaves.push(node.id);
                }
            }
        }
    }
    leaves.push(target.id);
    leaves
}

/// 浏览某分类时该源应使用的 type_id；`rotation` 让多个源/多页铺开覆盖不同叶子，
/// 一次浏览只需每源一个请求，不必「N 个二级分类 × M 个源」一起打上游。
pub fn plan_source_category(source_url: &str, cat_name: &str, rotation: usize) -> Option<i32> {
    let nodes = match catalog_of(source_url) {
        Some(nodes) => nodes,
        // 还没学到这个源的分类表：按标准 id 试，不能当成「它不支持」
        None => return static_type_id_for_name(cat_name),
    };
    let mut ids = browse_ids_for(&nodes, cat_name);
    // 末尾是分类自己：只有「它本身就是叶子」或「该源没有叶子可轮」时才用
    let own = ids.pop();
    if ids.is_empty() {
        return own;
    }
    Some(ids[rotation % ids.len()])
}

/// 判断某源是否支持某分类
///
/// 只有「确实拿到过该源分类表、里面没有这个分类」才算不支持。
/// 目录还没学到该源时一律放行：判成不支持会把候选源筛到 0 个，
/// 页面就瞬间变成 0 资源，而这恰恰是最需要兜底的场景。
pub fn source_supports_category(source_url: &str, cat_name: &str) -> bool {
    match catalog_of(source_url) {
        Some(nodes) => find_node(&nodes, cat_name).is_some(),
        None => true,
    }
}

/// 从 type_id 反查分类显示名（先查静态表，再查已学到的目录）
pub fn lookup_cat_name(type_id: i32) -> Option<String> {
    for (id, name) in mapping::CORE_CATEGORIES {
        if *id == type_id {
            return Some(name.to_string());
        }
    }
    for cfg in source_handlers::all_configs() {
        for (tid, tname) in cfg.categories {
            if *tid == type_id {
                return Some(tname.to_string());
            }
        }
    }
    for (tid, tname) in mapping::FALLBACK_EXTENDED {
        if *tid == type_id {
            return Some(tname.to_string());
        }
    }
    all_catalogs()
        .into_iter()
        .find_map(|nodes| nodes.into_iter().find(|n| n.id == type_id).map(|n| n.name))
}

/// 静态兜底：按分类显示名取标准 type_id（该源分类表尚未学到时使用）
pub fn static_type_id_for_name(cat_name: &str) -> Option<i32> {
    let name = cat_name.trim();
    if let Some((tid, _)) = mapping::CORE_CATEGORIES.iter().find(|(_, n)| *n == name) {
        return Some(*tid);
    }
    for cfg in source_handlers::all_configs() {
        for (tid, tname) in cfg.categories {
            if *tname == name {
                return Some(*tid);
            }
        }
    }
    mapping::FALLBACK_EXTENDED
        .iter()
        .find(|(_, n)| *n == name)
        .map(|(tid, _)| *tid)
}

// ─── 结果分类校验 ────────────────────────────────────────────────────────
//
// 采集源的 type_id 各家自定义，静态兜底只能猜标准值（1 电影 / 2 电视剧 /
// 3 综艺 / 4 动漫）。猜错时源会老老实实按自己的 id 返回内容，于是「动漫」里
// 出现香港剧、「电影」里出现短剧。这里用条目自带的 type_name 做家族比对：
// 只在「明显属于另一个家族」时剔除，判断不了就保留，宁滥勿缺。

/// 四大内容家族
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Movie,
    Series,
    Variety,
    Anime,
}

/// 分类名 → 家族关键词（一条名称可能同时命中多个，如「动画电影」）
fn families_of(name: &str) -> Vec<Family> {
    let n = name.trim();
    if n.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if ["动漫", "动画", "漫剧", "番剧", "二次元", "国漫", "日漫", "OVA"]
        .iter()
        .any(|k| n.contains(k))
    {
        out.push(Family::Anime);
    }
    // 「剧」覆盖 连续剧 / 国产剧 / 韩剧 / 美剧 / 短剧 / 爽剧 等
    if n.contains('剧') {
        out.push(Family::Series);
    }
    if n.contains("电影") || n.contains("影片") || n.ends_with('片') {
        out.push(Family::Movie);
    }
    if ["综艺", "真人秀", "脱口秀", "相声", "小品", "戏曲", "演唱会", "晚会", "体育", "赛事", "音乐"]
        .iter()
        .any(|k| n.contains(k))
    {
        out.push(Family::Variety);
    }
    out
}

/// 请求的分类对应的家族；无法唯一确定（如「动画片」既是动漫也是电影）时返回 None，交给源自己决定
fn target_family(cat_name: &str) -> Option<Family> {
    let name = mapping::resolve_display_name(cat_name.trim());
    let direct = match name {
        "电影" | "电影片" => Some(Family::Movie),
        "电视剧" | "连续剧" | "短剧" => Some(Family::Series),
        "综艺" | "综艺片" => Some(Family::Variety),
        "动漫" | "动漫片" => Some(Family::Anime),
        _ => None,
    };
    direct.or_else(|| {
        let set = families_of(name);
        if set.len() == 1 { set.first().copied() } else { None }
    })
}

/// 条目声明的分类是否与请求分类明显不同族（true = 应剔除）
pub fn category_mismatch(cat_name: &str, item_type_name: Option<&str>) -> bool {
    let Some(raw) = item_type_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return false; // 源不回报分类：无从判断，保留
    };
    let Some(target) = target_family(cat_name) else {
        return false;
    };
    let item = families_of(mapping::resolve_display_name(raw));
    // 条目名称没命中任何家族关键词时同样保留，避免误杀小众分类
    !item.is_empty() && !item.contains(&target)
}

// ─── 输出给界面的分类 ────────────────────────────────────────────────────

#[derive(Serialize, Clone)]
pub struct CatDisplayItem {
    pub type_id: i32,
    pub type_name: String,
    pub source_name: String,
    /// 父分类 type_id（0 = 一级分类，>0 = 二级分类的父分类 ID）
    pub type_pid: i32,
}

/// 侧栏用的一级分类列表
///
/// 首屏最多等 `BUILD_WAIT_BUDGET`：发现是逐源限时、边学边存的，
/// 等不满也有可用结果，不会像旧实现那样整批作废。
pub async fn build_mapping(sources: &[SourceDef]) -> Vec<CatDisplayItem> {
    let _ = tokio::time::timeout(BUILD_WAIT_BUDGET, discover(sources)).await;
    render_categories(sources)
}

fn render_categories(sources: &[SourceDef]) -> Vec<CatDisplayItem> {
    // 规范显示名 → (声明它的源数, 首个源名, 该源里的真实 id)
    let mut stats: HashMap<String, (u32, String, i32)> = HashMap::new();
    for src in sources {
        let Some(nodes) = catalog_of(&src.url) else {
            continue;
        };
        // 有些源的 class 不带 type_pid（清一色 0），此时只能按叶子分类名分辨层级
        let has_pid_info = nodes.iter().any(|n| n.pid != 0);
        for node in &nodes {
            let top_level = if has_pid_info {
                node.pid == 0
            } else {
                !mapping::is_leaf_name(&node.name)
            };
            if !top_level {
                continue;
            }
            let name = mapping::canonical_name(&node.name).to_string();
            let entry = stats
                .entry(name)
                .or_insert((0, src.name.clone(), node.id));
            entry.0 += 1;
        }
    }
    // 一个源都没学到（全新安装 + 断网）：至少把四大核心分类给出去
    if stats.is_empty() {
        for (tid, name) in mapping::CORE_CATEGORIES {
            stats.insert((*name).to_string(), (1, String::new(), *tid));
        }
    }

    let standard = ["电影", "电视剧", "综艺", "动漫", "短剧", "动作片", "喜剧片", "爱情片", "科幻片", "恐怖片", "剧情片", "战争片", "国产剧", "港台剧", "日韩剧", "欧美剧"];
    let mut out: Vec<CatDisplayItem> = stats
        .into_iter()
        .filter(|(name, (count, _, _))| *count >= 2 || standard.contains(&name.as_str()))
        .map(|(type_name, (_, source_name, type_id))| CatDisplayItem {
            type_id,
            type_name,
            source_name,
            // 侧栏只列一级分类
            type_pid: 0,
        })
        .collect();
    out.sort_by_key(|c| standard.iter().position(|s| *s == c.type_name).unwrap_or(99));
    out
}

/// 二级分类项（用于前端筛选组件）
///
/// 只返回分类名：各源 type_id 不通用，前端按名称发请求，
/// 由后端翻译成每个源自己的（叶子）type_id，避免 id 错位导致空列表。
#[derive(Serialize, Clone)]
pub struct SubCategoryItem {
    pub type_name: String,
}

/// 一级导航分类名（含各源别名），二级分类里不应再出现
///
/// 注意：不包含「短剧」。「短剧」不再单列一级分类，而是作为电视剧的
/// 二级分类出现（各采集源的国产剧里本来就混着大量短剧，无法可靠区分）。
const TOP_LEVEL_NAMES: &[&str] = &[
    "电影", "电视剧", "连续剧", "综艺", "动漫", "电影片", "综艺片", "动漫片",
];

fn is_top_level_name(name: &str) -> bool {
    TOP_LEVEL_NAMES.contains(&name)
}

/// 获取指定一级分类的二级分类列表
///
/// 取所有已学到目录里的叶子分类名，按同义组规范成一个标签
/// （内地剧/大陆剧/国产剧 只显示「国产剧」），点它时再逐源翻译回去。
pub fn get_subcategories(parent_name: &str) -> Vec<SubCategoryItem> {
    load_catalog();
    let want = mapping::resolve_display_name(parent_name.trim());
    let mut names: Vec<String> = Vec::new();
    for nodes in all_catalogs() {
        for id in browse_ids_for(&nodes, parent_name) {
            let Some(node) = nodes.iter().find(|n| n.id == id) else {
                continue;
            };
            // 列表末尾垫的是父分类自己，不是二级标签
            if node.name == want {
                continue;
            }
            let canon = mapping::canonical_name(&node.name).to_string();
            if !is_top_level_name(&canon) && !names.contains(&canon) {
                names.push(canon);
            }
        }
    }
    if names.is_empty() {
        // 分类表还没学到：退回本地标准表，至少界面有得点
        let pid = static_type_id_for_name(parent_name).unwrap_or(0);
        return mapping::get_subcategories(pid)
            .into_iter()
            .map(|(_, name)| SubCategoryItem {
                type_name: name.to_string(),
            })
            .collect();
    }
    names.sort_by_key(|n| SUBCAT_ORDER.iter().position(|s| *s == n.as_str()).unwrap_or(99));
    names
        .into_iter()
        .map(|type_name| SubCategoryItem { type_name })
        .collect()
}

/// 二级分类标签的展示顺序
const SUBCAT_ORDER: &[&str] = &[
    "动作片", "喜剧片", "爱情片", "科幻片", "恐怖片", "剧情片", "战争片", "记录片", "伦理片",
    "国产剧", "港台剧", "日韩剧", "欧美剧", "泰剧", "短剧", "大陆综艺", "港台综艺", "日韩综艺",
    "欧美综艺", "国产动漫", "日韩动漫", "欧美动漫",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes(list: &[(i32, &str, i32)]) -> Vec<ClassNode> {
        list.iter()
            .map(|(id, name, pid)| ClassNode {
                id: *id,
                name: (*name).to_string(),
                pid: *pid,
            })
            .collect()
    }

    #[test]
    fn static_type_ids_resolve_for_core_and_extended_categories() {
        assert_eq!(static_type_id_for_name("电影"), Some(1));
        assert_eq!(static_type_id_for_name("电视剧"), Some(2));
        assert_eq!(static_type_id_for_name("国产剧"), Some(12));
        assert_eq!(static_type_id_for_name("不存在的分类"), None);
        assert_eq!(lookup_cat_name(1).as_deref(), Some("电影"));
    }

    /// 火狐：1=电视剧、2=电影（与标准相反），且带 type_pid
    #[test]
    fn top_level_category_expands_to_that_sources_own_leaves() {
        let hh = nodes(&[
            (1, "电视剧", 0),
            (2, "电影", 0),
            (3, "欧美剧", 1),
            (4, "香港剧", 1),
            (9, "动作片", 2),
            (11, "喜剧片", 2),
            (17, "动漫", 0),
            (24, "中国动漫", 17),
        ]);
        // 一级分类自己垫底，先用的全是叶子
        assert_eq!(browse_ids_for(&hh, "电影"), vec![9, 11, 2]);
        assert_eq!(browse_ids_for(&hh, "电视剧"), vec![3, 4, 1]);
        // 叶子分类名直接命中自己
        assert_eq!(browse_ids_for(&hh, "动作片"), vec![9]);
        // 同义名：界面点「港台剧」要用火狐的「香港剧」
        assert_eq!(browse_ids_for(&hh, "港台剧"), vec![4]);
        // 轮转覆盖不同叶子
        assert_eq!(browse_ids_for(&hh, "动漫")[0], 24);
    }

    /// 无尽/百度：class 不带 type_pid，一级分类必须按标准叶子名认领
    #[test]
    fn missing_type_pid_falls_back_to_standard_child_names() {
        let wujin = nodes(&[
            (1, "电影", 0),
            (2, "电视剧", 0),
            (6, "动作片", 0),
            (7, "喜剧片", 0),
            (13, "国产剧", 0),
        ]);
        assert_eq!(browse_ids_for(&wujin, "电影"), vec![6, 7, 1]);
        assert_eq!(browse_ids_for(&wujin, "电视剧"), vec![13, 2]);
    }

    #[test]
    fn unknown_names_resolve_to_nothing_rather_than_a_wrong_id() {
        let hh = nodes(&[(1, "电视剧", 0), (9, "动作片", 1)]);
        assert!(browse_ids_for(&hh, "不存在的分类").is_empty());
        assert!(find_node(&hh, "不存在的分类").is_none());
        assert!(find_node(&hh, "动作片").is_some());
        // 源没报过分类表时不能判成「不支持」，否则候选源会被筛空成 0 资源
        assert!(source_supports_category(
            "https://never-discovered.example.com/api",
            "电影"
        ));
    }

    #[test]
    fn off_family_items_are_dropped_from_category_browsing() {
        // 火狐把 type_id 4 用作「香港剧」，猜成标准的动漫(4) 就会串类
        assert!(category_mismatch("动漫", Some("香港剧")));
        assert!(category_mismatch("动漫", Some("国产剧")));
        assert!(category_mismatch("电影", Some("短剧")));
        assert!(category_mismatch("电视剧", Some("欧美动漫")));
        assert!(category_mismatch("动漫", Some("体育赛事")));
    }

    #[test]
    fn same_family_and_unknown_items_are_kept() {
        // 别名 / 子分类 / 二级名称
        assert!(!category_mismatch("动漫", Some("动漫片")));
        assert!(!category_mismatch("动漫", Some("国产动漫")));
        assert!(!category_mismatch("电视剧", Some("台湾剧")));
        assert!(!category_mismatch("连续剧", Some("韩剧")));
        assert!(!category_mismatch("综艺", Some("戏曲")));
        // 跨家族的复合名称（动画电影）两边都算，不误杀
        assert!(!category_mismatch("电影", Some("动画电影")));
        assert!(!category_mismatch("动漫", Some("动画电影")));
        // 判断不了的一律保留
        assert!(!category_mismatch("动漫", None));
        assert!(!category_mismatch("动漫", Some("  ")));
        assert!(!category_mismatch("动漫", Some("有声小说")));
        assert!(!category_mismatch("动画片", Some("香港剧")));
        assert!(!category_mismatch("神婆探案", Some("香港剧")));
    }
}
