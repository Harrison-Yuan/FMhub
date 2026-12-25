//! 离线下载：把 `fm_media::download` 的队列状态机接到本项目的 HTTP 与磁盘缓存
//!
//! 分层原则（也是「下一个项目能不能整块搬走」的关键）：
//!
//! | 内容 | 位置 | 说明 |
//! | --- | --- | --- |
//! | 队列、槽位、退避、续传游标、进度口径 | `fm_media::download` | 纯逻辑，无 IO，可单测 |
//! | 取字节、落盘 | 本文件的 [`Fetcher`] / [`BlockSink`] 实现 | 唯一的胶水层 |
//! | 参数校验、命令、事件广播 | 本文件底部的 `#[tauri::command]` | 换框架只改这里 |
//!
//! 落盘复用代理自己的分块磁盘缓存（[`cache::disk`]），所以「先下载再看」和
//! 「边看边缓存」命中**同一批块**：下完的剧集播放时零回源，看过的剧集下载时
//! 已落盘的块也不会再拉一遍。
//!
//! 驱动循环刻意做到「锁内只做状态机、IO 全在锁外」：一次网络往返可能上秒，
//! 若攥在队列锁里，暂停 / 取消 / 刷新进度就得等那一块下完才有反应。

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use reqwest::Method;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration};

use fm_media::chunk::{stream_key, ChunkSpec};
use fm_media::disk::{DiskStats, DiskStore, StreamMeta};
use fm_media::download::{
    self, BlockSink, DownloadQueue, Fetcher, Pump, PumpStep, QueueConfig, TaskSpec, TaskView,
};
use fm_media::mono_now;

use fm_core::m3u8;
use fm_core::net::is_forbidden_target;

use super::{cache, decode_extra_headers, origin_of, response_header, send_media_request};

/// 同时下几集。拉整片是带宽大户，默认一集一集来，别把正在播的那路挤兑了
const MAX_ACTIVE: usize = 1;
/// 前端监听的事件名
const EVENT: &str = "download-update";

// ── 全局状态 ──────────────────────────────────────────────────────────────────

fn queue() -> &'static Mutex<DownloadQueue> {
    static QUEUE: OnceLock<Mutex<DownloadQueue>> = OnceLock::new();
    QUEUE.get_or_init(|| {
        Mutex::new(DownloadQueue::new(QueueConfig {
            max_active: MAX_ACTIVE,
            ..QueueConfig::default()
        }))
    })
}

/// 驱动循环是否已经在跑。多次 enqueue 只该有一个循环，否则槽位控制就形同虚设
fn driving() -> &'static AtomicBool {
    static FLAG: OnceLock<AtomicBool> = OnceLock::new();
    FLAG.get_or_init(|| AtomicBool::new(false))
}

/// 任务 id：进程内唯一即可（队列不跨重启，重启后靠磁盘上已有的块续传）
fn next_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!("dl-{}", SEQ.fetch_add(1, Ordering::Relaxed))
}

// ── 取数接缝 ──────────────────────────────────────────────────────────────────

/// 复用代理的 [`send_media_request`]：于是 Referer 策略学习、TLS 兜底、
/// SSRF 门控与播放走的是同一套口径，不会出现「能播不能下」的怪异差异
struct HttpFetcher;

/// 下载只接受可分段的 http(s) 直链
fn guard(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("播放地址为空".to_string());
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("只支持下载 http(s) 直链".to_string());
    }
    if m3u8::looks_like_m3u8(url) {
        return Err("这是 HLS 播放列表，下载请先切到具体清晰度".to_string());
    }
    if is_forbidden_target(url) {
        return Err("目标地址指向内网，已拒绝".to_string());
    }
    Ok(())
}

fn extra_headers(hdr: Option<&str>) -> Vec<(String, String)> {
    hdr.map(decode_extra_headers).unwrap_or_default()
}

impl Fetcher for HttpFetcher {
    fn head<'a>(
        &'a mut self,
        url: &'a str,
        referer: &'a str,
        hdr: Option<&'a str>,
    ) -> impl Future<Output = Result<StreamMeta, String>> + Send + 'a {
        async move {
            guard(url)?;
            let extra = extra_headers(hdr);
            // 用 `bytes=0-0` 探长度，而不是 HEAD：不少 CDN 直接拒 HEAD，
            // 却老老实实回 206 + Content-Range，代价只有一个字节
            let resp = send_media_request(
                Method::GET,
                url,
                referer,
                &extra,
                Some("bytes=0-0"),
                None,
            )
            .await
            .map_err(|error| error.message())?;
            let status = resp.status().as_u16();
            if status == 200 {
                // 上游把 Range 忽略了：按块续传无从谈起，硬下会把整片塞进一个块
                return Err("上游不支持分段请求，无法断点下载".to_string());
            }
            if status != 206 {
                return Err(format!("上游返回 {status}"));
            }
            let total = response_header(&resp, "content-range")
                .and_then(|value| fm_media::chunk::parse_total_size(Some(&value)))
                .unwrap_or(0);
            Ok(StreamMeta::new(
                total,
                true,
                response_header(&resp, "content-type").unwrap_or_default(),
            ))
        }
    }

    fn get_range<'a>(
        &'a mut self,
        url: &'a str,
        referer: &'a str,
        hdr: Option<&'a str>,
        start: u64,
        end: u64,
    ) -> impl Future<Output = Result<Vec<u8>, String>> + Send + 'a {
        async move {
            guard(url)?;
            let extra = extra_headers(hdr);
            let range = format!("bytes={start}-{end}");
            let resp =
                send_media_request(Method::GET, url, referer, &extra, Some(&range), None)
                    .await
                    .map_err(|error| error.message())?;
            let status = resp.status().as_u16();
            if status != 206 {
                return Err(format!("上游返回 {status}（分段请求未生效）"));
            }
            let bytes = resp.bytes().await.map_err(|error| error.to_string())?;
            Ok(bytes.to_vec())
        }
    }
}

// ── 落盘接缝 ──────────────────────────────────────────────────────────────────

struct DiskSink {
    store: Arc<DiskStore>,
}

impl BlockSink for DiskSink {
    fn spec(&self) -> ChunkSpec {
        *self.store.spec()
    }

    fn put_meta<'a>(
        &'a mut self,
        stream: &'a str,
        meta: StreamMeta,
    ) -> impl Future<Output = Result<(), String>> + Send + 'a {
        async move { self.store.put_meta(stream, meta).await.map_err(|e| e.to_string()) }
    }

    fn has_block<'a>(
        &'a mut self,
        stream: &'a str,
        index: usize,
    ) -> impl Future<Output = bool> + Send + 'a {
        async move { self.store.has_block(stream, index) }
    }

    fn put_block<'a>(
        &'a mut self,
        stream: &'a str,
        index: usize,
        bytes: &'a [u8],
    ) -> impl Future<Output = Result<(), String>> + Send + 'a {
        async move {
            match self.store.put_block(stream, index, bytes).await {
                Ok(true) => Ok(()),
                // `false` 是 DiskStore 的「腾不出地方」信号（单条流装满 / 总配额不够）。
                // 必须当成失败：否则驱动会以为这块已经有了，最后谎报「下载完成」
                Ok(false) => Err("磁盘缓存配额已满，先删几部已下载的剧集".to_string()),
                Err(error) => Err(error.to_string()),
            }
        }
    }

    fn mark_complete<'a>(
        &'a mut self,
        stream: &'a str,
    ) -> impl Future<Output = Result<(), String>> + Send + 'a {
        async move {
            self.store
                .mark_complete(stream)
                .await
                .map_err(|error| error.to_string())
        }
    }
}

// ── 快照与广播 ────────────────────────────────────────────────────────────────

/// 一次给全前端：任务列表 + 汇总 + 磁盘占用（面板只要一个订阅就能画完）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub tasks: Vec<TaskView>,
    pub summary: download::QueueSummary,
    pub disk_enabled: bool,
    pub disk: Option<DiskStats>,
}

async fn snapshot() -> Snapshot {
    let at = mono_now();
    let guard = queue().lock().await;
    Snapshot {
        tasks: guard.view(at),
        summary: guard.summary(),
        disk_enabled: cache::disk_enabled(),
        disk: cache::disk_stats(),
    }
}

async fn publish(app: &AppHandle) {
    let payload = snapshot().await;
    let _ = app.emit(EVENT, &payload);
}

// ── 驱动循环 ──────────────────────────────────────────────────────────────────

/// 叫醒驱动循环；已经在跑就直接返回
fn kick(app: AppHandle) {
    if driving().swap(true, Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        driver(app).await;
    });
}

async fn claim() -> Option<(Pump, Arc<DiskStore>)> {
    // 没有磁盘层就没有下载：内存缓存装不下一整集，重启也会全丢
    let store = cache::disk()?;
    let mut queue = queue().lock().await;
    let at = mono_now();
    let id = queue.next_startable(at)?.spec.id.clone();
    if !queue.begin(&id, at) {
        return None;
    }
    let task = queue.get(&id).cloned()?;
    Some((Pump::new(&task, *store.spec()), store))
}

async fn running(id: &str) -> bool {
    queue().lock().await.is_running(id)
}

/// 把游标写回队列（锁内只做这一件事，微秒级）
async fn tally(pump: &Pump) {
    let at = mono_now();
    let (index, done, total) = (pump.index, pump.done_bytes(), pump.total);
    queue().lock().await.set_progress(&pump.id, index, done, total, at);
}

async fn finish(pump: &Pump) {
    let at = mono_now();
    let (index, done, total) = (pump.index, pump.done_bytes(), pump.total);
    let mut queue = queue().lock().await;
    queue.set_progress(&pump.id, index, done, total, at);
    queue.complete(&pump.id, at);
}

/// 记一次失败（含退避），并按队列给出的时刻把自己再叫醒一次
async fn give_up(app: &AppHandle, id: &str, error: String) {
    let retry_at = {
        let at = mono_now();
        let mut queue = queue().lock().await;
        queue.fail(id, error, at);
        queue.get(id).and_then(|task| task.retry_at)
    };
    let Some(at) = retry_at else { return };
    let delay = at.saturating_sub(mono_now());
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        sleep(Duration::from_millis(delay)).await;
        kick(app);
    });
}

async fn driver(app: AppHandle) {
    let mut fetcher = HttpFetcher;
    loop {
        let Some((mut pump, store)) = claim().await else {
            driving().store(false, Ordering::SeqCst);
            return;
        };
        let mut sink = DiskSink { store };
        loop {
            // 队列是唯一事实来源：每下完一块就回头看一眼，
            // 用户暂停 / 取消最迟一块之后生效，已落盘的块留在原地等续传
            if !running(&pump.id).await {
                break;
            }
            match pump.step(&mut fetcher, &mut sink).await {
                PumpStep::Block { .. } => {
                    tally(&pump).await;
                    publish(&app).await;
                }
                PumpStep::Ready => {
                    match pump.finish(&mut sink).await {
                        Ok(()) => finish(&pump).await,
                        Err(error) => give_up(&app, &pump.id, error).await,
                    }
                    break;
                }
                PumpStep::Failed(error) => {
                    give_up(&app, &pump.id, error).await;
                    break;
                }
            }
        }
        publish(&app).await;
    }
}

// ── 命令 ──────────────────────────────────────────────────────────────────────

/// 展示用的文件名：去掉路径分隔符与控制字符，长度封顶
fn default_filename(title: &str, episode: &str) -> String {
    let clean = |raw: &str| -> String {
        raw.chars()
            .filter(|ch| !matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            .filter(|ch| !ch.is_control())
            .collect::<String>()
            .trim()
            .chars()
            .take(60)
            .collect::<String>()
    };
    let name = clean(title);
    let label = clean(episode);
    if label.is_empty() {
        format!("{name}.mp4")
    } else {
        format!("{name} {label}.mp4")
    }
}

/// 加入下载队列。`hdr` 与预取用的是同一个不透明鉴权串（base64(JSON)）
#[tauri::command]
pub async fn download_add(
    app: AppHandle,
    url: String,
    referer: Option<String>,
    hdr: Option<String>,
    title: String,
    episode: String,
) -> Result<Snapshot, String> {
    let url = url.trim().to_string();
    guard(&url)?;
    if !cache::disk_enabled() {
        return Err("磁盘缓存未启用，无法下载".to_string());
    }
    let referer = referer
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            let mut origin = origin_of(&url);
            origin.push('/');
            origin
        });
    let hdr = hdr.filter(|value| !value.trim().is_empty());
    let spec = TaskSpec {
        id: next_id(),
        url,
        referer,
        hdr,
        title: title.trim().to_string(),
        episode: episode.trim().to_string(),
        filename: default_filename(&title, &episode),
    };
    let at = mono_now();
    queue()
        .lock()
        .await
        .enqueue(spec, at)
        .map_err(|error| error.message().to_string())?;
    kick(app.clone());
    Ok(snapshot().await)
}

#[tauri::command]
pub async fn download_list() -> Snapshot {
    snapshot().await
}

/// 队列控制：`pause` / `resume` / `cancel` / `remove`
#[tauri::command]
pub async fn download_control(
    app: AppHandle,
    id: String,
    action: String,
) -> Result<Snapshot, String> {
    let at = mono_now();
    let dropped = {
        let mut queue = queue().lock().await;
        let stream = if action == "remove" {
            // 正在跑的任务不许直接删：驱动还会再写一块，
            // 与随后的清盘动作抢同一目录
            if queue.is_running(&id) {
                return Err("这一集正在下载，先暂停再删除".to_string());
            }
            let task = queue.remove(&id);
            task.map(|task| {
                stream_key(
                    &task.spec.url,
                    &task.spec.referer,
                    task.spec.hdr.as_deref(),
                )
            })
        } else {
            let changed = match action.as_str() {
                "pause" => queue.pause(&id, at),
                "resume" => queue.resume(&id, at),
                "cancel" => queue.cancel(&id, at),
                other => return Err(format!("未知的下载操作: {other}")),
            };
            if !changed {
                return Err("这个下载任务已经不在了".to_string());
            }
            None
        };
        stream
    };
    if let Some(stream) = dropped {
        cache::invalidate(&stream).await;
    }
    if action == "resume" {
        kick(app.clone());
    }
    publish(&app).await;
    Ok(snapshot().await)
}

/// 清掉所有终态任务并顺手释放它们的磁盘块
#[tauri::command]
pub async fn download_clear(app: AppHandle) -> Result<Snapshot, String> {
    let removed = queue().lock().await.prune_finished();
    for task in removed {
        let stream = stream_key(
            &task.spec.url,
            &task.spec.referer,
            task.spec.hdr.as_deref(),
        );
        cache::invalidate(&stream).await;
    }
    publish(&app).await;
    Ok(snapshot().await)
}

/// 导出结果：前端要拿路径告诉用户文件去了哪
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Exported {
    pub path: String,
    pub bytes: u64,
}

/// 把已下完的一集合并导出成单个文件（交给系统播放器 / 拷到别处）。
/// `target` 留空则落到 `<应用数据目录>/downloads/<文件名>`。
#[tauri::command]
pub async fn download_export(
    app: AppHandle,
    id: String,
    target: Option<String>,
) -> Result<Exported, String> {
    let (stream, default_name) = {
        let queue = queue().lock().await;
        let task = queue
            .get(&id)
            .ok_or_else(|| "这个下载任务已经不在了".to_string())?;
        if task.state != download::TaskState::Completed {
            return Err("这一集还没下完，暂时不能导出".to_string());
        }
        (
            stream_key(
                &task.spec.url,
                &task.spec.referer,
                task.spec.hdr.as_deref(),
            ),
            task.spec.filename.clone(),
        )
    };
    let path = match target
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        Some(value) => PathBuf::from(value),
        None => {
            let dir = app
                .path()
                .app_data_dir()
                .map_err(|error| format!("拿不到数据目录: {error}"))?
                .join("downloads");
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|error| error.to_string())?;
            dir.join(default_name)
        }
    };
    let bytes = cache::export_stream(&stream, &path).await?;
    let shown = path.display().to_string();
    let _ = app.emit(
        "download-exported",
        serde_json::json!({ "id": id, "path": shown, "bytes": bytes }),
    );
    Ok(Exported { path: shown, bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_chunkable_targets() {
        assert!(guard("").is_err());
        assert!(guard("park://hongguo/123").is_err());
        assert!(guard("https://host/index.m3u8").is_err());
        assert!(guard("http://127.0.0.1:8080/a.mp4").is_err(), "内网必须挡住");
        assert!(guard("https://cdn.example.com/episode.mp4").is_ok());
    }

    #[test]
    fn filename_is_safe_and_capped() {
        let name = default_filename("玫瑰/冠冕:第1季", "第 03 集<>|");
        assert!(!name.contains('/'), "{name}");
        assert!(!name.contains(':'), "{name}");
        assert!(name.ends_with(".mp4"), "{name}");
        assert!(default_filename("很长".repeat(60).as_str(), "").chars().count() <= 64 + 4);
    }

    #[test]
    fn ids_are_unique() {
        assert_ne!(next_id(), next_id());
    }
}
