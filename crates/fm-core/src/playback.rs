// ═══════════════════════════════════════════════════════════════════════════════
// 播放决策：跨源候选顺序、同集匹配、恢复集数
//
// 这些决策原先散落在前端 App.tsx / DetailView.tsx 里，既无法单测也无法复用。
// 统一下沉到 core 后，前端只负责展示状态；自动换源与续播定位都走同一套规则。
// ═══════════════════════════════════════════════════════════════════════════════

use crate::models::{SourceGroup, VideoDetail, VideoItem};
use crate::parser::extract_episode_num;

/// 候选源的唯一标识（与前端 triedSources 保持一致）
pub fn candidate_key(item: &VideoItem) -> String {
    format!("{}|{}", item.source.api_url, item.id)
}

/// 下一个候选源：跳过已尝试过的，按给定顺序取前 `limit` 个
pub fn next_source_candidates<'a>(
    candidates: &'a [VideoItem],
    tried: &[String],
    limit: usize,
) -> Vec<&'a VideoItem> {
    let limit = limit.max(1);
    candidates
        .iter()
        .filter(|item| !tried.iter().any(|t| t == &candidate_key(item)))
        .take(limit)
        .collect()
}

/// 去掉「源名·」前缀后的剧集名（如「量子源·第01集」→「第01集」）
fn strip_group_prefix(label: &str) -> &str {
    label
        .trim()
        .rsplit_once('·')
        .map(|(_, rest)| rest.trim())
        .unwrap_or_else(|| label.trim())
}

/// 在一组剧集标签里找到与 `target` 对应的序号：
/// 1. 标签完全一致
/// 2. 去掉分组前缀后一致
/// 3. 集数数字一致（第 12 集 ↔ 12 ↔ 第十二集 中的阿拉伯数字）
pub fn match_episode_index(labels: &[String], target: &str) -> Option<usize> {
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    if let Some(index) = labels.iter().position(|label| label.trim() == target) {
        return Some(index);
    }
    let target_clean = strip_group_prefix(target);
    if let Some(index) = labels
        .iter()
        .position(|label| strip_group_prefix(label) == target_clean)
    {
        return Some(index);
    }
    if let Some(number) = extract_episode_num(target_clean) {
        if let Some(index) = labels.iter().position(|label| {
            extract_episode_num(strip_group_prefix(label)) == Some(number)
        }) {
            return Some(index);
        }
    }
    None
}

/// 详情默认展示的分组（与详情主源同名的那组，否则第一组）
pub fn primary_group(detail: &VideoDetail) -> Option<&SourceGroup> {
    detail
        .source_groups
        .iter()
        .find(|group| group.source_name == detail.source_name)
        .or_else(|| detail.source_groups.first())
}

/// 换源后回到同一集：优先在默认分组里按标签/集数匹配，找不到再回退到扁平列表。
/// 返回新详情里实际存在的标签，前端据此选中剧集。
pub fn resolve_resume_label(detail: &VideoDetail, target: &str) -> Option<String> {
    if target.trim().is_empty() {
        return None;
    }
    if let Some(group) = primary_group(detail) {
        let labels: Vec<String> = group.episodes.iter().map(|ep| ep.label.clone()).collect();
        if let Some(index) = match_episode_index(&labels, target) {
            return group.episodes.get(index).map(|ep| ep.label.clone());
        }
    }
    let labels: Vec<String> = detail.episodes.iter().map(|ep| ep.label.clone()).collect();
    match_episode_index(&labels, target)
        .and_then(|index| detail.episodes.get(index).map(|ep| ep.label.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{EpisodeItem, SourceInfo};

    fn item(source: &str, id: &str) -> VideoItem {
        VideoItem {
            id: id.to_string(),
            title: "片名".to_string(),
            poster: String::new(),
            remark: String::new(),
            description: String::new(),
            source: SourceInfo {
                name: source.to_string(),
                api_url: format!("https://{source}.example.com/api"),
            },
            episodes: vec![],
            source_groups: vec![],
            hits: 0,
            score: 0.0,
            year: String::new(),
            area: String::new(),
        }
    }

    #[test]
    fn picks_next_source_candidates_skipping_tried() {
        let candidates = vec![item("a", "1"), item("b", "2"), item("c", "3")];
        let tried = vec![candidate_key(&candidates[0])];
        let next = next_source_candidates(&candidates, &tried, 2);
        assert_eq!(next.len(), 2);
        assert_eq!(next[0].source.name, "b");
        assert_eq!(next[1].source.name, "c");

        let all_tried: Vec<String> = candidates.iter().map(candidate_key).collect();
        assert!(next_source_candidates(&candidates, &all_tried, 2).is_empty());
    }

    #[test]
    fn matches_episode_by_exact_prefix_and_number() {
        let labels = vec![
            "量子源·第01集".to_string(),
            "量子源·第02集".to_string(),
            "量子源·第12集".to_string(),
        ];
        assert_eq!(match_episode_index(&labels, "量子源·第02集"), Some(1));
        assert_eq!(match_episode_index(&labels, "第12集"), Some(2));
        assert_eq!(match_episode_index(&labels, "12"), Some(2));
        assert_eq!(match_episode_index(&labels, "第99集"), None);
        assert_eq!(match_episode_index(&labels, ""), None);
    }

    fn detail(source_name: &str, groups: Vec<(&str, Vec<&str>)>) -> VideoDetail {
        let source_groups: Vec<SourceGroup> = groups
            .into_iter()
            .map(|(name, labels)| SourceGroup {
                source_name: name.to_string(),
                episodes: labels
                    .into_iter()
                    .map(|label| EpisodeItem {
                        label: label.to_string(),
                        url: format!("https://cdn.example.com/{label}.m3u8"),
                    })
                    .collect(),
            })
            .collect();
        let episodes = source_groups
            .iter()
            .flat_map(|g| g.episodes.clone())
            .collect();
        VideoDetail {
            id: "1".into(),
            title: "片名".into(),
            poster: String::new(),
            description: String::new(),
            source_name: source_name.to_string(),
            episodes,
            source_groups,
        }
    }

    #[test]
    fn resolves_resume_label_within_primary_group() {
        let d = detail(
            "量子源",
            vec![
                ("非凡源", vec!["非凡源·第01集", "非凡源·第02集"]),
                ("量子源", vec!["量子源·第01集", "量子源·第02集"]),
            ],
        );
        assert_eq!(
            resolve_resume_label(&d, "第02集").as_deref(),
            Some("量子源·第02集")
        );
        assert_eq!(
            resolve_resume_label(&d, "非凡源·第02集").as_deref(),
            Some("量子源·第02集")
        );
        assert_eq!(resolve_resume_label(&d, ""), None);
        assert_eq!(resolve_resume_label(&d, "第9集"), None);
    }
}
