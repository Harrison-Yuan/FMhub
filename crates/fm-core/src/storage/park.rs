// 插件源持久化状态（ParkHost 的 persist 能力落库，重启不丢）

use super::{now_ms, with_conn};

pub fn park_state_get(source_key: &str) -> Option<String> {
    with_conn(|conn| {
        conn.query_row(
            "SELECT data FROM park_state WHERE source_key = ?1",
            [source_key],
            |row| row.get::<_, String>(0),
        )
    })
}

pub fn park_state_set(source_key: &str, data: &str) {
    let _ = with_conn(|conn| {
        conn.execute(
            "INSERT INTO park_state (source_key, data, updated_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT(source_key) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
            rusqlite::params![source_key, data, now_ms()],
        )
    });
}
