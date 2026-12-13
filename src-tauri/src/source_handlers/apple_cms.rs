// ═══════════════════════════════════════════════════════════════════════════════
// Apple CMS 处理器
//
// 标准 Apple CMS v10 资源平台处理器。
// 覆盖大多数视频采集站（量子、非凡、红牛、短剧资源等）。
//
// URL 格式：
//   {base}/?ac=list&wd={keyword}&t={type_id}&pg={page}&{ps_param}={ps_val}&area={area}&year={year}
// ═══════════════════════════════════════════════════════════════════════════════

use crate::mapping::{SearchUrlParams, SourceConfig};
use super::SourceHandler;

/// Apple CMS 标准配置（空列表 — 具体平台参数在各平台独立文件中定义）
/// 未匹配到任何平台文件的源将使用 handler 默认值（pagesize=20）
pub const PLATFORM_CONFIGS: &[SourceConfig] = &[];

/// Apple CMS 处理器实例
pub struct AppleCmsHandler;

impl SourceHandler for AppleCmsHandler {
    fn build_list_url(&self, base: &str, config: Option<&SourceConfig>, params: &SearchUrlParams) -> String {
        // ac=list 只返回轻量字段（不含封面），分类/首页浏览改用 ac=detail
        let action = if params.full { "detail" } else { "list" };
        let (ps_param, ps_val) = match config {
            Some(cfg) if !cfg.page_size_param.is_empty() => {
                (cfg.page_size_param, cfg.default_page_size)
            }
            _ => ("pagesize", 20),
        };

        let mut pairs: Vec<(&str, String)> = vec![("ac", action.to_string())];
        if !params.keyword.is_empty() {
            pairs.push(("wd", params.keyword.clone()));
        }
        if let Some(t) = params.type_id {
            pairs.push(("t", t.to_string()));
        }
        pairs.push(("pg", params.page.to_string()));
        pairs.push((ps_param, ps_val.to_string()));
        if let Some(ref a) = params.area {
            if !a.is_empty() {
                pairs.push(("area", a.clone()));
            }
        }
        if let Some(y) = params.year {
            pairs.push(("year", y.to_string()));
        }

        crate::mapping::build_api_url(base, &pairs)
    }

    fn build_detail_urls(&self, base: &str, video_id: &str) -> Vec<String> {
        // 与列表接口共用 URL 构建，兼容源自带 ?ac=list 的写法
        vec![crate::mapping::build_api_url(
            base,
            &[
                ("ac", "detail".to_string()),
                ("ids", video_id.to_string()),
            ],
        )]
    }
}
