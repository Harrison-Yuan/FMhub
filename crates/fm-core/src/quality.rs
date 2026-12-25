// ═══════════════════════════════════════════════════════════════════════════════
// 清晰度档位与有界降档
//
// FM 的片源以 HLS 多码率为主，个别源只有单档直链，因此这里的「档位」是
// 对 hls.js level 的选择策略，而不是像红果那样重新取源：
//   auto   → 交给 hls.js ABR（受播放器尺寸限制）
//   1080/720/480 → 锁定「不超过目标分辨率里最高的一档」，失败时按阶梯有界下探
//   compat → 最低分辨率 / 最低码率，给解码能力弱的电视盒子或弱网使用
// 手动档位不会自动回到更高档，也不会循环回第一档。
// ═══════════════════════════════════════════════════════════════════════════════

use serde::{Deserialize, Serialize};

/// 用户可选的清晰度偏好（与前端 QualityPref 字符串一致）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    Auto,
    High1080,
    Mid720,
    Low480,
    Compat,
}

impl Quality {
    pub fn as_str(self) -> &'static str {
        match self {
            Quality::Auto => "auto",
            Quality::High1080 => "1080p",
            Quality::Mid720 => "720p",
            Quality::Low480 => "480p",
            Quality::Compat => "compat",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "1080p" | "1080" => Self::High1080,
            "720p" | "720" => Self::Mid720,
            "480p" | "480" => Self::Low480,
            "compat" | "h264" | "save" => Self::Compat,
            _ => Self::Auto,
        }
    }

    /// 用户显式指定的档位（会自动下探，但不做 ABR）
    pub fn is_locked(self) -> bool {
        matches!(self, Self::High1080 | Self::Mid720 | Self::Low480)
    }

    /// 该档位对应的最高分辨率上限
    pub fn max_height(self) -> Option<u32> {
        match self {
            Self::High1080 => Some(1080),
            Self::Mid720 => Some(720),
            Self::Low480 => Some(480),
            _ => None,
        }
    }

    /// 失败后的下一档：有界、不循环回最高档
    pub fn next_fallback(self) -> Option<Quality> {
        match self {
            Self::High1080 => Some(Self::Mid720),
            Self::Mid720 => Some(Self::Low480),
            Self::Low480 => Some(Self::Compat),
            Self::Compat | Self::Auto => None,
        }
    }

    /// 从用户偏好开始的完整尝试阶梯
    pub fn ladder(self) -> Vec<Quality> {
        let mut chain = vec![self];
        let mut current = self;
        while let Some(next) = current.next_fallback() {
            chain.push(next);
            current = next;
        }
        chain
    }
}

/// 一条 HLS level 的可用信息（前端从 hls.js 读出的高度与码率）
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LevelInfo {
    pub index: usize,
    pub height: u32,
    pub bitrate: u32,
}

/// 按档位偏好挑一条 level：
/// - auto / 没有可用 level → None（保持 ABR）
/// - compat → 高度最低，高度相同取码率最低
/// - 其余 → 不超过上限里取最高；没有满足项则取整体最低
pub fn pick_level(levels: &[LevelInfo], quality: Quality) -> Option<usize> {
    if levels.is_empty() {
        return None;
    }
    if quality == Quality::Auto {
        return None;
    }
    if quality == Quality::Compat {
        return Some(
            levels
                .iter()
                .min_by_key(|level| (level.height, level.bitrate))
                .map(|level| level.index)?,
        );
    }
    let ceiling = quality.max_height()?;
    let fitting: Vec<&LevelInfo> = levels
        .iter()
        .filter(|level| level.height > 0 && level.height <= ceiling)
        .collect();
    let chosen = fitting
        .into_iter()
        .max_by_key(|level| (level.height, level.bitrate))
        .or_else(|| levels.iter().min_by_key(|level| (level.height, level.bitrate)))
        .map(|level| level.index);
    chosen
}

/// ABR 模式下允许的最高分辨率（auto 不设上限，交给 capLevelToPlayerSize）
pub fn abr_ceiling(quality: Quality) -> Option<u32> {
    match quality {
        Quality::Auto => None,
        Quality::High1080 | Quality::Mid720 | Quality::Low480 => quality.max_height(),
        Quality::Compat => Some(480),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels() -> Vec<LevelInfo> {
        vec![
            LevelInfo { index: 0, height: 360, bitrate: 400_000 },
            LevelInfo { index: 1, height: 720, bitrate: 1_500_000 },
            LevelInfo { index: 2, height: 1080, bitrate: 3_000_000 },
            LevelInfo { index: 3, height: 480, bitrate: 900_000 },
        ]
    }

    #[test]
    fn parses_and_roundtrips_quality_labels() {
        assert_eq!(Quality::parse("1080P"), Quality::High1080);
        assert_eq!(Quality::parse(" compat "), Quality::Compat);
        assert_eq!(Quality::parse("unknown"), Quality::Auto);
        assert_eq!(Quality::Mid720.as_str(), "720p");
        assert!(Quality::High1080.is_locked());
        assert!(!Quality::Auto.is_locked());
    }

    #[test]
    fn picks_closest_level_below_ceiling() {
        let all = levels();
        assert_eq!(pick_level(&all, Quality::Auto), None);
        // 1080 档：取 1080
        assert_eq!(pick_level(&all, Quality::High1080), Some(2));
        // 720 档：不超过 720 里取最高
        assert_eq!(pick_level(&all, Quality::Mid720), Some(1));
        // 480 档：只有 480 与 360 满足
        assert_eq!(pick_level(&all, Quality::Low480), Some(3));
        // 兼容档：最低高度
        assert_eq!(pick_level(&all, Quality::Compat), Some(0));
    }

    #[test]
    fn falls_back_to_lowest_when_no_level_meets_target() {
        let only_hd = vec![
            LevelInfo { index: 0, height: 1080, bitrate: 3_000_000 },
            LevelInfo { index: 1, height: 2160, bitrate: 8_000_000 },
        ];
        // 上游没有 480 及以下：480 档退化为最低可用档，而不是报错
        assert_eq!(pick_level(&only_hd, Quality::Low480), Some(0));
        assert_eq!(pick_level(&[], Quality::High1080), None);
    }

    #[test]
    fn ignores_levels_without_reported_height() {
        let unknown = vec![LevelInfo { index: 5, height: 0, bitrate: 1 }];
        // 高度未知的单档源：显式档位仍选它，避免没有可播 level
        assert_eq!(pick_level(&unknown, Quality::Mid720), Some(5));
        assert_eq!(pick_level(&unknown, Quality::Compat), Some(5));
    }

    #[test]
    fn fallback_ladder_is_bounded_and_never_loops_up() {
        assert_eq!(
            Quality::High1080.ladder(),
            vec![
                Quality::High1080,
                Quality::Mid720,
                Quality::Low480,
                Quality::Compat
            ]
        );
        assert_eq!(Quality::Compat.next_fallback(), None);
        assert_eq!(Quality::Auto.ladder(), vec![Quality::Auto]);
        assert_eq!(abr_ceiling(Quality::Compat), Some(480));
        assert_eq!(abr_ceiling(Quality::Auto), None);
    }
}
