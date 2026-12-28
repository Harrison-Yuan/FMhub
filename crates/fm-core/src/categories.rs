// ═══════════════════════════════════════════════════════════════════════════════
// 分类-源映射管理
//
// 每个源可能有不同的 type_id 对应同一分类名称（如"电影"），
// 本模块维护 type_name → {source_url → type_id} 的按源映射，
// 确保搜索时各源使用各自对应的 type_id 查询。
//
// 映射来源：
//   - mapping.rs 提供静态基础映射（核心分类 + 别名 + 父子层级）
//   - source_handlers/ 各独立文件中维护各平台参数映射
//   - 运行时动态查询各源 class 接口，补充静态映射未覆盖的分类
//
// 别名处理：源可能返回"连续剧"（官方标准名），我们显示为"电视剧"，
//   resolve_display_name() 负责从原始名到显示名的转换。
// ═══════════════════════════════════════════════════════════════════════════════

use crate::mapping;
use crate::models::{AppleCmsResponse, SourceDef};
use crate::source_handlers;

use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::OnceLock;

// ─── 核心映射缓存 ─────────────────────────────────────────────────────────

/// 分类-按源映射：type_name → {source_url → 该源对应的 type_id}
///
/// type_name 是标准显示名（如"电视剧"，而非原始名"连续剧"）。
/// source_url 是源的完整 api_base URL（如 "https://cj.lziapi.com/api.php/provide/vod/at/json"）。
static CATEGORY_PER_SOURCE: OnceLock<Mutex<HashMap<String, HashMap<String, i32>>>> =
    OnceLock::new();

/// 分类树缓存：父分类显示名 → 子分类显示名（多源聚合去重）
///
/// 采集源之间 type_id 并不通用（同一个"国产剧"在 A 源是 12、B 源是 13），
/// 所以二级分类不能只靠本地静态表，必须来自各源 class 接口的 type_pid 关系。
static CATEGORY_TREE: OnceLock<Mutex<HashMap<String, Vec<String>>>> = OnceLock::new();

fn init_cache() {
    CATEGORY_PER_SOURCE.get_or_init(|| Mutex::new(HashMap::new()));
}

/// 清空动态分类映射缓存（源配置变更后调用，下次 fetch_categories 重新构建）
pub fn invalidate_cache() {
    if let Some(cache) = CATEGORY_PER_SOURCE.get() {
        if let Ok(mut guard) = cache.lock() {
            guard.clear();
        }
    }
    if let Some(tree) = CATEGORY_TREE.get() {
        if let Ok(mut guard) = tree.lock() {
            guard.clear();
        }
    }
}

/// 判断 URL 是否匹配 source_url_prefix
fn url_matches_prefix(source_url: &str, prefix: &str) -> bool {
    if prefix.is_empty() { return true; } // 空前缀通配所有
    source_url.contains(prefix)
}

/// 从 per-source map 中找到匹配给定 source_url 的 type_id
fn find_type_id_for_url(map: &HashMap<String, i32>, source_url: &str) -> Option<i32> {
    // 1. 精确匹配
    if let Some(&tid) = map.get(source_url) {
        return if tid == 0 { None } else { Some(tid) }; // 0 标记排除
    }
    // 2. 前缀匹配（per-source 扩展使用 URL 前缀）
    for (key, &tid) in map {
        if !key.is_empty() && tid != 0 && url_matches_prefix(source_url, key) {
            return Some(tid);
        }
    }
    // 3. 空 key 通配
    if let Some(&tid) = map.get("") {
        return if tid == 0 { None } else { Some(tid) };
    }
    None
}

/// 从 type_id 反查 type_name（先查静态映射，再查缓存）
pub fn lookup_cat_name(type_id: i32) -> Option<String> {
    // 先从 CORE_CATEGORIES 查
    for (id, name) in mapping::CORE_CATEGORIES {
        if *id == type_id {
            return Some(name.to_string());
        }
    }
    // 查各平台参数映射的扩展分类
    for cfg in source_handlers::all_configs() {
        for (tid, tname) in cfg.categories {
            if *tid == type_id {
                return Some(tname.to_string());
            }
        }
    }
    // 查 FALLBACK_EXTENDED
    for (tid, tname) in mapping::FALLBACK_EXTENDED {
        if *tid == type_id {
            return Some(tname.to_string());
        }
    }
    // 再查运行时缓存（动态发现的分类）
    let cache = CATEGORY_PER_SOURCE.get()?;
    let guard = cache.lock().ok()?;
    for (name, src_map) in guard.iter() {
        if src_map.values().any(|&tid| tid == type_id) {
            return Some(name.clone());
        }
    }
    None
}

/// 从 per-source map 中找到匹配给定 source_url 的 type_id（不含空 key 通配）
fn find_concrete_type_id(map: &HashMap<String, i32>, source_url: &str) -> Option<i32> {
    if let Some(&tid) = map.get(source_url) {
        if tid != 0 {
            return Some(tid);
        }
    }
    for (key, &tid) in map {
        if !key.is_empty() && tid != 0 && url_matches_prefix(source_url, key) {
            return Some(tid);
        }
    }
    None
}

/// 判断某源是否支持某分类
///
/// 只认「该源自己声明过」的 type_id；动态映射就绪后不再用空 key 兜底，
/// 避免把本不存在的分类塞给该源、查出别的分类的片子。
pub fn source_supports_category(source_url: &str, cat_name: &str) -> bool {
    let cache = CATEGORY_PER_SOURCE.get();
    let guard = match cache.and_then(|c| c.lock().ok()) {
        Some(g) => g,
        None => return true,
    };
    if guard.is_empty() {
        return true; // 冷启动（分类接口还没回来）：先按静态映射放行
    }
    guard
        .get(cat_name)
        .map(|m| find_concrete_type_id(m, source_url).is_some())
        .unwrap_or(false)
}

/// 获取某源在某分类下的 type_id（用于搜索时构建 per-source 参数）
pub fn get_type_id_for_source(cat_name: &str, source_url: &str) -> Option<i32> {
    let cache = CATEGORY_PER_SOURCE.get();
    let guard = match cache.and_then(|c| c.lock().ok()) {
        Some(g) => g,
        None => return None,
    };
    guard
        .get(cat_name)
        .and_then(|m| find_type_id_for_url(m, source_url))
}

/// 静态兜底：按分类显示名取标准 type_id（动态映射尚未就绪时使用）
pub fn static_type_id_for_name(cat_name: &str) -> Option<i32> {
    if let Some((tid, _)) = mapping::CORE_CATEGORIES.iter().find(|(_, n)| *n == cat_name) {
        return Some(*tid);
    }
    for cfg in source_handlers::all_configs() {
        for (tid, tname) in cfg.categories {
            if *tname == cat_name {
                return Some(*tid);
            }
        }
    }
    mapping::FALLBACK_EXTENDED
        .iter()
        .find(|(_, n)| *n == cat_name)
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

// ─── 构建映射（由 fetch_categories 调用） ────────────────────────────────

#[derive(Serialize, Clone)]
pub struct CatDisplayItem {
    pub type_id: i32,
    pub type_name: String,
    pub source_name: String,
    /// 父分类 type_id（0 = 一级分类，>0 = 二级分类的父分类 ID）
    pub type_pid: i32,
}

/// 构建全部分类映射
///
/// 以 mapping.rs 静态映射 + 各平台参数映射为基础，动态发现补充。
pub async fn build_mapping(sources: &[SourceDef]) -> Vec<CatDisplayItem> {
    let platform_configs: Vec<&'static mapping::SourceConfig> = source_handlers::all_configs();

    // ── 1. 从静态映射构建基础 per-source 映射 ──
    let mut per_src: HashMap<String, HashMap<String, i32>> =
        mapping::build_static_per_source(&platform_configs);
    let mut cat_stats: HashMap<String, (u32, String)> = HashMap::new();
    for (_id, name) in mapping::CORE_CATEGORIES {
        cat_stats.entry(name.to_string()).or_insert((0, String::new()));
    }

    // ── 2. 动态发现：查询各源 class，记录真实 type_id 与父子分类树 ──
    let mut tree: HashMap<String, Vec<String>> = HashMap::new();

    // 并发拉取，避免逐个等待拖慢启动；整体设 6s 上限，
    // 避免个别被墙且无代理的源把分类构建拖到 8s 以上（超时则退回静态映射）。
    let fetches = sources.iter().map(|src| async move {
        let url = mapping::build_api_url(
            &src.url,
            &[
                ("ac", "list".to_string()),
                ("t", "1".to_string()),
                ("pg", "1".to_string()),
                ("pagesize", "1".to_string()),
            ],
        );
        let classes = async {
            // 双通道：被墙源的分类接口同样需要经代理才能拿到，
            // 否则该源的二级分类会整体缺失，分类浏览可选源变少。
            let text = crate::client::get_text(&src.url, &url).await.ok()?;
            let ac = serde_json::from_str::<AppleCmsResponse>(&text).ok()?;
            ac.class
        }
        .await;
        (src, classes)
    });
    let results = match tokio::time::timeout(
        std::time::Duration::from_secs(6),
        futures::future::join_all(fetches),
    )
    .await
    {
        Ok(results) => results,
        Err(_) => {
            eprintln!("[categories] 分类接口拉取超时，使用静态映射");
            Vec::new()
        }
    };

    // 已成功读到分类表的源：它们的分类集合是已知的，不该再猜标准 id
    let mut declared: HashSet<String> = HashSet::new();

    for (src, classes) in results {
        let Some(classes) = classes else {
            continue;
        };
        if !classes.is_empty() {
            declared.insert(src.url.clone());
        }

        // 先建立「源内 type_id → 显示名」索引，再解析子分类的父级
        let mut id_to_name: HashMap<i32, String> = HashMap::new();
        for c in &classes {
            let raw = c.type_name.trim();
            if raw.is_empty() {
                continue;
            }
            id_to_name.insert(c.type_id, mapping::resolve_display_name(raw).to_string());
        }

        for c in &classes {
            let raw = c.type_name.trim();
            if raw.is_empty() {
                continue;
            }
            let display_name = mapping::resolve_display_name(raw).to_string();
            let entry = cat_stats
                .entry(display_name.clone())
                .or_insert((0, src.name.clone()));
            entry.0 += 1;

            // 源自己声明的 type_id 最可信，直接覆盖静态映射
            per_src
                .entry(display_name.clone())
                .or_default()
                .insert(src.url.clone(), c.type_id);

            if c.type_pid != 0 {
                if let Some(parent) = id_to_name.get(&c.type_pid) {
                    let children = tree.entry(parent.clone()).or_default();
                    if !children.iter().any(|n| n == &display_name) {
                        children.push(display_name.clone());
                    }
                }
            }
        }
    }

    // ── 3. 缓存分类树 ──
    let tree_lock = CATEGORY_TREE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = tree_lock.lock() {
        *guard = tree;
    }

    // ── 4. 为核心分类填充每源具体 type_id ──
    //
    // 只给「class 接口没拿到」的源猜标准 id。已经报过自己分类表的源，
    // 缺某个分类就是真没有，硬套标准 id 会串到别的分类上去
    // （例如火狐 1=电视剧、17=动漫，套标准 4 会返回一堆香港剧）。
    for (tid, tname) in mapping::CORE_CATEGORIES {
        let name = tname.to_string();
        if let Some(src_map) = per_src.get_mut(&name) {
            src_map.retain(|k, v| !k.is_empty() && *v != 0);
            for src in sources {
                if declared.contains(&src.url) {
                    continue;
                }
                src_map.entry(src.url.clone()).or_insert(*tid);
            }
        }
    }

    // ── 5. 缓存 per-source 映射 ──
    init_cache();
    if let Some(cache) = CATEGORY_PER_SOURCE.get() {
        if let Ok(mut guard) = cache.lock() {
            *guard = per_src.clone();
        }
    }

    // ── 6. 输出格式化分类列表 ──
    let standard = ["电影", "电视剧", "综艺", "动漫", "短剧", "动作片", "喜剧片", "爱情片", "科幻片", "恐怖片", "剧情片", "战争片", "国产剧", "港台剧", "日韩剧", "欧美剧"];
    let mut out: Vec<CatDisplayItem> = cat_stats
        .into_iter()
        .filter(|(name, (count, _))| *count >= 2 || standard.contains(&name.as_str()))
        .map(|(type_name, (_, source_name))| {
            let tid = per_src
                .get(&type_name)
                .and_then(|m| m.values().find(|&&v| v != 0).copied())
                .unwrap_or(1);
            let type_pid = mapping::get_parent_type_id(tid).unwrap_or(0);
            CatDisplayItem { type_id: tid, type_name, source_name, type_pid }
        })
        .collect();
    out.sort_by_key(|c| standard.iter().position(|s| *s == c.type_name).unwrap_or(99));

    out
}

// ─── 二级分类查询 ────────────────────────────────────────────────────────

/// 二级分类项（用于前端筛选组件）
///
/// 只返回分类名：各源 type_id 不通用，前端按名称发请求，
/// 由后端翻译成每个源自己的 type_id，避免 id 错位导致空列表。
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
/// 直接按分类名查询，避免「同一个名字在不同源是不同的 type_id」带来的歧义
/// （例如部分源里 电视剧 的 id 是 1，和标准的电影(1) 撞车）。
/// 优先使用各源 class 接口真实返回的父子关系；拿不到时退回本地静态表。
pub fn get_subcategories(parent_name: &str) -> Vec<SubCategoryItem> {
    if let Some(tree) = CATEGORY_TREE.get() {
        if let Ok(guard) = tree.lock() {
            if let Some(children) = guard.get(parent_name) {
                let filtered: Vec<&String> = children
                    .iter()
                    .filter(|name| !is_top_level_name(name))
                    .collect();
                if !filtered.is_empty() {
                    return filtered
                        .into_iter()
                        .map(|name| SubCategoryItem {
                            type_name: name.clone(),
                        })
                        .collect();
                }
            }
        }
    }
    let pid = static_type_id_for_name(parent_name).unwrap_or(0);
    mapping::get_subcategories(pid)
        .into_iter()
        .map(|(_, name)| SubCategoryItem {
            type_name: name.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_type_ids_resolve_for_core_and_extended_categories() {
        assert_eq!(static_type_id_for_name("电影"), Some(1));
        assert_eq!(static_type_id_for_name("电视剧"), Some(2));
        assert_eq!(static_type_id_for_name("国产剧"), Some(12));
        assert_eq!(static_type_id_for_name("不存在的分类"), None);
        assert_eq!(lookup_cat_name(1).as_deref(), Some("电影"));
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
