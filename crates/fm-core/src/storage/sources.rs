// 采集源配置：内置源 + 用户自定义源 + TVBox 配置，全部以数据库为准

use super::{now_ms, with_conn, with_conn_err, SourceRow, TvboxRow};
use crate::models::SourceDef;

const MAX_NAME_CHARS: usize = 40;

fn normalize_source_url(raw: &str) -> String {
    crate::sources::normalize_api_url(&crate::sources::idn_encode(raw.trim()))
}

fn validate_http_url(url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|_| "地址格式不正确".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("只支持 http/https 地址".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("缺少主机名".to_string());
    }
    Ok(())
}

pub fn source_list() -> Vec<SourceRow> {
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT name, url, kind, builtin, enabled FROM sources \
             ORDER BY builtin DESC, created_at ASC, name ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SourceRow {
                name: row.get(0)?,
                url: row.get(1)?,
                kind: row.get(2)?,
                builtin: row.get::<_, i64>(3)? != 0,
                enabled: row.get::<_, i64>(4)? != 0,
            })
        })?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// 新增用户自定义 Apple CMS 采集源
pub fn source_add(name: &str, url: &str) -> Result<SourceRow, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("请输入源名称".to_string());
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("源名称不能超过 {MAX_NAME_CHARS} 个字"));
    }
    let url = normalize_source_url(url);
    validate_http_url(&url)?;

    with_conn_err(|conn| {
        let exists: Option<String> = conn
            .query_row("SELECT name FROM sources WHERE url = ?1", [&url], |row| row.get(0))
            .ok();
        if let Some(_existing) = exists {
            return Err("该数据源已存在".to_string());
        }
        conn.execute(
            "INSERT INTO sources (url, name, kind, builtin, enabled, created_at) \
             VALUES (?1, ?2, 'cms', 0, 1, ?3)",
            rusqlite::params![url, name, now_ms()],
        )
        .map_err(|e| format!("添加数据源失败: {e}"))?;
        Ok(SourceRow {
            name: name.to_string(),
            url: url.clone(),
            kind: "cms".to_string(),
            builtin: false,
            enabled: true,
        })
    })
}

pub fn source_remove(url: &str) -> Result<(), String> {
    with_conn_err(|conn| {
        let builtin: i64 = conn
            .query_row("SELECT builtin FROM sources WHERE url = ?1", [url], |row| row.get(0))
            .map_err(|_| "数据源不存在".to_string())?;
        if builtin != 0 {
            return Err("内置源不可删除，可先停用".to_string());
        }
        conn.execute("DELETE FROM sources WHERE url = ?1", [url])
            .map_err(|e| format!("删除数据源失败: {e}"))?;
        Ok(())
    })
}

pub fn source_set_enabled(url: &str, enabled: bool) -> Result<(), String> {
    with_conn_err(|conn| {
        let changed = conn
            .execute(
                "UPDATE sources SET enabled = ?1 WHERE url = ?2",
                rusqlite::params![if enabled { 1 } else { 0 }, url],
            )
            .map_err(|e| format!("更新数据源失败: {e}"))?;
        if changed == 0 {
            return Err("数据源不存在".to_string());
        }
        Ok(())
    })
}

/// 启用中的采集源（内置 + 自定义）
pub fn enabled_sources() -> Vec<SourceDef> {
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT name, url FROM sources WHERE enabled = 1 \
             ORDER BY builtin DESC, created_at ASC, name ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(SourceDef {
                name: row.get(0)?,
                url: row.get(1)?,
            })
        })?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

// ─── TVBox 配置 ──────────────────────────────────────────────────────────────

pub fn tvbox_list() -> Vec<TvboxRow> {
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT url, builtin, enabled FROM tvbox_configs \
             ORDER BY builtin DESC, created_at ASC, url ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(TvboxRow {
                url: row.get(0)?,
                builtin: row.get::<_, i64>(1)? != 0,
                enabled: row.get::<_, i64>(2)? != 0,
            })
        })?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

pub fn tvbox_add(url: &str) -> Result<TvboxRow, String> {
    let url = crate::sources::idn_encode(url.trim());
    validate_http_url(&url)?;
    with_conn_err(|conn| {
        let exists: Option<String> = conn
            .query_row(
                "SELECT url FROM tvbox_configs WHERE url = ?1",
                [&url],
                |row| row.get(0),
            )
            .ok();
        if exists.is_some() {
            return Err("该 TVBox 配置已存在".to_string());
        }
        conn.execute(
            "INSERT INTO tvbox_configs (url, builtin, enabled, created_at) VALUES (?1, 0, 1, ?2)",
            rusqlite::params![url, now_ms()],
        )
        .map_err(|e| format!("添加 TVBox 配置失败: {e}"))?;
        Ok(TvboxRow {
            url: url.clone(),
            builtin: false,
            enabled: true,
        })
    })
}

pub fn tvbox_remove(url: &str) -> Result<(), String> {
    with_conn_err(|conn| {
        let builtin: i64 = conn
            .query_row(
                "SELECT builtin FROM tvbox_configs WHERE url = ?1",
                [url],
                |row| row.get(0),
            )
            .map_err(|_| "配置不存在".to_string())?;
        if builtin != 0 {
            return Err("内置配置不可删除，可先停用".to_string());
        }
        conn.execute("DELETE FROM tvbox_configs WHERE url = ?1", [url])
            .map_err(|e| format!("删除配置失败: {e}"))?;
        Ok(())
    })
}

pub fn tvbox_set_enabled(url: &str, enabled: bool) -> Result<(), String> {
    with_conn_err(|conn| {
        let changed = conn
            .execute(
                "UPDATE tvbox_configs SET enabled = ?1 WHERE url = ?2",
                rusqlite::params![if enabled { 1 } else { 0 }, url],
            )
            .map_err(|e| format!("更新配置失败: {e}"))?;
        if changed == 0 {
            return Err("配置不存在".to_string());
        }
        Ok(())
    })
}

pub fn enabled_tvbox_urls() -> Vec<String> {
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT url FROM tvbox_configs WHERE enabled = 1 ORDER BY builtin DESC, created_at ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_sources_and_tvbox_configs() {
        crate::storage::init(None).unwrap();
        let url = "https://custom.example.com/api.php/provide/vod/?ac=list";
        let row = source_add("自定义源", url).unwrap();
        assert_eq!(row.url, "https://custom.example.com/api.php/provide/vod");
        assert!(!row.builtin);
        assert!(source_list().iter().any(|s| s.url == row.url));
        assert!(source_add("重复", url).is_err());
        assert!(source_add("坏地址", "ftp://x").is_err());
        assert!(source_add("非法", "not a url").is_err());

        // 内置源可停用但不可删除
        let builtin_url = crate::sources::BUILTIN_SOURCES[0].1;
        assert!(source_remove(builtin_url).is_err());
        source_set_enabled(builtin_url, false).unwrap();
        assert!(!enabled_sources().iter().any(|s| s.url == builtin_url));
        source_set_enabled(builtin_url, true).unwrap();
        assert!(enabled_sources().iter().any(|s| s.url == builtin_url));

        // 自定义源可删除
        source_set_enabled(&row.url, false).unwrap();
        source_remove(&row.url).unwrap();
        assert!(!source_list().iter().any(|s| s.url == row.url));

        let cfg = "https://tvbox.example.com/config.json";
        tvbox_add(cfg).unwrap();
        assert!(tvbox_add(cfg).is_err());
        assert!(enabled_tvbox_urls().iter().any(|u| u == cfg));
        tvbox_set_enabled(cfg, false).unwrap();
        assert!(!enabled_tvbox_urls().iter().any(|u| u == cfg));
        tvbox_remove(cfg).unwrap();
    }
}
