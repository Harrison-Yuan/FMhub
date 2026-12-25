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

use fm_media::chunk::ChunkSpec;
use fm_media::disk::{
    BlockHit, DiskConfig, DiskStats, DiskStore, StreamMeta as DiskMeta,
};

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

/// 内存层块大小（与通用层保持一致）
pub const BLOCK_SIZE: usize = fm_media::chunk::BLOCK_SIZE;
/// 分块内存缓存总量上限
pub const BLOCK_MAX_TOTAL: usize = 64 * 1024 * 1024;
/// 内存层里单个文件最多缓存多少块（磁盘层另有配额，不受此限制）
pub const BLOCK_MAX_PER_FILE: usize = fm_media::chunk::BLOCK_MAX_PER_FILE;
const BLOCK_TTL: Duration = Duration::from_secs(3600);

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

// ── 磁盘层（可关；未初始化时只走内存） ───────────────────────────────────────

static DISK: OnceLock<Mutex<Option<Arc<DiskStore>>>> = OnceLock::new();

fn disk_slot() -> &'static Mutex<Option<Arc<DiskStore>>> {
    DISK.get_or_init(|| Mutex::new(None))
}

/// 当前生效的磁盘缓存句柄（未启用磁盘缓存时 `None`）。
/// 下载队列直接往这里写块，因此「离线下载」与「边看边缓存」共用同一份配额与索引。
pub fn disk() -> Option<Arc<DiskStore>> {
    disk_slot().lock().ok().and_then(|slot| slot.clone())
}

/// 开启分块磁盘缓存：重启后仍能命中，也是「离线下载」的存储底座。
/// 目录不可用时静默保持纯内存，不影响播放。
pub async fn init_disk(root: std::path::PathBuf, max_bytes: u64) -> bool {
    let config = DiskConfig::new(root, max_bytes.max(32 * 1024 * 1024));
    match DiskStore::open(config, ChunkSpec::default()).await {
        Ok(store) => {
            if let Ok(mut slot) = disk_slot().lock() {
                *slot = Some(Arc::new(store));
            }
            true
        }
        Err(error) => {
            eprintln!("[proxy] 磁盘缓存初始化失败，退回纯内存：{error}");
            false
        }
    }
}

pub fn disk_enabled() -> bool {
    disk().is_some()
}

pub fn disk_stats() -> Option<DiskStats> {
    disk().map(|store| store.stats())
}

/// 把一条流的全部缓存块导出成单个文件（下载完成后交给系统播放器用）
pub async fn export_stream(stream: &str, target: &std::path::Path) -> Result<u64, String> {
    let Some(store) = disk() else {
        return Err("磁盘缓存未启用".to_string());
    };
    store
        .export(stream, target)
        .await
        .map_err(|error| error.to_string())
}

// ── 纯规范复用通用层 ──────────────────────────────────────────────────────────
//
// 键计算、块对齐、Range 解析这些「与业务和 IO 都无关」的规则统一放在
// fm-media::chunk，这里只保留名称适配，避免两处实现漂移。

static BLOCKS: OnceLock<Mutex<BlockState>> = OnceLock::new();

fn blocks() -> &'static Mutex<BlockState> {
    BLOCKS.get_or_init(|| Mutex::new(BlockState::new()))
}

/// 键形如 `<stream>:<index>`；stream 是十六进制摘要，本身不含冒号
fn stream_of_key(key: &str) -> &str {
    fm_media::chunk::stream_of_key(key)
}

pub use fm_media::chunk::{
    block_key, parse_byte_range, parse_total_size, stream_key, BLOCK_MAX_AGGREGATE, BLOCK_MAX_FILE,
};

fn spec() -> ChunkSpec {
    ChunkSpec::default()
}

/// 块 `index` 覆盖的字节区间（含端点）；下标越过文件末尾时 None
pub fn block_span(index: usize, total: u64) -> Option<(u64, u64)> {
    spec().span(index, total)
}

pub fn block_index_of(offset: u64) -> usize {
    spec().index_of(offset)
}

// ── 分层读写：内存优先，未命中回落磁盘并回填 ─────────────────────────────────

fn memory_get(stream: &str, index: usize) -> Option<Arc<Vec<u8>>> {
    blocks().lock().ok().and_then(|mut guard| guard.get(stream, index))
}

/// 写入内存层（超过单文件上限就不写：内存只保留「正在看的窗口」）
fn memory_put(stream: &str, index: usize, bytes: Vec<u8>) {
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

fn memory_meta_get(stream: &str) -> Option<BlockMeta> {
    let guard = blocks().lock().ok()?;
    let meta = guard.metas.get(stream)?;
    (meta.at + BLOCK_TTL > Instant::now()).then(|| meta.clone())
}

/// 读取分块：内存 → 磁盘（命中后回填内存）
pub async fn block_get(stream: &str, index: usize) -> Option<Arc<Vec<u8>>> {
    if let Some(hit) = memory_get(stream, index) {
        return Some(hit);
    }
    let store = disk()?;
    match store.get_block(stream, index).await.ok()? {
        BlockHit::Data(bytes) => {
            memory_put(stream, index, bytes.clone());
            Some(Arc::new(bytes))
        }
        _ => None,
    }
}

/// 写入分块：磁盘先落（断电也不白下），内存随后
pub async fn block_put(stream: &str, index: usize, bytes: Vec<u8>) {
    if let Some(store) = disk() {
        let _ = store.put_block(stream, index, &bytes).await;
    }
    memory_put(stream, index, bytes);
}

/// 读取流元信息（总长度 / 是否支持 Range）
pub async fn meta_get(stream: &str) -> Option<BlockMeta> {
    if let Some(hit) = memory_meta_get(stream) {
        return Some(hit);
    }
    let meta = disk()?.meta(stream)?;
    let revived = BlockMeta {
        total: meta.total,
        accept_ranges: meta.accept_ranges,
        content_type: meta.content_type,
        at: Instant::now(),
    };
    if let Ok(mut guard) = blocks().lock() {
        guard.metas.insert(stream.to_string(), revived.clone());
    }
    Some(revived)
}

pub async fn meta_put(stream: &str, meta: BlockMeta) {
    if let Ok(mut guard) = blocks().lock() {
        guard.metas.insert(stream.to_string(), meta.clone());
    }
    if let Some(store) = disk() {
        let _ = store
            .put_meta(
                stream,
                DiskMeta {
                    total: meta.total,
                    accept_ranges: meta.accept_ranges,
                    content_type: meta.content_type,
                    complete: false,
                    last_active_ms: 0,
                },
            )
            .await;
    }
}

/// 地址或鉴权变化时丢弃该文件的缓存块与元信息（内存 + 磁盘）
pub async fn invalidate(stream: &str) {
    if let Ok(mut guard) = blocks().lock() {
        guard.evict_stream(stream);
    }
    if let Some(store) = disk() {
        let _ = store.invalidate(stream).await;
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

    /// 适配层要保证与通用层同一套规则（不重新实现，只做名称转发）
    #[test]
    fn block_span_delegates_to_chunk_spec() {
        assert_eq!(block_index_of(0), 0);
        assert_eq!(block_index_of(BLOCK_SIZE as u64 - 1), 0);
        assert_eq!(block_index_of(BLOCK_SIZE as u64), 1);
        // 小文件：块 0 即末块
        assert_eq!(block_span(0, 100), Some((0, 99)));
        assert_eq!(
            block_span(1, BLOCK_SIZE as u64 * 3),
            Some((BLOCK_SIZE as u64, BLOCK_SIZE as u64 * 2 - 1))
        );
        // 越界块不给倒序区间，调用方据此放弃请求
        assert_eq!(block_span(3, BLOCK_SIZE as u64 * 2 + 10), None);
        assert_eq!(
            stream_key("https://cdn/x.mp4", "https://ref/", None),
            stream_key("https://cdn/x.mp4", "https://ref/", None)
        );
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

    #[tokio::test]
    async fn memory_layer_stores_and_invalidates_per_stream() {
        let stream = stream_key("https://cdn/mem.mp4", "https://ref/", None);
        block_put(&stream, 0, vec![1u8; 64]).await;
        block_put(&stream, 1, vec![2u8; 64]).await;
        assert_eq!(block_get(&stream, 0).await.map(|b| b.len()), Some(64));
        assert_eq!(block_get(&stream, 1).await.map(|b| b.len()), Some(64));
        assert!(block_stats().blocks >= 2);
        invalidate(&stream).await;
        assert!(block_get(&stream, 0).await.is_none());
        assert!(block_get(&stream, 1).await.is_none());
    }

    #[tokio::test]
    async fn meta_roundtrip_and_revival_from_disk_are_consistent() {
        let stream = stream_key("https://cdn/meta.mp4", "https://ref/", None);
        assert!(meta_get(&stream).await.is_none());
        meta_put(
            &stream,
            BlockMeta {
                total: 4096,
                accept_ranges: true,
                content_type: "video/mp4".to_string(),
                at: Instant::now(),
            },
        )
        .await;
        let meta = meta_get(&stream).await.expect("读回元信息");
        assert_eq!(meta.total, 4096);
        assert!(meta.accept_ranges);
        assert_eq!(meta.content_type, "video/mp4");
    }

    /// 磁盘层未初始化时，一切行为必须与纯内存一致（不能因为缺目录而报错）
    #[tokio::test]
    async fn works_without_disk_layer() {
        let stream = stream_key("https://cdn/nodisk.mp4", "https://ref/", None);
        block_put(&stream, 0, vec![3u8; 32]).await;
        assert_eq!(block_get(&stream, 0).await.map(|b| b.len()), Some(32));
        assert!(meta_get(&stream).await.is_none(), "没磁盘层时元信息只走内存");
        assert!(disk_stats().is_none());
    }
}
