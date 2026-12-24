// 键值设置（TV 模式、自动连播、TLS 策略等）

use super::{with_conn, with_conn_err};
use std::collections::HashMap;

pub fn settings_all() -> HashMap<String, String> {
    with_conn(|conn| {
        let mut out = HashMap::new();
        let mut stmt = conn.prepare("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows.flatten() {
            out.insert(row.0, row.1);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

pub fn setting_get(key: &str) -> Option<String> {
    with_conn(|conn| {
        conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [key],
            |row| row.get::<_, String>(0),
        )
    })
}

pub fn setting_set(key: &str, value: &str) -> Result<(), String> {
    with_conn_err(|conn| {
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )
        .map_err(|e| format!("保存设置失败: {e}"))?;
        Ok(())
    })
}

pub fn setting_bool(key: &str, default: bool) -> bool {
    match setting_get(key).as_deref() {
        Some("1") | Some("true") | Some("TRUE") => true,
        Some("0") | Some("false") | Some("FALSE") => false,
        _ => default,
    }
}
