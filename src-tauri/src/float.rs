// ═══════════════════════════════════════════════════════════════════════════════
// 悬浮小窗播放器（桌面端）
//
// 借鉴红果的「小窗追剧」：把正在看的这一集从详情页摘出来，放进一个置顶小窗，
// 主窗口回到列表继续挑片。两个窗口跑在同一个进程里，因此共用本地视频代理、
// SQLite 进度与主机竞速记录——小窗里换的线路、存的进度，回到主窗口即刻生效。
//
// 小窗只做播放本身：没有选集列表，连播靠打开时带进来的队列。
// 移动端（Android TV）没有多窗能力，命令直接返回不支持。
// ═══════════════════════════════════════════════════════════════════════════════

use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

#[cfg(desktop)]
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// 小窗标签（同时用作事件名前缀，便于两个窗口互相识别）
#[cfg(desktop)]
pub const FLOAT_LABEL: &str = "fm-float";
/// 小窗关闭 → 通知主窗口接管回播放
#[cfg(desktop)]
const CLOSED_EVENT: &str = "fm-float-closed";
/// 小窗已存在时推送新的播放内容
#[cfg(desktop)]
const LOAD_EVENT: &str = "fm-float-load";
/// 上次小窗的位置与尺寸（逻辑像素：x,y,w,h）
#[cfg(desktop)]
const GEOMETRY_KEY: &str = "float_geometry";
#[cfg(desktop)]
const DEFAULT_WIDTH: f64 = 520.0;
#[cfg(desktop)]
const DEFAULT_HEIGHT: f64 = 320.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FloatEpisode {
    pub label: String,
    pub url: String,
    #[serde(default)]
    pub referer: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FloatRequest {
    /// 原始播放地址（不是代理地址；小窗内自己按端口 + 令牌拼代理 URL）
    pub src: String,
    #[serde(default)]
    pub referer: String,
    /// base64(JSON)，与代理地址的 hdr 参数一致
    pub hdr: Option<String>,
    pub title: String,
    pub episode: String,
    /// 是否置顶
    #[serde(default = "default_top")]
    pub on_top: bool,
    /// 是否连播下一集
    #[serde(default)]
    pub auto_next: bool,
    /// 连播队列（只放已经拿到直链的集）
    #[serde(default)]
    pub queue: Vec<FloatEpisode>,
    /// 同一集的其他线路：小窗里这条放不出来时按顺序换线
    #[serde(default)]
    pub alts: Vec<FloatEpisode>,
}

fn default_top() -> bool {
    true
}

// ─── 待播内容：窗口刚建好时前端主动取一次，避免事件早于监听器到达 ──────────────

static CURRENT: OnceLock<Mutex<Option<FloatRequest>>> = OnceLock::new();

fn current() -> &'static Mutex<Option<FloatRequest>> {
    CURRENT.get_or_init(|| Mutex::new(None))
}

fn set_current(request: &FloatRequest) {
    if let Ok(mut slot) = current().lock() {
        *slot = Some(request.clone());
    }
}

fn take_current() -> Option<FloatRequest> {
    current().lock().ok().and_then(|slot| slot.clone())
}

#[cfg(any(desktop, test))]
fn title_of(request: &FloatRequest) -> String {
    let episode = request.episode.trim();
    if episode.is_empty() {
        request.title.clone()
    } else {
        format!("{} · {}", request.title, episode)
    }
}

// ─── 命令 ────────────────────────────────────────────────────────────────────

/// 打开（或复用）悬浮小窗
#[tauri::command]
pub fn float_open(app: tauri::AppHandle, request: FloatRequest) -> Result<(), String> {
    if request.src.trim().is_empty() {
        return Err("没有可播放的地址".to_string());
    }
    set_current(&request);

    #[cfg(desktop)]
    {
        if let Some(window) = app.get_webview_window(FLOAT_LABEL) {
            let _ = window.set_title(&title_of(&request));
            let _ = window.set_always_on_top(request.on_top);
            let _ = window.emit_to(FLOAT_LABEL, LOAD_EVENT, &request);
            let _ = window.set_focus();
            return Ok(());
        }
        let (width, height, position) = restore_geometry();
        let mut builder = WebviewWindowBuilder::new(
            &app,
            FLOAT_LABEL,
            WebviewUrl::App("index.html".into()),
        )
        .title(title_of(&request))
        .inner_size(width, height)
        .min_inner_size(320.0, 200.0)
        .resizable(true)
        .decorations(true)
        .always_on_top(request.on_top)
        .visible(true)
        .focused(true);
        if let Some((x, y)) = position {
            builder = builder.position(x, y);
        }
        let window = builder.build().map_err(|error| error.to_string())?;
        bind_window_events(app.clone(), window);
    }

    #[cfg(not(desktop))]
    {
        let _ = app;
        return Err("当前平台不支持悬浮小窗".to_string());
    }

    Ok(())
}

/// 小窗首次加载时取回待播内容
#[tauri::command]
pub fn float_take() -> Option<FloatRequest> {
    take_current()
}

/// 置顶开关（小窗内按钮调用）
#[tauri::command]
pub fn float_set_ontop(app: tauri::AppHandle, on_top: bool) -> Result<(), String> {
    #[cfg(desktop)]
    {
        if let Some(window) = app.get_webview_window(FLOAT_LABEL) {
            window
                .set_always_on_top(on_top)
                .map_err(|error| error.to_string())?;
            if let Ok(mut slot) = current().lock() {
                if let Some(request) = slot.as_mut() {
                    request.on_top = on_top;
                }
            }
        }
    }
    #[cfg(not(desktop))]
    {
        let _ = (app, on_top);
    }
    Ok(())
}

/// 关闭小窗并把播放收回主窗口
#[tauri::command]
pub fn float_close(app: tauri::AppHandle) -> Result<(), String> {
    #[cfg(desktop)]
    {
        if let Some(window) = app.get_webview_window(FLOAT_LABEL) {
            remember_geometry(&window);
            window.close().map_err(|error| error.to_string())?;
        }
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.set_focus();
        }
    }
    #[cfg(not(desktop))]
    {
        let _ = app;
    }
    Ok(())
}

// ─── 桌面端辅助 ──────────────────────────────────────────────────────────────

#[cfg(desktop)]
fn bind_window_events(app: tauri::AppHandle, window: WebviewWindow) {
    window.on_window_event(move |event| {
        // 原生关闭按钮 / Cmd-W 也要把位置尺寸记下来，并通知主窗口接管回播放
        if !matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
            return;
        }
        if let Some(current) = app.get_webview_window(FLOAT_LABEL) {
            remember_geometry(&current);
        }
        let payload = take_current()
            .map(|request| FloatingClosed {
                title: request.title,
                episode: request.episode,
            })
            .unwrap_or_default();
        let _ = app.emit_to("main", CLOSED_EVENT, &payload);
    });
}

#[cfg(desktop)]
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct FloatingClosed {
    title: String,
    episode: String,
}

/// 记下小窗当前的位置与尺寸（逻辑像素），下次打开回到原处
#[cfg(desktop)]
fn remember_geometry(window: &WebviewWindow) {
    let Ok(scale) = window.scale_factor() else {
        return;
    };
    let (Ok(position), Ok(size)) = (window.outer_position(), window.inner_size()) else {
        return;
    };
    let value = format!(
        "{},{},{},{}",
        position.x as f64 / scale,
        position.y as f64 / scale,
        size.width as f64 / scale,
        size.height as f64 / scale
    );
    let _ = fm_core::storage::setting_set(GEOMETRY_KEY, &value);
}

#[cfg(desktop)]
fn restore_geometry() -> (f64, f64, Option<(f64, f64)>) {
    let raw = fm_core::storage::settings_all()
        .get(GEOMETRY_KEY)
        .cloned()
        .unwrap_or_default();
    let values: Vec<f64> = raw
        .split(',')
        .filter_map(|part| part.trim().parse::<f64>().ok())
        .collect();
    if values.len() == 4 && values[2] >= 200.0 && values[3] >= 120.0 {
        return (values[2], values[3], Some((values[0], values[1])));
    }
    (DEFAULT_WIDTH, DEFAULT_HEIGHT, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_includes_episode_when_present() {
        let request = FloatRequest {
            src: "https://a/b.mp4".into(),
            title: "玫瑰冠冕".into(),
            episode: "第12集".into(),
            ..Default::default()
        };
        assert_eq!(title_of(&request), "玫瑰冠冕 · 第12集");
        let bare = FloatRequest {
            episode: "  ".into(),
            ..request
        };
        assert_eq!(title_of(&bare), "玫瑰冠冕");
    }

    #[test]
    fn request_roundtrips_camel_case_json() {
        let json = serde_json::json!({
            "src": "https://a/b.m3u8",
            "referer": "https://a/",
            "hdr": null,
            "title": "测试",
            "episode": "第1集",
            "onTop": false,
            "autoNext": true,
            "queue": [{ "label": "第2集", "url": "https://a/2.m3u8", "referer": "https://a/" }]
        });
        let request: FloatRequest = serde_json::from_value(json).expect("可解析");
        assert!(!request.on_top);
        assert!(request.auto_next);
        assert_eq!(request.queue.len(), 1);
        assert_eq!(request.queue[0].label, "第2集");
    }
}
