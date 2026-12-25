//! 主机 / 数据源的健康追踪
//!
//! 同一套逻辑既能用来给「同一集的多条播放线路」排序（键 = CDN 主机名），
//! 也能用来判断「某个采集源还活着吗、出片率如何」（键 = 源地址）——
//! 区别只是键的语义，指标是一样的：
//!
//! - 延迟 EWMA：新样本权重可调，避免一次抖动就把线路判死
//! - 连续失败 → 指数退避冷却：坏节点在冷却期内不再被优先选中
//! - 出片率：请求成功 ≠ 有内容。源能连通但返回空列表，对播放器就是坏源
//!
//! 择优只认一个口径：[`Verdict::rank`]（Healthy > Unknown > Shaky > Down）。
//! 「没样本」排在「慢」之前——没数据不等于差，否则新源永远抢不到探测机会。
//!
//! 时间一律由调用方传入（[`MonoMs`]，单调时钟毫秒），因此不依赖真实时钟，
//! 冷却与老化逻辑可以直接单测。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// 单调时钟毫秒。由调用方换算（例如 `Instant::now()` 相对某个起点）。
pub type MonoMs = u64;

/// 综合判定。**择优顺序由 [`Verdict::rank`] 定义，不靠 derive 的字段顺序**
/// （枚举声明顺序只是 `Unknown, Down, Shaky, Healthy` 这个可读列表，
/// 一旦拿它当排序键就会得出「没样本比慢节点还差」的错误结论）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Verdict {
    /// 完全没有样本
    Unknown,
    /// 近期失败或仍在冷却
    Down,
    /// 能用但慢 / 出片率低
    Shaky,
    /// 正常
    Healthy,
}

impl Verdict {
    /// 择优等级（0–3），越大越该被选中。**这是唯一的排序口径**：
    /// [`HealthTracker::score`] 与 [`HealthTracker::snapshot`] 都走它。
    ///
    /// 关键点：`Unknown` 排在 `Shaky` **之前**。没有样本 ≠ 差——新线路、刚重启的
    /// 进程、刚加进来的源都是 Unknown，若把它们踩在 Shaky 之下，它们永远拿不到
    /// 探测机会，坏的线路一旦被判 Shaky 就再也翻不了身（冷启动饿死）。
    /// 但 Unknown 也不该高过 Healthy：已有证据表明能用的线路优先。
    pub fn rank(self) -> u8 {
        match self {
            Verdict::Healthy => 3,
            Verdict::Unknown => 2,
            Verdict::Shaky => 1,
            Verdict::Down => 0,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct HealthConfig {
    /// 连续失败达到该次数即判定 Down
    pub down_after: u32,
    /// 首次失败冷却时长（毫秒），之后按 2 的幂翻倍
    pub cooldown_base_ms: MonoMs,
    /// 冷却时长上限
    pub cooldown_max_ms: MonoMs,
    /// 新样本权重（0–1）。0.35 ≈ 老数据留 65%
    pub ewma_alpha: f64,
    /// 延迟超过该值视为「慢」
    pub slow_ms: MonoMs,
    /// 样本数达到该值后才用出片率判定
    pub yield_min_probes: u32,
    /// 出片率低于该值视为「慢/差」（0–1）
    pub yield_floor: f64,
    /// 超过这么久没有新样本就退回 [`Verdict::Unknown`]。
    ///
    /// 没有这一条，一次网络抖动留下的三连失败会把源**永久**判死：判定只按
    /// 「连续失败次数」算，而冷却最长只有 `cooldown_max_ms`。留出这个窗口，
    /// 久未使用的源才会被重新纳入候选，巡检也才有机会把它救回来。
    pub stale_ms: MonoMs,
    /// 最多记多少个键，超出时淘汰最久没更新的
    pub max_entries: usize,
}

impl Default for HealthConfig {
    fn default() -> Self {
        HealthConfig {
            down_after: 3,
            cooldown_base_ms: 15_000,
            cooldown_max_ms: 60_000,
            ewma_alpha: 0.35,
            slow_ms: 1_500,
            yield_min_probes: 4,
            yield_floor: 0.35,
            stale_ms: 300_000,
            max_entries: 128,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Record {
    ok: u32,
    fail: u32,
    consecutive_fails: u32,
    ewma_ms: Option<MonoMs>,
    /// 出片率分子分母：连通性 OK 之后，是否真的拿到了可用内容
    probes: u32,
    yields: u32,
    cooldown_until: Option<MonoMs>,
    updated_at: MonoMs,
}

/// 一个键的当前健康状况（给 UI / 诊断用）
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthSnapshot {
    pub key: String,
    pub ok: u32,
    pub fail: u32,
    pub consecutive_fails: u32,
    pub ewma_ms: Option<MonoMs>,
    pub cooling: bool,
    pub verdict: Verdict,
    pub yield_rate: Option<f64>,
    pub probes: u32,
    pub age_ms: MonoMs,
}

#[derive(Debug, Clone)]
pub struct HealthTracker {
    config: HealthConfig,
    records: HashMap<String, Record>,
}

impl Default for HealthTracker {
    fn default() -> Self {
        HealthTracker::new(HealthConfig::default())
    }
}

impl HealthTracker {
    pub fn new(config: HealthConfig) -> Self {
        HealthTracker { config, records: HashMap::new() }
    }

    pub fn config(&self) -> &HealthConfig {
        &self.config
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// 记一次连通性结果（成功带延迟，失败带原因）
    pub fn record_probe(&mut self, key: &str, ok: bool, latency_ms: MonoMs, at: MonoMs) {
        if key.is_empty() {
            return;
        }
        self.prune(at);
        let entry = self.records.entry(key.to_string()).or_default();
        entry.updated_at = at;
        let sample = latency_ms.max(1);
        if ok {
            entry.ok += 1;
            entry.consecutive_fails = 0;
            entry.cooldown_until = None;
            entry.ewma_ms = Some(match entry.ewma_ms {
                Some(current) => blend(current, sample, self.config.ewma_alpha),
                None => sample,
            });
        } else {
            entry.fail += 1;
            entry.consecutive_fails += 1;
            // 位移步数必须封顶：`down_after` 由调用方配置，配成 >63 会让 `1 << steps` 直接 panic。
            // 上限取 6（与本 crate 其它退避点一致），再大也早已撞到 cooldown_max_ms。
            let steps = entry
                .consecutive_fails
                .min(self.config.down_after.max(1))
                .min(6)
                .saturating_sub(1);
            let backoff = self
                .config
                .cooldown_base_ms
                .saturating_mul(1u64 << steps)
                .min(self.config.cooldown_max_ms);
            entry.cooldown_until = Some(at.saturating_add(backoff));
        }
    }

    /// 记一次「有没有真拿到内容」：连通但空结果也要计入，才能识别空壳源
    pub fn record_yield(&mut self, key: &str, produced: bool, at: MonoMs) {
        if key.is_empty() {
            return;
        }
        self.prune(at);
        let entry = self.records.entry(key.to_string()).or_default();
        entry.updated_at = at;
        entry.probes += 1;
        if produced {
            entry.yields += 1;
        }
    }

    pub fn ewma(&self, key: &str) -> Option<MonoMs> {
        self.records.get(key).and_then(|record| record.ewma_ms)
    }

    pub fn cooling(&self, key: &str, at: MonoMs) -> bool {
        self.records
            .get(key)
            .and_then(|record| record.cooldown_until)
            .is_some_and(|until| until > at)
    }

    pub fn yield_rate(&self, key: &str) -> Option<f64> {
        let record = self.records.get(key)?;
        if record.probes == 0 {
            return None;
        }
        Some(record.yields as f64 / record.probes as f64)
    }

    /// 当前判定。**没做过连通性探测的记录一律 Unknown**（不是 Healthy 也不是 Shaky），
    /// 除非出片样本已经证明它空壳 —— 那才是有证据的差。
    ///
    /// 同理，样本太旧也算「没证据」：`stale_ms` 之前的一次三连失败不该永久判死，
    /// 否则源再也没有回到候选池的机会。
    pub fn verdict(&self, key: &str, at: MonoMs) -> Verdict {
        let Some(record) = self.records.get(key) else {
            return Verdict::Unknown;
        };
        // 冷却是硬闸，与样本新旧无关：没到点就是不能用
        if self.cooling(key, at) {
            return Verdict::Down;
        }
        if record.updated_at.saturating_add(self.config.stale_ms) <= at {
            return Verdict::Unknown;
        }
        if record.consecutive_fails >= self.config.down_after {
            return Verdict::Down;
        }
        let poor = self.yield_rate(key).is_some_and(|rate| {
            record.probes >= self.config.yield_min_probes && rate < self.config.yield_floor
        });
        if record.ok + record.fail == 0 {
            // 只记过出片、没测过延迟：延迟维度无从判断，别假装它是 Healthy
            return if poor { Verdict::Shaky } else { Verdict::Unknown };
        }
        let slow = record.ewma_ms.is_some_and(|ms| ms > self.config.slow_ms);
        if slow || poor {
            return Verdict::Shaky;
        }
        Verdict::Healthy
    }

    /// 排序权重：越大越该被选中。用于源列表排序、线路择优。
    /// 就是 [`Verdict::rank`]，排序口径只有这一处定义。
    pub fn score(&self, key: &str, at: MonoMs) -> u8 {
        self.verdict(key, at).rank()
    }

    pub fn forget(&mut self, key: &str) {
        self.records.remove(key);
    }

    /// 容量保护：淘汰「最久没更新」的一条
    fn prune(&mut self, _at: MonoMs) {
        if self.records.len() < self.config.max_entries {
            return;
        }
        let oldest = self
            .records
            .iter()
            .min_by_key(|(_, record)| record.updated_at)
            .map(|(key, _)| key.clone());
        if let Some(key) = oldest {
            self.records.remove(&key);
        }
    }

    /// 全量快照，按「择优等级 → 延迟」降序排列，可直接丢给前端展示。
    /// 排序口径与 [`HealthTracker::score`] 完全一致（都来自 [`Verdict::rank`]），
    /// 所以「score 高」与「排前面」永远不会互相矛盾。
    pub fn snapshot(&self, at: MonoMs) -> Vec<HealthSnapshot> {
        let mut rows: Vec<HealthSnapshot> = self
            .records
            .iter()
            .map(|(key, record)| HealthSnapshot {
                key: key.clone(),
                ok: record.ok,
                fail: record.fail,
                consecutive_fails: record.consecutive_fails,
                ewma_ms: record.ewma_ms,
                cooling: self.cooling(key, at),
                verdict: self.verdict(key, at),
                yield_rate: self.yield_rate(key),
                probes: record.probes,
                age_ms: at.saturating_sub(record.updated_at),
            })
            .collect();
        rows.sort_by(|a, b| {
            b.verdict
                .rank()
                .cmp(&a.verdict.rank())
                .then_with(|| {
                    a.ewma_ms
                        .unwrap_or(u64::MAX)
                        .cmp(&b.ewma_ms.unwrap_or(u64::MAX))
                })
        });
        rows
    }
    /// 导出全部状态用于落盘（重启后不必从零重新观察一轮）。
    /// 只导有证据的键，空记录没意义。
    pub fn dump(&self, at: MonoMs) -> Vec<HealthRecord> {
        self.records
            .iter()
            .map(|(key, record)| HealthRecord {
                key: key.clone(),
                ok: record.ok,
                fail: record.fail,
                consecutive_fails: record.consecutive_fails,
                ewma_ms: record.ewma_ms,
                probes: record.probes,
                yields: record.yields,
                cooldown_left_ms: record
                    .cooldown_until
                    .map(|until| until.saturating_sub(at))
                    .unwrap_or(0),
                age_ms: at.saturating_sub(record.updated_at),
            })
            .collect()
    }

    /// 从落盘状态恢复。已经过期的冷却不再恢复（那是上个进程留下的时限），
    /// 超出容量的键直接忽略，避免一次恢复就把淘汰逻辑挤爆。
    pub fn restore(&mut self, records: &[HealthRecord], at: MonoMs) {
        for item in records {
            if item.key.is_empty() || self.records.len() >= self.config.max_entries {
                continue;
            }
            self.records.insert(
                item.key.clone(),
                Record {
                    ok: item.ok,
                    fail: item.fail,
                    consecutive_fails: item.consecutive_fails,
                    ewma_ms: item.ewma_ms,
                    probes: item.probes,
                    yields: item.yields,
                    cooldown_until: match item.cooldown_left_ms {
                        0 => None,
                        left => Some(at.saturating_add(left)),
                    },
                    updated_at: at.saturating_sub(item.age_ms),
                },
            );
        }
    }
}

/// 可持久化的单键状态（[`HealthTracker::dump`] / [`HealthTracker::restore`]）
///
/// 存的全是**相对量**：`cooldown_left_ms` 是「还剩多久出冷却」，`age_ms` 是
/// 「距上次更新过了多久」。因为 [`MonoMs`] 是单调时钟（本进程起点为 0），
/// 绝对毫秒数换一次进程就毫无意义，直接落盘会把恢复后的判定全算错。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthRecord {
    pub key: String,
    pub ok: u32,
    pub fail: u32,
    pub consecutive_fails: u32,
    pub ewma_ms: Option<MonoMs>,
    pub probes: u32,
    pub yields: u32,
    pub cooldown_left_ms: MonoMs,
    pub age_ms: MonoMs,
}

/// 指数加权平均：`alpha` 是新样本权重
pub fn blend(current: MonoMs, sample: MonoMs, alpha: f64) -> MonoMs {
    let alpha = alpha.clamp(0.05, 0.95);
    ((current as f64) * (1.0 - alpha) + (sample as f64) * alpha).round() as MonoMs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker() -> HealthTracker {
        HealthTracker::new(HealthConfig { max_entries: 8, ..Default::default() })
    }

    #[test]
    fn unknown_until_first_sample() {
        let subject = tracker();
        assert_eq!(subject.verdict("a.example", 0), Verdict::Unknown);
        assert_eq!(subject.score("a.example", 0), 2);
        assert_eq!(subject.ewma("a.example"), None);
    }

    #[test]
    fn first_success_seeds_the_ewma() {
        let mut subject = tracker();
        subject.record_probe("a.example", true, 200, 1_000);
        assert_eq!(subject.ewma("a.example"), Some(200));
        assert_eq!(subject.verdict("a.example", 1_000), Verdict::Healthy);
    }

    #[test]
    fn ewma_damps_a_single_spike() {
        let mut subject = tracker();
        subject.record_probe("a.example", true, 200, 0);
        subject.record_probe("a.example", true, 4_000, 10);
        let blended = subject.ewma("a.example").unwrap_or_default();
        assert!(blended > 200 && blended < 4_000, "应当落在两个样本之间：{blended}");
        // 再补几个正常样本，判定回到健康
        for index in 0..4 {
            subject.record_probe("a.example", true, 220, 20 + index);
        }
        assert_eq!(subject.verdict("a.example", 40), Verdict::Healthy);
    }

    #[test]
    fn slow_host_is_shaky_not_down() {
        let mut subject = tracker();
        subject.record_probe("slow.example", true, 5_000, 0);
        assert_eq!(subject.verdict("slow.example", 0), Verdict::Shaky);
        assert_eq!(subject.score("slow.example", 0), 1);
    }

    #[test]
    fn consecutive_failments_cool_down_with_backoff() {
        let mut subject = tracker();
        subject.record_probe("bad.example", false, 3_000, 0);
        assert!(subject.cooling("bad.example", 0));
        // 默认首次冷却 15s
        assert!(!subject.cooling("bad.example", 15_000));
        subject.record_probe("bad.example", false, 3_000, 16_000);
        // 第二次 30s
        assert!(subject.cooling("bad.example", 16_000 + 29_000));
        assert!(!subject.cooling("bad.example", 16_000 + 31_000));
        subject.record_probe("bad.example", false, 3_000, 50_000);
        assert_eq!(subject.verdict("bad.example", 50_000), Verdict::Down);
        // 冷却上限 60s，不会无限翻倍
        assert!(subject.cooling("bad.example", 50_000 + 60_000 - 1));
        assert!(!subject.cooling("bad.example", 50_000 + 60_000 + 1));
    }

    #[test]
    fn success_clears_cooldown() {
        let mut subject = tracker();
        subject.record_probe("x.example", false, 3_000, 0);
        assert!(subject.cooling("x.example", 0));
        subject.record_probe("x.example", true, 100, 1_000);
        assert!(!subject.cooling("x.example", 1_000));
        assert_eq!(subject.verdict("x.example", 1_000), Verdict::Healthy);
    }

    #[test]
    fn reachable_but_empty_source_is_shaky() {
        let mut subject = tracker();
        // 连通了 6 次，但只有 1 次真拿到内容
        for index in 0..6 {
            subject.record_probe("empty.source", true, 120, index);
            subject.record_yield("empty.source", index == 0, index);
        }
        assert_eq!(subject.verdict("empty.source", 10), Verdict::Shaky);
        let rate = subject.yield_rate("empty.source").unwrap_or_default();
        assert!(rate > 0.15 && rate < 0.2, "出片率应为 1/6：{rate}");
    }

    #[test]
    fn snapshot_orders_good_before_bad() {
        let mut subject = tracker();
        subject.record_probe("fast", true, 100, 0);
        subject.record_probe("slow", true, 9_000, 0);
        subject.record_probe("dead", false, 9_000, 0);
        subject.record_probe("dead", false, 9_000, 1);
        subject.record_probe("dead", false, 9_000, 2);
        let keys: Vec<String> = subject.snapshot(3).into_iter().map(|row| row.key).collect();
        assert_eq!(keys.first().map(String::as_str), Some("fast"));
        assert_eq!(keys.last().map(String::as_str), Some("dead"));
    }

    #[test]
    fn rank_is_the_only_sorting_rule() {
        // 文档里说清的三件事，用断言钉住：好 > 没样本 > 慢 > 坏
        assert!(Verdict::Healthy.rank() > Verdict::Unknown.rank());
        assert!(Verdict::Unknown.rank() > Verdict::Shaky.rank(), "没样本不等于差");
        assert!(Verdict::Shaky.rank() > Verdict::Down.rank());
        assert_eq!(Verdict::Down.rank(), 0);
        assert_eq!(Verdict::Healthy.rank(), 3);
    }

    #[test]
    fn snapshot_puts_unknown_before_shaky_and_down_last() {
        let mut subject = tracker();
        subject.record_probe("fast", true, 100, 0); // Healthy
        subject.record_probe("slow", true, 9_000, 0); // Shaky：延迟超标
        subject.record_yield("fresh", true, 0); // Unknown：只有出片样本，没测过延迟
        for at in 0..3 {
            subject.record_probe("dead", false, 9_000, at); // Down
        }
        let rows = subject.snapshot(10_000);
        let keys: Vec<&str> = rows.iter().map(|row| row.key.as_str()).collect();
        assert_eq!(keys, vec!["fast", "fresh", "slow", "dead"]);
        assert_eq!(rows[1].verdict, Verdict::Unknown, "Unknown 排在 Shaky 之前");
        assert_eq!(
            keys.last().map(|key| *key),
            Some("dead"),
            "Down 一定垫底"
        );
        // 排序与 score 必须同源，两处口径不能互相矛盾
        let scores: Vec<u8> = rows
            .iter()
            .map(|row| subject.score(row.key.as_str(), 10_000))
            .collect();
        assert_eq!(scores, vec![3, 2, 1, 0]);
        let mut previous = u8::MAX;
        for score in scores {
            assert!(score <= previous, "snapshot 顺序必须按 score 降序");
            previous = score;
        }
    }

    #[test]
    fn absurd_down_after_neither_panics_nor_escapes_the_cap() {
        // down_after 没有上限：配成 100 时 1 << steps 曾经直接 panic（steps > 63）。
        // cooldown_base_ms 取极端值顺带验证乘法/加法都不溢出回绕。
        let mut subject = HealthTracker::new(HealthConfig {
            down_after: 100,
            cooldown_base_ms: u64::MAX / 2,
            cooldown_max_ms: 60_000,
            ..Default::default()
        });
        for at in 0..120u64 {
            subject.record_probe("bad.example", false, 3_000, at);
        }
        // 冷却严格封顶在 cooldown_max_ms：最后一次失败起 60s 内还在冷却，到点就出冷却
        assert!(subject.cooling("bad.example", 119 + 60_000 - 1));
        assert!(!subject.cooling("bad.example", 119 + 60_000));
        assert_eq!(subject.verdict("bad.example", 119), Verdict::Down);
        // 仍在 stale 窗口内（默认 300s），证据新鲜，判定照旧是 Down
        assert_eq!(subject.score("bad.example", 119 + 60_000), 0);
        // 时钟贴近 u64::MAX 时 saturating_add：回绕会把冷却误判成「早就结束了」
        subject.record_probe("edge", false, 3_000, u64::MAX - 10);
        assert!(subject.cooling("edge", u64::MAX - 1));
    }

    #[test]
    fn capacity_guard_drops_the_stalest_entry() {
        let mut subject = tracker();
        for index in 0..8 {
            subject.record_probe(&format!("host-{index}"), true, 100, index);
        }
        assert_eq!(subject.len(), 8);
        subject.record_probe("host-new", true, 100, 100);
        assert_eq!(subject.len(), 8, "超出上限应淘汰一条而不是无限增长");
        assert!(subject.ewma("host-new").is_some());
    }

    #[test]
    fn empty_keys_are_ignored() {
        let mut subject = tracker();
        subject.record_probe("", true, 100, 0);
        subject.record_yield("", true, 0);
        assert!(subject.is_empty());
    }

    #[test]
    fn stale_evidence_stops_being_evidence() {
        let mut subject = tracker();
        for at in 0..3 {
            subject.record_probe("dead.source", false, 3_000, at);
        }
        assert_eq!(subject.verdict("dead.source", 3), Verdict::Down);
        // 冷却早结束了，但三连失败还记着：窗口内仍是 Down
        assert_eq!(subject.verdict("dead.source", 40_000), Verdict::Down);
        // 太久没有任何新样本：判死不该是永久刑，放回候选池等下一次巡检
        assert_eq!(subject.verdict("dead.source", 3 + 300_001), Verdict::Unknown);
        // 一旦又有结果，立刻恢复判定能力
        subject.record_probe("dead.source", true, 180, 400_000);
        assert_eq!(subject.verdict("dead.source", 400_000), Verdict::Healthy);
    }

    #[test]
    fn cooldown_outlives_the_stale_window() {
        // 冷却是硬闸：即使样本已经旧到该 Unknown，没到点也不能用
        let mut subject = HealthTracker::new(HealthConfig {
            stale_ms: 1_000,
            cooldown_base_ms: 60_000,
            ..Default::default()
        });
        subject.record_probe("slow-to-recover", false, 3_000, 0);
        assert_eq!(subject.verdict("slow-to-recover", 50_000), Verdict::Down);
    }

    #[test]
    fn dump_and_restore_survive_a_clock_reset() {
        let mut subject = tracker();
        subject.record_probe("fast", true, 120, 10_000);
        for at in [20_000, 21_000, 22_000] {
            subject.record_probe("broken", false, 3_000, at);
        }
        subject.record_probe("broken", true, 900, 23_000);
        subject.record_probe("broken", false, 3_000, 24_000);
        let saved = subject.dump(30_000);
        assert_eq!(saved.len(), 2);

        // 新进程：单调时钟从 0 重新开始
        let mut revived = tracker();
        revived.restore(&saved, 1_000);
        for row in &saved {
            assert_eq!(
                revived.verdict(&row.key, 1_000),
                subject.verdict(&row.key, 30_000),
                "{} 的判定应跨进程一致",
                row.key
            );
            assert_eq!(revived.ewma(&row.key), subject.ewma(&row.key));
        }
        // 冷却按时限而非绝对时刻恢复：还剩多久，就再冷却多久
        let broken = saved.iter().find(|row| row.key == "broken").unwrap();
        assert!(broken.cooldown_left_ms > 0);
        assert!(revived.cooling("broken", 1_000));
        assert!(!revived.cooling("broken", 1_000 + broken.cooldown_left_ms));
    }

    #[test]
    fn restore_drops_expired_cooldown_and_empty_keys() {
        let mut subject = tracker();
        subject.record_probe("x", false, 3_000, 0);
        let mut saved = subject.dump(1_000);
        saved.push(HealthRecord {
            key: String::new(),
            ok: 9,
            fail: 9,
            consecutive_fails: 9,
            ewma_ms: Some(1),
            probes: 9,
            yields: 0,
            cooldown_left_ms: 50_000,
            age_ms: 0,
        });
        // 上个进程留下的冷却已经过期：不该再挡住新进程
        for row in saved.iter_mut() {
            row.cooldown_left_ms = 0;
        }
        let mut revived = tracker();
        revived.restore(&saved, 5_000);
        assert_eq!(revived.len(), 1, "空键不该被恢复");
        assert!(!revived.cooling("x", 5_000));
    }
}
