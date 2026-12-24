// 最近观看（继续观看入口）

use super::{now_ms, with_conn};
use serde::Serialize;

/// 最多保留的最近观看条数
const RECENT_KEEP: i64 = 30;

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RecentRow {
    pub title: String,
    pub poster: String,
    pub id: String,
    pub api_url: String,
    pub source_name: String,
    pub episode: String,
    /// 最近一次播放时间（毫秒时间戳）
    pub at: i64,
}

pub fn recent_list(limit: usize) -> Vec<RecentRow> {
    let limit = limit.clamp(1, 100) as i64;
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT title, poster, video_id, api_url, source_name, episode, watched_at \
             FROM recent_views ORDER BY watched_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |row| {
            Ok(RecentRow {
                title: row.get(0)?,
                poster: row.get(1)?,
                id: row.get(2)?,
                api_url: row.get(3)?,
                source_name: row.get(4)?,
                episode: row.get(5)?,
                at: row.get(6)?,
            })
        })?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

pub fn recent_record(
    title: &str,
    poster: &str,
    video_id: &str,
    api_url: &str,
    source_name: &str,
    episode: &str,
) {
    if title.trim().is_empty() || video_id.trim().is_empty() || api_url.trim().is_empty() {
        return;
    }
    let _ = with_conn(|conn| {
        conn.execute(
            "INSERT INTO recent_views \
               (api_url, video_id, title, poster, source_name, episode, watched_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(api_url, video_id) DO UPDATE SET \
               title = excluded.title, poster = excluded.poster, \
               source_name = excluded.source_name, episode = excluded.episode, \
               watched_at = excluded.watched_at",
            rusqlite::params![api_url, video_id, title, poster, source_name, episode, now_ms()],
        )?;
        // 只保留最近 N 条，避免表无限增长
        conn.execute(
            "DELETE FROM recent_views WHERE (api_url, video_id) NOT IN (
                SELECT api_url, video_id FROM recent_views ORDER BY watched_at DESC LIMIT ?1
             )",
            [RECENT_KEEP],
        )
    });
}

pub fn recent_remove(api_url: &str, video_id: &str) {
    let _ = with_conn(|conn| {
        conn.execute(
            "DELETE FROM recent_views WHERE api_url = ?1 AND video_id = ?2",
            rusqlite::params![api_url, video_id],
        )
    });
}
