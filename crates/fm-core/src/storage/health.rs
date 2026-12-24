// 源健康状态持久化（替代原先的 ~/.awesome-zhuiju/source-health.json）

use super::with_conn;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthRow {
    pub url: String,
    pub fail_count: u32,
    pub via_proxy: bool,
    /// 最近一次尝试时间（Unix 秒）
    pub updated_at: i64,
}

pub fn health_load() -> Vec<HealthRow> {
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT url, fail_count, via_proxy, updated_at FROM source_health",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(HealthRow {
                url: row.get(0)?,
                fail_count: row.get::<_, i64>(1)?.max(0) as u32,
                via_proxy: row.get::<_, i64>(2)? != 0,
                updated_at: row.get(3)?,
            })
        })?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// 整体替换健康快照（调用方只传需要持久化的源：失效或需代理的）
pub fn health_save(rows: &[HealthRow]) {
    let _ = with_conn(|conn| {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM source_health", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO source_health (url, fail_count, via_proxy, updated_at) \
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for row in rows {
                let _ = stmt.execute(rusqlite::params![
                    row.url,
                    row.fail_count as i64,
                    if row.via_proxy { 1 } else { 0 },
                    row.updated_at
                ]);
            }
        }
        tx.commit()
    });
}
