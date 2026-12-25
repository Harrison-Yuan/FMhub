//! 磁盘分块缓存
//!
//! 内存块缓存一重启就没了；这一层把同一套「块」规范（见 [`crate::chunk`]）
//! 落到磁盘，于是得到三件实际好处：
//!
//! 1. 续看 / 换设备进程后仍然免回源（拖动进度条不再二次消耗流量）
//! 2. 「下载」= 把一个流的所有块写满 + 合并成文件，不需要另写一套 IO
//! 3. 崩溃 / 强杀之后，重启时扫描目录就能接着用（块是自校验的：下标 + 长度）
//!
//! 目录布局（`root` 由调用方决定，本 crate 不猜任何应用路径）：
//!
//! ```text
//! root/streams/<stream>/meta.json     总长度 / 是否支持 Range / 内容类型 / 完成标记
//! root/streams/<stream>/<index>.bin   单个数据块
//! ```
//!
//! 淘汰按「整条流」为粒度（LRU by 最近活动），避免留下半截无法播放的文件。
//!
//! 三条必须成立的不变式（本文件围绕它们设计）：
//!
//! - **元信息是唯一真相**：没有（或读不出）meta.json 的目录视为损坏，整条删掉。
//!   绝不凭空造一份 `total=0` / `content_type=""` 的元信息继续登记 —— 那种条目
//!   会丢掉 Range 支持、内容类型与完整标记，而且之后再也纠不回来（宁缺不残）。
//! - **字节账本记实际长度**：`blocks` 是「块下标 → 该块真实字节数」，末块可能短于
//!   `block_size`；所有加减都走这同一份账，配额、stats、LRU 才不会随短块漂移。
//! - **总配额是硬约束**：`max_bytes` 与 `max_per_stream` 都在写入**之前**检查；
//!   放不下时先按最近活动淘汰其它流，淘汰完仍放不下就拒写。淘汰的 IO 全在锁外。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::chunk::ChunkSpec;

/// meta.json 回写的节流窗口（毫秒）：读命中只改内存，超过这个窗口才补写文件
const META_PERSIST_MS: u64 = 30_000;

/// 一条流的元信息（持久化在 meta.json）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamMeta {
    /// 文件总字节数；0 表示还不知道
    pub total: u64,
    pub accept_ranges: bool,
    pub content_type: String,
    /// 所有块都在 → 可以直接合并成完整文件
    #[serde(default)]
    pub complete: bool,
    /// 最近一次写入/读取的挂钟毫秒（跨进程也能排 LRU）
    pub last_active_ms: u64,
}

impl StreamMeta {
    pub fn new(total: u64, accept_ranges: bool, content_type: impl Into<String>) -> Self {
        StreamMeta {
            total,
            accept_ranges,
            content_type: content_type.into(),
            complete: false,
            last_active_ms: 0,
        }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    meta: StreamMeta,
    /// 块下标 → 该块**实际**落盘字节数（末块可能短），字节账本的唯一来源
    blocks: HashMap<usize, u64>,
    /// 本流占用字节（= `blocks` 各值之和，缓存起来免得每次求和）
    bytes: u64,
    /// 上次写 meta.json 时落盘的内容；`None` 表示这条流还没有元信息文件
    persisted: Option<StreamMeta>,
    /// 上次写 meta.json 的挂钟毫秒（节流用）
    persisted_ms: u64,
}

impl Entry {
    fn new(meta: StreamMeta) -> Self {
        Entry {
            meta,
            blocks: HashMap::new(),
            bytes: 0,
            persisted: None,
            persisted_ms: 0,
        }
    }

    /// 扫描重建：`disk` 是刚从 meta.json 读到的内容，即「磁盘现状」
    fn from_disk(disk: StreamMeta) -> Self {
        let mut entry = Entry::new(disk.clone());
        entry.meta = disk.clone();
        entry.persisted = Some(disk);
        entry.persisted_ms = now_ms();
        entry
    }

    /// 该不该把内存里的元信息再写回文件。
    ///
    /// 没有元信息文件（调用方没 `put_meta`）就**不造文件**：那种条目的
    /// accept_ranges / content_type 全是猜的。其余情况要求「状态变了」
    /// （`last_active_ms` 的漂移不算，否则每命中一块都要落盘，节流形同虚设）
    /// 或者「距上次持久化超过窗口」，两个条件都不满足就只改内存。
    fn needs_persist(&self, at_ms: u64) -> bool {
        let Some(prev) = &self.persisted else {
            return false;
        };
        let changed = prev.total != self.meta.total
            || prev.accept_ranges != self.meta.accept_ranges
            || prev.content_type != self.meta.content_type
            || prev.complete != self.meta.complete;
        changed || at_ms.saturating_sub(self.persisted_ms) >= META_PERSIST_MS
    }
}

/// 磁盘层配置
#[derive(Debug, Clone)]
pub struct DiskConfig {
    /// 缓存根目录
    pub root: PathBuf,
    /// 磁盘配额（字节）；超出时按整条流 LRU 淘汰
    pub max_bytes: u64,
    /// 单条流最多占多少字节（防止一部 4K 片把别的节目全挤掉）
    pub max_per_stream: u64,
}

impl DiskConfig {
    pub fn new(root: impl Into<PathBuf>, max_bytes: u64) -> Self {
        let max_bytes = max_bytes.max(1);
        DiskConfig {
            root: root.into(),
            max_bytes,
            max_per_stream: max_bytes / 4,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskStats {
    pub bytes: u64,
    pub blocks: usize,
    pub streams: usize,
    pub complete_streams: usize,
    pub hits: u64,
    pub misses: u64,
}

/// 读一块的结果：命中 / 未命中 / 该流已不完整（需要重新对齐元信息）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockHit {
    Data(Vec<u8>),
    Miss,
    UnknownStream,
}

pub struct DiskStore {
    config: DiskConfig,
    spec: ChunkSpec,
    inner: Mutex<Index>,
}

#[derive(Default)]
struct Index {
    entries: HashMap<String, Entry>,
    total_bytes: u64,
    hits: u64,
    misses: u64,
}

impl Index {
    /// 记下一个块。同下标覆盖时按真实长度调整，全局与该流的字节数永远等于
    /// `blocks` 里的值之和 —— 短末块不会让账本越漂越歪。
    fn admit_block(&mut self, stream: &str, index: usize, bytes: u64) {
        let entry = self
            .entries
            .entry(stream.to_string())
            .or_insert_with(|| Entry::new(StreamMeta::new(0, true, String::new())));
        let previous = entry.blocks.insert(index, bytes).unwrap_or(0);
        entry.bytes = entry.bytes.saturating_sub(previous).saturating_add(bytes);
        self.total_bytes = self
            .total_bytes
            .saturating_sub(previous)
            .saturating_add(bytes);
    }

    /// 撤掉一个块的账（文件没了 / 判定损坏），返回释放的字节数
    fn drop_block(&mut self, stream: &str, index: usize) -> u64 {
        let Some(entry) = self.entries.get_mut(stream) else {
            return 0;
        };
        let Some(bytes) = entry.blocks.remove(&index) else {
            return 0;
        };
        entry.bytes = entry.bytes.saturating_sub(bytes);
        self.total_bytes = self.total_bytes.saturating_sub(bytes);
        bytes
    }

    fn held(&self, stream: &str) -> u64 {
        self.entries.get(stream).map(|entry| entry.bytes).unwrap_or(0)
    }
}

impl DiskStore {
    /// 打开（或初始化）磁盘缓存，并扫描已有内容建立索引。
    /// 目录不存在会创建；扫描时逐条自愈：元信息缺失的流整条删除，尺寸对不上的块删掉，
    /// 任何一步都不让整份缓存失效。
    pub async fn open(config: DiskConfig, spec: ChunkSpec) -> io::Result<Self> {
        let streams = config.root.join("streams");
        tokio::fs::create_dir_all(&streams).await?;
        let store = DiskStore {
            config,
            spec,
            inner: Mutex::new(Index::default()),
        };
        store.scan().await?;
        Ok(store)
    }

    pub fn config(&self) -> &DiskConfig {
        &self.config
    }

    pub fn spec(&self) -> &ChunkSpec {
        &self.spec
    }

    /// 取索引锁。`PoisonError` 不能直接用 `?` 转成 `io::Error`，这里统一翻译一次。
    fn lock_index(&self) -> io::Result<MutexGuard<'_, Index>> {
        self.inner
            .lock()
            .map_err(|error| io::Error::other(format!("缓存索引锁被毒化：{error}")))
    }

    fn stream_dir(&self, stream: &str) -> PathBuf {
        self.config.root.join("streams").join(stream)
    }

    fn block_path(&self, stream: &str, index: usize) -> PathBuf {
        self.stream_dir(stream).join(format!("{index}.bin"))
    }

    fn meta_path(&self, stream: &str) -> PathBuf {
        self.stream_dir(stream).join("meta.json")
    }

    async fn scan(&self) -> io::Result<()> {
        let mut dirs = tokio::fs::read_dir(self.config.root.join("streams")).await?;
        while let Some(dir) = dirs.next_entry().await? {
            let name = dir.file_name().to_string_lossy().to_string();
            if !dir.path().is_dir() {
                continue;
            }
            // 降级语义（有意为之的「宁缺不残」）：元信息读不出来，这条流就无法校验，
            // 同目录的 .bin 一律随目录清掉。以前这里是「照旧登记块 + 造一个
            // total=0 的 StreamMeta」，结果 content_type / accept_ranges / complete
            // 全丢、还自认为可用，且重启后再没有纠正的机会。
            let Ok(meta) = read_meta(&self.meta_path(&name)).await else {
                let _ = tokio::fs::remove_dir_all(dir.path()).await;
                continue;
            };
            let mut found = Vec::<(usize, PathBuf)>::new();
            let mut files = tokio::fs::read_dir(dir.path()).await?;
            while let Some(file) = files.next_entry().await? {
                let text = file.file_name().to_string_lossy().to_string();
                if let Some(stem) = text.strip_suffix(".bin") {
                    if let Ok(index) = stem.parse::<usize>() {
                        found.push((index, file.path()));
                    }
                }
            }
            let mut admitted = Vec::<(usize, u64)>::new();
            for (index, path) in found {
                let Ok(size) = tokio::fs::metadata(&path).await else {
                    continue;
                };
                match self.expected_size(&meta, index, size.len()) {
                    Some(bytes) => admitted.push((index, bytes)),
                    None => {
                        // 尺寸与块规范对不上 = 半截写入，删掉让它重新回源
                        let _ = tokio::fs::remove_file(&path).await;
                    }
                }
            }
            let mut entry = Entry::from_disk(meta);
            for (index, bytes) in admitted {
                if entry.blocks.insert(index, bytes).is_some() {
                    continue;
                }
                entry.bytes += bytes;
            }
            // complete 只能由磁盘现状背书：总长度未知谈不上完整（末块可能只写了一半），
            // 已知长度但块不齐也一样。收回标记后 meta.json 会在下次读命中时被纠正。
            let full = entry.meta.total > 0
                && entry.blocks.len() >= self.spec.count(entry.meta.total);
            if entry.meta.complete && !full {
                entry.meta.complete = false;
            }
            let mut guard = self.lock_index()?;
            guard.total_bytes = guard.total_bytes.saturating_add(entry.bytes);
            guard.entries.insert(name, entry);
        }
        Ok(())
    }

    /// 校验落盘块的尺寸是否与该流的块规范一致，返回可信的字节数
    fn expected_size(&self, meta: &StreamMeta, index: usize, bytes: u64) -> Option<u64> {
        if bytes == 0 {
            return None;
        }
        if meta.total > 0 {
            // 已知总长度：下标越界（上游换了更短的文件）时 span 给不出区间，直接算损坏；
            // 否则末块按总长度截断、中间块必须整块。
            let (start, end) = self.spec.span(index, meta.total)?;
            return (bytes == end - start + 1).then_some(bytes);
        }
        // 总长度未知（先探不到长度、边下边写）：末块天然可能只有一小截，
        // 只要 0 < bytes <= block_size 就认。判损坏删掉会让「下到一半」的流
        // 每次重启都前功尽弃；代价是这条流不能自称完整，登记时收回 complete。
        (bytes <= self.spec.block_size).then_some(bytes)
    }

    /// 写入元信息（长度 / Range 支持 / 内容类型）。总长度变化意味着上游换了文件，
    /// 旧块一律作废；删除旧块与写文件这些 IO 都在索引锁之外做。
    pub async fn put_meta(&self, stream: &str, mut meta: StreamMeta) -> io::Result<()> {
        let at_ms = now_ms();
        meta.last_active_ms = meta.last_active_ms.max(at_ms);
        tokio::fs::create_dir_all(self.stream_dir(stream)).await?;
        let encoded = serde_json::to_vec_pretty(&meta)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        tokio::fs::write(self.meta_path(stream), encoded).await?;

        let dropped = {
            let mut guard = self.lock_index()?;
            let stale: Vec<usize> = guard
                .entries
                .get(stream)
                .map(|entry| {
                    if entry.meta.total != 0 && meta.total != 0 && entry.meta.total != meta.total {
                        // 总长度变了：整条流的旧块都不能再复用
                        return entry.blocks.keys().copied().collect();
                    }
                    if meta.total > 0 {
                        // 刚探到 / 变长后的总长度：落在文件之外的旧块也不能留
                        return entry
                            .blocks
                            .keys()
                            .copied()
                            .filter(|index| self.spec.span(*index, meta.total).is_none())
                            .collect();
                    }
                    Vec::new()
                })
                .unwrap_or_default();
            for index in &stale {
                guard.drop_block(stream, *index);
            }
            let entry = guard
                .entries
                .entry(stream.to_string())
                .or_insert_with(|| Entry::new(StreamMeta::new(0, true, String::new())));
            entry.meta = meta.clone();
            entry.persisted = Some(meta);
            entry.persisted_ms = at_ms;
            if !stale.is_empty() {
                // 块被清过，完整性由后续 put_block 重新盖章
                entry.meta.complete = false;
            }
            stale
        };
        for index in dropped {
            let _ = tokio::fs::remove_file(self.block_path(stream, index)).await;
        }
        Ok(())
    }

    pub fn meta(&self, stream: &str) -> Option<StreamMeta> {
        let guard = self.inner.lock().ok()?;
        guard.entries.get(stream).map(|entry| entry.meta.clone())
    }

    pub fn has_block(&self, stream: &str, index: usize) -> bool {
        let guard = match self.inner.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };
        guard
            .entries
            .get(stream)
            .is_some_and(|entry| entry.blocks.contains_key(&index))
    }

    /// 读取一块
    pub async fn get_block(&self, stream: &str, index: usize) -> io::Result<BlockHit> {
        {
            let mut guard = self.lock_index()?;
            let Some(entry) = guard.entries.get_mut(stream) else {
                guard.misses += 1;
                return Ok(BlockHit::UnknownStream);
            };
            if !entry.blocks.contains_key(&index) {
                guard.misses += 1;
                return Ok(BlockHit::Miss);
            }
        }
        match tokio::fs::read(self.block_path(stream, index)).await {
            Ok(bytes) => {
                // 命中同样是「最近活动」，否则一条只看不写的流会被误当成冷数据淘汰
                let pending = {
                    let mut guard = self.lock_index()?;
                    guard.hits += 1;
                    self.mark_active(&mut guard, stream)
                };
                write_meta_throttled(pending).await?;
                Ok(BlockHit::Data(bytes))
            }
            Err(_) => {
                // 索引说有、磁盘上没有（外部删了文件、崩溃时没落盘）：
                // 清掉这一条并按**账本里的真实长度**回滚，下次自然回源
                let pending = {
                    let mut guard = self.lock_index()?;
                    guard.misses += 1;
                    guard.drop_block(stream, index);
                    self.revoke_complete(&mut guard, stream);
                    // 完整性刚被收回，属于状态变化：借这次读取把纠正后的 meta.json 写回去
                    self.mark_active(&mut guard, stream)
                };
                write_meta_throttled(pending).await?;
                Ok(BlockHit::Miss)
            }
        }
    }

    /// 写入一块。返回 `false` 表示没写：空数据、该块已存在、超单条流上限，
    /// 或按 LRU 淘汰完其它流仍放不下总配额。
    ///
    /// 契约：调用方应先 `put_meta`。没有元信息的流只有内存索引，也不会生成
    /// meta.json，重启后会在扫描阶段被当作损坏目录清掉。
    pub async fn put_block(&self, stream: &str, index: usize, bytes: &[u8]) -> io::Result<bool> {
        if bytes.is_empty() {
            return Ok(false);
        }
        let len = bytes.len() as u64;
        {
            let guard = self.lock_index()?;
            if guard
                .entries
                .get(stream)
                .is_some_and(|entry| entry.blocks.contains_key(&index))
            {
                return Ok(false);
            }
            if guard.held(stream).saturating_add(len) > self.config.max_per_stream {
                return Ok(false);
            }
        }
        if !self.make_room(stream, len).await? {
            return Ok(false);
        }
        let dir = self.stream_dir(stream);
        tokio::fs::create_dir_all(&dir).await?;
        // 先写数据再更索引，中途崩掉最多是「有文件没索引」，扫描时会补回来
        tokio::fs::write(self.block_path(stream, index), bytes).await?;
        let pending = {
            let mut guard = self.lock_index()?;
            guard.admit_block(stream, index, len);
            if let Some(entry) = guard.entries.get_mut(stream) {
                // 只有总长度已知才谈得上「齐了」
                if entry.meta.total > 0
                    && entry.blocks.len() >= self.spec.count(entry.meta.total)
                {
                    entry.meta.complete = true;
                }
            }
            self.mark_active(&mut guard, stream)
        };
        write_meta_throttled(pending).await?;
        Ok(true)
    }

    /// 总配额预检：先按「最近活动」淘汰**其它**流腾地方（LRU 判定在锁内、
    /// 删除的 IO 在锁外，复用 [`DiskStore::invalidate`]）。返回 `false`
    /// 表示即使腾也放不下（单块就超总配额，或这条流本身已经撑满），调用方别写。
    async fn make_room(&self, stream: &str, need: u64) -> io::Result<bool> {
        loop {
            let (fits, victim) = {
                let guard = self.lock_index()?;
                if guard.held(stream).saturating_add(need) > self.config.max_bytes {
                    // 光这条流加上这块就撑破总配额：别去动其它流，直接拒
                    (false, None)
                } else if guard.total_bytes.saturating_add(need) <= self.config.max_bytes {
                    (true, None)
                } else {
                    let victim = guard
                        .entries
                        .iter()
                        .filter(|(name, _)| name.as_str() != stream)
                        .min_by_key(|(_, entry)| entry.meta.last_active_ms)
                        .map(|(name, _)| name.clone());
                    (false, victim)
                }
            };
            if fits {
                return Ok(true);
            }
            let Some(victim) = victim else {
                return Ok(false);
            };
            self.invalidate(&victim).await?;
        }
    }

    /// 标记一条流已完整（下载完成时调用）；元信息属于状态变化，立即落盘
    pub async fn mark_complete(&self, stream: &str) -> io::Result<()> {
        let pending = {
            let mut guard = self.lock_index()?;
            let Some(entry) = guard.entries.get_mut(stream) else {
                return Ok(());
            };
            entry.meta.complete = true;
            let at = now_ms();
            entry.meta.last_active_ms = entry.meta.last_active_ms.max(at);
            let encoded = serde_json::to_vec_pretty(&entry.meta)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            entry.persisted = Some(entry.meta.clone());
            entry.persisted_ms = at;
            (self.meta_path(stream), encoded)
        };
        let (path, encoded) = pending;
        tokio::fs::write(path, encoded).await
    }

    /// 已覆盖的块数与需要的块数（总长度未知时 needed = 0）
    pub fn coverage(&self, stream: &str) -> (usize, usize) {
        let guard = match self.inner.lock() {
            Ok(guard) => guard,
            Err(_) => return (0, 0),
        };
        let Some(entry) = guard.entries.get(stream) else {
            return (0, 0);
        };
        (entry.blocks.len(), self.spec.count(entry.meta.total))
    }

    /// 丢弃一条流（地址或鉴权变化、文件被替换、被 LRU 淘汰）
    pub async fn invalidate(&self, stream: &str) -> io::Result<()> {
        let removed = {
            let mut guard = self.lock_index()?;
            guard.entries.remove(stream)
        };
        if let Some(entry) = removed {
            let mut guard = self.lock_index()?;
            guard.total_bytes = guard.total_bytes.saturating_sub(entry.bytes);
        }
        let dir = self.stream_dir(stream);
        if tokio::fs::try_exists(&dir).await.unwrap_or(false) {
            tokio::fs::remove_dir_all(&dir).await?;
        }
        Ok(())
    }

    /// 把一条流合并成完整文件（要求已覆盖全部块）。
    /// 任何一步失败都会删掉半成品，绝不留「长度不对但看着像下载完了」的文件。
    pub async fn export(&self, stream: &str, target: &Path) -> io::Result<u64> {
        let (total, needed, have) = {
            let guard = self.lock_index()?;
            let entry = guard
                .entries
                .get(stream)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "缓存里没有这条流"))?;
            (entry.meta.total, self.spec.count(entry.meta.total), entry.blocks.len())
        };
        if total == 0 || needed == 0 || have < needed {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("块不完整：{have}/{needed}"),
            ));
        }
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        match self.merge(stream, target, needed, total).await {
            Ok(written) => Ok(written),
            Err(error) => {
                let _ = tokio::fs::remove_file(target).await;
                Err(error)
            }
        }
    }

    async fn merge(
        &self,
        stream: &str,
        target: &Path,
        needed: usize,
        total: u64,
    ) -> io::Result<u64> {
        use tokio::io::AsyncWriteExt;
        let mut out = tokio::fs::File::create(target).await?;
        let mut written = 0u64;
        for index in 0..needed {
            let path = self.block_path(stream, index);
            let bytes = match tokio::fs::read(&path).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    // 磁盘与索引不一致：顺手把这一块的账退掉，别让整个缓存的字节账漂移
                    let mut guard = self.lock_index()?;
                    guard.drop_block(stream, index);
                    self.revoke_complete(&mut guard, stream);
                    return Err(error);
                }
            };
            out.write_all(&bytes).await?;
            written += bytes.len() as u64;
        }
        out.flush().await?;
        if written != total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("合并结果 {written} 字节，期望 {total} 字节"),
            ));
        }
        Ok(written)
    }

    /// 配额保护：按「最近活动」逐条淘汰整条流，返回被淘汰的流键
    pub async fn enforce_quota(&self) -> io::Result<Vec<String>> {
        let mut evicted = Vec::new();
        loop {
            let victim = {
                let guard = self.lock_index()?;
                if guard.total_bytes <= self.config.max_bytes || guard.entries.is_empty() {
                    break;
                }
                guard
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.meta.last_active_ms)
                    .map(|(stream, _)| stream.clone())
            };
            let Some(stream) = victim else { break };
            self.invalidate(&stream).await?;
            evicted.push(stream);
        }
        Ok(evicted)
    }

    /// 刷新一条流的「最近活动」。需要落盘时返回 `(meta.json 路径, 内容)`，
    /// 由调用方在锁外写；节流规则见 [`Entry::needs_persist`]。
    fn mark_active(&self, guard: &mut Index, stream: &str) -> Option<(PathBuf, Vec<u8>)> {
        let entry = guard.entries.get_mut(stream)?;
        let at = now_ms();
        entry.meta.last_active_ms = entry.meta.last_active_ms.max(at);
        if !entry.needs_persist(at) {
            return None;
        }
        let encoded = serde_json::to_vec_pretty(&entry.meta).ok()?;
        entry.persisted = Some(entry.meta.clone());
        entry.persisted_ms = at;
        Some((self.meta_path(stream), encoded))
    }

    /// 块被撤掉后收回「完整」标记：完整性只能由块集合背书，不能留在旧结论上。
    /// （盖章仍由 `put_block` 在补齐时做，这里只负责收回。）
    fn revoke_complete(&self, guard: &mut Index, stream: &str) {
        let Some(entry) = guard.entries.get_mut(stream) else {
            return;
        };
        let needed = self.spec.count(entry.meta.total);
        if entry.meta.complete && (entry.meta.total == 0 || entry.blocks.len() < needed) {
            entry.meta.complete = false;
        }
    }

    pub fn stats(&self) -> DiskStats {
        let Ok(guard) = self.inner.lock() else {
            return DiskStats::default();
        };
        DiskStats {
            bytes: guard.total_bytes,
            blocks: guard.entries.values().map(|entry| entry.blocks.len()).sum(),
            streams: guard.entries.len(),
            complete_streams: guard
                .entries
                .values()
                .filter(|entry| entry.meta.complete)
                .count(),
            hits: guard.hits,
            misses: guard.misses,
        }
    }
}

/// 把 `mark_active` 交回来的元信息写到磁盘（锁外执行）
async fn write_meta_throttled(pending: Option<(PathBuf, Vec<u8>)>) -> io::Result<()> {
    match pending {
        Some((path, encoded)) => tokio::fs::write(path, encoded).await,
        None => Ok(()),
    }
}

async fn read_meta(path: &Path) -> io::Result<StreamMeta> {
    let raw = tokio::fs::read(path).await?;
    serde_json::from_slice(&raw).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// 挂钟毫秒（只用于 LRU 排序与节流，不需要单调性）
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// 每个用例一个独立临时目录，避免共享状态互相污染
    fn temp_root(tag: &str) -> PathBuf {
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "fm-media-disk-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn block(index: usize, len: usize) -> Vec<u8> {
        (0..len).map(|at| ((index * 7 + at) % 251) as u8).collect()
    }

    /// LRU 用的是挂钟毫秒，测试要靠真实时间拉开「谁更冷」
    fn settle() {
        std::thread::sleep(Duration::from_millis(5));
    }

    /// 读磁盘上的 meta.json（绕开内存索引）
    async fn disk_meta(root: &Path, stream: &str) -> StreamMeta {
        let raw = tokio::fs::read(root.join("streams").join(stream).join("meta.json"))
            .await
            .expect("读 meta.json");
        serde_json::from_slice(&raw).expect("meta.json 应当可解析")
    }

    /// 块的实际长度（末块按总长度截断）
    fn span_len(spec: &ChunkSpec, index: usize, total: u64) -> usize {
        let (start, end) = spec.span(index, total).expect("块下标应在文件内");
        (end - start + 1) as usize
    }

    #[tokio::test]
    async fn roundtrips_blocks_and_stats() {
        let root = temp_root("roundtrip");
        let spec = ChunkSpec::default();
        let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("打开缓存");
        let total = spec.block_size as u64 * 2 + 100;
        store
            .put_meta("s1", StreamMeta::new(total, true, "video/mp4"))
            .await
            .expect("写元信息");
        assert_eq!(store.coverage("s1"), (0, 3));

        for index in 0..3 {
            assert!(store
                .put_block("s1", index, &block(index, span_len(&spec, index, total)))
                .await
                .unwrap());
        }
        assert_eq!(store.coverage("s1"), (3, 3));
        let hit = store.get_block("s1", 1).await.unwrap();
        match hit {
            BlockHit::Data(bytes) => assert_eq!(bytes, block(1, spec.block_size as usize)),
            other => panic!("应当命中，实际 {other:?}"),
        }
        assert_eq!(store.get_block("s1", 9).await.unwrap(), BlockHit::Miss);
        assert_eq!(store.get_block("nope", 0).await.unwrap(), BlockHit::UnknownStream);
        let stats = store.stats();
        assert_eq!(stats.streams, 1);
        assert_eq!(stats.blocks, 3);
        assert_eq!(stats.bytes, total, "字节账必须等于文件总长度");
        assert!(stats.complete_streams == 1, "补齐后应标记完整");
        assert!(stats.hits > 0 && stats.misses > 0);

        // 合并成文件后长度必须与总长度一致
        let target = root.join("out.mp4");
        let written = store.export("s1", &target).await.expect("合并");
        assert_eq!(written, total);
        assert_eq!(tokio::fs::metadata(&target).await.unwrap().len(), total);

        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn rebuilds_index_after_reopen() {
        let root = temp_root("reopen");
        let spec = ChunkSpec::default();
        let total = spec.block_size as u64 * 3;
        {
            let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
                .await
                .expect("首次打开");
            store
                .put_meta("s2", StreamMeta::new(total, true, "video/mp4"))
                .await
                .unwrap();
            for index in 0..2 {
                store.put_block("s2", index, &block(index, spec.block_size as usize)).await.unwrap();
            }
        }
        // 重新打开：块与元信息都应从磁盘恢复
        let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("二次打开");
        assert_eq!(store.coverage("s2"), (2, 3));
        assert_eq!(store.meta("s2").map(|meta| meta.total), Some(total));
        assert_eq!(store.stats().bytes, spec.block_size as u64 * 2);
        assert!(matches!(
            store.get_block("s2", 0).await.unwrap(),
            BlockHit::Data(_)
        ));
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn stale_meta_length_discards_old_blocks() {
        let root = temp_root("length");
        let spec = ChunkSpec::default();
        let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("打开缓存");
        store.put_meta("s3", StreamMeta::new(spec.block_size as u64 * 4, true, "video/mp4"))
            .await
            .unwrap();
        store.put_block("s3", 0, &block(0, spec.block_size as usize)).await.unwrap();
        assert_eq!(store.coverage("s3").0, 1);
        // 上游换了文件（总长度变化）：旧块不能再复用
        store
            .put_meta("s3", StreamMeta::new(spec.block_size as u64 * 8, true, "video/mp4"))
            .await
            .unwrap();
        assert_eq!(store.coverage("s3"), (0, 8));
        assert_eq!(store.stats().bytes, 0, "作废的块要把字节账一并退回");
        assert!(!tokio::fs::try_exists(store.block_path("s3", 0)).await.unwrap());
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn per_stream_and_total_limits_are_enforced() {
        let root = temp_root("quota");
        let spec = ChunkSpec::default();
        let mut config = DiskConfig::new(&root, spec.block_size as u64 * 6);
        config.max_per_stream = spec.block_size as u64 * 2;
        let store = DiskStore::open(config, spec).await.expect("打开缓存");
        for stream in ["a", "b", "c"] {
            store
                .put_meta(stream, StreamMeta::new(spec.block_size as u64 * 8, true, "video/mp4"))
                .await
                .unwrap();
            for index in 0..4 {
                // 单条流只允许两块
                let stored = store.put_block(stream, index, &block(index, spec.block_size as usize)).await.unwrap();
                assert_eq!(stored, index < 2);
            }
        }
        assert!(store.stats().bytes <= spec.block_size as u64 * 6);
        store.enforce_quota().await.unwrap();
        assert!(store.stats().bytes <= spec.block_size as u64 * 6);
        // 被淘汰的流应当整条消失，而不是留下半截
        let remaining = store.stats().streams;
        assert!(remaining <= 3 && remaining >= 1, "剩余 {remaining} 条流");
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn total_quota_evicts_other_streams_before_writing() {
        let spec = ChunkSpec::default();
        let bs = spec.block_size;
        let root = temp_root("total");
        // 单条流上限放到等于总配额，专门考察总配额这条路径
        let mut config = DiskConfig::new(&root, bs * 2);
        config.max_per_stream = bs * 2;
        let store = DiskStore::open(config, spec).await.expect("打开缓存");
        store.put_meta("cold", StreamMeta::new(bs * 8, true, "video/mp4")).await.unwrap();
        store.put_block("cold", 0, &block(0, bs as usize)).await.unwrap();
        settle();
        store.put_meta("warm", StreamMeta::new(bs * 8, true, "video/mp4")).await.unwrap();
        store.put_block("warm", 0, &block(0, bs as usize)).await.unwrap();
        assert_eq!(store.stats().bytes, bs * 2);
        settle();
        // 再写一块就超总配额：应淘汰更冷的 cold，而不是拒写，也不能超账
        assert!(store.put_block("warm", 1, &block(1, bs as usize)).await.unwrap());
        assert_eq!(store.stats().bytes, bs * 2, "淘汰后总占用必须回到配额内");
        assert!(store.meta("cold").is_none(), "被淘汰的流要整条从索引消失");
        assert!(!tokio::fs::try_exists(root.join("streams").join("cold")).await.unwrap(), "不能留半截目录");
        assert!(store.has_block("warm", 1));
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refuses_write_when_block_can_never_fit() {
        let bs = ChunkSpec::default().block_size;
        let root = temp_root("impossible");
        let spec = ChunkSpec::default();
        let mut config = DiskConfig::new(&root, bs / 2);
        // 单块就比总配额大（单条流上限放宽），必须拒写而不是先删掉别的流
        config.max_per_stream = bs * 4;
        let store = DiskStore::open(config, spec).await.expect("打开缓存");
        store.put_meta("keep", StreamMeta::new(bs * 4, true, "video/mp4")).await.unwrap();
        store.put_block("keep", 0, &vec![3u8; (bs / 4) as usize]).await.unwrap();
        let before = store.stats();
        assert!(!store.put_block("other", 0, &block(0, bs as usize)).await.unwrap());
        assert_eq!(store.stats().bytes, before.bytes, "放不下时不该改动已有内容");
        assert!(store.has_block("keep", 0), "更冷的流不该被白白淘汰");
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn byte_ledger_uses_real_block_sizes() {
        let root = temp_root("ledger");
        let spec = ChunkSpec::default();
        let bs = spec.block_size;
        let total = bs * 2 + 137;
        let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("打开缓存");
        store.put_meta("s7", StreamMeta::new(total, true, "video/mp4")).await.unwrap();
        for index in 0..3 {
            store.put_block("s7", index, &block(index, span_len(&spec, index, total))).await.unwrap();
        }
        assert_eq!(store.stats().bytes, total, "短末块要按实际长度入账");

        // 索引说有、文件被外部删掉：回滚的必须是该块的真实长度（137），不是整块
        tokio::fs::remove_file(store.block_path("s7", 2)).await.unwrap();
        assert_eq!(store.get_block("s7", 2).await.unwrap(), BlockHit::Miss);
        assert_eq!(store.stats().bytes, bs * 2);
        assert_eq!(store.coverage("s7"), (2, 3));
        assert_eq!(
            store.meta("s7").map(|meta| meta.complete),
            Some(false),
            "块不全就不能自称完整"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn refuses_oversized_and_truncated_blocks() {
        let root = temp_root("guards");
        let spec = ChunkSpec::default();
        let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("打开缓存");
        store.put_block("s4", 0, &[]).await.unwrap();
        assert_eq!(store.coverage("s4"), (0, 0));
        // 总长度已知时，尺寸不对的历史文件在扫描阶段会被删掉
        let dir = root.join("streams").join("s5");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        store
            .put_meta("s5", StreamMeta::new(spec.block_size as u64 * 2, true, "video/mp4"))
            .await
            .unwrap();
        tokio::fs::write(dir.join("0.bin"), vec![7u8; 123]).await.unwrap();
        drop(store);
        let reopened = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("重新打开");
        assert_eq!(reopened.coverage("s5"), (0, 2));
        assert!(!tokio::fs::try_exists(dir.join("0.bin")).await.unwrap());
        drop(reopened);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn scan_deletes_stream_without_readable_meta() {
        let root = temp_root("no-meta");
        let spec = ChunkSpec::default();
        let bs = spec.block_size as usize;
        {
            let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
                .await
                .expect("首次打开");
            store.put_meta("good", StreamMeta::new(spec.block_size * 2, true, "video/mp4")).await.unwrap();
            for index in 0..2 {
                store.put_block("good", index, &block(index, bs)).await.unwrap();
            }
        }
        // 两条坏流：一条 meta.json 是垃圾，一条干脆没有 meta.json，但都留着 .bin
        let garbage = root.join("streams").join("broken");
        tokio::fs::create_dir_all(&garbage).await.unwrap();
        tokio::fs::write(garbage.join("meta.json"), b"{ not json".as_slice()).await.unwrap();
        tokio::fs::write(garbage.join("0.bin"), vec![9u8; bs]).await.unwrap();
        let headless = root.join("streams").join("headless");
        tokio::fs::create_dir_all(&headless).await.unwrap();
        tokio::fs::write(headless.join("0.bin"), vec![9u8; bs]).await.unwrap();

        let reopened = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("重新打开");
        // 宁缺不残：坏流整条目录删掉，绝不登记成「total=0 但块还在」的假条目
        assert_eq!(reopened.meta("broken"), None);
        assert_eq!(reopened.meta("headless"), None);
        assert_eq!(reopened.coverage("broken"), (0, 0));
        assert!(!tokio::fs::try_exists(&garbage).await.unwrap());
        assert!(!tokio::fs::try_exists(&headless).await.unwrap());
        // 好流不受影响
        assert_eq!(reopened.coverage("good"), (2, 2));
        assert!(reopened.meta("good").is_some_and(|meta| meta.complete));
        assert_eq!(reopened.meta("good").map(|meta| meta.content_type).as_deref(), Some("video/mp4"));
        assert_eq!(reopened.stats().bytes, spec.block_size * 2);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn scan_keeps_short_tail_when_total_unknown() {
        let root = temp_root("tail");
        let spec = ChunkSpec::default();
        let bs = spec.block_size as usize;
        {
            let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
                .await
                .expect("首次打开");
            // 探不到长度就边下边写：末块只有一百来字节
            store.put_meta("live", StreamMeta::new(0, true, "video/mp4")).await.unwrap();
            store.put_block("live", 0, &block(0, bs)).await.unwrap();
            store.put_block("live", 1, &block(1, 137)).await.unwrap();
            assert!(!store.meta("live").unwrap().complete, "总长度未知不该自称完整");
        }
        let reopened = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("重新打开");
        // 短末块不再被判损坏删掉，续传游标得以保留
        assert_eq!(reopened.coverage("live"), (2, 0));
        assert!(reopened.has_block("live", 1));
        assert_eq!(reopened.stats().bytes, spec.block_size + 137);
        assert!(
            !reopened.meta("live").unwrap().complete,
            "未知总长度的流重启后仍不可信完整"
        );
        // 元信息（含内容类型）完好保留
        assert_eq!(reopened.meta("live").map(|meta| meta.content_type).as_deref(), Some("video/mp4"));
        assert!(matches!(
            reopened.get_block("live", 1).await.unwrap(),
            BlockHit::Data(bytes) if bytes.len() == 137
        ));
        drop(reopened);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn scan_revokes_complete_when_blocks_missing() {
        let root = temp_root("revoke");
        let spec = ChunkSpec::default();
        let bs = spec.block_size as usize;
        let total = spec.block_size * 3;
        let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("打开缓存");
        store.put_meta("lie", StreamMeta::new(total, true, "video/mp4")).await.unwrap();
        store.put_block("lie", 0, &block(0, bs)).await.unwrap();
        store.mark_complete("lie").await.unwrap();
        assert!(store.meta("lie").unwrap().complete);
        drop(store);

        // meta.json 说完整，磁盘上只有 1/3 的块：重启扫描必须以磁盘为准收回标记
        let reopened = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("重新打开");
        assert_eq!(reopened.coverage("lie"), (1, 3));
        assert!(!reopened.meta("lie").unwrap().complete);
        assert_eq!(reopened.stats().complete_streams, 0);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn read_hit_refreshes_activity_but_throttles_meta_write() {
        let root = temp_root("touch");
        let spec = ChunkSpec::default();
        let bs = spec.block_size as usize;
        let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("打开缓存");
        let total = spec.block_size * 2;
        store.put_meta("s8", StreamMeta::new(total, true, "video/mp4")).await.unwrap();
        store.put_block("s8", 0, &block(0, bs)).await.unwrap();
        settle();
        // 元信息刚落过盘（put_meta 写的），此后只有 last_active_ms 变化，不该再动文件
        let before = disk_meta(&root, "s8").await;
        let before_persisted = before.last_active_ms;
        settle();
        assert!(matches!(store.get_block("s8", 0).await.unwrap(), BlockHit::Data(_)));
        settle();
        assert!(matches!(store.get_block("s8", 0).await.unwrap(), BlockHit::Data(_)));

        let after = store.meta("s8").expect("内存里有元信息");
        assert!(
            after.last_active_ms > before_persisted,
            "命中要更新最近活动：{} -> {}",
            before_persisted,
            after.last_active_ms
        );
        let on_disk = disk_meta(&root, "s8").await;
        assert_eq!(
            on_disk.last_active_ms, before_persisted,
            "节流窗口内不能每命中一块就重写 meta.json"
        );
        // 但状态一变（标记完整）就得立刻落盘，否则重启后完整性判断丢失
        store.mark_complete("s8").await.unwrap();
        assert!(disk_meta(&root, "s8").await.complete);
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn meta_write_gate_needs_state_change_or_window() {
        let mut entry = Entry::new(StreamMeta::new(10, true, "video/mp4"));
        // 没有元信息文件就不造文件
        assert!(!entry.needs_persist(1_000));
        entry.persisted = Some(entry.meta.clone());
        entry.persisted_ms = 1_000;
        entry.meta.last_active_ms = 9_000;
        assert!(!entry.needs_persist(2_000), "只有活跃时间漂移不该落盘");
        assert!(!entry.needs_persist(1_000 + META_PERSIST_MS - 1));
        assert!(entry.needs_persist(1_000 + META_PERSIST_MS), "超过节流窗口要补写");
        entry.meta.complete = true;
        assert!(entry.needs_persist(2_100), "状态变化立刻落盘");
    }

    #[tokio::test]
    async fn export_requires_all_blocks_and_leaves_no_partial_file() {
        let root = temp_root("export");
        let spec = ChunkSpec::default();
        let bs = spec.block_size as usize;
        let total = spec.block_size * 3;
        let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("打开缓存");
        let stream_dir = root.join("streams").join("s9");
        tokio::fs::create_dir_all(&stream_dir).await.unwrap();
        store.put_meta("s9", StreamMeta::new(total, true, "video/mp4")).await.unwrap();
        store.put_block("s9", 0, &block(0, bs)).await.unwrap();
        store.put_block("s9", 1, &block(1, bs)).await.unwrap();

        // 块不全：报错，且连文件都不该创建
        let early = root.join("out/early.mp4");
        let error = store.export("s9", &early).await.expect_err("两块拼不出三段");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(!tokio::fs::try_exists(&early).await.unwrap());

        // 索引说有、文件却没了：合并中途失败同样不能留下半成品
        store.put_block("s9", 2, &block(2, span_len(&spec, 2, total))).await.unwrap();
        tokio::fs::remove_file(stream_dir.join("1.bin")).await.unwrap();
        let mid = root.join("mid.mp4");
        store.export("s9", &mid).await.expect_err("磁盘与索引不一致");
        assert!(!tokio::fs::try_exists(&mid).await.unwrap(), "失败不能留半成品文件");
        assert!(
            !store.has_block("s9", 1),
            "合并时发现文件没了，要把这一块从索引与字节账里退掉"
        );
        assert_eq!(store.stats().bytes, bs as u64 * 2);

        // 补齐后导出长度必须精确等于 meta.total
        assert!(store.put_block("s9", 1, &block(1, bs)).await.unwrap());
        store.mark_complete("s9").await.unwrap();
        let good = root.join("good.mp4");
        let written = store.export("s9", &good).await.expect("合并");
        assert_eq!(written, total);
        assert_eq!(tokio::fs::metadata(&good).await.unwrap().len(), total);
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn mark_complete_survives_reopen_and_enables_export() {
        let root = temp_root("complete");
        let spec = ChunkSpec::default();
        let bs = spec.block_size as usize;
        let total = spec.block_size + 100;
        {
            let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
                .await
                .expect("首次打开");
            store.put_meta("dl", StreamMeta::new(total, true, "video/mp4")).await.unwrap();
            store.put_block("dl", 0, &block(0, bs)).await.unwrap();
            store.put_block("dl", 1, &block(1, 100)).await.unwrap();
            // 块本来就齐，put_block 已自动盖章；这里再显式标记一次确认幂等
            store.mark_complete("dl").await.unwrap();
        }
        let reopened = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("重新打开");
        assert!(reopened.meta("dl").unwrap().complete, "完成标记要能从磁盘恢复");
        assert_eq!(reopened.stats().complete_streams, 1);
        let target = root.join("dl.mp4");
        assert_eq!(reopened.export("dl", &target).await.unwrap(), total);
        drop(reopened);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn unknown_stream_never_gets_a_fabricated_meta_file() {
        let root = temp_root("headless-write");
        let spec = ChunkSpec::default();
        let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("打开缓存");
        // 没 put_meta 就直接写块：内存里可以有索引，但不能凭空生成 meta.json
        assert!(store.put_block("orphan", 0, &block(0, spec.block_size as usize)).await.unwrap());
        let meta_file = root.join("streams").join("orphan").join("meta.json");
        assert!(!tokio::fs::try_exists(&meta_file).await.unwrap());
        // 且总长度未知时不会自称完整
        assert!(!store.meta("orphan").unwrap().complete);
        drop(store);
        // 重启后这种无元信息的流按损坏清掉（见 scan）
        let reopened = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec)
            .await
            .expect("重新打开");
        assert_eq!(reopened.coverage("orphan"), (0, 0));
        drop(reopened);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 本项目要把 DiskStore 放进 `tauri::async_runtime::spawn`，而 `#[tokio::test]`
    /// 默认是 current_thread 运行时、不会检查 future 是否 `Send`。
    /// 这里做编译期断言：整条调用链的 future 必须 `Send`（索引锁不能跨 `.await` 持有）。
    #[test]
    fn futures_are_send() {
        fn assert_send<T: Send>() {}
        fn assert_send_future<T>(_: T)
        where
            T: std::future::Future + Send + 'static,
        {
        }
        assert_send::<DiskStore>();
        assert_send::<StreamMeta>();
        assert_send::<DiskConfig>();
        assert_send::<BlockHit>();

        let root = temp_root("send");
        let spec = ChunkSpec::default();
        let boxed_root = root.clone();
        let probe = async move {
            let store = DiskStore::open(DiskConfig::new(&root, 10 << 20), spec).await?;
            store
                .put_meta("s", StreamMeta::new(spec.block_size * 2, true, "video/mp4"))
                .await?;
            store.put_block("s", 0, b"head").await?;
            store.get_block("s", 0).await?;
            store.has_block("s", 0);
            store.mark_complete("s").await?;
            let target = store.config().root.join("s.mp4");
            let _ = store.export("s", &target).await;
            store.enforce_quota().await?;
            store.invalidate("s").await?;
            Ok::<(), io::Error>(())
        };
        assert_send_future(probe);
        // 装箱成 `dyn Future + Send` 才是真正会被 spawn 用的形态，这一步过不了就说明有锁跨 await
        let _boxed: Box<dyn std::future::Future<Output = ()> + Send + 'static> =
            Box::new(async move {
                let store = DiskStore::open(DiskConfig::new(boxed_root, 10 << 20), spec).await.unwrap();
                let _ = store.get_block("s", 0).await;
            });
        // 这两个 future 只参与类型检查、从不被轮询，所以不会真的创建目录
    }
}
