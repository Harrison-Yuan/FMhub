// ═══════════════════════════════════════════════════════════════════════════════
// 播放决策：跨源候选顺序、同集匹配、恢复集数
//
// 这些决策原先散落在前端 App.tsx / DetailView.tsx 里，既无法单测也无法复用。
// 统一下沉到 core 后，前端只负责展示状态；自动换源与续播定位都走同一套规则。
// ═══════════════════════════════════════════════════════════════════════════════

use crate::models::{SourceGroup, VideoDetail, VideoItem};
use crate::parser::extract_episode_num;

/// 播放失败的粗分类（由播放器/代理上报），用于决定是否继续自动兜底。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Cancelled,
    Decode,
    Timeout,
    Network,
    Media,
    SourceRejected,
    Unknown,
}

impl FailureKind {
    /// 解析前端上报的失败类型；无法识别时按 Unknown 处理。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cancelled" | "canceled" | "abort" => Self::Cancelled,
            "decode" | "decoder" | "black-screen" => Self::Decode,
            "timeout" | "stall" | "first-frame-timeout" => Self::Timeout,
            "network" | "net" | "http" => Self::Network,
            "media" | "source" | "src" => Self::Media,
            "rejected" | "forbidden" | "source-rejected" => Self::SourceRejected,
            _ => Self::Unknown,
        }
    }

    /// 用户主动取消时不再自动换线路/换源。
    pub fn allows_auto_fallback(self) -> bool {
        !matches!(self, Self::Cancelled)
    }
}

/// 失败后是否可以自动兜底（未上报失败时按可兜底处理）。
pub fn should_try_next_source(failure: Option<FailureKind>) -> bool {
    failure
        .map(FailureKind::allows_auto_fallback)
        .unwrap_or(true)
}

/// 片头/片尾跳过的秒数上限（10 分钟，避免误填把整集吃掉）
pub const SERIES_SKIP_MAX_SECONDS: i64 = 600;
/// 距离片头/片尾边界至少保留的安全秒数
const SERIES_SKIP_GUARD_SECONDS: f64 = 5.0;

/// 规范化跳过秒数：非法值归零，超出范围截断
pub fn normalize_skip_seconds(value: i64) -> i64 {
    if value <= 0 {
        0
    } else {
        value.min(SERIES_SKIP_MAX_SECONDS)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkipPlan {
    /// 实际起播位置（已叠加片头跳过）
    pub seek_to: f64,
    /// 到达该时间点即视为播完（触发连播）；无片尾设置时为 None
    pub outro_at: Option<f64>,
}

/// 按剧记忆片头/片尾后的起播与「播完」判定点。
/// 两条边界都留出 `SERIES_SKIP_GUARD_SECONDS`，避免跳过整集或立刻触发连播。
pub fn skip_plan(resume: f64, duration: f64, intro: i64, outro: i64) -> SkipPlan {
    let resume = if resume.is_finite() && resume > 0.0 { resume } else { 0.0 };
    if !duration.is_finite() || duration <= 0.0 {
        return SkipPlan { seek_to: resume, outro_at: None };
    }
    let latest = (duration - SERIES_SKIP_GUARD_SECONDS).max(0.0);
    let intro = normalize_skip_seconds(intro) as f64;
    let outro = normalize_skip_seconds(outro) as f64;
    let seek_to = resume.max(intro.min(latest));
    let outro_at = if outro > 0.0 {
        Some(duration - outro.min(latest))
    } else {
        None
    };
    SkipPlan { seek_to, outro_at }
}

/// 候选源的唯一标识（与前端 triedSources 保持一致）
pub fn candidate_key(item: &VideoItem) -> String {
    format!("{}|{}", item.source.api_url, item.id)
}

/// 候选源兜底状态：记录已尝试来源，按顺序产出下一批待尝试候选。
#[derive(Debug, Default)]
pub struct FallbackTracker {
    tried: Vec<String>,
}

impl FallbackTracker {
    pub fn new(tried: Vec<String>) -> Self {
        let mut tracker = Self { tried: Vec::new() };
        for key in tried {
            if !tracker.tried.contains(&key) {
                tracker.tried.push(key);
            }
        }
        tracker
    }

    pub fn tried(&self) -> &[String] {
        &self.tried
    }

    pub fn mark_tried(&mut self, item: &VideoItem) {
        let key = candidate_key(item);
        if !self.tried.contains(&key) {
            self.tried.push(key);
        }
    }

    /// 取下一批待尝试候选：用户取消时返回空；已尝试的跳过。
    /// 调用方在真正尝试时再 `mark_tried`，命中后其余候选不会被误记为已尝试。
    pub fn take_next<'a>(
        &mut self,
        candidates: &'a [VideoItem],
        limit: usize,
        failure: Option<FailureKind>,
    ) -> Vec<&'a VideoItem> {
        if !should_try_next_source(failure) {
            return Vec::new();
        }
        let limit = limit.max(1);
        candidates
            .iter()
            .filter(|item| !self.tried.contains(&candidate_key(item)))
            .take(limit)
            .collect()
    }
}

/// 同源多线路（分组）兜底：从当前线路之后循环查找第一条未尝试过的线路。
/// 返回 None 表示没有可用线路（或用户已取消）。
pub fn next_line_index(
    active: usize,
    total: usize,
    tried: &[usize],
    failure: Option<FailureKind>,
) -> Option<usize> {
    if total == 0 || !should_try_next_source(failure) {
        return None;
    }
    let active = active % total;
    (1..total)
        .map(|step| (active + step) % total)
        .find(|index| !tried.contains(index))
}

/// 带优先顺序的线路兜底：先按 `prefer`（如竞速结果的快慢顺序）挑未尝试过的线路，
/// 没命中再退回从当前线路开始的循环顺序。
pub fn next_line_index_pref(
    prefer: &[usize],
    active: usize,
    total: usize,
    tried: &[usize],
    failure: Option<FailureKind>,
) -> Option<usize> {
    if total == 0 || !should_try_next_source(failure) {
        return None;
    }
    let active = active % total;
    if let Some(index) = prefer
        .iter()
        .filter(|index| **index < total && **index != active && !tried.contains(index))
        .copied()
        .next()
    {
        return Some(index);
    }
    next_line_index(active, total, tried, failure)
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

    #[test]
    fn parses_failure_kind_and_stops_on_cancel() {
        assert_eq!(FailureKind::parse("cancelled"), FailureKind::Cancelled);
        assert_eq!(FailureKind::parse(" DECODE "), FailureKind::Decode);
        assert_eq!(FailureKind::parse("timeout"), FailureKind::Timeout);
        assert_eq!(FailureKind::parse("wat"), FailureKind::Unknown);
        assert!(!FailureKind::Cancelled.allows_auto_fallback());
        assert!(FailureKind::Decode.allows_auto_fallback());
        assert!(!should_try_next_source(Some(FailureKind::Cancelled)));
        assert!(should_try_next_source(None));
    }

    #[test]
    fn fallback_tracker_skips_tried_and_marks_attempts() {
        let candidates = vec![item("a", "1"), item("b", "2"), item("c", "3")];
        let mut tracker = FallbackTracker::new(vec![candidate_key(&candidates[0])]);
        let next = tracker.take_next(&candidates, 2, None);
        assert_eq!(next.len(), 2);
        assert_eq!(next[0].source.name, "b");
        assert_eq!(next[1].source.name, "c");
        // 未真正尝试前不会写入已尝试列表
        assert_eq!(tracker.tried().len(), 1);
        tracker.mark_tried(next[0]);
        assert_eq!(tracker.tried().len(), 2);
        assert!(tracker
            .take_next(&candidates, 2, Some(FailureKind::Cancelled))
            .is_empty());
    }

    #[test]
    fn next_line_wraps_and_returns_none_when_exhausted() {
        assert_eq!(next_line_index(0, 3, &[0], None), Some(1));
        assert_eq!(next_line_index(1, 3, &[0, 1], None), Some(2));
        // 从中间开始循环查找前面的线路
        assert_eq!(next_line_index(1, 3, &[1, 2], None), Some(0));
        assert_eq!(next_line_index(0, 3, &[0, 1, 2], None), None);
        assert_eq!(next_line_index(0, 1, &[0], None), None);
        assert_eq!(next_line_index(2, 0, &[], None), None);
        // 用户取消时不再自动换线路
        assert_eq!(
            next_line_index(0, 3, &[0], Some(FailureKind::Cancelled)),
            None
        );
    }

    #[test]
    fn prefer_order_wins_over_rotation() {
        // 竞速结果：线路 2 最快 → 失败后应先试 2
        assert_eq!(next_line_index_pref(&[2, 1], 0, 3, &[0], None), Some(2));
        // 已试过的优先线路被跳过
        assert_eq!(next_line_index_pref(&[2, 1], 0, 3, &[0, 2], None), Some(1));
        // 越界 / 当前线路的优先项被忽略，退回循环顺序
        assert_eq!(next_line_index_pref(&[0, 9], 0, 3, &[0], None), Some(1));
        // 优先列表为空时等价于循环顺序
        assert_eq!(next_line_index_pref(&[], 1, 3, &[1], None), Some(2));
        assert_eq!(
            next_line_index_pref(&[2], 0, 3, &[0], Some(FailureKind::Cancelled)),
            None
        );
    }

    #[test]
    fn skip_plan_resumes_after_intro_and_marks_outro() {
        // 100 秒的集，片头 30 秒、片尾 10 秒：从头播应跳到 30 秒
        let plan = skip_plan(0.0, 100.0, 30, 10);
        assert_eq!(plan.seek_to, 30.0);
        assert_eq!(plan.outro_at, Some(90.0));

        // 续播位置已经在片头之后：保留续播位置
        let plan = skip_plan(45.0, 100.0, 30, 0);
        assert_eq!(plan.seek_to, 45.0);
        assert_eq!(plan.outro_at, None);
    }

    #[test]
    fn skip_plan_clamps_to_safe_window() {
        // 片头填得比整集还长：最多跳到 duration - 5
        let plan = skip_plan(0.0, 40.0, 600, 0);
        assert_eq!(plan.seek_to, 35.0);
        // 片尾同理，不会在开场就触发「播完」
        let plan = skip_plan(0.0, 40.0, 0, 600);
        assert_eq!(plan.outro_at, Some(5.0));
        // 非法输入归零；时长未知时不做任何跳转
        assert_eq!(normalize_skip_seconds(-3), 0);
        assert_eq!(normalize_skip_seconds(9999), SERIES_SKIP_MAX_SECONDS);
        let plan = skip_plan(12.0, 0.0, 30, 30);
        assert_eq!(plan.seek_to, 12.0);
        assert_eq!(plan.outro_at, None);
    }
}
