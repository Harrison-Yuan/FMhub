// ═══════════════════════════════════════════════════════════════════════════════
// 弹幕：本地缓存优先 + 后台远程拉取
//
// 协议来自 huangxd-/danmu_api：
//   GET /api/v2/search/anime?keyword={title}        → 搜索动漫
//   GET /api/v2/bangumi/{animeId}                   → 获取剧集列表
//   GET /api/v2/comment/{episodeId}?withRelated=true → 获取弹幕
//
// 该 API 有速率限制（默认 3 次/分钟）且可能返回非 JSON（限流 HTML），
// 所有错误/缺失弹幕均返回空列表而非 Err；总超时 8 秒避免阻塞播放器初始化。
// ═══════════════════════════════════════════════════════════════════════════════

use crate::client::DANMAKU_CLIENT;
use crate::models::DanmuItem;
use crate::parser::{extract_episode_num, urlencode};
use crate::storage;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

/// 默认自部署 Workers 地址；可用环境变量 FM_DANMAKU_BASE 覆盖
pub const DANMAKU_WORKERS_BASE: &str = "https://danmu.cosvast.cn";

/// 缓存过期时间（小时）
const CACHE_TTL_HOURS: i64 = 24;

fn workers_base() -> String {
    std::env::var("FM_DANMAKU_BASE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DANMAKU_WORKERS_BASE.to_string())
}

fn cache_key(title: &str, episode_label: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(title.as_bytes());
    hasher.update(b"||");
    hasher.update(episode_label.as_bytes());
    hex::encode(hasher.finalize())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 读取未过期的缓存弹幕
fn get_cached(title: &str, episode_label: &str) -> Option<Vec<DanmuItem>> {
    let key = cache_key(title, episode_label);
    let (data, created_at) = storage::danmaku_get(&key)?;
    let age = now_secs().saturating_sub(created_at);
    if age > CACHE_TTL_HOURS * 3600 {
        storage::danmaku_delete(&key);
        return None;
    }
    serde_json::from_str::<Vec<DanmuItem>>(&data).ok()
}

/// 缓存优先 + MISS 时后台拉取（立即返回空，播放器秒开）
pub async fn get_danmaku(title: String, episode_label: String) -> Vec<DanmuItem> {
    let cached = get_cached(&title, &episode_label).unwrap_or_default();
    if !cached.is_empty() {
        eprintln!("[danmaku] cache HIT: {} items for '{}'", cached.len(), title);
        return cached;
    }

    let t = title.clone();
    let el = episode_label.clone();
    tokio::spawn(async move {
        let danmu = fetch_from_workers(&t, &el).await;
        if !danmu.is_empty() {
            let key = cache_key(&t, &el);
            if let Ok(json) = serde_json::to_string(&danmu) {
                storage::danmaku_set(&key, &json);
            }
        }
        eprintln!(
            "[danmaku] background fetch done: {} items for '{}'",
            danmu.len(),
            t
        );
    });
    Vec::new()
}

/// 把 danmu_api 的单条评论（`p` 为 `time,mode,?,color,...`）映射为前端结构
pub fn parse_comment(value: &serde_json::Value) -> Option<DanmuItem> {
    let text = value["m"].as_str()?;
    if text.trim().is_empty() {
        return None;
    }
    let p = value["p"].as_str()?;
    let parts: Vec<&str> = p.split(',').collect();
    if parts.len() < 4 {
        return None;
    }
    let time: f64 = parts[0].parse().ok()?;
    // dandanplay mode → artplayer-plugin-danmuku mode 映射
    //   1(滚动) → 0, 4(底部) → 2, 5(顶部) → 1
    let mode = match parts.get(1).and_then(|s| s.parse::<i32>().ok()) {
        Some(4) => 2,
        Some(5) => 1,
        _ => 0,
    };
    let color_int: u32 = parts
        .get(3)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xFFFFFF);
    Some(DanmuItem {
        text: text.to_string(),
        mode,
        color: format!("#{:06x}", color_int),
        time,
    })
}

async fn try_get_json(
    client: &reqwest::Client,
    url: &str,
    timeout_secs: u64,
) -> Option<serde_json::Value> {
    let resp = client
        .get(url)
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    serde_json::from_str(&text).ok()
}

async fn fetch_inner(title: &str, episode_label: &str) -> Vec<DanmuItem> {
    let base = workers_base();

    // ── 1. 搜索动漫 ──
    let search_url = format!("{}/api/v2/search/anime?keyword={}", base, urlencode(title));
    let Some(body) = try_get_json(&DANMAKU_CLIENT, &search_url, 15).await else {
        eprintln!("[danmaku] search failed for '{}'", title);
        return vec![];
    };
    let Some(animes) = body["animes"].as_array().filter(|a| !a.is_empty()) else {
        eprintln!("[danmaku] no animes for '{}'", title);
        return vec![];
    };
    let Some(anime_id) = animes[0]["animeId"].as_i64() else {
        eprintln!("[danmaku] missing animeId for '{}'", title);
        return vec![];
    };
    eprintln!("[danmaku] matched anime_id={} for '{}'", anime_id, title);

    // 短暂间隔，缓解限流
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // ── 2. 获取剧集列表 ──
    let bangumi_url = format!("{}/api/v2/bangumi/{}", base, anime_id);
    let Some(bg_body) = try_get_json(&DANMAKU_CLIENT, &bangumi_url, 10).await else {
        eprintln!("[danmaku] bangumi failed for anime_id={}", anime_id);
        return vec![];
    };
    let Some(episodes) = bg_body["bangumi"]["episodes"].as_array() else {
        eprintln!("[danmaku] no episodes in bangumi for anime_id={}", anime_id);
        return vec![];
    };

    // 匹配剧集
    let target_num = extract_episode_num(episode_label);
    let matched = if let Some(num) = target_num {
        episodes
            .iter()
            .find(|ep| {
                // episodeNumber 可能是字符串 "1" 或数字 1
                ep["episodeNumber"]
                    .as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .or_else(|| ep["episodeNumber"].as_i64())
                    == Some(num as i64)
            })
            .or_else(|| episodes.first())
    } else {
        episodes.first()
    };
    let Some(episode) = matched else {
        eprintln!("[danmaku] no matching episode for '{}'", episode_label);
        return vec![];
    };
    let Some(episode_id) = episode["episodeId"].as_i64() else {
        eprintln!("[danmaku] missing episodeId");
        return vec![];
    };
    eprintln!(
        "[danmaku] matched episode_id={} for ep='{}'",
        episode_id, episode_label
    );

    // 间隔，缓解限流
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // ── 3. 获取弹幕 ──
    let comment_url = format!(
        "{}/api/v2/comment/{}?withRelated=true",
        base, episode_id
    );
    let Some(cmt_body) = try_get_json(&DANMAKU_CLIENT, &comment_url, 15).await else {
        eprintln!(
            "[danmaku] comment failed for episode_id={} (rate-limited or no data)",
            episode_id
        );
        return vec![];
    };
    let Some(comments) = cmt_body["comments"].as_array() else {
        eprintln!("[danmaku] no comments array");
        return vec![];
    };
    comments.iter().filter_map(parse_comment).collect()
}

async fn fetch_from_workers(title: &str, episode_label: &str) -> Vec<DanmuItem> {
    match tokio::time::timeout(
        std::time::Duration::from_secs(8),
        fetch_inner(title, episode_label),
    )
    .await
    {
        Ok(items) => items,
        Err(_) => {
            eprintln!(
                "[danmaku] timeout (8s) for '{}' ep='{}'",
                title, episode_label
            );
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_dandanplay_comment_fields() {
        let item = parse_comment(&json!({"m": "好耶", "p": "12.5,1,16777215,16711680,0"})).unwrap();
        assert_eq!(item.text, "好耶");
        assert_eq!(item.mode, 0);
        assert_eq!(item.color, "#ff0000");
        assert!((item.time - 12.5).abs() < 1e-6);

        // 底部/顶部弹幕映射
        assert_eq!(
            parse_comment(&json!({"m": "底", "p": "1,4,1,16777215"}))
                .unwrap()
                .mode,
            2
        );
        assert_eq!(
            parse_comment(&json!({"m": "顶", "p": "1,5,1,16777215"}))
                .unwrap()
                .mode,
            1
        );
        // 空文本 / 字段不足 丢弃
        assert!(parse_comment(&json!({"m": "  ", "p": "1,1,1,1"})).is_none());
        assert!(parse_comment(&json!({"m": "x", "p": "1,1"})).is_none());
    }
}
