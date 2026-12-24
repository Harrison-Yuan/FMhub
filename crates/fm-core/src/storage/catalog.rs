// 本地片库索引：搜索结果落库，支持离线/弱网关键词搜索与分页
//
// 中文片名没有天然分词，FTS5 默认分词器对中文基本无效（trigram 又要求 ≥3 字），
// 所以这里用「标准化标题 + LIKE 子串匹配 + Rust 侧相关性排序」，
// 对本应用的片名检索场景更准确，也避免额外索引维护成本。

use super::{now_ms, with_conn};
use crate::models::{SourceInfo, VideoItem};
use crate::parser::normalize_title;

struct CatalogRecord {
    source_url: String,
    source_name: String,
    video_id: String,
    title: String,
    norm_title: String,
    poster: String,
    remark: String,
    year: String,
    area: String,
    hits: i64,
    score: f64,
    updated_at: i64,
}

/// 批量写入/更新本地片库（按 源 + 视频 id 幂等）
pub fn catalog_upsert(items: &[VideoItem]) {
    if items.is_empty() {
        return;
    }
    let ts = now_ms();
    let _ = with_conn(|conn| {
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO catalog \
                   (source_url, source_name, video_id, title, norm_title, poster, remark, \
                    year, area, hits, score, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
                 ON CONFLICT(source_url, video_id) DO UPDATE SET \
                   source_name = excluded.source_name, title = excluded.title, \
                   norm_title = excluded.norm_title, poster = excluded.poster, \
                   remark = excluded.remark, year = excluded.year, area = excluded.area, \
                   hits = excluded.hits, score = excluded.score, updated_at = excluded.updated_at",
            )?;
            for item in items {
                let norm = normalize_title(&item.title);
                if norm.is_empty() || item.source.api_url.is_empty() || item.id.is_empty() {
                    continue;
                }
                let _ = stmt.execute(rusqlite::params![
                    item.source.api_url,
                    item.source.name,
                    item.id,
                    item.title,
                    norm,
                    item.poster,
                    item.remark,
                    item.year,
                    item.area,
                    item.hits,
                    item.score,
                    ts,
                ]);
            }
        }
        tx.commit()
    });
}

fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn relevance_rank(norm_title: &str, kw_norm: &str) -> u8 {
    if norm_title == kw_norm {
        0
    } else if norm_title.starts_with(kw_norm) {
        1
    } else if norm_title.contains(kw_norm) {
        2
    } else {
        3
    }
}

const SELECT_COLUMNS: &str = "source_url, source_name, video_id, title, norm_title, \
    poster, remark, year, area, hits, score, updated_at";

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<CatalogRecord> {
    Ok(CatalogRecord {
        source_url: row.get(0)?,
        source_name: row.get(1)?,
        video_id: row.get(2)?,
        title: row.get(3)?,
        norm_title: row.get(4)?,
        poster: row.get(5)?,
        remark: row.get(6)?,
        year: row.get(7)?,
        area: row.get(8)?,
        hits: row.get(9)?,
        score: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

fn record_to_item(record: CatalogRecord) -> VideoItem {
    VideoItem {
        id: record.video_id,
        title: record.title,
        poster: record.poster,
        remark: record.remark,
        description: String::new(),
        source: SourceInfo {
            name: record.source_name,
            api_url: record.source_url,
        },
        episodes: Vec::new(),
        source_groups: Vec::new(),
        hits: record.hits,
        score: record.score,
        year: record.year,
        area: record.area,
    }
}

/// 搜索本地片库，返回 (当前页条目, 匹配总数)
///
/// - 关键词为空：按最近写入时间倒序分页（相当于「最近缓存」）
/// - 有关键词：按标准化标题子串匹配，完全匹配 > 前缀 > 包含，
///   同档按热度/评分/更新时间排序
pub fn catalog_search(keyword: Option<&str>, limit: usize, offset: usize) -> (Vec<VideoItem>, usize) {
    let limit = limit.clamp(1, 200);
    let kw_norm = keyword.map(normalize_title).unwrap_or_default();

    if kw_norm.is_empty() {
        return with_conn(|conn| {
            let total: i64 =
                conn.query_row("SELECT COUNT(*) FROM catalog", [], |row| row.get(0))?;
            let sql = format!(
                "SELECT {SELECT_COLUMNS} FROM catalog ORDER BY updated_at DESC LIMIT ?1 OFFSET ?2"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params![limit as i64, offset as i64],
                row_to_record,
            )?;
            let items: Vec<VideoItem> = rows
                .flatten()
                .map(record_to_item)
                .collect();
            Ok((items, total.max(0) as usize))
        })
        .unwrap_or_default();
    }

    let pattern = format!("%{}%", escape_like(&kw_norm));
    let mut records = with_conn(|conn| {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM catalog \
             WHERE norm_title LIKE ?1 ESCAPE '\\' \
             ORDER BY hits DESC, score DESC, updated_at DESC LIMIT 1000"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([&pattern], row_to_record)?;
        Ok(rows.flatten().collect::<Vec<CatalogRecord>>())
    })
    .map(|mut records| {
        records.sort_by(|a, b| {
            relevance_rank(&a.norm_title, &kw_norm)
                .cmp(&relevance_rank(&b.norm_title, &kw_norm))
                .then_with(|| b.hits.cmp(&a.hits))
                .then_with(|| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        records
    })
    .unwrap_or_default();

    let total = records.len();
    let page: Vec<VideoItem> = records
        .drain(..)
        .skip(offset)
        .take(limit)
        .map(record_to_item)
        .collect();
    (page, total)
}

pub fn catalog_count() -> usize {
    with_conn(|conn| {
        conn.query_row("SELECT COUNT(*) FROM catalog", [], |row| {
            row.get::<_, i64>(0)
        })
    })
    .map(|n| n.max(0) as usize)
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(source: &str, id: &str, title: &str, hits: i64) -> VideoItem {
        VideoItem {
            id: id.to_string(),
            title: title.to_string(),
            poster: String::new(),
            remark: String::new(),
            description: String::new(),
            source: SourceInfo {
                name: source.to_string(),
                api_url: format!("https://{source}.example.com/api"),
            },
            episodes: vec![],
            source_groups: vec![],
            hits,
            score: 0.0,
            year: String::new(),
            area: String::new(),
        }
    }

    #[test]
    fn upserts_and_searches_with_ranking_and_paging() {
        crate::storage::init(None).unwrap();
        let prefix = "本地目录测试-";
        catalog_upsert(&[
            item("源A", "t1", &format!("{prefix}星辰变"), 10),
            item("源B", "t2", &format!("{prefix}星辰变 第五季"), 999),
            item("源C", "t3", &format!("{prefix}星辰"), 5),
        ]);
        // 完全匹配排最前，前缀其次，包含最后
        let (page, total) = catalog_search(Some(&format!("{prefix}星辰变")), 10, 0);
        assert_eq!(total, 2);
        assert_eq!(page[0].id, "t1");
        assert_eq!(page[1].id, "t2");

        // 前缀匹配两个
        let (_, total_prefix) = catalog_search(Some(&format!("{prefix}星辰")), 10, 0);
        assert_eq!(total_prefix, 3);

        // 分页
        let (page1, _) = catalog_search(Some(&format!("{prefix}星辰")), 1, 0);
        let (page2, _) = catalog_search(Some(&format!("{prefix}星辰")), 1, 1);
        assert_eq!(page1.len(), 1);
        assert_eq!(page2.len(), 1);
        assert_ne!(page1[0].id, page2[0].id);

        // 幂等更新：同一 源+id 不产生重复行
        catalog_upsert(&[item("源A", "t1", &format!("{prefix}星辰变"), 100)]);
        let (page, total) = catalog_search(Some(&format!("{prefix}星辰变")), 10, 0);
        assert_eq!(total, 2);
        assert!(page.iter().any(|p| p.id == "t1" && p.hits == 100));
    }
}
