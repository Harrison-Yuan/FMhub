//! 下载任务队列（纯调度状态机）
//!
//! 这一层**不发请求、不写磁盘**，只回答三个问题：
//!
//! 1. 现在该跑哪个任务（并发槽位、暂停/取消、失败退避到期）
//! 2. 进度怎么记账（已下字节、下一个块、总长度）
//! 3. 给 UI 一个可以直接渲染的快照
//!
//! 状态机在这里，IO 在调用方：把上游取数实现成 [`Fetcher`]、把落盘实现成
//! [`BlockSink`]（本项目的 [`crate::disk::DiskStore`] 就能直接适配），
//! [`drive`] 负责把两者与队列粘起来 —— 于是天然得到断点续传：
//! 「下一个块」就是第一个不存在的块，重启后从磁盘索引恢复，已落盘的块不会重复回源。
//!
//! 两种驱动方式：[`drive`] 一口气把一个任务跑完（适合批处理）；
//! [`Pump`] 一次只推进一块且**不碰队列**，适合交互应用 —— 队列往往与 UI 读操作
//! 共用一把锁，把一次网络往返攥在锁里，暂停 / 取消 / 刷新进度就得等那块下完。

use std::future::Future;

use serde::Serialize;

use crate::chunk::{self, ChunkSpec};
use crate::disk::StreamMeta;
use crate::health::MonoMs;

pub type TaskId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskState {
    Queued,
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl TaskState {
    /// 已经不会再自己变动的状态
    pub fn is_terminal(self) -> bool {
        matches!(self, TaskState::Completed | TaskState::Cancelled)
    }
}

/// 提交一个任务需要的信息
#[derive(Debug, Clone)]
pub struct TaskSpec {
    pub id: TaskId,
    pub url: String,
    pub referer: String,
    /// 不透明鉴权标识（本项目是 base64(JSON)）
    pub hdr: Option<String>,
    pub title: String,
    pub episode: String,
    /// 展示用的文件名（不含路径）
    pub filename: String,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub spec: TaskSpec,
    pub state: TaskState,
    /// 总字节数；0 表示还没探到
    pub total: u64,
    pub done: u64,
    /// 下一个待取的块下标（断点续传游标）
    pub next_block: usize,
    pub attempts: u32,
    /// 失败后退避到什么时候；None 表示不需要重试
    pub retry_at: Option<MonoMs>,
    pub error: Option<String>,
    pub updated_at: MonoMs,
}

impl Task {
    fn fresh(spec: TaskSpec, at: MonoMs) -> Self {
        Task {
            spec,
            state: TaskState::Queued,
            total: 0,
            done: 0,
            next_block: 0,
            attempts: 0,
            retry_at: None,
            error: None,
            updated_at: at,
        }
    }

    pub fn percent(&self) -> u8 {
        if self.total == 0 {
            return 0;
        }
        ((self.done as f64 / self.total as f64) * 100.0).clamp(0.0, 100.0) as u8
    }
}

#[derive(Debug, Clone, Copy)]
pub struct QueueConfig {
    /// 同时下载几个任务（拉流是带宽大户，默认只跑一个）
    pub max_active: usize,
    /// 队列长度上限（含已完成，超限时拒绝新任务）
    pub max_tasks: usize,
    pub retry_base_ms: MonoMs,
    pub retry_max_ms: MonoMs,
    /// 自动重试几次就放弃（此后 `retry_at` 置 None，只能靠用户手动 resume）。
    /// 必须可配：弱网与鉴权过期的合理重试次数完全不同。
    pub max_attempts: u32,
}

impl Default for QueueConfig {
    fn default() -> Self {
        QueueConfig {
            max_active: 1,
            max_tasks: 64,
            retry_base_ms: 10_000,
            retry_max_ms: 240_000,
            max_attempts: 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueError {
    /// 同一个地址已经在队列里且没结束
    Duplicate,
    /// 队列满了
    Full,
}

impl EnqueueError {
    pub fn message(&self) -> &'static str {
        match self {
            EnqueueError::Duplicate => "这一集已经在下载列表里了",
            EnqueueError::Full => "下载队列已满，先清掉一些已完成的任务",
        }
    }
}

/// 给前端的任务视图
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskView {
    pub id: TaskId,
    pub title: String,
    pub episode: String,
    pub filename: String,
    pub state: TaskState,
    pub total: u64,
    pub done: u64,
    pub next_block: usize,
    pub percent: u8,
    pub attempts: u32,
    pub error: Option<String>,
    /// 距离可以重试还有多少毫秒（0 表示没有退避）
    pub retry_in_ms: MonoMs,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueSummary {
    pub total: usize,
    pub active: usize,
    pub queued: usize,
    pub completed: usize,
    pub failed: usize,
    pub bytes_done: u64,
}

#[derive(Debug, Clone)]
pub struct DownloadQueue {
    config: QueueConfig,
    tasks: Vec<Task>,
}

impl Default for DownloadQueue {
    fn default() -> Self {
        DownloadQueue::new(QueueConfig::default())
    }
}

impl DownloadQueue {
    pub fn new(config: QueueConfig) -> Self {
        DownloadQueue { config, tasks: Vec::new() }
    }

    pub fn config(&self) -> &QueueConfig {
        &self.config
    }

    pub fn tasks(&self) -> &[Task] {
        &self.tasks
    }

    pub fn get(&self, id: &str) -> Option<&Task> {
        self.tasks.iter().find(|task| task.spec.id == id)
    }

    pub fn len(&self) -> usize {
        self.tasks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// 加入队列。同一地址只要没取消/没完成就不重复排。
    pub fn enqueue(&mut self, spec: TaskSpec, at: MonoMs) -> Result<(), EnqueueError> {
        if self
            .tasks
            .iter()
            .any(|task| task.spec.url == spec.url && task.state != TaskState::Cancelled)
        {
            return Err(EnqueueError::Duplicate);
        }
        if self.tasks.len() >= self.config.max_tasks {
            return Err(EnqueueError::Full);
        }
        self.tasks.push(Task::fresh(spec, at));
        Ok(())
    }

    pub fn active_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.state == TaskState::Running)
            .count()
    }

    /// 任务当前是否仍在运行。按块驱动的循环每轮都该问一次：
    /// **队列是唯一事实来源**，用户在 UI 上暂停/取消后才能立刻让出带宽。
    pub fn is_running(&self, id: &str) -> bool {
        self.get(id)
            .is_some_and(|task| task.state == TaskState::Running)
    }

    pub fn free_slots(&self) -> usize {
        self.config.max_active.saturating_sub(self.active_count())
    }

    /// 挑下一个该跑的任务：先排队中的，再退避到期的失败任务。
    /// 没有空槽或没有候选时返回 None。
    pub fn next_startable(&self, at: MonoMs) -> Option<&Task> {
        if self.free_slots() == 0 {
            return None;
        }
        self.tasks
            .iter()
            .find(|task| task.state == TaskState::Queued)
            .or_else(|| {
                self.tasks.iter().find(|task| {
                    task.state == TaskState::Failed
                        && task.retry_at.is_some_and(|when| when <= at)
                })
            })
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        self.tasks.iter().position(|task| task.spec.id == id)
    }

    fn transition(&mut self, id: &str, at: MonoMs, apply: impl FnOnce(&mut Task)) -> bool {
        let Some(index) = self.index_of(id) else {
            return false;
        };
        let task = &mut self.tasks[index];
        apply(task);
        task.updated_at = at;
        true
    }

    pub fn begin(&mut self, id: &str, at: MonoMs) -> bool {
        if self.free_slots() == 0 {
            return false;
        }
        self.transition(id, at, |task| {
            if task.state == TaskState::Queued
                || task.state == TaskState::Failed
                || task.state == TaskState::Paused
            {
                task.state = TaskState::Running;
                task.error = None;
                task.retry_at = None;
            }
        })
    }

    /// 记一块的进度。`total` 允许在探到长度后补上。
    pub fn set_progress(
        &mut self,
        id: &str,
        next_block: usize,
        done: u64,
        total: u64,
        at: MonoMs,
    ) -> bool {
        self.transition(id, at, |task| {
            task.next_block = next_block;
            task.done = done;
            if total > 0 {
                task.total = total;
            }
        })
    }

    pub fn complete(&mut self, id: &str, at: MonoMs) -> bool {
        self.transition(id, at, |task| {
            task.state = TaskState::Completed;
            task.done = task.total.max(task.done);
            task.error = None;
            task.retry_at = None;
        })
    }

    /// 记一次失败：按 2 的幂退避，达到 [`QueueConfig::max_attempts`] 后不再自动重试
    pub fn fail(&mut self, id: &str, error: impl Into<String>, at: MonoMs) -> bool {
        let max_attempts = self.config.max_attempts.max(1);
        let base = self.config.retry_base_ms;
        let cap = self.config.retry_max_ms;
        let message = error.into();
        self.transition(id, at, move |task| {
            task.attempts += 1;
            task.state = TaskState::Failed;
            task.error = Some(message);
            if task.attempts >= max_attempts {
                // 放弃自动重试：留 None 才能让 next_startable 不再捞它
                task.retry_at = None;
            } else {
                let steps = task.attempts.saturating_sub(1).min(6);
                task.retry_at = Some(
                    at.saturating_add(base.saturating_mul(1u64 << steps).min(cap)),
                );
            }
        })
    }

    pub fn pause(&mut self, id: &str, at: MonoMs) -> bool {
        self.transition(id, at, |task| {
            if task.state == TaskState::Running || task.state == TaskState::Queued {
                task.state = TaskState::Paused;
                task.retry_at = None;
            }
        })
    }

    pub fn resume(&mut self, id: &str, at: MonoMs) -> bool {
        self.transition(id, at, |task| {
            if task.state == TaskState::Paused || task.state == TaskState::Failed {
                task.state = TaskState::Queued;
                task.attempts = 0;
                task.retry_at = None;
                task.error = None;
            }
        })
    }

    pub fn cancel(&mut self, id: &str, at: MonoMs) -> bool {
        self.transition(id, at, |task| {
            if !task.state.is_terminal() {
                task.state = TaskState::Cancelled;
                task.retry_at = None;
            }
        })
    }

    pub fn remove(&mut self, id: &str) -> Option<Task> {
        let index = self.index_of(id)?;
        Some(self.tasks.remove(index))
    }

    /// 清掉所有终态任务（文件本身由调用方决定删不删）
    pub fn prune_finished(&mut self) -> Vec<Task> {
        let (kept, removed): (Vec<Task>, Vec<Task>) = self
            .tasks
            .clone()
            .into_iter()
            .partition(|task| !task.state.is_terminal());
        self.tasks = kept;
        removed
    }

    pub fn view(&self, at: MonoMs) -> Vec<TaskView> {
        self.tasks
            .iter()
            .map(|task| TaskView {
                id: task.spec.id.clone(),
                title: task.spec.title.clone(),
                episode: task.spec.episode.clone(),
                filename: task.spec.filename.clone(),
                state: task.state,
                total: task.total,
                done: task.done,
                next_block: task.next_block,
                percent: task.percent(),
                attempts: task.attempts,
                error: task.error.clone(),
                retry_in_ms: task.retry_at.map(|when| when.saturating_sub(at)).unwrap_or(0),
            })
            .collect()
    }

    pub fn summary(&self) -> QueueSummary {
        QueueSummary {
            total: self.tasks.len(),
            active: self.active_count(),
            queued: self
                .tasks
                .iter()
                .filter(|task| task.state == TaskState::Queued)
                .count(),
            completed: self
                .tasks
                .iter()
                .filter(|task| task.state == TaskState::Completed)
                .count(),
            failed: self
                .tasks
                .iter()
                .filter(|task| task.state == TaskState::Failed)
                .count(),
            bytes_done: self.tasks.iter().map(|task| task.done).sum(),
        }
    }
}

/// 上游取数接缝。**状态机在本 crate，字节搬运在调用方**：
/// 本 crate 不引 HTTP 客户端，调用方把 reqwest / 自建连接池 / 鉴权头实现在这里。
///
/// 返回的 future 显式要求 `Send`：这些调用最终会进
/// `tauri::async_runtime::spawn`（或任何多线程运行时），
/// 不写清 `Send` 就会把「不能跨线程」的问题推迟到调用方编译期才爆出来。
pub trait Fetcher {
    /// 探元信息（总长度 / Range / 内容类型）。探不到总长度就返回 `total = 0`。
    fn head<'a>(
        &'a mut self,
        url: &'a str,
        referer: &'a str,
        hdr: Option<&'a str>,
    ) -> impl Future<Output = Result<StreamMeta, String>> + Send + 'a;

    /// 取 `bytes=start-end`（含端点）。返回长度可以短于请求区间（上游不守规矩时），
    /// 由 [`drive`] 按实际长度记账。
    fn get_range<'a>(
        &'a mut self,
        url: &'a str,
        referer: &'a str,
        hdr: Option<&'a str>,
        start: u64,
        end: u64,
    ) -> impl Future<Output = Result<Vec<u8>, String>> + Send + 'a;
}

/// 落盘接缝。断点续传只需要三件事：写过什么、这块在不在、把块存起来。
/// [`crate::disk::DiskStore`] 天然满足（自己实现一个十几行的适配即可）。
pub trait BlockSink {
    /// 块布局必须与写盘实现一致，否则游标会指错位置
    fn spec(&self) -> ChunkSpec;

    fn put_meta<'a>(
        &'a mut self,
        stream: &'a str,
        meta: StreamMeta,
    ) -> impl Future<Output = Result<(), String>> + Send + 'a;

    /// 这块已经在盘上吗 —— 决定游标能不能直接前进（免重复回源）
    fn has_block<'a>(
        &'a mut self,
        stream: &'a str,
        index: usize,
    ) -> impl Future<Output = bool> + Send + 'a;

    fn put_block<'a>(
        &'a mut self,
        stream: &'a str,
        index: usize,
        bytes: &'a [u8],
    ) -> impl Future<Output = Result<(), String>> + Send + 'a;

    fn mark_complete<'a>(
        &'a mut self,
        stream: &'a str,
    ) -> impl Future<Output = Result<(), String>> + Send + 'a;
}

/// [`drive`] 一次调用的结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveStep {
    /// 没有可启动的任务（队空 / 槽位占满 / 还在退避）
    Idle,
    /// 该任务已跑完：块全落盘 + 标记完整
    Completed(TaskId),
    /// 该任务本轮失败，**已按配置记好退避**（`retry_at`），调用方无需额外处理
    Failed(TaskId, String),
}

/// 单个任务的按块驱动游标 —— **只碰 IO，不碰队列**
///
/// 为什么要和队列分开：交互应用里「驱动循环」与「UI 读状态」共用一把队列锁，
/// 如果一次网络往返也攥在锁里，暂停 / 取消 / 刷新进度就全得等这一块下完。
/// [`Pump`] 把「下一步该拉哪一块」做成可独立推进的状态，于是调用方可以：
///
/// 1. 锁内认领任务（`begin` + `Pump::new`）
/// 2. 锁外跑 [`Pump::step`]（一次至多一个 head + 一个块）
/// 3. 锁内写回 `set_progress` / `fail`，顺手看看用户是不是已经暂停了
///
/// [`drive`] 就是这三步的紧凑版本，供不需要中途让出带宽的场景直接调用。
pub struct Pump {
    pub id: TaskId,
    pub url: String,
    pub referer: String,
    pub hdr: Option<String>,
    /// 落盘侧的流键，与 [`crate::chunk::stream_key`] 同一口径
    pub stream: String,
    /// 总长度；`0` 表示还没探到
    pub total: u64,
    /// 需要多少块
    pub needed: usize,
    /// 第一个还没落盘的块
    pub index: usize,
    spec: ChunkSpec,
    primed: bool,
}

/// 一次 [`Pump::step`] 的结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PumpStep {
    /// 又落盘一块：`index` 是刚写完的块，`bytes` 是它的实际长度（末块可能偏短）
    Block { index: usize, bytes: u64 },
    /// 需要的块全在盘上了（还没标记完整，调用方再 [`Pump::finish`]）
    Ready,
    /// 这一步失败；原因已格式化好，交给队列记退避
    Failed(String),
}

impl Pump {
    /// 从队列里的任务快照建游标。游标以 `Task::next_block` 为准，
    /// 但真正的跳过靠 [`BlockSink::has_block`]（游标只用来少问几次）。
    pub fn new(task: &Task, spec: ChunkSpec) -> Self {
        Pump {
            id: task.spec.id.clone(),
            url: task.spec.url.clone(),
            referer: task.spec.referer.clone(),
            hdr: task.spec.hdr.clone(),
            stream: chunk::stream_key(
                &task.spec.url,
                &task.spec.referer,
                task.spec.hdr.as_deref(),
            ),
            total: task.total,
            needed: spec.count(task.total),
            index: task.next_block,
            spec,
            primed: false,
        }
    }

    /// 游标之前已覆盖的字节数（末块按总长度截断，不能简单相乘）
    pub fn done_bytes(&self) -> u64 {
        covered_bytes(&self.spec, self.index.min(self.needed), self.total)
    }

    /// 推进一步：首次探元信息，之后跳过已落盘的块并拉取下一个缺失块。
    /// 一次调用最多产生一次 head + 一次 get_range。
    pub async fn step<F, S>(&mut self, fetcher: &mut F, sink: &mut S) -> PumpStep
    where
        F: Fetcher + ?Sized,
        S: BlockSink + ?Sized,
    {
        if !self.primed {
            let meta = match fetcher
                .head(&self.url, &self.referer, self.hdr.as_deref())
                .await
            {
                Ok(meta) => meta,
                Err(error) => return PumpStep::Failed(error),
            };
            self.total = meta.total;
            self.needed = self.spec.count(self.total);
            if self.needed == 0 {
                // 按块驱动必须有总长度，否则无从判断「下完了」
                return PumpStep::Failed("上游没给出总长度，无法按块续传".to_string());
            }
            if let Err(error) = sink.put_meta(&self.stream, meta).await {
                return PumpStep::Failed(error);
            }
            self.primed = true;
        }
        // 断点续传：已落盘的块直接跳过，绝不重复回源
        while self.index < self.needed && sink.has_block(&self.stream, self.index).await {
            self.index += 1;
        }
        if self.index >= self.needed {
            return PumpStep::Ready;
        }
        let Some((start, end)) = self.spec.span(self.index, self.total) else {
            // index < needed 时本不该发生；真发生了就是块布局与总长度对不上，
            // 绝不能当成「下完了」去标记完成
            return PumpStep::Failed(format!(
                "块 {} 落在总长度 {} 之外，块布局与文件不一致",
                self.index, self.total
            ));
        };
        let got = match fetcher
            .get_range(&self.url, &self.referer, self.hdr.as_deref(), start, end)
            .await
        {
            Ok(bytes) => bytes,
            Err(error) => return PumpStep::Failed(error),
        };
        if let Err(error) = sink.put_block(&self.stream, self.index, &got).await {
            return PumpStep::Failed(error);
        }
        let index = self.index;
        self.index += 1;
        PumpStep::Block {
            index,
            bytes: got.len() as u64,
        }
    }

    /// 块齐了以后标记完整（落盘侧据此判断能否直接合并成单文件）
    pub async fn finish<S: BlockSink + ?Sized>(&self, sink: &mut S) -> Result<(), String> {
        sink.mark_complete(&self.stream).await
    }
}

/// 推进一个可启动的任务：探元信息 → 按块续传 → 标记完成（一口气跑完）。
///
/// 游标语义：`Task::next_block` 始终指向第一个还没落盘的块，重启后靠
/// [`BlockSink::has_block`] 跳过已有块，因此**已经下好的块绝不会被重复拉取**。
/// 需要在块与块之间让出锁 / 上报进度的调用方请用 [`Pump`] 自己驱动。
pub async fn drive<F, S, C>(
    queue: &mut DownloadQueue,
    fetcher: &mut F,
    sink: &mut S,
    mut now: C,
) -> DriveStep
where
    F: Fetcher + ?Sized,
    S: BlockSink + ?Sized,
    C: FnMut() -> MonoMs,
{
    let at = now();
    let Some(task) = queue.next_startable(at) else {
        return DriveStep::Idle;
    };
    // 先把任务参数拷出来，免得下面一边读队列一边改队列
    let id = task.spec.id.clone();
    let mut pump = Pump::new(task, sink.spec());
    if !queue.begin(&id, at) {
        return DriveStep::Idle;
    }
    loop {
        // 队列是唯一事实来源：用户中途暂停 / 取消就立刻让出带宽，
        // 已落盘的块留在原地，下次驱动从游标继续（不会重复回源）
        if !queue.is_running(&id) {
            return DriveStep::Idle;
        }
        match pump.step(fetcher, sink).await {
            PumpStep::Block { .. } | PumpStep::Ready => {
                let index = pump.index;
                let done = pump.done_bytes();
                let total = pump.total;
                queue.set_progress(&id, index, done, total, now());
                if pump.index >= pump.needed {
                    break;
                }
            }
            PumpStep::Failed(error) => return gave_up(queue, id, error, now()),
        }
    }
    if let Err(error) = pump.finish(sink).await {
        return gave_up(queue, id, error, now());
    }
    queue.complete(&id, now());
    DriveStep::Completed(id)
}

/// 失败收口：写进队列（含退避）并把原因交回调用方
fn gave_up(queue: &mut DownloadQueue, id: TaskId, error: String, at: MonoMs) -> DriveStep {
    queue.fail(&id, error.clone(), at);
    DriveStep::Failed(id, error)
}

/// 游标推进到 `count`（前 count 块都在盘上）时已覆盖的字节数。
/// 末块按总长度截断，所以不能简单用 `count * block_size`。
fn covered_bytes(spec: &ChunkSpec, count: usize, total: u64) -> u64 {
    if count == 0 || total == 0 {
        return 0;
    }
    let (_, end) = spec.span_or_zero(count - 1, total);
    end.saturating_add(1).min(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str, url: &str) -> TaskSpec {
        TaskSpec {
            id: id.to_string(),
            url: url.to_string(),
            referer: "https://site/".into(),
            hdr: None,
            title: "玫瑰冠冕".into(),
            episode: format!("第{id}集"),
            filename: format!("{id}.mp4"),
        }
    }

    #[test]
    fn rejects_duplicate_until_cancelled() {
        let mut queue = DownloadQueue::default();
        assert!(queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).is_ok());
        assert_eq!(
            queue.enqueue(spec("2", "https://cdn/1.mp4"), 0),
            Err(EnqueueError::Duplicate)
        );
        queue.cancel("1", 10);
        assert!(queue.enqueue(spec("3", "https://cdn/1.mp4"), 20).is_ok());
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn slots_gate_concurrency() {
        let mut queue = DownloadQueue::new(QueueConfig { max_active: 1, ..Default::default() });
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        queue.enqueue(spec("2", "https://cdn/2.mp4"), 0).unwrap();
        assert_eq!(queue.next_startable(0).map(|task| task.spec.id.clone()), Some("1".into()));
        assert!(queue.begin("1", 1));
        assert!(queue.next_startable(2).is_none(), "只有一个槽位");
        assert_eq!(queue.free_slots(), 0);
        assert!(queue.complete("1", 3));
        assert_eq!(queue.free_slots(), 1);
        assert_eq!(queue.next_startable(4).map(|task| task.spec.id.clone()), Some("2".into()));
    }

    #[test]
    fn progress_and_percent() {
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        assert!(queue.begin("1", 1));
        assert!(queue.set_progress("1", 3, 1_500, 0, 2));
        let task = queue.get("1").unwrap();
        assert_eq!(task.total, 0, "还没探到长度时不该被覆盖");
        assert_eq!(task.next_block, 3);
        assert!(queue.set_progress("1", 4, 2_000, 4_000, 3));
        let task = queue.get("1").unwrap();
        assert_eq!(task.percent(), 50);
        assert!(queue.complete("1", 4));
        assert_eq!(queue.get("1").unwrap().state, TaskState::Completed);
        assert_eq!(queue.summary().completed, 1);
    }

    #[test]
    fn failures_back_off_then_stop_retrying() {
        let mut queue = DownloadQueue::new(QueueConfig {
            max_active: 1,
            retry_base_ms: 1_000,
            retry_max_ms: 4_000,
            ..Default::default()
        });
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        assert!(queue.begin("1", 1));
        assert!(queue.fail("1", "上游 502", 10));
        // 退避 1s 内不会被重新调度
        assert!(queue.next_startable(500).is_none());
        assert!(queue.next_startable(1_020).is_some());
        assert!(queue.begin("1", 1_020));
        assert!(queue.fail("1", "上游 502", 20));
        // 第二次退避 2s
        assert!(queue.next_startable(20 + 1_900).is_none());
        assert!(queue.next_startable(20 + 2_100).is_some());
        for at in [30, 40, 50] {
            assert!(queue.begin("1", at));
            assert!(queue.fail("1", "上游 502", at));
        }
        assert_eq!(queue.get("1").unwrap().attempts, 5);
        assert_eq!(queue.get("1").unwrap().retry_at, None, "重试次数用尽后不再自动重试");
        // 用户手动重试会清零
        assert!(queue.resume("1", 60));
        assert_eq!(queue.get("1").unwrap().state, TaskState::Queued);
        assert_eq!(queue.get("1").unwrap().attempts, 0);
    }

    #[test]
    fn max_attempts_comes_from_config() {
        assert_eq!(QueueConfig::default().max_attempts, 4, "默认仍是 4 次");
        let mut queue = DownloadQueue::new(QueueConfig {
            max_attempts: 2,
            retry_base_ms: 1_000,
            retry_max_ms: 4_000,
            ..Default::default()
        });
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        assert!(queue.begin("1", 1));
        assert!(queue.fail("1", "上游 502", 10));
        assert_eq!(
            queue.get("1").unwrap().retry_at,
            Some(1_010),
            "第一次失败仍会自动重试（10 + base 1000）"
        );
        assert!(queue.begin("1", 1_010));
        assert!(queue.fail("1", "上游 502", 20));
        let task = queue.get("1").unwrap();
        assert_eq!(task.attempts, 2);
        assert_eq!(task.retry_at, None, "配成 2 次就到此为止");
        assert!(queue.next_startable(10_000).is_none(), "放弃之后不该被自动捞起来");
        // 只有用户手动重试才重新给预算
        assert!(queue.resume("1", 20));
        let task = queue.get("1").unwrap();
        assert_eq!(task.state, TaskState::Queued);
        assert_eq!(task.attempts, 0, "手动 resume 必须清零重试次数");
        assert_eq!(task.retry_at, None);
        assert!(queue.begin("1", 21));
        assert!(queue.fail("1", "上游 502", 30));
        assert_eq!(
            queue.get("1").unwrap().retry_at,
            Some(1_030),
            "清零后又能退避重试"
        );
    }

    #[test]
    fn retry_deadline_never_wraps() {
        let mut queue = DownloadQueue::new(QueueConfig {
            retry_base_ms: u64::MAX / 2,
            retry_max_ms: 30_000,
            ..Default::default()
        });
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        assert!(queue.fail("1", "超时", u64::MAX - 5));
        // 回绕会把退避算成「早就到期」，等于失败瞬间就无限重试
        assert_eq!(queue.get("1").unwrap().retry_at, Some(u64::MAX));
    }

    #[test]
    fn percent_handles_unknown_and_overflow() {
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        // 总长度未知：不该拿 0 当分母，也不能谎报进度
        assert!(queue.set_progress("1", 3, 1_500, 0, 1));
        assert_eq!(queue.get("1").unwrap().percent(), 0);
        // 上游中途把文件改短：done > total 时封顶 100，别溢出成小整数
        assert!(queue.set_progress("1", 4, 4_000, 3_000, 2));
        assert_eq!(queue.get("1").unwrap().percent(), 100);
        let mut exact = Task::fresh(spec("2", "https://cdn/2.mp4"), 0);
        exact.total = 100;
        exact.done = 100;
        assert_eq!(exact.percent(), 100);
        assert_eq!(Task::fresh(spec("3", "https://cdn/3.mp4"), 0).percent(), 0);
    }

    #[test]
    fn prune_finished_keeps_running_tasks() {
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        queue.enqueue(spec("2", "https://cdn/2.mp4"), 0).unwrap();
        assert!(queue.begin("1", 1));
        assert!(queue.complete("1", 2));
        let removed = queue.prune_finished();
        assert_eq!(removed.len(), 1);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.get("2").unwrap().state, TaskState::Queued);
    }

    #[test]
    fn capacity_limit_rejects_extra_tasks() {
        let mut queue = DownloadQueue::new(QueueConfig { max_tasks: 2, ..Default::default() });
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        queue.enqueue(spec("2", "https://cdn/2.mp4"), 0).unwrap();
        assert_eq!(
            queue.enqueue(spec("3", "https://cdn/3.mp4"), 0),
            Err(EnqueueError::Full)
        );
        assert!(EnqueueError::Full.message().contains("队列"));
    }

    #[test]
    fn view_exposes_resume_cursor() {
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        assert!(queue.begin("1", 1));
        assert!(queue.set_progress("1", 7, 3_500, 10_000, 2));
        assert!(queue.fail("1", "连接中断", 3));
        let rows = queue.view(4);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.next_block, 7, "断点续传游标要能被上层读回去");
        assert_eq!(row.done, 3_500);
        assert_eq!(row.percent, 35);
        assert_eq!(row.state, TaskState::Failed);
        assert!(row.retry_in_ms > 0, "应报告还有多久可重试");
        assert_eq!(row.error.as_deref(), Some("连接中断"));
        let summary = queue.summary();
        assert_eq!((summary.total, summary.failed, summary.bytes_done), (1, 1, 3_500));
    }

    #[test]
    fn paused_task_never_starts_itself() {
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", "https://cdn/1.mp4"), 0).unwrap();
        assert!(queue.pause("1", 1));
        assert!(queue.next_startable(10_000).is_none());
        assert!(queue.begin("1", 10_000), "暂停后可以手动继续");
        assert_eq!(queue.get("1").unwrap().state, TaskState::Running);
    }

    // ── drive / Fetcher / BlockSink：用纯内存假实现验证续传游标 ──────────────

    use std::collections::HashMap;

    /// 内存假上游：整份文件放 HashMap，按 Range 切片返回
    struct FakeUpstream {
        files: HashMap<String, Vec<u8>>,
        /// 命中这个起始偏移的那次取块失败一次（模拟连接中断）
        break_at: Option<u64>,
        unknown_total: bool,
        heads: usize,
        gets: Vec<(String, u64, u64)>,
    }

    impl FakeUpstream {
        fn new(url: &str, data: Vec<u8>) -> Self {
            let mut files = HashMap::new();
            files.insert(url.to_string(), data);
            FakeUpstream {
                files,
                break_at: None,
                unknown_total: false,
                heads: 0,
                gets: Vec::new(),
            }
        }
    }

    impl Fetcher for FakeUpstream {
        fn head<'a>(
            &'a mut self,
            url: &'a str,
            _referer: &'a str,
            _hdr: Option<&'a str>,
        ) -> impl Future<Output = Result<StreamMeta, String>> + Send + 'a {
            self.heads += 1;
            let found = self.files.get(url).map(|data| data.len()).unwrap_or(0);
            let unknown = self.unknown_total;
            async move {
                if found == 0 {
                    return Err(format!("404 {url}"));
                }
                Ok(StreamMeta {
                    total: if unknown { 0 } else { found as u64 },
                    accept_ranges: !unknown,
                    content_type: "video/mp4".into(),
                    complete: false,
                    last_active_ms: 0,
                })
            }
        }

        fn get_range<'a>(
            &'a mut self,
            url: &'a str,
            _referer: &'a str,
            _hdr: Option<&'a str>,
            start: u64,
            end: u64,
        ) -> impl Future<Output = Result<Vec<u8>, String>> + Send + 'a {
            self.gets.push((url.to_string(), start, end));
            let reply = if self.break_at == Some(start) {
                self.break_at = None;
                Err("连接中断".to_string())
            } else {
                match self.files.get(url) {
                    Some(data) => {
                        let hi = (end as usize + 1).min(data.len());
                        let lo = (start as usize).min(hi);
                        Ok(data[lo..hi].to_vec())
                    }
                    None => Err(format!("404 {url}")),
                }
            };
            async move { reply }
        }
    }

    /// 内存假装盘：块放在 HashMap 里，可注入一次写失败
    #[derive(Default)]
    struct MemSink {
        layout: ChunkSpec,
        meta: HashMap<String, StreamMeta>,
        blocks: HashMap<(String, usize), Vec<u8>>,
        completed: Vec<String>,
        break_put: usize,
    }

    impl BlockSink for MemSink {
        fn spec(&self) -> ChunkSpec {
            self.layout
        }

        fn put_meta<'a>(
            &'a mut self,
            stream: &'a str,
            meta: StreamMeta,
        ) -> impl Future<Output = Result<(), String>> + Send + 'a {
            self.meta.insert(stream.to_string(), meta);
            async move { Ok(()) }
        }

        fn has_block<'a>(
            &'a mut self,
            stream: &'a str,
            index: usize,
        ) -> impl Future<Output = bool> + Send + 'a {
            let has = self.blocks.contains_key(&(stream.to_string(), index));
            async move { has }
        }

        fn put_block<'a>(
            &'a mut self,
            stream: &'a str,
            index: usize,
            bytes: &'a [u8],
        ) -> impl Future<Output = Result<(), String>> + Send + 'a {
            let reply = if self.break_put > 0 {
                self.break_put -= 1;
                Err("磁盘写入失败".to_string())
            } else {
                self.blocks
                    .insert((stream.to_string(), index), bytes.to_vec());
                Ok(())
            };
            async move { reply }
        }

        fn mark_complete<'a>(
            &'a mut self,
            stream: &'a str,
        ) -> impl Future<Output = Result<(), String>> + Send + 'a {
            self.completed.push(stream.to_string());
            async move { Ok(()) }
        }
    }

    fn payload(layout: &ChunkSpec) -> (String, Vec<u8>) {
        let url = "https://cdn/episode.mp4".to_string();
        let total = layout.block_size * 2 + 100;
        let data = (0..total as usize).map(|at| (at % 251) as u8).collect();
        (url, data)
    }

    #[tokio::test]
    async fn drive_fetches_every_block_exactly_once() {
        let layout = ChunkSpec::default();
        let (url, data) = payload(&layout);
        let total = data.len() as u64;
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", &url), 0).unwrap();
        let mut fetcher = FakeUpstream::new(&url, data.clone());
        let mut sink = MemSink {
            layout,
            ..Default::default()
        };

        let step = drive(&mut queue, &mut fetcher, &mut sink, || 5).await;
        assert_eq!(step, DriveStep::Completed("1".into()));
        assert_eq!(fetcher.heads, 1);
        assert_eq!(fetcher.gets.len(), 3, "三块各拉一次");
        // Range 必须块对齐，末块按总长度截断
        assert_eq!(fetcher.gets[0], (url.clone(), 0, layout.block_size - 1));
        assert_eq!(
            fetcher.gets[2],
            (url.clone(), layout.block_size * 2, total - 1)
        );
        let stream = chunk::stream_key(&url, "https://site/", None);
        assert_eq!(sink.meta[&stream].total, total);
        assert_eq!(sink.completed, vec![stream.clone()]);
        // 拼回来的字节与源文件一致
        let mut joined = Vec::new();
        for index in 0..3 {
            joined.extend_from_slice(&sink.blocks[&(stream.clone(), index)]);
        }
        assert_eq!(joined, data);
        let task = queue.get("1").unwrap();
        assert_eq!(task.state, TaskState::Completed);
        assert_eq!((task.total, task.done, task.next_block), (total, total, 3));
        assert_eq!(task.percent(), 100);
        assert_eq!(task.retry_at, None);
        assert_eq!(queue.summary().completed, 1);
    }

    #[tokio::test]
    async fn drive_skips_blocks_already_on_disk() {
        let layout = ChunkSpec::default();
        let (url, data) = payload(&layout);
        let total = data.len() as u64;
        let stream = chunk::stream_key(&url, "https://site/", None);
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", &url), 0).unwrap();
        let mut fetcher = FakeUpstream::new(&url, data.clone());
        let mut sink = MemSink {
            layout,
            ..Default::default()
        };
        // 上一个进程留下的半成品：块 0 已在盘上
        sink.blocks.insert(
            (stream.clone(), 0),
            data[..layout.block_size as usize].to_vec(),
        );
        // 故意把游标退回 0：跳过必须靠「盘上有没有」，而不是靠游标记忆
        assert!(queue.set_progress("1", 0, 0, total, 1));

        let step = drive(&mut queue, &mut fetcher, &mut sink, || 2).await;
        assert_eq!(step, DriveStep::Completed("1".into()));
        let starts: Vec<u64> = fetcher.gets.iter().map(|get| get.1).collect();
        assert_eq!(
            starts,
            vec![layout.block_size, layout.block_size * 2],
            "已存在的块绝不能重复回源"
        );
        let task = queue.get("1").unwrap();
        assert_eq!(task.next_block, 3);
        assert_eq!(task.done, total, "跳过已有块时进度也要按实际长度补上");
        assert_eq!(task.percent(), 100);
    }

    #[tokio::test]
    async fn drive_failure_backs_off_and_resumes_without_refetching() {
        let layout = ChunkSpec::default();
        let (url, data) = payload(&layout);
        let total = data.len() as u64;
        let stream = chunk::stream_key(&url, "https://site/", None);
        let mut queue = DownloadQueue::new(QueueConfig {
            max_active: 1,
            retry_base_ms: 1_000,
            retry_max_ms: 4_000,
            ..Default::default()
        });
        queue.enqueue(spec("1", &url), 0).unwrap();
        let mut fetcher = FakeUpstream::new(&url, data);
        fetcher.break_at = Some(layout.block_size); // 第二块拉失败
        let mut sink = MemSink {
            layout,
            ..Default::default()
        };

        let step = drive(&mut queue, &mut fetcher, &mut sink, || 10).await;
        assert!(matches!(step, DriveStep::Failed(ref id, _) if id == "1"));
        let task = queue.get("1").unwrap();
        assert_eq!(task.state, TaskState::Failed);
        assert_eq!(task.attempts, 1);
        assert_eq!(task.retry_at, Some(1_010), "按 retry_base_ms 退避");
        assert_eq!(task.next_block, 1, "游标停在第一块没落盘的块上");
        assert_eq!(task.done, layout.block_size, "已成功的那块要计入进度");
        assert!(sink.blocks.contains_key(&(stream.clone(), 0)));
        assert!(!sink.blocks.contains_key(&(stream.clone(), 1)));
        assert!(sink.completed.is_empty(), "没下完不该标记完整");

        // 退避期内再驱动：一个字节都不该再拉
        let logged = fetcher.gets.len();
        assert_eq!(
            drive(&mut queue, &mut fetcher, &mut sink, || 1_009).await,
            DriveStep::Idle
        );
        assert_eq!(fetcher.gets.len(), logged, "冷却中不得重复拉取");

        // 到期后自动续传：块 0 已在盘上 → 不再拉，从块 1 接着下
        assert_eq!(
            drive(&mut queue, &mut fetcher, &mut sink, || 1_011).await,
            DriveStep::Completed("1".into())
        );
        let zero_fetches = fetcher
            .gets
            .iter()
            .filter(|get| get.1 == 0)
            .count();
        assert_eq!(zero_fetches, 1, "已落盘的块在整个生命周期里只拉一次");
        let task = queue.get("1").unwrap();
        assert_eq!(task.state, TaskState::Completed);
        assert_eq!((task.done, task.next_block), (total, 3));
        assert_eq!(sink.completed.len(), 1);
    }

    #[tokio::test]
    async fn drive_reports_failure_when_sink_rejects_write() {
        let layout = ChunkSpec::default();
        let (url, data) = payload(&layout);
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", &url), 0).unwrap();
        let mut fetcher = FakeUpstream::new(&url, data);
        let mut sink = MemSink {
            layout,
            break_put: 1, // 第一次落盘就失败（配额满 / 磁盘坏）
            ..Default::default()
        };
        let step = drive(&mut queue, &mut fetcher, &mut sink, || 3).await;
        assert!(matches!(step, DriveStep::Failed(_, ref why) if why == "磁盘写入失败"));
        let task = queue.get("1").unwrap();
        assert_eq!(task.state, TaskState::Failed);
        assert_eq!(task.next_block, 0, "没写进去的块不能推进游标");
        assert!(sink.blocks.is_empty());
    }

    #[tokio::test]
    async fn drive_gives_up_when_upstream_hides_total_length() {
        let layout = ChunkSpec::default();
        let (url, data) = payload(&layout);
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", &url), 0).unwrap();
        let mut fetcher = FakeUpstream::new(&url, data);
        fetcher.unknown_total = true;
        let mut sink = MemSink {
            layout,
            ..Default::default()
        };
        let step = drive(&mut queue, &mut fetcher, &mut sink, || 3).await;
        assert!(matches!(step, DriveStep::Failed(_, _)));
        assert!(
            queue
                .get("1")
                .unwrap()
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("总长度"),
            "报错要说明为什么不能按块续传"
        );
        assert!(sink.meta.is_empty(), "探不到长度时不该往落盘侧写元信息");
        assert!(fetcher.gets.is_empty(), "更不该开始拉数据");
    }

    #[tokio::test]
    async fn pump_steps_one_block_per_call() {
        let layout = ChunkSpec::default();
        let (url, data) = payload(&layout);
        let total = data.len() as u64;
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", &url), 0).unwrap();
        assert!(queue.begin("1", 1));
        let task = queue.get("1").cloned().unwrap();
        let mut pump = Pump::new(&task, layout);
        assert_eq!(pump.stream, chunk::stream_key(&url, "https://site/", None));
        let mut fetcher = FakeUpstream::new(&url, data);
        let mut sink = MemSink {
            layout,
            ..Default::default()
        };

        // 一次 step 只落一块：驱动方因此能在两步之间放锁、发进度事件
        let sizes = [layout.block_size as u64, layout.block_size as u64, 100];
        for (index, bytes) in sizes.into_iter().enumerate() {
            assert_eq!(
                pump.step(&mut fetcher, &mut sink).await,
                PumpStep::Block { index, bytes },
                "第 {index} 步只该落一块"
            );
            assert_eq!(fetcher.gets.len(), index + 1);
            queue.set_progress(&pump.id, pump.index, pump.done_bytes(), pump.total, index as u64);
            let task = queue.get("1").unwrap();
            assert_eq!(task.done, pump.done_bytes(), "进度口径必须由游标唯一决定");
            assert_eq!(task.next_block, index + 1);
        }
        assert_eq!(pump.step(&mut fetcher, &mut sink).await, PumpStep::Ready);
        assert_eq!((pump.total, pump.done_bytes()), (total, total));
        assert!(pump.finish(&mut sink).await.is_ok());
        assert_eq!(fetcher.heads, 1, "游标还在就不该重复探元信息");
        assert_eq!(queue.get("1").unwrap().percent(), 100);
    }

    /// 与 disk.rs 的 `futures_are_send` 同理：这条链最终要进多线程运行时，
    /// 编译期就得保证 drive 的 future 是 `Send`。
    #[test]
    fn drive_future_is_send() {
        fn assert_send<T: Send>() {}
        fn assert_send_future<T>(_: T)
        where
            T: Future + Send + 'static,
        {
        }
        assert_send::<FakeUpstream>();
        assert_send::<MemSink>();
        assert_send::<DriveStep>();
        assert_send::<Pump>();
        assert_send::<PumpStep>();
        assert_send::<QueueConfig>();
        let layout = ChunkSpec::default();
        let (url, data) = payload(&layout);
        let mut queue = DownloadQueue::default();
        queue.enqueue(spec("1", &url), 0).unwrap();
        let mut fetcher = FakeUpstream::new(&url, data);
        let mut sink = MemSink {
            layout,
            ..Default::default()
        };
        assert_send_future(async move { drive(&mut queue, &mut fetcher, &mut sink, || 0).await });
    }
}
