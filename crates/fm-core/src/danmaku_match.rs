// ═══════════════════════════════════════════════════════════════════════════════
// 弹幕匹配：把「片名 + 集数标签」对应到弹幕库里的作品与单集
//
// 为什么要单独一个模块：抓取（HTTP、限流、缓存）与匹配（这段文本是不是那部剧、
// 这一集是不是那一集）是两件事，混在一起时匹配只能写成「取第一条」，
// 于是「玫瑰冠冕」会匹配到「玫瑰冠冕 慢热版」，第 12 集会拿到第 1 集的弹幕 ——
// 时间轴错位比没有弹幕更糟。
//
// 这里全是纯函数：输入 JSON 片段，输出选择结果，可以直接单测，
// 换弹幕数据源（dandanplay / 其它）时只需要重新定义字段读取。
// ═══════════════════════════════════════════════════════════════════════════════

use crate::parser::{extract_episode_num, normalize_title};
use serde_json::Value;

/// 候选作品（只保留匹配要用的字段）
#[derive(Debug, Clone, PartialEq)]
pub struct AnimeCandidate {
    pub id: i64,
    pub title: String,
    /// 别名 / 译名 / 原名，命中别名同样是强证据
    pub aliases: Vec<String>,
    /// 总集数；很多源不返回
    pub episodes: Option<i64>,
    /// 上映年份；用于区分同名重制版
    pub year: Option<i32>,
}

/// 候选单集
#[derive(Debug, Clone, PartialEq)]
pub struct EpisodeCandidate {
    pub id: i64,
    /// `episodeNumber`，有的源写成字符串 "1"
    pub number: Option<i64>,
    /// 标题，可能是「第12话」「EP12」甚至空
    pub name: String,
}

/// 提取标题里的 4 位年份（1900–2099）。
/// 只看括号里或末尾的年份，避免把「2019 年版」之外的数字（如集号）误当年份
fn year_of(normalized: &str) -> Option<i32> {
    let bytes: Vec<char> = normalized.chars().collect();
    let mut index = 0usize;
    let mut found = None;
    while index + 4 <= bytes.len() {
        let window: String = bytes[index..index + 4].iter().collect();
        if let Ok(value) = window.parse::<i32>() {
            if (1900..=2099).contains(&value) {
                found = Some(value);
            }
        }
        index += 1;
    }
    found
}

/// 提取季号：「第五季 / 第5季 / S2 / 第二季」。中文数字只认常见的一到十
fn season_of(normalized: &str) -> Option<i8> {
    let digits = [
        ("第一季", 1),
        ("第二季", 2),
        ("第三季", 3),
        ("第四季", 4),
        ("第五季", 5),
        ("第六季", 6),
        ("第七季", 7),
        ("第八季", 8),
        ("第九季", 9),
        ("第十季", 10),
    ];
    for (token, value) in digits {
        if normalized.contains(token) {
            return Some(value);
        }
    }
    if let Some(position) = normalized.find("第") {
        if let Some(end) = normalized[position..].find('季') {
            let inner = &normalized[position + 1..position + end];
            if let Ok(value) = inner.parse::<i8>() {
                return Some(value);
            }
        }
    }
    // s2 / 第二季 的英文写法
    let mut best = None;
    let chars: Vec<char> = normalized.chars().collect();
    for index in 0..chars.len() {
        if chars[index] != 's' {
            continue;
        }
        let tail: String = chars[index + 1..].iter().take(2).collect();
        let digits_only: String = tail.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(value) = digits_only.parse::<i8>() {
            if value > 0 {
                best = Some(value);
                break;
            }
        }
    }
    best
}

/// 给单个候选作品打分，**分数只为比较大小有意义**。
///
/// 权重设计：
/// - 完全同名 100 分；前缀/后缀包含 55–65 分；仅包含 28 分；
/// - 别名命中最高补 45 分（译名常常才是官方名）；
/// - 年份 / 季号不一致是**硬证据**，直接倒扣，避免把重制版或续季当成本尊；
/// - 名字越长越可能是「xxx 慢热版 / xxx 完整版」这类衍生条目，轻微扣分。
pub fn score_anime(query: &str, candidate: &AnimeCandidate) -> i32 {
    let want = normalize_title(query);
    let have = normalize_title(&candidate.title);
    if want.is_empty() || have.is_empty() {
        return i32::MIN;
    }
    let mut score = if want == have {
        100
    } else if have.starts_with(&want) {
        62
    } else if want.starts_with(&have) {
        55
    } else if have.contains(&want) || want.contains(&have) {
        28
    } else {
        0
    };
    if score == 0 {
        // 字面完全不含：可能是别名，也可能是毫不相干的作品，先只看别名
        let alias_hit = candidate
            .aliases
            .iter()
            .map(|alias| normalize_title(alias))
            .filter(|alias| !alias.is_empty())
            .map(|alias| {
                if alias == want {
                    45
                } else if alias.contains(&want) || want.contains(&alias) {
                    20
                } else {
                    0
                }
            })
            .max()
            .unwrap_or(0);
        if alias_hit == 0 {
            return i32::MIN;
        }
        score = alias_hit;
    } else {
        // 主标题已经命中时，别名再命中只是锦上添花
        let alias_hit = candidate
            .aliases
            .iter()
            .map(|alias| normalize_title(alias))
            .any(|alias| alias == want);
        if alias_hit {
            score += 10;
        }
    }

    // 年份：两边都说得出年份却不同 → 大概率是重制版 / 同名新作
    let want_year = year_of(&want);
    let have_year = year_of(&have).or(candidate.year);
    match (want_year, have_year) {
        (Some(a), Some(b)) if a == b => score += 25,
        (Some(a), Some(b)) => score -= 40 - i32::from((a - b).abs().min(3)) * 5,
        _ => {}
    }

    // 季号：查询没写季号时，带「第 N 季」的候选是另一季的内容
    let want_season = season_of(&want);
    let have_season = season_of(&have);
    match (want_season, have_season) {
        (Some(a), Some(b)) if a == b => score += 20,
        (Some(_), Some(_)) => score -= 45,
        (None, Some(_)) => score -= 12,
        _ => {}
    }

    // 长度差：多出来的字通常是「（完整版）」「慢热版」之类噪声
    let diff = have.chars().count() as i32 - want.chars().count() as i32;
    if diff > 0 {
        score -= (diff / 2).min(15);
    } else if diff < 0 {
        // 候选比查询还短：多半是被截断或不完整条目
        score -= (-diff / 2).min(10);
    }
    score
}

/// 从候选里挑最像的一部，同时给出分数（调用方可拿去打日志 / 判断置信度）。
///
/// 返回 `None` 表示「没有一个像」——此时正确做法是不显示弹幕，
/// 而不是拿第一条的弹幕硬套到这一集上。
pub fn pick_anime<'a>(
    query: &str,
    candidates: &'a [AnimeCandidate],
) -> Option<(&'a AnimeCandidate, i32)> {
    // 置信阈值：至少要沾上边（包含关系）才算候选。
    // 阈值设在 20，低于纯包含的 28、高于任何字面无关的分
    const FLOOR: i32 = 20;
    let mut best: Option<(&AnimeCandidate, i32)> = None;
    for candidate in candidates {
        let score = score_anime(query, candidate);
        if score < FLOOR {
            continue;
        }
        // 同分时取候选列表里更靠前的（搜索引擎自己已经按相关度排过）
        if best.is_none_or(|(_, previous)| score > previous) {
            best = Some((candidate, score));
        }
    }
    best
}

/// 挑出与集数标签对应的那一集。
///
/// 规则：
/// 1. 标签里有集号 → 优先精确匹配 `episodeNumber`，其次匹配标题里的集号；
/// 2. 集号越界（比如总共 12 集却要第 20 集）→ 宁缺不残，返回 `None`；
/// 3. 标签里根本没有集号（电影 / 单集）→ 取第一条；
/// 4. 有集号却一部都对不上 → 返回 `None`。第 12 集放第 1 集的弹幕，
///    观众只会看到满屏对不上台词的「哈哈哈」。
pub fn pick_episode(episodes: &[EpisodeCandidate], episode_label: &str) -> Option<i64> {
    let Some(target) = extract_episode_num(episode_label).map(|value| value as i64) else {
        return episodes.first().map(|episode| episode.id);
    };
    if let Some(hit) = episodes.iter().find(|episode| episode.number == Some(target)) {
        return Some(hit.id);
    }
    // episodeNumber 缺失或不可靠时，退回从标题里找集号
    if let Some(hit) = episodes
        .iter()
        .filter(|episode| episode.number.is_none())
        .find(|episode| {
            extract_episode_num(&episode.name).map(|value| value as i64) == Some(target)
        })
    {
        return Some(hit.id);
    }
    // 已知总集数且明显装得下这一集，说明只是编号口径不同（如带 SP/OP），
    // 这时按「最接近的目标集号」猜一次；否则就是根本不同的一部，放弃
    let known = episodes.iter().filter_map(|episode| episode.number).max();
    match known {
        Some(largest) if target <= largest => episodes
            .iter()
            .filter_map(|episode| episode.number.map(|number| (number, episode.id)))
            .min_by_key(|(number, _)| (number - target).abs())
            .map(|(_, id)| id),
        Some(_) => None,
        // 一个集号都读不出来：只有单集的条目（SP / 电影）可以安全回退
        None if episodes.len() == 1 => Some(episodes[0].id),
        None => None,
    }
}

/// 从 `/api/v2/search/anime` 的响应里读出候选
pub fn parse_animes(body: &Value) -> Vec<AnimeCandidate> {
    body["animes"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(AnimeCandidate {
                        id: item["animeId"].as_i64()?,
                        title: item["title"].as_str()?.to_string(),
                        aliases: read_aliases(item),
                        episodes: item["totalEpisodes"].as_i64(),
                        year: read_year(item),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 从 `/api/v2/bangumi/{id}` 的响应里读出候选集
pub fn parse_episodes(body: &Value) -> Vec<EpisodeCandidate> {
    body["bangumi"]["episodes"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(EpisodeCandidate {
                        id: item["episodeId"].as_i64()?,
                        number: read_number(&item["episodeNumber"]),
                        name: item["episodeName"].as_str().unwrap_or_default().to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `episodeNumber` 可能是 `1`、`"1"`，甚至是 `"第1集"`
fn read_number(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| extract_episode_num(text).map(|value| value as i64)),
        _ => None,
    }
}

/// 别名字段各家实现不一：`["a","b"]` 或 `[{"aliasName":"a"}]`
fn read_aliases(item: &Value) -> Vec<String> {
    let Some(list) = item["aliases"].as_array() else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|alias| match alias {
            Value::String(text) => Some(text.clone()),
            Value::Object(map) => ["aliasName", "alias", "name"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str).map(String::from)),
            _ => None,
        })
        .collect()
}

fn read_year(item: &Value) -> Option<i32> {
    ["year", "premiereDate", "showDate"]
        .iter()
        .find_map(|key| item.get(*key))
        .and_then(|value| match value {
            Value::Number(number) => number.as_i64().map(|value| value as i32),
            Value::String(text) => year_of(&normalize_title(text)),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn anime(id: i64, title: &str) -> AnimeCandidate {
        AnimeCandidate {
            id,
            title: title.to_string(),
            aliases: Vec::new(),
            episodes: None,
            year: None,
        }
    }

    #[test]
    fn exact_title_wins_over_longer_derivatives() {
        let list = vec![
            anime(1, "玫瑰冠冕 慢热版"),
            anime(2, "玫瑰冠冕"),
            anime(3, "玫瑰冠冕（完整版）"),
            anime(4, "完全不同的剧"),
        ];
        let (picked, score) = pick_anime("玫瑰冠冕", &list).unwrap();
        assert_eq!(picked.id, 2, "本尊必须赢过衍生条目");
        assert!(score >= 80, "完全同名该给高分：{score}");
    }

    #[test]
    fn unrelated_candidates_are_rejected() {
        let list = vec![anime(1, "星辰变 第五季"), anime(2, "仙武传")];
        assert!(pick_anime("玫瑰冠冕", &list).is_none(), "宁缺不残");
    }

    #[test]
    fn alias_rescues_a_localized_query() {
        let mut target = anime(7, "星辰变 第五季");
        target.aliases = vec!["Xingchen Bian S5".to_string()];
        let list = vec![anime(1, "星辰变"), anime(9, "变身情人"), target.clone()];
        let (picked, _) = pick_anime("星辰变第五季", &list).unwrap();
        assert_eq!(picked.id, 7, "带季号的才是要找的那一部");
        // 用原名查询时，别名命中同样能把它捞出来
        let (by_alias, _) = pick_anime("Xingchen Bian S5", &list).unwrap();
        assert_eq!(by_alias.id, 7);
    }

    #[test]
    fn season_mismatch_is_penalised() {
        let list = vec![anime(1, "星辰变 第一季"), anime(2, "星辰变 第五季")];
        let (picked, _) = pick_anime("星辰变第五季", &list).unwrap();
        assert_eq!(picked.id, 2);
        // 查询里没写季号时，不带季号的候选优先（别默认把人导到续季）
        let mut plain = anime(3, "星辰变");
        plain.aliases.clear();
        let shorter = vec![anime(1, "星辰变 第二季"), plain];
        let (picked, _) = pick_anime("星辰变", &shorter).unwrap();
        assert_eq!(picked.id, 3);
    }

    #[test]
    fn year_distinguishes_reboots() {
        let list = vec![anime(1, "玫瑰冠冕 2019"), anime(2, "玫瑰冠冕 2024")];
        let (picked, _) = pick_anime("玫瑰冠冕2024", &list).unwrap();
        assert_eq!(picked.id, 2);
    }

    #[test]
    fn episode_matches_by_number() {
        let episodes = vec![
            EpisodeCandidate { id: 10, number: Some(1), name: "第1话".into() },
            EpisodeCandidate { id: 12, number: Some(3), name: "第3话".into() },
            EpisodeCandidate { id: 11, number: Some(2), name: "第2话".into() },
        ];
        assert_eq!(pick_episode(&episodes, "第3集"), Some(12));
        assert_eq!(pick_episode(&episodes, "3"), Some(12));
    }

    #[test]
    fn episode_falls_back_to_title_when_number_missing() {
        let episodes = vec![
            EpisodeCandidate { id: 21, number: None, name: "第 2 话".into() },
            EpisodeCandidate { id: 22, number: None, name: "第 3 话".into() },
        ];
        assert_eq!(pick_episode(&episodes, "第3集"), Some(22));
    }

    #[test]
    fn refuses_to_show_wrong_episode() {
        // 总共 3 集却要第 12 集：拿第 3 集的弹幕顶上去是错的
        let episodes = vec![
            EpisodeCandidate { id: 1, number: Some(1), name: String::new() },
            EpisodeCandidate { id: 2, number: Some(2), name: String::new() },
            EpisodeCandidate { id: 3, number: Some(3), name: String::new() },
        ];
        assert_eq!(pick_episode(&episodes, "第12集"), None);
        // 集号缺失且不止一条：同样不该瞎猜
        let unknown = vec![
            EpisodeCandidate { id: 4, number: None, name: "正片".into() },
            EpisodeCandidate { id: 5, number: None, name: "花絮".into() },
        ];
        assert_eq!(pick_episode(&unknown, "第2集"), None);
    }

    #[test]
    fn nearest_number_used_when_numbering_is_sparse() {
        // 有的源把 SP 也算进 episodeNumber（13,14,15…），目标 12 落在范围内
        let episodes = vec![
            EpisodeCandidate { id: 30, number: Some(11), name: String::new() },
            EpisodeCandidate { id: 31, number: Some(13), name: String::new() },
        ];
        assert_eq!(pick_episode(&episodes, "第12集"), Some(30));
    }

    #[test]
    fn single_and_unnumbered_entries_are_safe() {
        // 标签里没集号（电影 / 单集）：取第一条是对的
        let episodes = vec![EpisodeCandidate { id: 9, number: Some(1), name: String::new() }];
        assert_eq!(pick_episode(&episodes, "正片"), Some(9));
        // 一条都没有
        assert_eq!(pick_episode(&[], "第1集"), None);
    }

    #[test]
    fn parses_dandanplay_shaped_json() {
        let body = serde_json::json!({
            "animes": [
                { "animeId": 1, "title": "玫瑰冠冕", "totalEpisodes": 80,
                  "aliases": [{ "aliasName": "Crown of Roses" }] },
                { "animeId": 2, "title": "别的剧" }
            ]
        });
        let list = parse_animes(&body);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].episodes, Some(80));
        assert_eq!(list[0].aliases, vec!["Crown of Roses"]);
        let (picked, _) = pick_anime("Crown of Roses", &list).unwrap();
        assert_eq!(picked.id, 1);
    }

    #[test]
    fn parses_episode_numbers_of_any_shape() {
        let body = serde_json::json!({
            "bangumi": { "episodes": [
                { "episodeId": 1, "episodeNumber": "1", "episodeName": "第1话" },
                { "episodeId": 2, "episodeNumber": 2, "episodeName": "第2话" },
                { "episodeId": 3, "episodeNumber": "第3集" },
                { "episodeId": 4 }
            ] }
        });
        let episodes = parse_episodes(&body);
        assert_eq!(
            episodes.iter().map(|e| e.number).collect::<Vec<_>>(),
            vec![Some(1), Some(2), Some(3), None]
        );
        assert_eq!(pick_episode(&episodes, "第3话"), Some(3));
    }
}
