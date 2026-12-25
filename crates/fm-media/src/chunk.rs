//! 分块缓存的字节规范
//!
//! 拖动进度条时，浏览器发出的 Range 是任意字节区间，而缓存只能按固定块对齐。
//! 这里负责「任意区间 ↔ 对齐块」的换算，以及上游返回的长度/区间解析。
//!
//! 全部为纯函数：给定同样的输入永远得到同样的输出，可以直接搬进任何
//! 「按 Range 缓存远端文件」的实现（HTTP 代理、离线下载、P2P 缓存皆适用）。

use sha2::{Digest, Sha256};

/// 默认块大小：与常见 MP4 / TS 的连续读取尺寸相当，兼顾命中率与内存占用
pub const BLOCK_SIZE: usize = 512 * 1024;
/// 一次 Range 请求最多从缓存/回源拼装多少块（防止一个超大 Range 把内存吃满）
pub const BLOCK_MAX_AGGREGATE: usize = 4;
/// 单个文件最多缓存多少块（避免整部电影塞满缓存，把别的节目挤出去）
pub const BLOCK_MAX_PER_FILE: usize = 32;
/// 文件大小上限：超过则不做分块缓存（如超大原盘，命中不了几块）
pub const BLOCK_MAX_FILE: u64 = 2 * 1024 * 1024 * 1024;

/// 分块参数。默认用 [`BLOCK_SIZE`]，但允许按项目调整（例如移动端用小块省内存）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkSpec {
    pub block_size: u64,
    pub max_per_file: usize,
    pub max_aggregate: usize,
    pub max_file_bytes: u64,
}

impl Default for ChunkSpec {
    fn default() -> Self {
        ChunkSpec {
            block_size: BLOCK_SIZE as u64,
            max_per_file: BLOCK_MAX_PER_FILE,
            max_aggregate: BLOCK_MAX_AGGREGATE,
            max_file_bytes: BLOCK_MAX_FILE,
        }
    }
}

impl ChunkSpec {
    /// 块 `index` 覆盖的字节区间（含端点）；末块按总长度截断。
    /// 下标越过总长度（例如上游换了更短的文件）时返回 `None`，
    /// 免得调用方拿到 `start > end` 的倒序区间再算出 0 长度。
    pub fn span(&self, index: usize, total: u64) -> Option<(u64, u64)> {
        if total == 0 {
            return None;
        }
        let start = index as u64 * self.block_size;
        if start >= total {
            return None;
        }
        let end = (start + self.block_size).saturating_sub(1).min(total - 1);
        Some((start, end))
    }

    /// 已知块一定有效时的便捷版本（越界返回 (0,0)，仅用于日志/诊断）
    pub fn span_or_zero(&self, index: usize, total: u64) -> (u64, u64) {
        self.span(index, total).unwrap_or((0, 0))
    }

    /// 字节偏移落在哪一块
    pub fn index_of(&self, offset: u64) -> usize {
        if self.block_size == 0 {
            return 0;
        }
        (offset / self.block_size) as usize
    }

    /// 总长度需要多少块才能盖住
    pub fn count(&self, total: u64) -> usize {
        if self.block_size == 0 || total == 0 {
            return 0;
        }
        ((total - 1) / self.block_size + 1) as usize
    }

    /// 这个文件值不值得分块缓存（总长度未知时也允许，探到长度后再判）
    pub fn accepts(&self, total: Option<u64>) -> bool {
        match total {
            Some(total) => total > 0 && total <= self.max_file_bytes,
            None => true,
        }
    }
}

/// 分块缓存的流键：目标地址 + Referer + 额外头（**不含 Range**）
///
/// 同一个文件的任意 Range 请求必须落到同一条流上，否则来回拖动就会重复回源；
/// 而鉴权头不同的两个请求不能共用缓存，否则会把 A 用户的内容喂给 B。
pub fn stream_key(target: &str, referer: &str, hdr: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(target.as_bytes());
    hasher.update([0u8]);
    hasher.update(referer.as_bytes());
    hasher.update([0u8]);
    hasher.update(hdr.unwrap_or("").as_bytes());
    let digest = hasher.finalize();
    // 取前 12 字节：碰撞概率对本场景足够低，同时保证不含分隔符 ':'
    digest.iter().take(12).map(|byte| format!("{byte:02x}")).collect()
}

/// 块的缓存键。流键本身不含冒号，因此可以安全地用 ':' 分隔。
pub fn block_key(stream: &str, index: usize) -> String {
    format!("{stream}:{index}")
}

/// 从块键还原流键（非块键原样返回）
pub fn stream_of_key(key: &str) -> &str {
    key.rsplit_once(':').map(|(stream, _)| stream).unwrap_or(key)
}

/// 解析单区间 Range 头；无效或多样本区间返回 None
pub fn parse_byte_range(header: Option<&str>, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let raw = header?.trim().to_ascii_lowercase();
    let spec = raw.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (first, last) = spec.split_once('-')?;
    if first.is_empty() && last.is_empty() {
        return None;
    }
    if first.is_empty() {
        // 后缀区间：bytes=-N 表示最后 N 字节
        let suffix: u64 = last.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        return Some((start, total - 1));
    }
    let start: u64 = first.parse().ok()?;
    if start >= total {
        return None;
    }
    let end = if last.is_empty() {
        total - 1
    } else {
        last.parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

/// 从 `Content-Range: bytes 0-49/100` 解析总长度
pub fn parse_total_size(content_range: Option<&str>) -> Option<u64> {
    let value = content_range?.trim().to_ascii_lowercase();
    let (_, tail) = value.split_once('/')?;
    if tail == "*" {
        return None;
    }
    let total: u64 = tail.trim().parse().ok()?;
    (total > 0).then_some(total)
}

/// 需要覆盖 [start, end] 的块下标列表；超过 `max_aggregate` 时返回 None
/// （交给调用方走整段回源，避免为了拼一小段读几十块）
pub fn covering_blocks(
    spec: &ChunkSpec,
    start: u64,
    end: u64,
    total: u64,
) -> Option<Vec<usize>> {
    let first = spec.index_of(start);
    let last = spec.index_of(end.min(total.saturating_sub(1)));
    if last < first {
        return None;
    }
    let count = last - first + 1;
    if count == 0 || count > spec.max_aggregate.max(1) {
        return None;
    }
    Some((first..=last).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_align_and_clamp_to_total() {
        let spec = ChunkSpec::default();
        let last = BLOCK_SIZE as u64 - 1;
        assert_eq!(spec.span(0, BLOCK_SIZE as u64 * 4), Some((0, last)));
        // 中间块完整、末块截断
        assert_eq!(
            spec.span(1, BLOCK_SIZE as u64 * 4),
            Some((BLOCK_SIZE as u64, BLOCK_SIZE as u64 * 2 - 1))
        );
        assert_eq!(
            spec.span(3, BLOCK_SIZE as u64 * 3 + 100),
            Some((BLOCK_SIZE as u64 * 3, BLOCK_SIZE as u64 * 3 + 99))
        );
        // 小文件：块 0 就是末块，按总长度截断
        assert_eq!(spec.span(0, 10_000), Some((0, 9_999)));
        assert_eq!(spec.index_of(0), 0);
        assert_eq!(spec.index_of(BLOCK_SIZE as u64 - 1), 0);
        assert_eq!(spec.index_of(BLOCK_SIZE as u64), 1);
        assert_eq!(spec.count(0), 0);
        assert_eq!(spec.count(1), 1);
        assert_eq!(spec.count(BLOCK_SIZE as u64 * 2 + 1), 3);
    }

    #[test]
    fn out_of_range_index_yields_no_span() {
        let spec = ChunkSpec::default();
        // 10 字节根本装不下第 9 块：绝不能给出 start > end 的倒序区间
        assert_eq!(spec.span(9, 10), None);
        assert_eq!(spec.span(1, 10), None);
        assert_eq!(spec.span(0, 0), None);
        assert_eq!(spec.span_or_zero(9, 10), (0, 0));
        assert_eq!(spec.count(10), 1);
    }

    #[test]
    fn accepts_only_reasonable_file_sizes() {
        let spec = ChunkSpec::default();
        assert!(spec.accepts(None));
        assert!(spec.accepts(Some(1024)));
        assert!(!spec.accepts(Some(0)));
        assert!(!spec.accepts(Some(BLOCK_MAX_FILE + 1)));
    }

    #[test]
    fn stream_key_ignores_range_but_honours_headers() {
        let a = stream_key("https://cdn/x.mp4", "https://site/", Some("b64"));
        let b = stream_key("https://cdn/x.mp4", "https://site/", Some("b64"));
        let other_hdr = stream_key("https://cdn/x.mp4", "https://site/", Some("other"));
        let other_ref = stream_key("https://cdn/x.mp4", "https://other/", Some("b64"));
        assert_eq!(a, b);
        assert_ne!(a, other_hdr);
        assert_ne!(a, other_ref);
        assert!(!a.contains(':'), "流键不能含块键分隔符");
        assert_eq!(stream_of_key(&block_key(&a, 3)), a);
    }

    #[test]
    fn parses_single_byte_ranges() {
        assert_eq!(parse_byte_range(Some("bytes=0-3"), 100), Some((0, 3)));
        assert_eq!(parse_byte_range(Some("BYTES=10-"), 100), Some((10, 99)));
        assert_eq!(parse_byte_range(Some("bytes=-20"), 100), Some((80, 99)));
        assert_eq!(parse_byte_range(Some("bytes=0-9999"), 100), Some((0, 99)));
        assert_eq!(parse_byte_range(Some("bytes=100-200"), 100), None);
        assert_eq!(parse_byte_range(Some("bytes=5-1"), 100), None);
        assert_eq!(parse_byte_range(Some("bytes=0-1,4-5"), 100), None);
        assert_eq!(parse_byte_range(Some("bytes=-0"), 100), None);
        assert_eq!(parse_byte_range(Some("none"), 100), None);
        assert_eq!(parse_byte_range(None, 100), None);
        assert_eq!(parse_byte_range(Some("bytes=0-1"), 0), None);
    }

    #[test]
    fn parses_total_size_from_content_range() {
        assert_eq!(parse_total_size(Some("bytes 0-49/100")), Some(100));
        assert_eq!(parse_total_size(Some("bytes */1024")), Some(1024));
        assert_eq!(parse_total_size(Some("bytes 0-49/*")), None);
        assert_eq!(parse_total_size(Some("garbage")), None);
        assert_eq!(parse_total_size(None), None);
    }

    #[test]
    fn covering_blocks_is_bounded() {
        let spec = ChunkSpec::default();
        let total = BLOCK_SIZE as u64 * 10;
        assert_eq!(
            covering_blocks(&spec, 10, 20, total),
            Some(vec![0])
        );
        assert_eq!(
            covering_blocks(&spec, 0, BLOCK_SIZE as u64 * 2, total),
            Some(vec![0, 1, 2])
        );
        // 跨块过多直接放弃，交给整段回源
        assert!(covering_blocks(&spec, 0, BLOCK_SIZE as u64 * 9, total).is_none());
    }
}
