// ═══════════════════════════════════════════════════════════════════════════════
// 多线路竞速
//
// 同一集往往有多条线路（TVBox 的 urls[]、插件返回的多个地址、采集站的不同分组）。
// 这里并发做「轻量探测」（HEAD，失败再退化为 Range 首字节 GET），
// 按实测延迟 + 历史 EWMA 打分排序，并在超时预算后立刻返回可用结果，
// 避免按顺序一路路串行试到超时。
// 主机 EWMA 与冷却记录在进程内，供后续播放/换线复用。
// ═══════════════════════════════════════════════════════════════════════════════

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::stream::{FuturesUnordered, StreamExt};

/// 同时探测的线路数
pub const MAX_PARALLEL: usize = 3;
/// 单次竞速的整体预算
pub const RACE_BUDGET: Duration = Duration::from_millis(2500);
/// 单条线路探测预算
pub const PROBE_BUDGET: Duration = Duration::from_millis(2500);
/// 主机失败冷却：基础 15 秒，最多 4 次翻倍
const HOST_BASE_COOLDOWN: Duration = Duration::from_secs(15);
const HOST_MAX_COOLDOWN: Duration = Duration::from_secs(60);
const HOST_STATS_LIMIT: usize = 64;

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub accept_ranges: bool,
    pub size: u64,
    pub status: u16,
}

impl ProbeResult {
    pub fn failed(latency_ms: u64, status: u16) -> Self {
        ProbeResult { ok: false, latency_ms, accept_ranges: false, size: 0, status }
    }
}

#[derive(Debug, Clone)]
pub struct LineOutcome {
    /// 调用方给定的线路序号
    pub index: usize,
    pub host: String,
    pub result: Option<ProbeResult>,
}

impl LineOutcome {
    pub fn is_usable(&self) -> bool {
        self.result.as_ref().is_some_and(|item| item.ok)
    }
}

/// 打分：实测延迟为主，历史 EWMA 做稳定性加权（分数越小越好）
pub fn score_of(latency_ms: u64, ewma_ms: Option<u64>) -> u64 {
    match ewma_ms {
        Some(ewma) if ewma > 0 => ((latency_ms as f64) * 0.7 + (ewma as f64) * 0.3) as u64,
        _ => latency_ms,
    }
}

/// 按可用性 + 打分排序，返回线路序号顺序（失败者排在最后，冷却中的主机更靠后）
pub fn rank_outcomes(outcomes: &[LineOutcome]) -> Vec<usize> {
    let mut keyed: Vec<(bool, u64, u8, usize)> = outcomes
        .iter()
        .map(|item| {
            let latency = item.result.as_ref().map(|r| r.latency_ms).unwrap_or(u64::MAX);
            let usable = item.is_usable();
            let ewma = host_hint(&item.host);
            (
                // 首键取「不可用」：排序后不可用的线路自然落到末尾
                !usable,
                if usable { score_of(latency, ewma) } else { u64::MAX },
                if !usable && host_cooling(&item.host) { 1 } else { 0 },
                item.index,
            )
        })
        .collect();
    keyed.sort_unstable();
    keyed.into_iter().map(|item| item.3).collect()
}

#[derive(Debug, Clone)]
pub struct HostStat {
    pub host: String,
    pub ok: u32,
    pub fail: u32,
    pub consecutive_fails: u32,
    pub ewma_ms: u64,
    cooldown_until: Option<Instant>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct HostSnapshot {
    pub host: String,
    pub ok: u32,
    pub fail: u32,
    pub ewma_ms: u64,
    pub cooling: bool,
}

static HOSTS: OnceLock<Mutex<HashMap<String, HostStat>>> = OnceLock::new();

fn hosts() -> &'static Mutex<HashMap<String, HostStat>> {
    HOSTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 记录一次探测结果：成功刷新 EWMA，失败进入指数退避冷却
pub fn record(host: &str, ok: bool, latency_ms: u64) {
    if host.is_empty() {
        return;
    }
    let Ok(mut map) = hosts().lock() else {
        return;
    };
    if map.len() >= HOST_STATS_LIMIT && !map.contains_key(host) {
        // 简单容量保护：清掉最久没更新的一条
        let oldest = map
            .iter()
            .min_by_key(|(_, stat)| stat.ok + stat.fail)
            .map(|(key, _)| key.clone());
        if let Some(key) = oldest {
            map.remove(&key);
        }
    }
    let entry = map.entry(host.to_string()).or_insert_with(|| HostStat {
        host: host.to_string(),
        ok: 0,
        fail: 0,
        consecutive_fails: 0,
        ewma_ms: 0,
        cooldown_until: None,
    });
    if ok {
        entry.ok += 1;
        entry.consecutive_fails = 0;
        entry.cooldown_until = None;
        let sample = latency_ms.max(1);
        entry.ewma_ms = if entry.ewma_ms == 0 {
            sample
        } else {
            ((entry.ewma_ms as f64) * 0.65 + (sample as f64) * 0.35) as u64
        };
    } else {
        entry.fail += 1;
        entry.consecutive_fails += 1;
        let steps = entry.consecutive_fails.min(3).saturating_sub(1);
        let backoff = HOST_BASE_COOLDOWN.mul_f64(2f64.powi(steps as i32)).min(HOST_MAX_COOLDOWN);
        entry.cooldown_until = Some(Instant::now() + backoff);
    }
}

/// 该主机的历史平均延迟（无记录时 None）
pub fn host_hint(host: &str) -> Option<u64> {
    hosts().lock().ok().and_then(|map| {
        map.get(host)
            .filter(|stat| stat.ewma_ms > 0)
            .map(|stat| stat.ewma_ms)
    })
}

/// 主机是否处于失败冷却期（用于跳过明显坏的线路）
pub fn host_cooling(host: &str) -> bool {
    hosts()
        .lock()
        .ok()
        .and_then(|map| {
            map.get(host)
                .and_then(|stat| stat.cooldown_until)
                .map(|until| until > Instant::now())
        })
        .unwrap_or(false)
}

pub fn snapshot() -> Vec<HostSnapshot> {
    let Ok(map) = hosts().lock() else {
        return Vec::new();
    };
    let now = Instant::now();
    let mut rows: Vec<HostSnapshot> = map
        .values()
        .map(|stat| HostSnapshot {
            host: stat.host.clone(),
            ok: stat.ok,
            fail: stat.fail,
            ewma_ms: stat.ewma_ms,
            cooling: stat.cooldown_until.is_some_and(|until| until > now),
        })
        .collect();
    rows.sort_by(|a, b| {
        a.cooling
            .cmp(&b.cooling)
            .then(a.ewma_ms.cmp(&b.ewma_ms).then(a.host.cmp(&b.host)))
    });
    rows
}

/// 并发探测前 `MAX_PARALLEL` 条线路：整体受 `budget` 限制，先完成的先生效；
/// 未参与竞速或超预算未返回的线路结果为 `None`，由调用方按顺序兜底。
/// 探测结果同时写入主机 EWMA / 冷却记录。
pub async fn race<F, Fut>(
    targets: Vec<(usize, String)>,
    budget: Duration,
    mut probe: F,
) -> Vec<LineOutcome>
where
    F: FnMut(usize, String) -> Fut,
    Fut: Future<Output = ProbeResult>,
{
    let racing: Vec<(usize, String)> = targets.iter().take(MAX_PARALLEL.max(1)).cloned().collect();
    let queued: Vec<(usize, String)> = targets.iter().skip(MAX_PARALLEL.max(1)).cloned().collect();

    let mut tasks = FuturesUnordered::new();
    for (index, host) in &racing {
        let index = *index;
        let result = probe(index, host.clone());
        tasks.push(async move {
            let started = Instant::now();
            let outcome = tokio::time::timeout(PROBE_BUDGET, result).await;
            let mut probe_result = match outcome {
                Ok(value) => value,
                Err(_) => ProbeResult::failed(started.elapsed().as_millis() as u64, 0),
            };
            if probe_result.latency_ms == 0 {
                probe_result.latency_ms = started.elapsed().as_millis().max(1) as u64;
            }
            (index, probe_result)
        });
    }

    let mut finished: HashMap<usize, ProbeResult> = HashMap::new();
    let deadline = Instant::now() + budget;
    while !tasks.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, tasks.next()).await {
            Ok(Some((index, result))) => {
                record(&result_host(&racing, index), result.ok, result.latency_ms);
                finished.insert(index, result);
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }

    let mut outcomes = Vec::with_capacity(targets.len());
    for (index, host) in racing {
        outcomes.push(LineOutcome { index, host: host.clone(), result: finished.remove(&index) });
    }
    for (index, host) in queued {
        outcomes.push(LineOutcome { index, host, result: None });
    }
    outcomes
}

fn result_host(racing: &[(usize, String)], index: usize) -> String {
    racing
        .iter()
        .find(|(entry, _)| *entry == index)
        .map(|(_, host)| host.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn races_lines_and_marks_unranked_as_absent() {
        let targets = vec![
            (0usize, "slow.example".to_string()),
            (1usize, "fast.example".to_string()),
            (2usize, "bad.example".to_string()),
            (3usize, "queued.example".to_string()),
        ];
        let outcomes = race(targets, Duration::from_millis(600), |index, _host| async move {
            match index {
                0 => {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    ProbeResult { ok: true, latency_ms: 120, accept_ranges: true, size: 10, status: 206 }
                }
                1 => ProbeResult { ok: true, latency_ms: 20, accept_ranges: false, size: 10, status: 200 },
                _ => ProbeResult::failed(30, 502),
            }
        })
        .await;
        assert_eq!(outcomes.len(), 4);
        let order = rank_outcomes(&outcomes);
        assert_eq!(order[0], 1, "延迟低的线路应排在最前");
        assert_eq!(order[1], 0);
        // 超出并发上限的线路不参与竞速
        let queued = outcomes.iter().find(|item| item.index == 3).expect("包含排队线路");
        assert!(queued.result.is_none());
    }

    #[tokio::test]
    async fn gives_up_when_budget_expires() {
        let targets = vec![(0usize, "hang.example".to_string())];
        let outcomes = race(targets, Duration::from_millis(60), |_index, _host| async move {
            tokio::time::sleep(Duration::from_millis(3000)).await;
            ProbeResult { ok: true, latency_ms: 3000, accept_ranges: false, size: 0, status: 200 }
        })
        .await;
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].result.is_none(), "超预算不应阻塞调用方");
    }

    fn outcome(index: usize, host: &str, ok: bool, latency_ms: u64) -> LineOutcome {
        LineOutcome {
            index,
            host: host.to_string(),
            result: Some(ProbeResult {
                ok,
                latency_ms,
                accept_ranges: ok,
                size: if ok { 1024 } else { 0 },
                status: if ok { 206 } else { 502 },
            }),
        }
    }

    #[test]
    fn ranks_usable_lines_before_failures() {
        let outcomes = vec![
            outcome(0, "slow.example", true, 900),
            outcome(1, "bad.example", false, 2500),
            outcome(2, "fast.example", true, 120),
        ];
        let order = rank_outcomes(&outcomes);
        assert_eq!(order[0], 2);
        assert_eq!(order[1], 0);
        assert_eq!(order[2], 1);
    }

    #[test]
    fn keeps_original_order_when_all_failed_or_single() {
        let outcomes = vec![outcome(0, "a.example", false, 100), outcome(1, "b.example", false, 50)];
        assert_eq!(rank_outcomes(&outcomes), vec![0, 1]);
        assert_eq!(rank_outcomes(&[outcome(3, "c.example", true, 10)]), vec![3]);
        assert_eq!(rank_outcomes(&[]), Vec::<usize>::new());
    }

    #[test]
    fn blends_history_latency_into_score() {
        assert_eq!(score_of(200, None), 200);
        assert_eq!(score_of(200, Some(0)), 200);
        // 历史记录差会让同样实测延迟的分数变高
        assert!(score_of(200, Some(1000)) > score_of(200, Some(100)));
    }

    #[test]
    fn cooling_hosts_sink_below_other_failures() {
        // 独立主机名，避免与其他用例的全局记录互相影响
        record("cooling-rank-bad.example", false, 3000);
        assert!(host_cooling("cooling-rank-bad.example"));
        let outcomes = vec![
            outcome(0, "cooling-rank-bad.example", false, 100),
            outcome(1, "cooling-rank-fresh.example", false, 900),
        ];
        assert_eq!(rank_outcomes(&outcomes), vec![1, 0]);
    }
}
