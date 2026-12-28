// ═══════════════════════════════════════════════════════════════════════════════
// 本地存储（SQLite + 版本化迁移）
//
// 所有用户数据都在这里：设置、观看进度、最近观看、收藏、本地片库索引、
// 采集源配置、源健康状态、弹幕缓存、插件持久化状态。
// 观看进度/最近观看以前存在 WebView localStorage，清站点数据或换机即丢，
// 现在统一落库，换端/重装也能保留。
// ═══════════════════════════════════════════════════════════════════════════════

mod catalog;
mod classes;
mod danmaku;
mod favorites;
mod health;
mod park;
mod progress;
mod recent;
mod settings;
mod sources;

use rusqlite::Connection;
use serde::Serialize;
use std::fs;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub use catalog::*;
pub use classes::*;
pub use danmaku::*;
pub use favorites::*;
pub use health::*;
pub use park::*;
pub use progress::*;
pub use recent::*;
pub use settings::*;
pub use sources::*;

// ─── 迁移表 ──────────────────────────────────────────────────────────────────

/// 版本化迁移脚本：下标 + 1 即版本号（PRAGMA user_version）
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init", include_str!("migrations/0001_init.sql")),
    (
        "0002_health_stats",
        include_str!("migrations/0002_health_stats.sql"),
    ),
    (
        "0003_source_class",
        include_str!("migrations/0003_source_class.sql"),
    ),
];

static DB: OnceLock<Mutex<Connection>> = OnceLock::new();

/// 初始化存储；`None` 表示内存库（测试 / 降级用）。
/// 重复调用无副作用。
pub fn init(path: Option<&Path>) -> Result<(), String> {
    if DB.get().is_some() {
        return Ok(());
    }
    let mut conn = match path {
        Some(p) => {
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("创建数据目录失败: {e}"))?;
            }
            Connection::open(p).map_err(|e| format!("打开数据库失败: {e}"))?
        }
        None => Connection::open_in_memory().map_err(|e| format!("打开内存数据库失败: {e}"))?,
    };
    // WAL 提升并发读写体验；内存库会忽略该设置
    let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=3000;");
    apply_migrations(&mut conn)?;
    seed_defaults(&conn)?;
    let _ = DB.set(Mutex::new(conn));
    crate::client::sync_tls_setting_from_storage();
    Ok(())
}

pub fn is_ready() -> bool {
    DB.get().is_some()
}

fn apply_migrations(conn: &mut Connection) -> Result<(), String> {
    let current: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| format!("读取 schema 版本失败: {e}"))?;
    for (index, (_name, sql)) in MIGRATIONS.iter().enumerate() {
        let version = (index + 1) as i64;
        if version <= current {
            continue;
        }
        let tx = conn
            .transaction()
            .map_err(|e| format!("开启迁移事务失败: {e}"))?;
        tx.execute_batch(sql)
            .map_err(|e| format!("执行迁移 v{version} 失败: {e}"))?;
        tx.pragma_update(None, "user_version", version)
            .map_err(|e| format!("写入 schema 版本失败: {e}"))?;
        tx.commit()
            .map_err(|e| format!("提交迁移事务失败: {e}"))?;
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 打开已初始化的连接并执行闭包；未初始化 / 锁异常时返回 None。
pub(crate) fn with_conn<T>(f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Option<T> {
    let mutex = DB.get()?;
    let mut guard = mutex.lock().ok()?;
    f(&mut guard).ok()
}

fn with_conn_err<T>(
    f: impl FnOnce(&mut Connection) -> Result<T, String>,
) -> Result<T, String> {
    let mutex = DB.get().ok_or_else(|| "本地存储未初始化".to_string())?;
    let mut guard = mutex.lock().map_err(|_| "本地存储锁异常".to_string())?;
    f(&mut guard)
}

// ─── 种子数据 ────────────────────────────────────────────────────────────────

/// 内置采集源 / TVBox 配置写入数据表（INSERT OR IGNORE：保留用户的启停与自定义项）
fn seed_defaults(conn: &Connection) -> Result<(), String> {
    let ts = now_ms();
    for (name, url) in crate::sources::BUILTIN_SOURCES {
        conn.execute(
            "INSERT OR IGNORE INTO sources (url, name, kind, builtin, enabled, created_at) \
             VALUES (?1, ?2, 'cms', 1, 1, ?3)",
            rusqlite::params![url, name, ts],
        )
        .map_err(|e| format!("初始化内置源失败: {e}"))?;
    }
    for url in crate::sources::TVBOX_CONFIGS {
        conn.execute(
            "INSERT OR IGNORE INTO tvbox_configs (url, builtin, enabled, created_at) \
             VALUES (?1, 1, 1, ?2)",
            rusqlite::params![url, ts],
        )
        .map_err(|e| format!("初始化 TVBox 配置失败: {e}"))?;
    }
    Ok(())
}

/// 通用行结构：给前端展示源列表用
#[derive(Debug, Serialize, Clone)]
pub struct SourceRow {
    pub name: String,
    pub url: String,
    pub kind: String,
    pub builtin: bool,
    pub enabled: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct TvboxRow {
    pub url: String,
    pub builtin: bool,
    pub enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_idempotent_and_tracked() {
        let mut conn = Connection::open_in_memory().unwrap();
        apply_migrations(&mut conn).unwrap();
        let v1: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v1, MIGRATIONS.len() as i64);
        // 再次执行不应报错、也不应重复建表失败
        apply_migrations(&mut conn).unwrap();
        // 表存在且可查询
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM settings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);

        seed_defaults(&conn).unwrap();
        let seeded: i64 = conn
            .query_row("SELECT COUNT(*) FROM sources WHERE builtin = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seeded, crate::sources::BUILTIN_SOURCES.len() as i64);
        // 再次 seed 不应重复插入
        seed_defaults(&conn).unwrap();
        let again: i64 = conn
            .query_row("SELECT COUNT(*) FROM sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(again, seeded);
    }

    /// 集成测试：全局库（内存）上的读写往返
    #[test]
    fn storage_roundtrips() {
        init(None).unwrap();
        setting_set("tv_mode", "1").unwrap();
        assert_eq!(setting_get("tv_mode").as_deref(), Some("1"));
        assert!(setting_bool("tv_mode", false));
        assert!(setting_bool("missing", true));

        progress_set("某剧", "第1集", 120.5);
        assert!(progress_get("某剧", "第1集") - 120.5 < 0.01);
        assert_eq!(progress_get("某剧", "第2集"), 0.0);
        let list = progress_list();
        assert!(list
            .iter()
            .any(|p| p.title == "某剧" && p.episode == "第1集" && (p.seconds - 120.5).abs() < 0.01));
        progress_clear("某剧", "第1集");
        assert_eq!(progress_get("某剧", "第1集"), 0.0);
        assert!(!progress_list().iter().any(|p| p.title == "某剧"));

        recent_record("某剧", "", "v1", "https://a/api", "A源", "第1集");
        let recent = recent_list(20);
        assert_eq!(recent[0].id, "v1");
        recent_remove("https://a/api", "v1");
        assert!(!recent_list(20).iter().any(|r| r.id == "v1"));

        favorite_add("某剧", "", "v1", "https://a/api", "A源");
        assert!(favorites_list().iter().any(|f| f.id == "v1"));
        favorite_remove("https://a/api", "v1");
        assert!(!favorites_list().iter().any(|f| f.id == "v1"));

        danmaku_set("k1", "[{\"text\":\"hi\"}]");
        let cached = danmaku_get("k1").unwrap();
        assert!(cached.0.contains("hi"));
        danmaku_delete("k1");
        assert!(danmaku_get("k1").is_none());

        park_state_set("huangdou", "{\"a\":1}");
        assert_eq!(park_state_get("huangdou").as_deref(), Some("{\"a\":1}"));
    }
}
