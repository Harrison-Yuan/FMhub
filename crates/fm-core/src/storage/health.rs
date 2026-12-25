// 源健康状态持久化（替代原先的 ~/.awesome-zhuiju/source-health.json）
//
// 这一层只存「跨进程还有意义」的东西：健康追踪器的可持久化快照
// （`HealthRecord`，全相对量）与代理偏好。旧版只有 fail_count 一列，
// 重启就等于观测清零，5 分钟内会重复撞已知死源。

use super::with_conn;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthRow {
    pub url: String,
    /// 旧版口径，保留给升级前的读取方；新逻辑一律看 `stats`
    pub fail_count: u32,
    pub via_proxy: bool,
    /// 最近一次尝试时间（Unix 秒）
    pub updated_at: i64,
    /// `fm_media::health::HealthRecord` 的 JSON；升级前的老记录为 None
    pub stats: Option<String>,
}

pub fn health_load() -> Vec<HealthRow> {
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT url, fail_count, via_proxy, updated_at, stats FROM source_health",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(HealthRow {
                url: row.get(0)?,
                fail_count: row.get::<_, i64>(1)?.max(0) as u32,
                via_proxy: row.get::<_, i64>(2)? != 0,
                updated_at: row.get(3)?,
                stats: row
                    .get::<_, String>(4)
                    .ok()
                    .filter(|value| !value.is_empty()),
            })
        })?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// 整体替换健康快照（调用方只传需要跨重启记住的源：判定失效或必须走代理的）
pub fn health_save(rows: &[HealthRow]) {
    let _ = with_conn(|conn| {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM source_health", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO source_health (url, fail_count, via_proxy, updated_at, stats) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for row in rows {
                let _ = stmt.execute(rusqlite::params![
                    row.url,
                    row.fail_count as i64,
                    if row.via_proxy { 1 } else { 0 },
                    row.updated_at,
                    row.stats.clone().unwrap_or_default()
                ]);
            }
        }
        tx.commit()
    });
}
