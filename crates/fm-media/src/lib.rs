//! fm-media：与业务无关的媒体播放能力层
//!
//! 这里放的都是「换一个视频类项目也能直接用」的东西：
//!
//! - [`chunk`]：分块缓存的字节规范（块对齐、Range 解析、流键），纯函数
//! - [`health`]：主机 / 数据源的健康追踪（EWMA 延迟、失败冷却、出片率、判定分级）
//! - [`disk`]：磁盘分块缓存（配额 LRU、完整性校验、断点续传所需的存在性查询）
//! - [`prefetch`]：预取窗口策略（按缓冲水位决定预取深度）与失败退避台账
//! - [`download`]：下载任务模型与队列调度（纯状态机，IO 由调用方实现）
//!
//! 刻意不包含：任何 HTTP 客户端、任何具体站点/协议知识、任何 UI 或框架依赖。
//!
//! 接缝的位置：**状态机在本 crate，IO 驱动在调用方**。需要发网络请求的调用方
//! 实现 [`download::Fetcher`]（取数）与 [`download::BlockSink`]（落盘），
//! 由 [`download::drive`] 把两者与 [`download::DownloadQueue`] 粘起来跑一个任务；
//! [`disk::DiskStore`] 就是 `BlockSink` 的一种现成落盘实现（写个十几行适配即可）。
//! 两个 trait 的返回 future 都显式要求 `Send`，可以直接进
//! `tauri::async_runtime::spawn` 这类多线程运行时（见各自的 `*_are_send` 测试）。
//!
//! 时间一律可注入（`at` / `now` 参数），因此全部逻辑都能脱离真实时钟单测。
//! 唯一的例外是 [`disk`] 的 LRU 与节流用的是挂钟（要跨进程比较新旧）。

pub mod chunk;
pub mod disk;
pub mod download;
pub mod health;
pub mod prefetch;

use std::sync::OnceLock;
use std::time::Instant;

/// 单调时钟毫秒：[`health::MonoMs`] 的统一来源
///
/// 逻辑层刻意不自己读时钟（这样才能脱离真实时间做单测），但适配层总得给个真值。
/// 起点是进程启动，全程单调、不受挂钟回拨影响。**所有模块必须共用这一个口径**：
/// 各自 `Instant::now()` 的基准不同，EWMA 与退避的差值就会算错。
pub fn mono_now() -> health::MonoMs {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now)
        .elapsed()
        .as_millis() as health::MonoMs
}
