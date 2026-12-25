// ═══════════════════════════════════════════════════════════════════════════════
// 代理缓存
//
// 两级缓存，都只按「目标地址 + Referer + 额外头」建键，与 Range 无关：
//   1. 整响应缓存：HLS 清单 / 分片 / KEY 等小文件（无 Range 的 GET）。
//   2. 分块缓存：MP4 直链按 512KB 对齐分块缓存，任意 Range 由块拼装，
//      因此来回拖动进度条、以及首块预热都能命中，不再反复回源。
// 只做数据结构与键计算，网络 IO 留在上层，便于单测。
// ═══════════════════════════════════════════════════════════════════════════════

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

// ── 整响应缓存（清单 / 分片 / KEY） ──────────────────────────────────────────

pub const CACHE_TTL: Duration = Duration::from_secs(3600);
pub const CACHE_MAX_ENTRY: usize = 8 * 1024 * 1024;
pub const CACHE_MAX_TOTAL: usize = 128 * 1024 * 1024;

#[derive(Clone)]
pub struct CacheEntry {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Arc<Vec<u8>>,
}

struct WholeState {
    map: HashMap<String, (Instant, CacheEntry)>,
    order: VecDeque<String>,
    total: usize,
}

impl WholeState {
    fn new() -> Self {
        WholeState {
            map: HashMap::new(),
            order: VecDeque::new(),
            total: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<CacheEntry> {
        let now = Instant::now();
        match self.map.get(key) {
            Some((expires, _)) if *expires > now => {}
            Some(_) => {
                self.remove(key);
                return None;
            }
            None => return None,
        }
        let entry = self.map.get(key)?.1.clone();
        self.touch(key);
        Some(entry)
    }

    fn touch(&mut self, key: &str) {
        if let Some(pos) = self.order.iter().position(|item| item == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.to_string());
    }

    fn remove(&mut self, key: &str) {
        if let Some((_, entry)) = self.map.remove(key) {
            self.total = self.total.saturating_sub(entry.body.len());
        }
        self.order.retain(|item| item != key);
    }

    fn put(&mut self, key: String, entry: CacheEntry) {
        let size = entry.body.len();
        if size == 0 || size > CACHE_MAX_ENTRY {
            return;
        }
        self.remove(&key);
        while self.total + size > CACHE_MAX_TOTAL {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old)) = self.map.remove(&oldest) {
                self.total = self.total.saturating_sub(old.body.len());
            }
        }
        self.total += size;
        self.map
            .insert(key.clone(), (Instant::now() + CACHE_TTL, entry));
        self.order.push_back(key);
    }
}

static WHOLE: OnceLock<Mutex<WholeState>> = OnceLock::new();

fn whole() -> &'static Mutex<WholeState> {
    WHOLE.get_or_init(|| Mutex::new(WholeState::new()))
}

/// 整响应缓存键：包含 Range，让不同区段互不干扰
pub fn cache_key(
    target: &str,
    referer: &str,
    hdr: Option<&str>,
    range: Option<&str>,
) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        target,
        referer,
        hdr.unwrap_or(""),
        range.unwrap_or("")
    )
}

pub fn cache_lookup(key: &str) -> Option<CacheEntry> {
    whole().lock().ok().and_then(|mut state| state.get(key))
}

pub fn cache_store(key: String, entry: CacheEntry) {
    if let Ok(mut state) = whole().lock() {
        state.put(key, entry);
    }
}

// ── 分块缓存（MP4 直链 Range 复用） ──────────────────────────────────────────

/// 分块大小：与常见 MP4 对齐读取相当，兼顾命中率与内存占用
pub const BLOCK_SIZE: usize = 512 * 1024;
/// 分块缓存总量上限
pub const BLOCK_MAX_TOTAL: usize = 64 * 1024 * 1024;
/// 单个文件最多缓存多少块（避免整部电影塞满缓存）
pub const BLOCK_MAX_PER_FILE: usize = 32;
/// 一次 Range 请求最多从缓存/回源拼装多少块
pub const BLOCK_MAX_AGGREGATE: usize = 4;
const BLOCK_TTL: Duration = Duration::from_secs(3600);
/// 文件大小上限：超过则不走分块（如超大原盘）
pub const BLOCK_MAX_FILE: u64 = 2 * 1024 * 1024 * 1024;

/// 探测得到的媒体元信息（总长度 / 是否支持 Range）
#[derive(Debug, Clone)]
pub struct BlockMeta {
    pub total: u64,
    pub accept_ranges: bool,
    pub content_type: String,
    pub at: Instant,
}

struct BlockEntry {
    bytes: Arc<Vec<u8>>,
    at: Instant,
}

struct BlockState {
    blocks: HashMap<String, BlockEntry>,
    order: VecDeque<String>,
    per_file: HashMap<String, usize>,
    metas: HashMap<String, BlockMeta>,
    total: usize,
    hits: u64,
    misses: u64,
}

impl BlockState {
    fn new() -> Self {
        BlockState {
            blocks: HashMap::new(),
            order: VecDeque::new(),
            per_file: HashMap::new(),
            metas: HashMap::new(),
            total: 0,
            hits: 0,
            misses: 0,
        }
    }

    fn remove_key(&mut self, key: &str) {
        if let Some(entry) = self.blocks.remove(key) {
            self.total = self.total.saturating_sub(entry.bytes.len());
            let stream = stream_of_key(key);
            if let Some(count) = self.per_file.get_mut(stream) {
                *count = count.saturating_sub(1);
            }
        }
        self.order.retain(|item| item != key);
    }

    fn touch(&mut self, key: &str) {
        if let Some(pos) = self.order.iter().position(|item| item == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.to_string());
    }

    fn get(&mut self, stream: &str, index: usize) -> Option<Arc<Vec<u8>>> {
        let key = block_key(stream, index);
        let now = Instant::now();
        match self.blocks.get(&key) {
            Some(entry) if entry.at + BLOCK_TTL > now => {}
            Some(_) => {
                self.remove_key(&key);
                self.misses += 1;
                return None;
            }
            None => {
                self.misses += 1;
                return None;
            }
        }
        let bytes = self.blocks.get(&key)?.bytes.clone();
        self.hits += 1;
        self.touch(&key);
        Some(bytes)
    }

    fn put(&mut self, stream: &str, index: usize, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let key = block_key(stream, index);
        self.remove_key(&key);
        while self.total + bytes.len() > BLOCK_MAX_TOTAL {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.remove_key(&oldest);
        }
        self.total += bytes.len();
        *self.per_file.entry(stream.to_string()).or_insert(0) += 1;
        self.blocks.insert(key.clone(), BlockEntry { bytes: Arc::new(bytes), at: Instant::now() });
        self.order.push_back(key);
    }

    fn evict_stream(&mut self, stream: &str) {
        let keys: Vec<String> = self
            .blocks
            .keys()
            .filter(|key| stream_of_key(key) == stream)
            .cloned()
            .collect();
        for key in keys {
            self.remove_key(&key);
        }
        self.per_file.remove(stream);
        self.metas.remove(stream);
    }
}

fn stream_of_key(key: &str) -> &str {
    // 键形如 `<stream>:<index>`；stream 本身是十六进制摘要，不含冒号
    key.rsplit_once(':').map(|(stream, _)| stream).unwrap_or(key)
}

static BLOCKS: OnceLock<Mutex<BlockState>> = OnceLock::new();

fn blocks() -> &'static Mutex<BlockState> {
    BLOCKS.get_or_init(|| Mutex::new(BlockState::new()))
}

/// 分块缓存的流键：目标地址 + Referer + 额外头（不含 Range）
pub fn stream_key(target: &str, referer: &str, hdr: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(target.as_bytes());
    hasher.update([0u8]);
    hasher.update(referer.as_bytes());
    hasher.update([0u8]);
    hasher.update(hdr.unwrap_or("").as_bytes());
    let digest = hasher.finalize();
    digest.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

pub fn block_key(stream: &str, index: usize) -> String {
    format!("{stream}:{index}")
}

/// 块 `index` 覆盖的字节区间（含端点）
pub fn block_span(index: usize, total: u64) -> (u64, u64) {
    let start = index as u64 * BLOCK_SIZE as u64;
    let end = (start + BLOCK_SIZE as u64).saturating_sub(1).min(total.saturating_sub(1));
    (start, end)
}

pub fn block_index_of(offset: u64) -> usize {
    (offset / BLOCK_SIZE as u64) as usize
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

/// 读取分块
pub fn block_get(stream: &str, index: usize) -> Option<Arc<Vec<u8>>> {
    let mut guard = blocks().lock().ok()?;
    guard.get(stream, index)
}

/// 写入分块（超过单文件上限时丢弃该文件更靠前之外的新块，保持简单：直接不缓存）
pub fn block_put(stream: &str, index: usize, bytes: Vec<u8>) {
    let Ok(mut guard) = blocks().lock() else {
        return;
    };
    if guard
        .per_file
        .get(stream)
        .is_some_and(|count| *count >= BLOCK_MAX_PER_FILE)
    {
        return;
    }
    guard.put(stream, index, bytes);
}

pub fn meta_get(stream: &str) -> Option<BlockMeta> {
    let guard = blocks().lock().ok()?;
    let meta = guard.metas.get(stream)?;
    (meta.at + BLOCK_TTL > Instant::now()).then(|| meta.clone())
}

pub fn meta_put(stream: &str, meta: BlockMeta) {
    if let Ok(mut guard) = blocks().lock() {
        guard.metas.insert(stream.to_string(), meta);
    }
}

/// 地址或鉴权变化时丢弃该文件的全部缓存块与元信息
pub fn invalidate(stream: &str) {
    if let Ok(mut guard) = blocks().lock() {
        guard.evict_stream(stream);
    }
}

pub fn block_stats() -> CacheStats {
    let Ok(guard) = blocks().lock() else {
        return CacheStats::default();
    };
    CacheStats {
        bytes: guard.total,
        blocks: guard.blocks.len(),
        files: guard.per_file.len(),
        hits: guard.hits,
        misses: guard.misses,
    }
}

pub fn whole_stats() -> CacheStats {
    let Ok(guard) = whole().lock() else {
        return CacheStats::default();
    };
    CacheStats {
        bytes: guard.total,
        blocks: guard.map.len(),
        files: guard.map.len(),
        hits: 0,
        misses: 0,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CacheStats {
    pub bytes: usize,
    pub blocks: usize,
    pub files: usize,
    pub hits: u64,
    pub misses: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_byte_ranges() {
        assert_eq!(parse_byte_range(Some("bytes=0-49"), 100), Some((0, 49)));
        assert_eq!(parse_byte_range(Some("bytes=50-"), 100), Some((50, 99)));
        assert_eq!(parse_byte_range(Some("bytes=-20"), 100), Some((80, 99)));
        // 越界 / 多区间 / 非法
        assert_eq!(parse_byte_range(Some("bytes=100-200"), 100), None);
        assert_eq!(parse_byte_range(Some("bytes=0-1,5-6"), 100), None);
        assert_eq!(parse_byte_range(Some("bytes=-0"), 100), None);
        assert_eq!(parse_byte_range(None, 100), None);
        assert_eq!(parse_byte_range(Some("bytes=0-9"), 0), None);
    }

    #[test]
    fn aligns_blocks_and_clamps_to_total() {
        assert_eq!(block_index_of(0), 0);
        assert_eq!(block_index_of(BLOCK_SIZE as u64 - 1), 0);
        assert_eq!(block_index_of(BLOCK_SIZE as u64), 1);
        // 文件比一块还小：整文件就是块 0
        assert_eq!(block_span(0, 100), (0, 99));
        // 中间块按对齐区间，末块截断到文件末尾
        assert_eq!(
            block_span(1, BLOCK_SIZE as u64 * 3),
            (BLOCK_SIZE as u64, BLOCK_SIZE as u64 * 2 - 1)
        );
        assert_eq!(
            block_span(2, BLOCK_SIZE as u64 * 2 + 10),
            (BLOCK_SIZE as u64 * 2, BLOCK_SIZE as u64 * 2 + 9)
        );
        // 超出文件长度的块号为空区间，调用方不应请求
        assert!(block_span(3, BLOCK_SIZE as u64 * 2 + 10).0 > BLOCK_SIZE as u64 * 2 + 9);
    }

    #[test]
    fn parses_total_size_from_content_range() {
        assert_eq!(parse_total_size(Some("bytes 0-49/100")), Some(100));
        assert_eq!(parse_total_size(Some("BYTES 0-49/*")), None);
        assert_eq!(parse_total_size(None), None);
    }

    #[test]
    fn stream_key_ignores_range_but_honours_headers() {
        let base = stream_key("https://cdn/x.mp4", "https://ref/", None);
        assert_eq!(base, stream_key("https://cdn/x.mp4", "https://ref/", None));
        assert_ne!(base, stream_key("https://cdn/x.mp4", "https://ref/", Some("eyJhIjoxfQ")));
        assert_ne!(base, stream_key("https://cdn/y.mp4", "https://ref/", None));
        assert!(!base.contains(':'));
    }

    #[test]
    fn whole_cache_roundtrip_and_size_guard() {
        let key = cache_key("https://cdn/seg.ts", "https://ref/", None, None);
        assert!(cache_lookup(&key).is_none());
        cache_store(
            key.clone(),
            CacheEntry {
                status: 200,
                headers: vec![("content-type".to_string(), "video/mp2t".to_string())],
                body: Arc::new(vec![7u8; 128]),
            },
        );
        let hit = cache_lookup(&key).expect("命中缓存");
        assert_eq!(hit.status, 200);
        assert_eq!(hit.body.len(), 128);
        // 超过单条上限的响应不缓存
        let big = cache_key("https://cdn/big.ts", "https://ref/", None, None);
        cache_store(
            big.clone(),
            CacheEntry {
                status: 200,
                headers: vec![],
                body: Arc::new(vec![0u8; CACHE_MAX_ENTRY + 1]),
            },
        );
        assert!(cache_lookup(&big).is_none());
    }

    #[test]
    fn block_cache_stores_and_invalidates_per_stream() {
        let stream = stream_key("https://cdn/a.mp4", "https://ref/", None);
        block_put(&stream, 0, vec![1u8; 64]);
        block_put(&stream, 1, vec![2u8; 64]);
        assert_eq!(block_get(&stream, 0).map(|bytes| bytes.len()), Some(64));
        assert_eq!(block_get(&stream, 1).map(|bytes| bytes.len()), Some(64));
        let stats = block_stats();
        assert!(stats.blocks >= 2);
        invalidate(&stream);
        assert!(block_get(&stream, 0).is_none());
        assert!(block_get(&stream, 1).is_none());
    }
}
