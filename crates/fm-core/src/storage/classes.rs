// 按源持久化的分类表（class 接口结果）
//
// 只存「这次真的从源上读到的分类」，学不到的源不留行，
// 这样「目录里没有这个源」= 还没学到，与「学到了但没有这个分类」是两件事。

use super::{now_secs, with_conn};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassRow {
    pub source_url: String,
    pub type_id: i32,
    pub type_name: String,
    pub type_pid: i32,
}

/// 某个源上次成功写入分类表的时间（Unix 秒）；没写过则 None
pub fn class_fetched_at(source_url: &str) -> Option<i64> {
    with_conn(|conn| {
        conn.query_row(
            "SELECT MAX(updated_at) FROM source_class WHERE source_url = ?1",
            [source_url],
            |row| row.get::<_, Option<i64>>(0),
        )
    })
    .flatten()
}

pub fn class_load_all() -> Vec<ClassRow> {
    with_conn(|conn| {
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT source_url, type_id, type_name, type_pid FROM source_class",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ClassRow {
                source_url: row.get(0)?,
                type_id: row.get::<_, i64>(1)? as i32,
                type_name: row.get(2)?,
                type_pid: row.get::<_, i64>(3)? as i32,
            })
        })?;
        for row in rows.flatten() {
            out.push(row);
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// 整体替换某个源的分类表（分类是源自己说了算，只能全量覆盖）
pub fn class_replace(source_url: &str, nodes: &[(i32, &str, i32)]) {
    let ts = now_secs();
    let url = source_url.to_string();
    let rows: Vec<(i32, String, i32)> = nodes
        .iter()
        .map(|(id, name, pid)| (*id, (*name).to_string(), *pid))
        .collect();
    let _ = with_conn(|conn| {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM source_class WHERE source_url = ?1", [&url])?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO source_class \
                 (source_url, type_id, type_name, type_pid, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (id, name, pid) in &rows {
                let _ = stmt.execute(rusqlite::params![url, id, name, pid, ts]);
            }
        }
        tx.commit()?;
        Ok(())
    });
}

/// 源被删除 / 停用后清掉它留下的分类表
pub fn class_drop(source_url: &str) {
    let _ = with_conn(|conn| {
        conn.execute("DELETE FROM source_class WHERE source_url = ?1", [source_url])?;
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_rows_roundtrip_and_replace() {
        crate::storage::init(None).unwrap();
        let url = "https://class-test.example.com/api.php/provide/vod";
        assert_eq!(class_fetched_at(url), None);
        class_replace(url, &[(1, "电影", 0), (6, "动作片", 1)]);
        let rows = class_load_all();
        let mine: Vec<&ClassRow> = rows.iter().filter(|r| r.source_url == url).collect();
        assert_eq!(mine.len(), 2);
        assert!(mine.iter().any(|r| r.type_name == "动作片" && r.type_pid == 1));
        assert!(class_fetched_at(url).unwrap() > 0);
        // 全量覆盖：旧的分类不该留下
        class_replace(url, &[(2, "电视剧", 0)]);
        let all = class_load_all();
        let after: Vec<&ClassRow> = all.iter().filter(|r| r.source_url == url).collect();
        assert_eq!(after.len(), 1);
        class_drop(url);
        assert!(class_load_all().iter().all(|r| r.source_url != url));
    }
}
