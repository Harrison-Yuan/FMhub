// 弹幕缓存（原 danmaku_cache.rs 的 SQLite 部分收敛到这里）

use super::{now_secs, with_conn};

/// 读取缓存，返回 (JSON 数据, 写入时间 Unix 秒)
pub fn danmaku_get(cache_key: &str) -> Option<(String, i64)> {
    with_conn(|conn| {
        conn.query_row(
            "SELECT data, created_at FROM danmaku_cache WHERE cache_key = ?1",
            [cache_key],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
    })
}

pub fn danmaku_set(cache_key: &str, data: &str) {
    let _ = with_conn(|conn| {
        conn.execute(
            "INSERT OR REPLACE INTO danmaku_cache (cache_key, data, created_at) \
             VALUES (?1, ?2, ?3)",
            rusqlite::params![cache_key, data, now_secs()],
        )
    });
}

pub fn danmaku_delete(cache_key: &str) {
    let _ = with_conn(|conn| {
        conn.execute(
            "DELETE FROM danmaku_cache WHERE cache_key = ?1",
            [cache_key],
        )
    });
}
