// 收藏

use super::{now_ms, with_conn};
use serde::Serialize;

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FavoriteRow {
    pub title: String,
    pub poster: String,
    pub id: String,
    pub api_url: String,
    pub source_name: String,
    /// 收藏时间（毫秒时间戳）
    pub at: i64,
}

pub fn favorites_list() -> Vec<FavoriteRow> {
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT title, poster, video_id, api_url, source_name, added_at \
             FROM favorites ORDER BY added_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(FavoriteRow {
                title: row.get(0)?,
                poster: row.get(1)?,
                id: row.get(2)?,
                api_url: row.get(3)?,
                source_name: row.get(4)?,
                at: row.get(5)?,
            })
        })?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

pub fn favorite_add(
    title: &str,
    poster: &str,
    video_id: &str,
    api_url: &str,
    source_name: &str,
) {
    if title.trim().is_empty() || video_id.trim().is_empty() || api_url.trim().is_empty() {
        return;
    }
    let _ = with_conn(|conn| {
        conn.execute(
            "INSERT INTO favorites (api_url, video_id, title, poster, source_name, added_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(api_url, video_id) DO NOTHING",
            rusqlite::params![api_url, video_id, title, poster, source_name, now_ms()],
        )
    });
}

pub fn favorite_remove(api_url: &str, video_id: &str) {
    let _ = with_conn(|conn| {
        conn.execute(
            "DELETE FROM favorites WHERE api_url = ?1 AND video_id = ?2",
            rusqlite::params![api_url, video_id],
        )
    });
}

pub fn favorite_exists(api_url: &str, video_id: &str) -> bool {
    with_conn(|conn| {
        conn.query_row(
            "SELECT 1 FROM favorites WHERE api_url = ?1 AND video_id = ?2",
            rusqlite::params![api_url, video_id],
            |_| Ok(()),
        )
    })
    .is_some()
}
