// 每集播放进度（秒）

use super::{now_ms, with_conn};
use serde::Serialize;

#[derive(Debug, Serialize, Clone)]
pub struct ProgressRow {
    pub title: String,
    pub episode: String,
    pub seconds: f64,
}

pub fn progress_list() -> Vec<ProgressRow> {
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT title, episode, seconds FROM watch_progress ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ProgressRow {
                title: row.get(0)?,
                episode: row.get(1)?,
                seconds: row.get(2)?,
            })
        })?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// 写入进度；seconds ≤ 0 视作清除（保留旧的清除语义）
pub fn progress_set(title: &str, episode: &str, seconds: f64) {
    if title.trim().is_empty() {
        return;
    }
    if seconds <= 0.0 || !seconds.is_finite() {
        progress_clear(title, episode);
        return;
    }
    let _ = with_conn(|conn| {
        conn.execute(
            "INSERT INTO watch_progress (title, episode, seconds, updated_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(title, episode) DO UPDATE SET \
               seconds = excluded.seconds, updated_at = excluded.updated_at",
            rusqlite::params![title, episode, seconds, now_ms()],
        )
    });
}

pub fn progress_clear(title: &str, episode: &str) {
    let _ = with_conn(|conn| {
        conn.execute(
            "DELETE FROM watch_progress WHERE title = ?1 AND episode = ?2",
            rusqlite::params![title, episode],
        )
    });
}
