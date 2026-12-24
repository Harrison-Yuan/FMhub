// ═══════════════════════════════════════════════════════════════════════════════
// 播放诊断日志：内存环形缓冲 + 导出文件
//
// 播放失败时用户往往只能描述「黑屏 / 一直转圈」。这里把前端播放器的
// 降级阶梯、看门狗与 hls.js 错误记录下来，可一键导出成文本发给维护者。
// ═══════════════════════════════════════════════════════════════════════════════

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_ENTRIES: usize = 500;

struct Entry {
    elapsed_ms: u128,
    category: String,
    message: String,
}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);
static ENTRIES: LazyLock<Mutex<VecDeque<Entry>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

/// 记录一条诊断日志（保留最近 500 条）
pub fn record(category: &str, message: &str) {
    let category = truncate(category.trim(), 32);
    let message = truncate(message.trim(), 1000);
    let entry = Entry {
        elapsed_ms: START.elapsed().as_millis(),
        category,
        message,
    };
    if let Ok(mut guard) = ENTRIES.lock() {
        while guard.len() >= MAX_ENTRIES {
            guard.pop_front();
        }
        guard.push_back(entry);
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

fn format_entries() -> Vec<String> {
    ENTRIES
        .lock()
        .map(|guard| {
            guard
                .iter()
                .map(|e| {
                    format!(
                        "[{:>8.3}s] [{}] {}",
                        e.elapsed_ms as f64 / 1000.0,
                        e.category,
                        e.message
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn snapshot() -> Vec<String> {
    format_entries()
}

pub fn clear() {
    if let Ok(mut guard) = ENTRIES.lock() {
        guard.clear();
    }
}

/// 把诊断日志写到 `dir` 下，返回文件路径
pub fn export(dir: &Path, app_version: &str) -> Result<String, String> {
    fs::create_dir_all(dir).map_err(|e| format!("创建目录失败: {e}"))?;
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("fm-diagnostics-{unix_secs}.log"));
    let mut content = String::new();
    content.push_str(&format!("FM diagnostics\n"));
    content.push_str(&format!("version: {}\n", app_version));
    content.push_str(&format!(
        "os: {} {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    content.push_str(&format!("time: {}\n", unix_secs));
    content.push_str("----------------------------------------\n");
    for line in format_entries() {
        content.push_str(&line);
        content.push('\n');
    }
    fs::write(&path, content).map_err(|e| format!("写入失败: {e}"))?;
    Ok(path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_latest_entries_and_exports() {
        clear();
        record("test", "first");
        for i in 0..MAX_ENTRIES + 5 {
            record("test", &format!("entry-{i}"));
        }
        let lines = snapshot();
        assert_eq!(lines.len(), MAX_ENTRIES);
        assert!(lines.last().unwrap().contains("entry-"));
        assert!(!lines.iter().any(|l| l.contains("first")));

        let dir = std::env::temp_dir().join(format!(
            "fm-diag-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = export(&dir, "test").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("version: test"));
        assert!(text.contains("[test]"));
        let _ = fs::remove_dir_all(&dir);
        clear();
    }
}
