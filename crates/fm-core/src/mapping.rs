// ═══════════════════════════════════════════════════════════════════════════════
// Apple CMS 标准分类 & 通用映射工具
//
// # 数据来源
// 参考官方文档：https://github.com/magicblack/maccms10
// 实测各源 class 接口（2026-07）
//
// # 官方联盟资源分配 type_id（各源可自定义名称）:
//   1=电影, 2=连续剧, 3=综艺, 4=动漫
//   5=动作片(v7)/资讯(v10), 6=喜剧片, 7=爱情片, 8=科幻片, 9=恐怖片,
//  10=剧情片, 11=战争片, 12=国产剧, 13=港台剧, 14=日韩剧, 15=欧美剧
//
// # 关键差异（实测）
//   - 量子/非凡: type_id 1-4 名称"电影片/连续剧/综艺片/动漫片"
//   - 红牛: type_id 1-4 名称"电影/连续剧/综艺/动漫"
//   - "短剧" type_id 因源而异：量子=46, 非凡=36, 红牛=30
//   - 分页参数：量子忽略 limit/pagesize，红牛两者都支持，非凡仅 pagesize
//   - 返回值类型：量子/非凡用字符串，红牛用数值
//
// # 各平台参数映射
// 各源的具体参数（type_id 映射、分页参数等）已移至
// source_handlers/ 下各独立文件中维护，互不影响。
// ═══════════════════════════════════════════════════════════════════════════════

use url::Url;

// ─── URL 构建 ─────────────────────────────────────────────────────────────

/// 由 URL 自身管理的查询参数（其余查询参数会原样保留）
const MANAGED_QUERY_KEYS: &[&str] = &[
    "ac", "wd", "t", "pg", "pagesize", "limit", "area", "year",
];

/// 统一构建采集接口 URL。
///
/// 有些源在配置里自带 `?ac=list`（甚至中文域名），直接字符串拼接会拼出
/// `...?ac=list/?ac=detail` 这种坏地址。这里先解析 URL、清掉由我们控制的
/// 参数，再统一追加，兼容各种写法。
pub fn build_api_url(base: &str, pairs: &[(&str, String)]) -> String {
    let trimmed = base.trim_end_matches('/');
    let Ok(mut url) = Url::parse(trimmed) else {
        let query = pairs
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("&");
        return format!("{}?{}", trimmed, query);
    };

    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !MANAGED_QUERY_KEYS.contains(&k.as_ref()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    url.set_query(None);
    {
        let mut query = url.query_pairs_mut();
        for (k, v) in &kept {
            query.append_pair(k, v);
        }
        for (k, v) in pairs {
            query.append_pair(k, v);
        }
    }
    url.to_string()
}

// ─── 核心分类 ──────────────────────────────────────────────────────────────
//
// type_id 1-4 是所有 Apple CMS 源通用的一级标准分类。
// type_name 使用"电视剧"而非官方"连续剧"，因为这是用户习惯的中文说法。

pub const CORE_CATEGORIES: &[(i32, &str)] = &[
    (1, "电影"),
    (2, "电视剧"),
    (3, "综艺"),
    (4, "动漫"),
];

// ─── 分类别名 ──────────────────────────────────────────────────────────────
//
// 源返回的 raw class name ≠ 我们显示的名称，通过别名映射统一。

pub const CATEGORY_ALIASES: &[(&str, &str)] = &[
    ("连续剧", "电视剧"),   // 各源均返回"连续剧"，我们显示"电视剧"
    ("电影片", "电影"),     // 量子/非凡使用"电影片"
    ("综艺片", "综艺"),     // 量子/非凡使用"综艺片"
    ("动漫片", "动漫"),     // 量子/非凡使用"动漫片"
];

/// 获取标准显示名（通过别名反向查找）
pub fn resolve_display_name(raw_name: &str) -> &str {
    for (alias, display) in CATEGORY_ALIASES {
        if *alias == raw_name {
            return display;
        }
    }
    raw_name
}

// ─── 同义分类名 ──────────────────────────────────────────────────────────
//
// 同一个二级分类在各源里叫法不同：火狐把国产剧叫「内地剧」、非凡叫「国产剧」、
// 百度叫「大陆剧」。界面上只出现一个规范名，发请求时按同义名单翻译成
// 每个源自己的分类，否则「按名称匹配」会让一大半源被判定成不支持该分类。

/// 互为同义的分类名（每组第一个是界面上显示的规范名）
pub const CATEGORY_SYNONYMS: &[&[&str]] = &[
    &["国产剧", "内地剧", "大陆剧", "内地", "国产"],
    &["港台剧", "香港剧", "港剧", "台湾剧", "台剧", "港台"],
    &["日韩剧", "韩国剧", "韩剧", "日本剧", "日剧", "日韩"],
    &["欧美剧", "海外剧", "美剧", "英剧", "欧美"],
    &["泰剧", "泰国剧", "马泰剧", "新马剧"],
    &["国产动漫", "中国动漫", "国漫", "大陆动漫"],
    &["日韩动漫", "日本动漫", "日漫", "韩国动漫"],
    &["欧美动漫", "美国动漫", "西洋动漫"],
    &["大陆综艺", "国产综艺", "内地综艺"],
    &["动作片", "动作电影"],
    &["喜剧片", "喜剧电影"],
    &["爱情片", "爱情电影"],
    &["科幻片", "科幻电影"],
    &["恐怖片", "恐怖电影"],
    &["剧情片", "剧情电影"],
];

/// 两个分类名是否指同一件事（先归一别名，再比同义组）
pub fn name_equivalent(a: &str, b: &str) -> bool {
    let a = resolve_display_name(a.trim());
    let b = resolve_display_name(b.trim());
    if a == b {
        return true;
    }
    CATEGORY_SYNONYMS
        .iter()
        .any(|group| group.contains(&a) && group.contains(&b))
}

/// 分类名的规范写法（同义组里第一个名字，用于生成筛选标签）
pub fn canonical_name(name: &str) -> &str {
    let trimmed = name.trim();
    for group in CATEGORY_SYNONYMS {
        if group.contains(&trimmed) {
            return group[0];
        }
    }
    trimmed
}

// ─── Per-source 结构化配置 ────────────────────────────────────────────────
//
// 每个源可能有以下差异：
//   1. type_id 映射（核心1-4通用，扩展因源而异）
//   2. 分页参数名（pagesize / limit）
//   3. 默认页大小
//   4. 处理器类型（platform 字段，默认 AppleCms）
//   5. 其他参数在扩展时加入

#[derive(Debug, Clone)]
pub struct SourceConfig {
    /// URL 前缀（contains 匹配）
    pub url_prefix: &'static str,
    /// 分页参数名（如 "pagesize"、"limit"、""=不支持）
    pub page_size_param: &'static str,
    /// 默认分页大小
    pub default_page_size: i32,
    /// 扩展分类映射：[(type_id, type_name)]
    /// 注意：核心分类（1-4）通用，不需要在此列出
    pub categories: &'static [(i32, &'static str)],
}

// ─── 搜索 URL 参数 ────────────────────────────────────────────────────────

/// 搜索请求参数（原始值，由 build_api_url 统一做 URL 编码）
/// 各源处理器（SourceHandler）接收此统一结构，转换为平台特有 URL
pub struct SearchUrlParams {
    pub keyword: String,
    pub type_id: Option<i32>,
    pub page: i32,
    pub area: Option<String>,
    pub year: Option<i32>,
    /// true = 使用 ac=detail 拉取完整字段（含封面），用于首页/分类浏览；
    /// 关键词搜索部分源不支持 detail+wd，走 ac=list 再由后端补封面。
    pub full: bool,
}

// ─── 父子分类层级映射表 ────────────────────────────────────────────────
//
// 数据来源：Apple CMS 官方文档 https://www.kancloud.cn/pgcms/maccms/2405302
// type_id 1-4 是固定的一级分类 (type_pid=0)。
// 以下定义二级分类与其父分类的对应关系。
//
// 注意：
// - type_id=5 在官方标准 v10 中为"资讯"(v7 中为"动作片")，因源而异
//   不在本映射表中包含 type_id=5，由动态发现或 per-source 处理
// - 各 per-source 扩展（如短剧 type_id=30/36/46）不在此定义，
//   统一视为一级分类（type_pid=0）
//
// 用法：前端侧栏显示 type_pid=0 的一级分类，
//       筛选栏显示 get_subcategories(pid) 返回的二级分类

pub const PARENT_CATEGORY_MAP: &[(i32, i32, &str)] = &[
    // (type_id, parent_type_id, display_name)
    // ── 电影(1) 的子分类 ──
    (6, 1, "喜剧片"),
    (7, 1, "爱情片"),
    (8, 1, "科幻片"),
    (9, 1, "恐怖片"),
    (10, 1, "剧情片"),
    (11, 1, "战争片"),
    // ── 电视剧(2) 的子分类 ──
    (12, 2, "国产剧"),
    (13, 2, "港台剧"),
    (14, 2, "日韩剧"),
    (15, 2, "欧美剧"),
];

/// 获取指定一级分类的二级分类列表
pub fn get_subcategories(parent_type_id: i32) -> Vec<(i32, &'static str)> {
    PARENT_CATEGORY_MAP
        .iter()
        .filter(|(_, pid, _)| *pid == parent_type_id)
        .map(|(tid, _, name)| (*tid, *name))
        .collect()
}

/// 一级分类常见的叶子分类名（按名称认领，不依赖 type_id）
///
/// 相当一部分采集源（无尽、百度采集）的 class 接口不带 type_pid，
/// 光看父子关系会把一级分类当成叶子。而采集站的片子只挂在叶子分类上——
/// 用一级分类的 id 查会稳定返回 0 条。所以这类源改按名称认领叶子分类。
pub const STANDARD_CHILDREN: &[(&str, &[&str])] = &[
    (
        "电影",
        &[
            "动作片", "喜剧片", "爱情片", "科幻片", "恐怖片", "剧情片", "战争片", "悬疑片",
            "犯罪片", "奇幻片", "灾难片", "伦理片", "记录片", "动画片", "动画电影", "微电影",
        ],
    ),
    (
        "电视剧",
        &[
            "国产剧", "内地剧", "大陆剧", "港台剧", "香港剧", "台湾剧", "日韩剧", "韩国剧",
            "日本剧", "欧美剧", "海外剧", "马泰剧", "泰国剧", "新马剧", "短剧", "美剧", "韩剧",
            "日剧",
        ],
    ),
    (
        "综艺",
        &[
            "大陆综艺", "国产综艺", "港台综艺", "日韩综艺", "欧美综艺", "海外综艺", "搞笑综艺",
            "音乐综艺", "真人秀",
        ],
    ),
    (
        "动漫",
        &[
            "国产动漫", "中国动漫", "日韩动漫", "日本动漫", "欧美动漫", "港台动漫", "海外动漫",
            "动画片", "动画电影", "热血动漫", "推理动漫",
        ],
    ),
];

/// 该一级分类的常见叶子分类名；不是已知一级分类时返回空
pub fn standard_children(parent_name: &str) -> &'static [&'static str] {
    let name = resolve_display_name(parent_name.trim());
    STANDARD_CHILDREN
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, kids)| *kids)
        .unwrap_or(&[])
}

/// 该名称是不是某个一级分类的叶子分类（用于源没给 type_pid 时分辨层级）
pub fn is_leaf_name(name: &str) -> bool {
    STANDARD_CHILDREN
        .iter()
        .flat_map(|(_, kids)| kids.iter())
        .any(|kid| name_equivalent(kid, name))
}

/// 获取指定分类的父分类 type_id
/// - 返回 None 表示一级分类（type_pid=0）
/// - 返回 Some(pid) 表示二级分类，pid 为父分类 type_id
pub fn get_parent_type_id(type_id: i32) -> Option<i32> {
    if CORE_CATEGORIES.iter().any(|(id, _)| *id == type_id) {
        return None; // 明确的一级分类
    }
    PARENT_CATEGORY_MAP
        .iter()
        .find(|(tid, _, _)| *tid == type_id)
        .map(|(_, pid, _)| *pid)
}

// ─── 通用默认扩展（兜底）─────────────────────────────────────────────────
//
// 当源未在任何平台参数映射中列出时（如 TVBox 动态发现的源），
// 且动态发现未覆盖时，使用此默认映射提供基础分类支持。
//
// 注意：type_id=5 在官方标准中是"动作片"或"资讯"，不是"短剧"！
// 因此不在兜底中包含 type_id=5，由动态发现补充。

pub const FALLBACK_EXTENDED: &[(i32, &str)] = &[
    (6, "喜剧片"),
    (7, "爱情片"),
    (8, "科幻片"),
    (9, "恐怖片"),
    (10, "剧情片"),
    (11, "战争片"),
    (12, "国产剧"),
    (13, "港台剧"),
    (14, "日韩剧"),
    (15, "欧美剧"),
];

// ─── 按 URL 查找配置 ─────────────────────────────────────────────────────

/// 通过源 URL 查找对应的 SourceConfig（遍历所有已注册平台的参数映射）
pub fn get_source_config(source_url: &str) -> Option<&'static SourceConfig> {
    crate::source_handlers::all_configs()
        .into_iter()
        .find(|cfg| source_url.contains(cfg.url_prefix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn build_api_url_replaces_managed_query_and_keeps_others() {
        let url = build_api_url(
            "https://a.example.com/api.php/provide/vod/?ac=list&token=abc",
            &[
                ("ac", "detail".to_string()),
                ("ids", "1,2".to_string()),
            ],
        );
        let parsed = Url::parse(&url).unwrap();
        let pairs: HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(pairs.get("ac").map(String::as_str), Some("detail"));
        assert_eq!(pairs.get("ids").map(String::as_str), Some("1,2"));
        assert_eq!(pairs.get("token").map(String::as_str), Some("abc"));
        assert_eq!(pairs.len(), 3);
    }

    #[test]
    fn category_alias_and_hierarchy() {
        assert_eq!(resolve_display_name("连续剧"), "电视剧");
        assert_eq!(resolve_display_name("电影片"), "电影");
        assert_eq!(resolve_display_name("短剧"), "短剧");
        assert_eq!(get_parent_type_id(1), None);
        assert_eq!(get_parent_type_id(12), Some(2));
        assert!(get_subcategories(1).iter().any(|(_, name)| *name == "喜剧片"));
    }

    #[test]
    fn same_category_under_different_names_matches() {
        // 各源对同一分类叫法不同，界面只显示规范名
        assert!(name_equivalent("国产剧", "内地剧"));
        assert!(name_equivalent("港台剧", "香港剧"));
        assert!(name_equivalent("动漫片", "动漫"));
        assert!(!name_equivalent("国产剧", "欧美剧"));
        assert_eq!(canonical_name("内地剧"), "国产剧");
        assert_eq!(canonical_name("冷门分类"), "冷门分类");
    }

    #[test]
    fn leaf_names_are_not_top_level() {
        assert!(is_leaf_name("动作片"));
        assert!(is_leaf_name("内地剧"));
        assert!(!is_leaf_name("电影"));
        assert!(!is_leaf_name("体育赛事"));
        assert!(standard_children("电影").contains(&"恐怖片"));
        assert!(standard_children("体育赛事").is_empty());
    }
}
