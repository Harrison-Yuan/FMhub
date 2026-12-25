//! 预取窗口策略与失败退避台账
//!
//! 「预取下一集」这件事看着简单，做错了会直接伤害当前播放：
//!
//! - 当前集缓冲已经快见底时再去拉下一集，就是自己跟自己抢带宽
//! - 弱网下预取两集等于把首帧时间翻倍
//! - 坏节点每次都试，等于每集都撞一次超时
//!
//! 所以这里把它拆成两件事：
//!
//! 1. [`plan`]：纯函数，输入「缓冲水位 + 线路延迟 + 剩余集数」，输出该往后进几集
//! 2. [`PrefetchLedger`]：地址级台账，记录「已经预取过」与「失败退避」，带容量上限
//!
//! 两者都不碰网络、不碰时钟，调用方（播放器/代理）自己决定怎么发请求。
//! 时间统一用 [`crate::health::MonoMs`]，方便单测。

use std::collections::{HashMap, VecDeque};

use serde::Serialize;

use crate::health::MonoMs;

/// 要预取的内容形态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PrefetchKind {
    /// HLS：拉清单（代理侧会顺带预热首批分片）
    Manifest,
    /// 直链：只预热首个数据块
    FirstBlock,
}

/// 一条预取任务
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefetchTarget {
    pub url: String,
    pub referer: String,
    /// 额外的不透明鉴权标识（例如 base64(JSON)），台账把它算进键里
    pub hdr: Option<String>,
    pub kind: PrefetchKind,
    /// 距当前集的偏移，1 表示下一集
    pub offset: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct PrefetchConfig {
    /// 缓冲低于该值：不预取，把带宽全留给当前集
    pub starving_ms: MonoMs,
    /// 缓冲低于该值：只预取下一集
    pub tight_ms: MonoMs,
    /// 线路延迟高于该值：视为弱网，只预取下一集
    pub slow_ms: MonoMs,
    /// 缓冲充足时最多往后预取几集
    pub max_depth: usize,
    /// 失败后的基础退避
    pub retry_base_ms: MonoMs,
    /// 失败退避上限
    pub retry_max_ms: MonoMs,
    /// 台账容量（超出按先进先出丢弃）
    pub ledger_limit: usize,
}

impl Default for PrefetchConfig {
    fn default() -> Self {
        PrefetchConfig {
            starving_ms: 6_000,
            tight_ms: 20_000,
            slow_ms: 900,
            max_depth: 2,
            retry_base_ms: 15_000,
            retry_max_ms: 300_000,
            ledger_limit: 256,
        }
    }
}

/// 计算应当往后进预取的集数偏移列表（相对当前集，从 1 开始）。
///
/// - `buffer_ms`：当前播放位置的剩余可播放缓冲（毫秒）；未知传 0（按最保守处理）
/// - `latency_ms`：本集所用线路的实测延迟；未知传 None
/// - `remaining`：当前集之后还有几集（没有就返回空）
pub fn plan(
    buffer_ms: MonoMs,
    latency_ms: Option<MonoMs>,
    remaining: usize,
    config: &PrefetchConfig,
) -> Vec<usize> {
    if remaining == 0 || buffer_ms < config.starving_ms {
        return Vec::new();
    }
    let slow = latency_ms.is_some_and(|value| value >= config.slow_ms);
    let depth = if buffer_ms < config.tight_ms || slow {
        1
    } else {
        config.max_depth.max(1)
    };
    (1..=depth.min(remaining)).collect()
}

/// 台账：谁已经预取过、谁在退避期内别再去撞
#[derive(Debug, Clone)]
pub struct PrefetchLedger {
    config: PrefetchConfig,
    done: VecDeque<String>,
    done_set: HashMap<String, MonoMs>,
    failed: VecDeque<String>,
    attempts: HashMap<String, (u32, MonoMs)>,
}

impl Default for PrefetchLedger {
    fn default() -> Self {
        PrefetchLedger::new(PrefetchConfig::default())
    }
}

impl PrefetchLedger {
    pub fn new(config: PrefetchConfig) -> Self {
        PrefetchLedger {
            config,
            done: VecDeque::new(),
            done_set: HashMap::new(),
            failed: VecDeque::new(),
            attempts: HashMap::new(),
        }
    }

    /// 按一次预取的结果记账：成功就不再重来，失败就进指数退避
    pub fn record(&mut self, key: &str, ok: bool, now: MonoMs) {
        if ok {
            self.mark_done(key, now);
        } else {
            self.mark_failed(key, now);
        }
    }

    /// 稳定键：地址 + Referer + 鉴权标识。同一文件不同鉴权要分开算。
    pub fn key(target: &PrefetchTarget) -> String {
        format!(
            "{}\u{1}{}\u{1}{}",
            target.url,
            target.referer,
            target.hdr.clone().unwrap_or_default()
        )
    }

    pub fn is_done(&self, key: &str) -> bool {
        self.done_set.contains_key(key)
    }

    pub fn cooling(&self, key: &str, now: MonoMs) -> bool {
        match self.attempts.get(key) {
            Some((attempts, retry_at)) => *attempts > 0 && *retry_at > now,
            None => false,
        }
    }

    /// 现在值不值得为这条地址花一次回源
    pub fn should_try(&self, key: &str, now: MonoMs) -> bool {
        !self.is_done(key) && !self.cooling(key, now)
    }

    pub fn mark_done(&mut self, key: &str, now: MonoMs) {
        self.attempts.remove(key);
        self.failed.retain(|item| item != key);
        if self.done_set.insert(key.to_string(), now).is_some() {
            return;
        }
        self.done.push_back(key.to_string());
        while self.done.len() > self.config.ledger_limit {
            if let Some(oldest) = self.done.pop_front() {
                self.done_set.remove(&oldest);
            }
        }
    }

    /// 记一次失败：按 2 的幂退避，封顶 [`PrefetchConfig::retry_max_ms`]
    pub fn mark_failed(&mut self, key: &str, now: MonoMs) {
        let steps = self
            .attempts
            .get(key)
            .map(|(count, _)| *count)
            .unwrap_or(0)
            .min(6);
        // 乘法与加法都可能溢出（base / now 由调用方配），一律 saturating，
        // 真正的上限由 retry_max_ms 兜住
        let backoff = self
            .config
            .retry_base_ms
            .saturating_mul(1u64 << steps)
            .min(self.config.retry_max_ms);
        self.attempts
            .insert(key.to_string(), (steps + 1, now.saturating_add(backoff)));
        if !self.failed.contains(&key.to_string()) {
            self.failed.push_back(key.to_string());
        }
        while self.failed.len() > self.config.ledger_limit {
            if let Some(oldest) = self.failed.pop_front() {
                self.attempts.remove(&oldest);
            }
        }
    }

    /// 换源 / 手动重试时清掉某条地址的状态
    pub fn forget(&mut self, key: &str) {
        self.done_set.remove(key);
        self.done.retain(|item| item != key);
        self.attempts.remove(key);
        self.failed.retain(|item| item != key);
    }

    /// 整轮重置（例如换了剧集范围）
    pub fn clear(&mut self) {
        self.done.clear();
        self.done_set.clear();
        self.failed.clear();
        self.attempts.clear();
    }

    pub fn len(&self) -> usize {
        self.done_set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.done_set.is_empty() && self.attempts.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> PrefetchConfig {
        PrefetchConfig {
            starving_ms: 6_000,
            tight_ms: 20_000,
            slow_ms: 900,
            max_depth: 3,
            retry_base_ms: 1_000,
            retry_max_ms: 8_000,
            ledger_limit: 4,
        }
    }

    #[test]
    fn deep_prefetch_only_when_buffer_is_comfortable() {
        let cfg = config();
        assert_eq!(plan(40_000, Some(120), 5, &cfg), vec![1, 2, 3]);
        // 缓冲一般：只预取下一集
        assert_eq!(plan(10_000, Some(120), 5, &cfg), vec![1]);
        // 快见底：完全不让预取抢带宽
        assert!(plan(5_000, Some(120), 5, &cfg).is_empty());
        // 没有下一集
        assert!(plan(40_000, Some(120), 0, &cfg).is_empty());
    }

    #[test]
    fn weak_link_reduces_depth() {
        let cfg = config();
        assert_eq!(plan(40_000, Some(1_500), 5, &cfg), vec![1]);
        assert_eq!(plan(40_000, None, 5, &cfg), vec![1, 2, 3]);
    }

    #[test]
    fn depth_is_capped_by_remaining_episodes() {
        let cfg = config();
        assert_eq!(plan(40_000, Some(80), 2, &cfg), vec![1, 2]);
        assert_eq!(plan(40_000, Some(80), 1, &cfg), vec![1]);
    }

    #[test]
    fn ledger_skips_done_and_backs_off_failures() {
        let mut ledger = PrefetchLedger::new(config());
        let key = "https://cdn/1.m3u8";
        assert!(ledger.should_try(key, 0));
        ledger.mark_failed(key, 0);
        // 退避 1s
        assert!(!ledger.should_try(key, 500));
        assert!(ledger.should_try(key, 1_100));
        ledger.mark_failed(key, 1_100);
        // 第二次翻倍到 2s
        assert!(!ledger.should_try(key, 1_100 + 1_900));
        assert!(ledger.should_try(key, 1_100 + 2_100));
        ledger.mark_done(key, 4_000);
        assert!(!ledger.should_try(key, 9_000), "已成功的不该再预取");
        assert!(ledger.is_done(key));
        ledger.forget(key);
        assert!(ledger.should_try(key, 9_000));
    }

    #[test]
    fn backoff_is_capped() {
        let cfg = config();
        let cap = cfg.retry_max_ms;
        let mut ledger = PrefetchLedger::new(cfg);
        let mut now = 0;
        for _ in 0..12 {
            ledger.mark_failed("bad", now);
            now += 100_000;
        }
        // 冷却窗口以「最后一次 mark_failed 的时刻」为基准。
        // 早先用的是循环结束后又推进了 100s 的 now，那条断言恒真、根本没测到上限。
        let last = now - 100_000;
        assert!(ledger.cooling("bad", last + cap - 1), "上限之内仍应处于冷却");
        assert!(!ledger.cooling("bad", last + cap), "冷却恰好在 retry_max_ms 处结束");
        assert!(!ledger.cooling("bad", last + cap + 1), "越过上限不该还在冷却");
        // 已经封顶之后再失败，窗口长度不变（不会一路翻倍）
        let mut early = PrefetchLedger::new(config());
        for step in 0..4 {
            early.mark_failed("bad", step * 100_000);
        }
        let early_last = 3 * 100_000;
        assert!(early.cooling("bad", early_last + cap - 1));
        assert!(!early.cooling("bad", early_last + cap));
    }

    #[test]
    fn backoff_never_wraps_the_clock() {
        // 时钟贴近 u64::MAX：退避必须 saturating，回绕会把「还在冷却」算成「早已结束」
        let mut ledger = PrefetchLedger::new(config());
        ledger.mark_failed("edge", u64::MAX - 1);
        assert!(ledger.cooling("edge", u64::MAX - 1));
        assert!(!ledger.should_try("edge", u64::MAX - 1));
    }

    #[test]
    fn ledger_capacity_is_bounded() {
        let mut ledger = PrefetchLedger::new(config());
        for index in 0..10 {
            ledger.mark_done(&format!("key-{index}"), index);
        }
        assert_eq!(ledger.len(), 4, "超出容量应淘汰最早的记录");
        assert!(!ledger.is_done("key-0"));
        assert!(ledger.is_done("key-9"));
    }

    #[test]
    fn key_distinguishes_headers_and_referer() {
        let base = PrefetchTarget {
            url: "https://cdn/1.m3u8".into(),
            referer: "https://site/".into(),
            hdr: Some("a".into()),
            kind: PrefetchKind::Manifest,
            offset: 1,
        };
        let same = base.clone();
        let other_hdr = PrefetchTarget { hdr: Some("b".into()), ..base.clone() };
        let other_ref = PrefetchTarget { referer: "https://other/".into(), ..base.clone() };
        assert_eq!(PrefetchLedger::key(&base), PrefetchLedger::key(&same));
        assert_ne!(PrefetchLedger::key(&base), PrefetchLedger::key(&other_hdr));
        assert_ne!(PrefetchLedger::key(&base), PrefetchLedger::key(&other_ref));
    }

    #[test]
    fn clear_resets_everything() {
        let mut ledger = PrefetchLedger::new(config());
        ledger.mark_done("a", 0);
        ledger.mark_failed("b", 0);
        ledger.clear();
        assert!(ledger.is_empty());
        assert!(ledger.should_try("a", 0));
        assert!(ledger.should_try("b", 0));
    }
}
