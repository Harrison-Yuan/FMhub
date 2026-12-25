// ═══════════════════════════════════════════════════════════════════════════════
// 本地视频代理
// ═══════════════════════════════════════════════════════════════════════════════
//
// 所有视频请求（HLS 清单、分片、KEY/MAP、普通 MP4）都经由本代理：
//   - 用 reqwest（no_proxy）直连 CDN，绕过系统代理/VPN 干扰
//   - 注入站点要求的 Referer / Origin
//   - 完整转发 Range / If-Range，保留 200 / 206 / 416 语义
//   - 把 HLS 清单中的 URI（含 EXT-X-KEY/MAP/MEDIA/PART 等标签）全部改写为代理地址，
//     这样无论是 hls.js 还是系统原生 HLS，后续子请求都会继续走代理
//   - 允许 HTTP/2 连接复用，避免每个分片重新握手

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures::StreamExt;
use reqwest::Method;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpListener;
use tokio::sync::{Mutex as TokioMutex, Notify};
use url::Url;

use base64::prelude::{Engine, BASE64_STANDARD};
use fm_core::m3u8;
use fm_core::net::is_forbidden_target;

mod cache;
mod race;

/// 全局代理用 HTTP 客户端（no_proxy 绕过系统代理）
///
/// 默认严格校验证书；采集源/CDN 证书不规范时，且用户允许回落，
/// 再退到宽松客户端重试一次（与 fm_core::client 的策略一致）。
/// 重定向由自定义策略逐跳校验，禁止跳到本机/内网地址。
struct ProxyClients {
    strict: reqwest::Client,
    insecure: reqwest::Client,
}

static PROXY_CLIENTS: OnceLock<ProxyClients> = OnceLock::new();

fn build_proxy_client(permissive: bool) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(15))
        // 分片/视频流可能持续很久：用读超时而不是总超时，避免长视频被整体掐断
        .read_timeout(Duration::from_secs(60))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(32)
        .tcp_keepalive(Duration::from_secs(60))
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36")
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if is_forbidden_target(attempt.url().as_str()) {
                attempt.error("redirect to forbidden target")
            } else {
                attempt.follow()
            }
        }));
    if permissive {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder.build().expect("proxy client init failed")
}

fn proxy_clients() -> &'static ProxyClients {
    PROXY_CLIENTS.get_or_init(|| ProxyClients {
        strict: build_proxy_client(false),
        insecure: build_proxy_client(true),
    })
}

/// 按「严格 → 宽松（若允许）」顺序取响应
async fn send_with_tls_fallback<F>(build: F) -> Result<reqwest::Response, reqwest::Error>
where
    F: Fn(&reqwest::Client) -> reqwest::RequestBuilder,
{
    let clients = proxy_clients();
    match build(&clients.strict).send().await {
        Ok(resp) => Ok(resp),
        Err(first_error) => {
            if !fm_core::client::allow_insecure_tls() {
                return Err(first_error);
            }
            build(&clients.insecure).send().await
        }
    }
}

/// 代理访问令牌（启动时随机生成）：
/// 只有拿到 token 的本地页面/播放器请求才能通过代理访问外部地址。
static PROXY_TOKEN: OnceLock<String> = OnceLock::new();

fn generate_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        // 极端情况下退化为时间戳（仍比无鉴权好）
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
    }
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// 获取代理访问令牌
pub fn get_token() -> Option<String> {
    PROXY_TOKEN.get().cloned()
}

fn token_matches(candidate: Option<&str>) -> bool {
    let Some(expected) = PROXY_TOKEN.get() else {
        return false;
    };
    let Some(candidate) = candidate else {
        return false;
    };
    !expected.is_empty() && expected == candidate
}

/// 代理端口（应用启动时初始化）
static PROXY_PORT: OnceLock<u16> = OnceLock::new();

/// 关闭信号
static PROXY_SHUTDOWN: OnceLock<Notify> = OnceLock::new();

/// 触发代理优雅关闭
#[allow(dead_code)]
pub fn shutdown() {
    if let Some(notify) = PROXY_SHUTDOWN.get() {
        notify.notify_one();
    }
}

/// 获取代理端口
pub fn get_proxy_port() -> Option<u16> {
    PROXY_PORT.get().copied()
}

// ── 缓存（实现在 proxy/cache.rs）──────────────────────────────────────────────
//
// 两级：整响应缓存（清单 / 分片 / KEY）+ 分块缓存（MP4 直链 Range 复用）。

pub use cache::{cache_key, cache_lookup, cache_store, CacheEntry, CACHE_MAX_ENTRY};
use cache::{
    block_get, block_index_of, block_put, block_span, meta_get, meta_put, parse_byte_range,
    parse_total_size, stream_key, BlockMeta, BLOCK_MAX_AGGREGATE, BLOCK_MAX_FILE, BLOCK_SIZE,
};
pub use race::HostSnapshot;

async fn serve_cached(writer: &mut OwnedWriteHalf, entry: &CacheEntry) -> std::io::Result<()> {
    write_head(writer, entry.status, &entry.headers, Some(entry.body.len())).await?;
    writer.write_all(&entry.body).await
}

/// 回源取一个对齐分块；返回（块字节, 文件总长, 是否支持 Range, Content-Type）
async fn fetch_block(
    stream: &str,
    target_url: &str,
    referer_header: &str,
    extra_headers: &[(String, String)],
    index: usize,
    total: Option<u64>,
) -> Option<(Vec<u8>, u64, bool, String)> {
    let (start, end) = match total {
        Some(total) if total > 0 => block_span(index, total)?,
        _ => {
            let first = index as u64 * BLOCK_SIZE as u64;
            (first, first + BLOCK_SIZE as u64 - 1)
        }
    };
    let resp = match send_media_request(
        Method::GET,
        target_url,
        referer_header,
        extra_headers,
        Some(&format!("bytes={start}-{end}")),
        None,
    )
    .await
    {
        Ok(response) => response,
        Err(_) => return None,
    };
    let status = resp.status().as_u16();
    if status == 416 {
        // 缓存里的总长度已不可信（文件变更），作废该流的元信息
        cache::invalidate(stream).await;
        return None;
    }
    if status != 206 {
        return None;
    }
    let content_range = response_header(&resp, "content-range");
    let total = parse_total_size(content_range.as_deref())?;
    let content_type = response_header(&resp, "content-type")
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let bytes = resp.bytes().await.ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some((bytes.to_vec(), total, true, content_type))
}

/// 用分块缓存满足 Range 请求：命中则直接回 206，返回 true。
/// 未命中 / 上游不支持分块 / 区间过大时返回 false，由调用方走流式转发。
async fn serve_range_from_cache(
    writer: &mut OwnedWriteHalf,
    target_url: &str,
    referer_header: &str,
    hdr_b64: Option<&str>,
    extra_headers: &[(String, String)],
    request_range: &str,
) -> bool {
    let stream = stream_key(target_url, referer_header, hdr_b64);
    let mut meta = match meta_get(&stream).await {
        Some(meta) if meta.accept_ranges && meta.total > 0 && meta.total <= BLOCK_MAX_FILE => meta,
        Some(_) => return false,
        None => {
            // 没有元信息时只为「从头开始」的请求回源取首块，避免为随机区间多拉 512KB
            let spec = request_range
                .trim()
                .to_ascii_lowercase()
                .strip_prefix("bytes=")
                .unwrap_or("")
                .to_string();
            if !(spec == "0-" || spec.starts_with("0-")) {
                return false;
            }
            match fetch_block(&stream, target_url, referer_header, extra_headers, 0, None).await {
                Some((bytes, total, _, content_type)) if total > 0 && total <= BLOCK_MAX_FILE => {
                    block_put(&stream, 0, bytes).await;
                    let meta = BlockMeta {
                        total,
                        accept_ranges: true,
                        content_type,
                        at: Instant::now(),
                    };
                    meta_put(&stream, meta.clone()).await;
                    meta
                }
                _ => return false,
            }
        }
    };

    let Some((start, end)) = parse_byte_range(Some(request_range), meta.total) else {
        return false;
    };
    let first = block_index_of(start);
    let last = block_index_of(end);
    if last.saturating_sub(first) + 1 > BLOCK_MAX_AGGREGATE {
        return false;
    }
    for index in first..=last {
        if block_get(&stream, index).await.is_some() {
            continue;
        }
        let Some((bytes, total, _, content_type)) = fetch_block(
            &stream,
            target_url,
            referer_header,
            extra_headers,
            index,
            Some(meta.total),
        )
        .await
        else {
            return false;
        };
        // 上游报告的总长度变化（换线路/重编码）：旧块不再可信
        if total != meta.total {
            cache::invalidate(&stream).await;
            meta = BlockMeta { total, accept_ranges: true, content_type, at: Instant::now() };
            meta_put(&stream, meta.clone()).await;
        }
        block_put(&stream, index, bytes).await;
    }

    let mut body: Vec<u8> = Vec::with_capacity((end - start + 1) as usize);
    for index in first..=last {
        let Some(bytes) = block_get(&stream, index).await else {
            return false;
        };
        let Some((block_start, block_end)) = block_span(index, meta.total) else {
            return false;
        };
        let from = start.max(block_start) - block_start;
        let to = end.min(block_end) - block_start;
        let Some(slice) = bytes.get(from as usize..=to as usize) else {
            return false;
        };
        body.extend_from_slice(slice);
    }

    let headers = vec![
        ("content-type".to_string(), meta.content_type.clone()),
        (
            "content-range".to_string(),
            format!("bytes {start}-{end}/{}", meta.total),
        ),
        ("accept-ranges".to_string(), "bytes".to_string()),
        ("cache-control".to_string(), "no-store".to_string()),
    ];
    if write_head(writer, 206, &headers, Some(body.len())).await.is_err() {
        return true;
    }
    let _ = writer.write_all(&body).await;
    true
}


fn urlencoding(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// 把任意 CDN URL 包成代理地址
fn proxy_url_for(target: &str, referer: &str, hdr: Option<&str>) -> String {
    // data: / blob: / file: 等非 HTTP 资源不经过代理
    if !target.starts_with("http://") && !target.starts_with("https://") {
        return target.to_string();
    }
    let port = PROXY_PORT.get().copied().unwrap_or(0);
    if port == 0 {
        return target.to_string();
    }
    let mut out = format!(
        "http://127.0.0.1:{}/proxy?url={}&ref={}",
        port,
        urlencoding(target),
        urlencoding(referer)
    );
    if let Some(extra) = hdr {
        if !extra.is_empty() {
            out.push_str("&hdr=");
            out.push_str(&urlencoding(extra));
        }
    }
    if let Some(token) = PROXY_TOKEN.get() {
        if !token.is_empty() {
            out.push_str("&tok=");
            out.push_str(token);
        }
    }
    out
}

/// 解析 `hdr` 参数（base64(JSON object<string,string>)）为可注入的请求头。
///
/// 用于 Hentai-Park 等需要 CDN 鉴权头的源；对普通源无影响（不传 hdr 即无额外头）。
fn decode_extra_headers(hdr_b64: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(bytes) = BASE64_STANDARD.decode(hdr_b64.trim()) else {
        return out;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return out;
    };
    let Some(map) = value.as_object() else {
        return out;
    };
    for (raw_key, raw_value) in map {
        let Some(value) = raw_value.as_str() else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        // 禁止覆盖由代理统一管理 / 传输层的头，防止请求走私
        if key.is_empty()
            || key.len() > 64
            || matches!(
                key.as_str(),
                "host"
                    | "connection"
                    | "content-length"
                    | "transfer-encoding"
                    | "upgrade"
                    | "accept-encoding"
                    | "referer"
                    | "origin"
            )
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || value.len() > 1024
            || value.bytes().any(|b| !(32..127).contains(&b))
        {
            continue;
        }
        out.push((key, value.to_string()));
    }
    out
}

fn origin_of(url: &str) -> String {
    if let Ok(u) = Url::parse(url) {
        if let Some(host) = u.host_str() {
            return match u.port() {
                Some(port) => format!("{}://{}:{}", u.scheme(), host, port),
                None => format!("{}://{}", u.scheme(), host),
            };
        }
    }
    url.trim_end_matches('/').to_string()
}

// ── Referer 策略 ──────────────────────────────────────────────────────────────
//
// 采集站的 CDN 对 Referer 的要求并不统一：有的要求来源站页面，有的只认自家域名，
// 有的反而拒绝任何 Referer。首次按调用方给的 Referer 请求，命中 403/404/410 时
// 依次退化到「媒体自身域名根」与「不带 Referer」，并把有效策略按主机记下来，
// 后续同主机请求（HLS 分片尤其多）直接用，不再每段都吃一次 403。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefererMode {
    Given,
    MediaOrigin,
    Bare,
}

const REFERER_MODES: [RefererMode; 3] = [
    RefererMode::Given,
    RefererMode::MediaOrigin,
    RefererMode::Bare,
];
const REFERER_MODE_TTL: Duration = Duration::from_secs(30 * 60);

static LEARNED_MODES: OnceLock<Mutex<HashMap<String, (RefererMode, Instant)>>> = OnceLock::new();

fn learned_modes() -> &'static Mutex<HashMap<String, (RefererMode, Instant)>> {
    LEARNED_MODES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn learned_mode(host: &str) -> Option<RefererMode> {
    learned_modes()
        .lock()
        .ok()
        .and_then(|map| {
            map.get(host)
                .filter(|(_, at)| at.elapsed() < REFERER_MODE_TTL)
                .map(|(mode, _)| *mode)
        })
}

fn remember_mode(host: &str, mode: RefererMode) {
    let Ok(mut map) = learned_modes().lock() else {
        return;
    };
    if map.len() >= 128 && !map.contains_key(host) {
        if let Some(oldest) = map.iter().min_by_key(|(_, (_, at))| *at).map(|(key, _)| key.clone())
        {
            map.remove(&oldest);
        }
    }
    map.insert(host.to_string(), (mode, Instant::now()));
}

fn host_of_url(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|value| value.to_string()))
        .unwrap_or_default()
}

/// 上游请求失败：网络/传输错误，或所有 Referer 策略都被拒绝
pub enum MediaRequestError {
    Transport(reqwest::Error),
    Unreachable,
}

impl MediaRequestError {
    pub fn message(&self) -> String {
        match self {
            MediaRequestError::Transport(error) => error.to_string(),
            MediaRequestError::Unreachable => "no upstream attempt".to_string(),
        }
    }
}

/// 按 Referer 策略发起请求：首个未被拒绝的响应直接返回，
/// 学到的有效策略按主机缓存，供后续同主机请求复用。
async fn send_media_request(
    method: Method,
    target_url: &str,
    referer_header: &str,
    extra_headers: &[(String, String)],
    range: Option<&str>,
    if_range: Option<&str>,
) -> Result<reqwest::Response, MediaRequestError> {
    let host = host_of_url(target_url);
    let media_origin = format!("{}/", origin_of(target_url));
    let learned = learned_mode(&host);
    let mut order: Vec<RefererMode> = Vec::with_capacity(REFERER_MODES.len());
    if let Some(mode) = learned {
        order.push(mode);
    }
    for mode in REFERER_MODES {
        if !order.contains(&mode) {
            order.push(mode);
        }
    }
    // 已知有效策略时全部试完；否则最多两种，避免坏源把一次请求拖成三跳
    let max_attempts = if learned.is_some() { order.len() } else { 2 };

    let mut last_rejected: Option<reqwest::Response> = None;
    for (attempt, mode) in order.into_iter().take(max_attempts).enumerate() {
        let resp = send_with_tls_fallback(|client| {
            let mut request = client
                .request(method.clone(), target_url)
                .header("Accept", "*/*")
                .header("Accept-Encoding", "identity");
            match mode {
                RefererMode::Given => {
                    request = request
                        .header("Referer", referer_header)
                        .header("Origin", origin_of(referer_header));
                }
                RefererMode::MediaOrigin => {
                    request = request
                        .header("Referer", media_origin.as_str())
                        .header("Origin", media_origin.as_str());
                }
                RefererMode::Bare => {}
            }
            if let Some(value) = range {
                request = request.header("Range", value);
            }
            if let Some(value) = if_range {
                request = request.header("If-Range", value);
            }
            for (name, value) in extra_headers {
                request = request.header(name.as_str(), value.as_str());
            }
            request
        })
        .await
        .map_err(MediaRequestError::Transport)?;

        let status = resp.status().as_u16();
        if matches!(status, 403 | 404 | 410) {
            last_rejected = Some(resp);
            continue;
        }
        if attempt > 0 || mode != RefererMode::Given {
            remember_mode(&host, mode);
        }
        return Ok(resp);
    }
    // 全部被拒绝：原样回传最后一次响应，保留状态码语义给播放器与日志
    last_rejected.ok_or(MediaRequestError::Unreachable)
}

fn status_line(status: u16) -> String {
    let reason = reqwest::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("");
    format!("HTTP/1.1 {} {}\r\n", status, reason)
}

fn push_header(head: &mut Vec<u8>, name: &str, value: &str) {
    let safe = value.replace('\r', "").replace('\n', "");
    head.extend_from_slice(name.as_bytes());
    head.extend_from_slice(b": ");
    head.extend_from_slice(safe.as_bytes());
    head.extend_from_slice(b"\r\n");
}

fn cors(head: &mut Vec<u8>) {
    head.extend_from_slice(b"Access-Control-Allow-Origin: *\r\n");
    head.extend_from_slice(b"Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n");
    head.extend_from_slice(b"Access-Control-Allow-Headers: Range, If-Range\r\n");
    head.extend_from_slice(
        b"Access-Control-Expose-Headers: Content-Length, Content-Range, Accept-Ranges, ETag, Last-Modified\r\n",
    );
    head.extend_from_slice(b"Connection: close\r\n");
}

async fn write_head(
    writer: &mut OwnedWriteHalf,
    status: u16,
    headers: &[(String, String)],
    content_length: Option<usize>,
) -> std::io::Result<()> {
    let mut head = status_line(status).into_bytes();
    for (name, value) in headers {
        push_header(&mut head, name, value);
    }
    if let Some(len) = content_length {
        push_header(&mut head, "Content-Length", &len.to_string());
    }
    cors(&mut head);
    head.extend_from_slice(b"\r\n");
    writer.write_all(&head).await
}

async fn write_empty(writer: &mut OwnedWriteHalf, status: u16) {
    let _ = write_head(writer, status, &[], Some(0)).await;
}

fn get_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn response_header(resp: &reqwest::Response, name: &str) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.to_string())
}

/// 启动本地视频代理（在随机端口监听）
pub async fn start() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("proxy bind: {}", e))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("proxy addr: {}", e))?
        .port();

    // 允许重新设置端口（重启场景）
    let _ = PROXY_PORT.set(port);
    let _ = PROXY_TOKEN.set(generate_token());

    eprintln!("[proxy] started on http://127.0.0.1:{}/proxy", port);

    tokio::spawn(async move {
        let shutdown = PROXY_SHUTDOWN.get_or_init(|| Notify::new());
        loop {
            tokio::select! {
                result = listener.accept() => {
                    match result {
                        Ok((stream, _)) => {
                            tokio::spawn(handle_connection(stream));
                        }
                        Err(e) => {
                            eprintln!("[proxy] accept error: {}", e);
                        }
                    }
                }
                _ = shutdown.notified() => {
                    eprintln!("[proxy] shutting down gracefully");
                    break;
                }
            }
        }
    });

    Ok(port)
}

async fn handle_connection(stream: tokio::net::TcpStream) {
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);

    // ── 请求行 ──
    let mut request_line = String::new();
    if buf_reader.read_line(&mut request_line).await.is_err() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    // ── 请求头 ──
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut header_line = String::new();
    loop {
        header_line.clear();
        match buf_reader.read_line(&mut header_line).await {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return,
        }
        if header_line.trim().is_empty() {
            break;
        }
        if let Some((key, value)) = header_line.split_once(':') {
            headers.push((key.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }

    if method == "OPTIONS" {
        let _ = write_head(&mut writer, 204, &[], None).await;
        return;
    }
    if method != "GET" && method != "HEAD" {
        let _ = write_empty(&mut writer, 405).await;
        return;
    }
    if !path.starts_with("/proxy") {
        let _ = write_empty(&mut writer, 404).await;
        return;
    }

    // ── 解析查询参数 ──
    let query = path.trim_start_matches("/proxy");
    let (target, referer, hdr, tok) = parse_query(query);
    let provided_token = tok.map(|value| percent_decode(&value));
    if !token_matches(provided_token.as_deref()) {
        let _ = write_empty(&mut writer, 403).await;
        return;
    }
    let target_url = match target {
        Some(value) => percent_decode(&value),
        None => {
            let _ = write_empty(&mut writer, 400).await;
            return;
        }
    };
    // 拒绝本机/内网目标（SSRF 防护）；测试构建需访问本地 mock 上游，故放宽
    if !cfg!(test) && is_forbidden_target(&target_url) {
        let _ = write_empty(&mut writer, 403).await;
        return;
    }
    let referer = referer.map(|value| percent_decode(&value)).unwrap_or_default();
    let referer_header = if referer.is_empty() {
        target_url.clone()
    } else {
        referer.clone()
    };
    let hdr_b64 = hdr.map(|value| percent_decode(&value)).filter(|v| !v.is_empty());
    let extra_headers = hdr_b64
        .as_deref()
        .map(decode_extra_headers)
        .unwrap_or_default();
    let request_range = get_header(&headers, "range").map(|value| value.to_string());
    let request_if_range = get_header(&headers, "if-range").map(|value| value.to_string());
    let cache_key_value = cache_key(
        &target_url,
        &referer_header,
        hdr_b64.as_deref(),
        request_range.as_deref(),
    );

    // ── 命中整响应缓存直接返回 ──
    if method == "GET" {
        if let Some(entry) = cache_lookup(&cache_key_value) {
            let _ = serve_cached(&mut writer, &entry).await;
            return;
        }
    }

    // ── Range 请求优先走分块缓存（MP4 拖动进度可复用已下载的块） ──
    if method == "GET" {
        if let Some(range) = request_range.as_deref() {
            if serve_range_from_cache(
                &mut writer,
                &target_url,
                &referer_header,
                hdr_b64.as_deref(),
                &extra_headers,
                range,
            )
            .await
            {
                return;
            }
        }
    }

    // ── 请求上游（Referer 策略被拒时自动退化） ──
    let upstream_method = if method == "HEAD" {
        Method::HEAD
    } else {
        Method::GET
    };
    let resp = match send_media_request(
        upstream_method,
        &target_url,
        &referer_header,
        &extra_headers,
        request_range.as_deref(),
        request_if_range.as_deref(),
    )
    .await
    {
        Ok(response) => response,
        Err(error) => {
            eprintln!("[proxy] upstream error: {} ({})", target_url, error.message());
            let _ = write_empty(&mut writer, 502).await;
            return;
        }
    };

    let status = resp.status().as_u16();
    let final_url = resp.url().clone();
    let content_type = response_header(&resp, "content-type").unwrap_or_default();
    let lower_type = content_type.to_ascii_lowercase();
    let path_lower = final_url.path().to_ascii_lowercase();
    let is_m3u8 = path_lower.ends_with(".m3u8")
        || lower_type.contains("mpegurl")
        || lower_type.contains("m3u8");

    // ── 需要透传的响应头 ──
    let mut forwarded: Vec<(String, String)> = Vec::new();
    for name in [
        "content-type",
        "content-length",
        "content-range",
        "accept-ranges",
        "etag",
        "last-modified",
        "cache-control",
    ] {
        if is_m3u8 && name == "content-type" {
            continue;
        }
        if let Some(value) = response_header(&resp, name) {
            forwarded.push((name.to_string(), value));
        }
    }

    // ── HEAD：只返回响应头 ──
    if method == "HEAD" {
        let _ = write_head(&mut writer, status, &forwarded, None).await;
        return;
    }

    // ── HLS 清单：读取完整内容并改写 URI ──
    if is_m3u8 && (200..300).contains(&status) {
        let bytes = match resp.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("[proxy] read m3u8 failed: {} ({})", target_url, error);
                let _ = write_empty(&mut writer, 502).await;
                return;
            }
        };
        let wrap = |abs: &str| proxy_url_for(abs, &referer_header, hdr_b64.as_deref());
        let rewritten = m3u8::rewrite(&String::from_utf8_lossy(&bytes), &final_url, &wrap);
        forwarded.retain(|(name, _)| name != "content-length");
        forwarded.push((
            "content-type".to_string(),
            "application/vnd.apple.mpegurl".to_string(),
        ));
        let body = rewritten.into_bytes();
        if write_head(&mut writer, 200, &forwarded, Some(body.len()))
            .await
            .is_err()
        {
            return;
        }
        let _ = writer.write_all(&body).await;
        return;
    }

    // ── 普通媒体 / 错误响应：流式转发（保留 206 / 416） ──
    let no_store = forwarded.iter().any(|(key, value)| {
        key == "cache-control" && value.to_ascii_lowercase().contains("no-store")
    });
    let cacheable_type = forwarded
        .iter()
        .find(|(key, _)| key == "content-type")
        .map(|(_, value)| {
            let value = value.to_ascii_lowercase();
            value.starts_with("video/")
                || value.starts_with("audio/")
                || value.starts_with("application/octet-stream")
                || value.starts_with("binary/octet-stream")
        })
        .unwrap_or(true);
    let known_length = forwarded
        .iter()
        .find(|(key, _)| key == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok());
    let mut cache_buffer =
        if method == "GET" && (200..300).contains(&status) && !no_store && cacheable_type {
            known_length
                .filter(|length| *length > 0 && *length <= CACHE_MAX_ENTRY)
                .map(|length| Vec::with_capacity(length))
        } else {
            None
        };

    if write_head(&mut writer, status, &forwarded, None)
        .await
        .is_err()
    {
        return;
    }

    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                if writer.write_all(&bytes).await.is_err() {
                    break;
                }
                let mut overflow = false;
                if let Some(buffer) = cache_buffer.as_mut() {
                    if buffer.len() + bytes.len() <= CACHE_MAX_ENTRY {
                        buffer.extend_from_slice(&bytes);
                    } else {
                        overflow = true;
                    }
                }
                if overflow {
                    cache_buffer = None;
                }
            }
            Err(error) => {
                eprintln!("[proxy] stream error: {} ({})", target_url, error);
                break;
            }
        }
    }

    if let Some(buffer) = cache_buffer {
        // 只有完整读完（长度与 Content-Length 一致）才写入缓存，避免缓存被截断的分片
        let complete = known_length.map_or(false, |length| buffer.len() == length);
        if complete && !buffer.is_empty() {
            let mut cache_headers = forwarded.clone();
            cache_headers.retain(|(key, _)| key != "content-length");
            cache_store(
                cache_key_value,
                CacheEntry {
                    status,
                    headers: cache_headers,
                    body: Arc::new(buffer),
                },
            );
        }
    }
}

/// 解析代理查询参数：url / ref / hdr / tok
fn parse_query(query: &str) -> (Option<String>, Option<String>, Option<String>, Option<String>) {
    let query = query.trim_start_matches('?');
    let mut url = None;
    let mut ref_ = None;
    let mut hdr = None;
    let mut tok = None;
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next().unwrap_or("");
        let val = parts.next().unwrap_or("");
        match key {
            "url" => url = Some(val.to_string()),
            "ref" => ref_ = Some(val.to_string()),
            "hdr" => hdr = Some(val.to_string()),
            "tok" => tok = Some(val.to_string()),
            _ => {}
        }
    }
    (url, ref_, hdr, tok)
}

fn percent_decode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            let hi = chars.next().and_then(|c| c.to_digit(16)).unwrap_or(0);
            let lo = chars.next().and_then(|c| c.to_digit(16)).unwrap_or(0);
            bytes.push((hi * 16 + lo) as u8);
        } else {
            bytes.push(c as u8);
        }
    }
    String::from_utf8_lossy(&bytes).to_string()
}

// ═══════════════════════════════════════════════════════════════════════════════
// 下一集预取
//
// HLS：拉清单，预热 KEY / MAP / 前两个分片（整响应缓存）。
// 直链文件（MP4 等）：预热首个对齐分块并记录总长度，起播即可命中分块缓存。
// ═══════════════════════════════════════════════════════════════════════════════

/// 预取入口（由 Tauri 命令调用）：返回是否预热到了内容，供前端做失败退避
pub async fn prefetch_media(
    url: String,
    referer: Option<String>,
    hdr: Option<String>,
) -> bool {
    let url = url.trim().to_string();
    if url.is_empty() {
        return false;
    }
    // 同一时间只跑一个预取；用户快速切集时直接跳过，避免请求堆积
    static PREFETCH_LOCK: OnceLock<TokioMutex<()>> = OnceLock::new();
    let Some(_guard) = PREFETCH_LOCK
        .get_or_init(|| TokioMutex::new(()))
        .try_lock()
        .ok()
    else {
        return false;
    };
    let referer = referer
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            let mut origin = origin_of(&url);
            origin.push('/');
            origin
        });
    let hdr = hdr.filter(|value| !value.trim().is_empty());
    // 台账放在后端而不是前端 ref 里：主窗口、小窗、切页面前后的预取请求
    // 才会共享同一份「已经预取过 / 正在退避」的结论，不会重复回源
    static PREFETCH_LEDGER: OnceLock<TokioMutex<fm_media::prefetch::PrefetchLedger>> =
        OnceLock::new();
    let ledger =
        PREFETCH_LEDGER.get_or_init(|| TokioMutex::new(fm_media::prefetch::PrefetchLedger::default()));
    let target = fm_media::prefetch::PrefetchTarget {
        url: url.clone(),
        referer: referer.clone(),
        hdr: hdr.clone(),
        kind: if m3u8::looks_like_m3u8(&url) {
            fm_media::prefetch::PrefetchKind::Manifest
        } else {
            fm_media::prefetch::PrefetchKind::FirstBlock
        },
        offset: 0,
    };
    let key = fm_media::prefetch::PrefetchLedger::key(&target);
    {
        // 判定完就放锁：预取本身要发好几个请求，别把台账按住
        let guard = ledger.lock().await;
        if !guard.should_try(&key, fm_media::mono_now()) {
            return false;
        }
    }
    let extra_headers = hdr
        .as_deref()
        .map(decode_extra_headers)
        .unwrap_or_default();
    let warmed = prefetch_media_inner(&url, &referer, hdr.as_deref(), &extra_headers).await;
    ledger
        .lock()
        .await
        .record(&key, warmed, fm_media::mono_now());
    eprintln!("[prefetch] done: {url} (warmed={warmed})");
    warmed
}

/// 预取窗口：给定「当前还剩多少缓冲 / 线路延迟 / 后面还剩几集」，
/// 该往后进几集。策略与退避台账都在 `fm_media::prefetch`，前端只照结果办事。
pub fn prefetch_plan(
    buffer_ms: u64,
    latency_ms: Option<u64>,
    remaining: usize,
) -> Vec<usize> {
    fm_media::prefetch::plan(
        buffer_ms,
        latency_ms,
        remaining,
        &fm_media::prefetch::PrefetchConfig::default(),
    )
}

async fn fetch_text(
    url: &str,
    referer: &str,
    extra_headers: &[(String, String)],
) -> Option<(String, Url)> {
    if !cfg!(test) && is_forbidden_target(url) {
        return None;
    }
    let resp = send_media_request(Method::GET, url, referer, extra_headers, None, None)
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let content_type = response_header(&resp, "content-type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !m3u8::looks_like_m3u8(url)
        && !content_type.contains("mpegurl")
        && !content_type.contains("m3u8")
    {
        return None;
    }
    if response_header(&resp, "content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|length| length > 4 * 1024 * 1024)
    {
        return None;
    }
    let base = resp.url().clone();
    let text = resp.text().await.ok()?;
    if text.len() > 4 * 1024 * 1024 {
        return None;
    }
    Some((text, base))
}

async fn fetch_cached(
    url: &str,
    referer: &str,
    hdr: Option<&str>,
    extra_headers: &[(String, String)],
) -> Option<CacheEntry> {
    if m3u8::looks_like_m3u8(url) {
        return None;
    }
    if !cfg!(test) && is_forbidden_target(url) {
        return None;
    }
    let key = cache_key(url, referer, hdr, None);
    if let Some(entry) = cache_lookup(&key) {
        return Some(entry);
    }
    let resp = send_media_request(Method::GET, url, referer, extra_headers, None, None)
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let content_type = response_header(&resp, "content-type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if content_type.contains("mpegurl")
        || content_type.contains("m3u8")
        || content_type.starts_with("text/")
    {
        return None;
    }
    let length = response_header(&resp, "content-length")
        .and_then(|value| value.parse::<usize>().ok())?;
    if length == 0 || length > CACHE_MAX_ENTRY {
        return None;
    }
    let status = resp.status().as_u16();
    if status != 200 {
        return None;
    }
    let mut headers = Vec::new();
    for name in [
        "content-type",
        "content-range",
        "accept-ranges",
        "etag",
        "last-modified",
        "cache-control",
    ] {
        if let Some(value) = response_header(&resp, name) {
            headers.push((name.to_string(), value));
        }
    }
    let body = resp.bytes().await.ok()?.to_vec();
    if body.is_empty() || body.len() > CACHE_MAX_ENTRY {
        return None;
    }
    let entry = CacheEntry {
        status,
        headers,
        body: Arc::new(body),
    };
    cache_store(key, entry.clone());
    Some(entry)
}

/// 预热直链文件的首个分块：起播时播放器通常先发 `bytes=0-1` 探测，命中分块缓存即可秒开
async fn warm_first_block(
    url: &str,
    referer: &str,
    hdr: Option<&str>,
    extra_headers: &[(String, String)],
) -> bool {
    if !cfg!(test) && is_forbidden_target(url) {
        return false;
    }
    let stream = stream_key(url, referer, hdr);
    if cache::meta_get(&stream).await.is_some() {
        return true;
    }
    let Some((bytes, total, _, content_type)) =
        fetch_block(&stream, url, referer, extra_headers, 0, None).await
    else {
        return false;
    };
    if total == 0 || total > BLOCK_MAX_FILE {
        return false;
    }
    block_put(&stream, 0, bytes).await;
    cache::meta_put(
        &stream,
        BlockMeta { total, accept_ranges: true, content_type, at: Instant::now() },
    )
    .await;
    true
}

async fn prefetch_media_inner(
    root: &str,
    referer: &str,
    hdr: Option<&str>,
    extra_headers: &[(String, String)],
) -> bool {
    let Some((text, base)) = fetch_text(root, referer, extra_headers).await else {
        // 不是清单：按直链文件预热首块
        return warm_first_block(root, referer, hdr, extra_headers).await;
    };
    let children = m3u8::collect_children(&text, &base);
    let mut playlists: Vec<m3u8::M3u8Child> = children
        .iter()
        .filter(|child| child.kind == m3u8::M3u8Kind::Playlist)
        .take(2)
        .cloned()
        .collect();
    if playlists.is_empty() {
        playlists = children
            .iter()
            .filter(|child| child.kind == m3u8::M3u8Kind::Alternate)
            .take(2)
            .cloned()
            .collect();
    }

    if playlists.is_empty() {
        return warm_media_children(&text, &base, referer, hdr, extra_headers).await > 0;
    }

    // 主清单：预取前两条线路的媒体清单
    let mut warmed = 0;
    for child in playlists {
        if let Some((text, base)) = fetch_text(&child.uri, referer, extra_headers).await {
            warmed +=
                warm_media_children(&text, &base, referer, hdr, extra_headers).await;
        }
    }
    warmed > 0
}

async fn warm_media_children(
    text: &str,
    base: &Url,
    referer: &str,
    hdr: Option<&str>,
    extra_headers: &[(String, String)],
) -> usize {
    let mut segments = 0;
    let mut warmed = 0;
    for child in m3u8::collect_children(text, base) {
        match child.kind {
            m3u8::M3u8Kind::Key | m3u8::M3u8Kind::Map => {
                if fetch_cached(&child.uri, referer, hdr, extra_headers).await.is_some() {
                    warmed += 1;
                }
            }
            m3u8::M3u8Kind::Segment => {
                if segments >= 2 {
                    continue;
                }
                segments += 1;
                if fetch_cached(&child.uri, referer, hdr, extra_headers).await.is_some() {
                    warmed += 1;
                }
            }
            m3u8::M3u8Kind::Playlist | m3u8::M3u8Kind::Alternate => {}
        }
    }
    if warmed > 0 {
        eprintln!("[prefetch] warmed {warmed} resources");
    }
    warmed
}

// ═══════════════════════════════════════════════════════════════════════════════
// 多线路竞速与缓存统计
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineSpec {
    pub url: String,
    #[serde(default)]
    pub referer: String,
    /// base64(JSON)，与代理地址的 hdr 参数一致
    #[serde(default)]
    pub hdr: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LineRank {
    /// 对应入参下标
    pub index: usize,
    pub ok: bool,
    pub latency_ms: u64,
    pub accept_ranges: bool,
    pub size: u64,
    pub host: String,
    /// 探测得到的 HTTP 状态码（0 表示未拿到响应）
    pub status: u16,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyStats {
    pub port: u16,
    pub blocks: cache::CacheStats,
    pub whole: cache::CacheStats,
    pub hosts: Vec<HostSnapshot>,
    /// 磁盘层统计（未启用磁盘缓存时为 null）
    pub disk: Option<fm_media::disk::DiskStats>,
}

/// 探测一条线路是否可用：HEAD 优先，退化为 Range 首字节 GET。
async fn probe_line(spec: &LineSpec) -> race::ProbeResult {
    if !cfg!(test) && is_forbidden_target(&spec.url) {
        return race::ProbeResult::failed(0, 0);
    }
    let referer = if spec.referer.trim().is_empty() {
        spec.url.clone()
    } else {
        spec.referer.clone()
    };
    let extra = spec
        .hdr
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(decode_extra_headers)
        .unwrap_or_default();
    let started = Instant::now();
    let unreachable = |status: u16| race::ProbeResult {
        ok: false,
        latency_ms: started.elapsed().as_millis() as u64,
        accept_ranges: false,
        size: 0,
        status,
    };

    // 先 HEAD；被拒或不被支持时退化为首字节 GET（顺带验证 Range）
    let mut resp = match send_media_request(
        Method::HEAD,
        &spec.url,
        &referer,
        &extra,
        None,
        None,
    )
    .await
    {
        Ok(resp) => resp,
        Err(_) => return unreachable(0),
    };
    let mut status = resp.status().as_u16();
    if status >= 400 {
        match send_media_request(
            Method::GET,
            &spec.url,
            &referer,
            &extra,
            Some("bytes=0-1"),
            None,
        )
        .await
        {
            Ok(next) => {
                resp = next;
                status = resp.status().as_u16();
            }
            Err(_) => return unreachable(status),
        }
    }
    let accept_ranges = status == 206
        || response_header(&resp, "accept-ranges")
            .is_some_and(|value| value.eq_ignore_ascii_case("bytes"));
    let size = parse_total_size(response_header(&resp, "content-range").as_deref())
        .or_else(|| {
            response_header(&resp, "content-length")
                .and_then(|value| value.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let content_type = response_header(&resp, "content-type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    // 返回 HTML/JSON 的多半是错误页，也算不可用
    let looks_like_error_page = content_type.contains("text/html")
        || content_type.contains("application/json");
    let ok = matches!(status, 200 | 206) && !looks_like_error_page;
    race::ProbeResult {
        ok,
        latency_ms: started.elapsed().as_millis() as u64,
        accept_ranges,
        size,
        status,
    }
}

fn host_of(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(|value| value.to_string()))
        .unwrap_or_default()
}

/// 并发探测多条线路，返回按可用性 + 延迟排序的下标顺序。
/// `budget` 用于「起播前竞速」这类需要更短等待的场景，缺省为 `RACE_BUDGET`。
pub async fn race_lines(lines: Vec<LineSpec>, budget: Option<Duration>) -> Vec<LineRank> {
    if lines.len() < 2 {
        return lines
            .iter()
            .enumerate()
            .map(|(index, line)| LineRank {
                index,
                ok: true,
                latency_ms: 0,
                accept_ranges: false,
                size: 0,
                host: host_of(&line.url),
                status: 0,
            })
            .collect();
    }
    let shared = Arc::new(lines);
    let targets: Vec<(usize, String)> = shared
        .iter()
        .enumerate()
        .map(|(index, line)| (index, host_of(&line.url)))
        .collect();
    let outcomes = race::race(targets, budget.unwrap_or(race::RACE_BUDGET), {
        let owned = shared.clone();
        move |index, _host| {
            let captured = owned.clone();
            async move {
                let mut result = probe_line(&captured[index]).await;
                // 探测耗时低于 1ms 时按 1ms 记录，避免 EWMA 被 0 拉平
                result.latency_ms = result.latency_ms.max(1);
                result
            }
        }
    })
    .await;
    let order = race::rank_outcomes(&outcomes);
    let by_index: HashMap<usize, &race::LineOutcome> =
        outcomes.iter().map(|item| (item.index, item)).collect();
    order
        .into_iter()
        .filter_map(|index| by_index.get(&index).copied())
        .map(|item| LineRank {
            index: item.index,
            ok: item.is_usable(),
            latency_ms: item.result.as_ref().map(|value| value.latency_ms).unwrap_or(0),
            accept_ranges: item
                .result
                .as_ref()
                .is_some_and(|value| value.accept_ranges),
            size: item.result.as_ref().map(|value| value.size).unwrap_or(0),
            host: item.host.clone(),
            status: item.result.as_ref().map(|value| value.status).unwrap_or(0),
        })
        .collect()
}

pub fn stats() -> ProxyStats {
    ProxyStats {
        port: PROXY_PORT.get().copied().unwrap_or(0),
        blocks: cache::block_stats(),
        whole: cache::whole_stats(),
        hosts: race::snapshot(),
        disk: cache::disk_stats(),
    }
}

/// 开启分块磁盘缓存（内存层之后的第二层）。
///
/// 有了它，「看到哪缓存到哪」不再随进程结束而消失，离线下载也才有地方落盘。
/// 目录不可用时只记一条日志、继续纯内存运行 —— 缓存是加速手段，不该成为启动前提。
pub async fn init_disk_cache(root: std::path::PathBuf, max_bytes: u64) -> bool {
    cache::init_disk(root, max_bytes).await
}

// ── 离线下载（复用同一套分块磁盘缓存）───────────────────────────────────────

pub mod download;


#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// `/big.mp4` 的单文件大小
    const BIG_SIZE: usize = 600_000;

    fn big_byte(at: usize) -> u8 {
        (at % 251) as u8
    }

    /// 启动一个 mock 上游，返回（base 地址, 该实例的请求计数）
    async fn spawn_upstream() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{}", addr);
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        tokio::spawn(async move {
            let hits = counted;
            let origin = origin;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let hits = hits.clone();
                let origin = origin.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = request.lines().next().unwrap_or("");
                    let path = first_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    let is_head = first_line.starts_with("HEAD ");
                    let lower = request.to_ascii_lowercase();
                    let range = lower
                        .split("range: ")
                        .nth(1)
                        .and_then(|rest| rest.split("\r\n").next())
                        .map(|value| value.trim().to_string());
                    let referer = lower
                        .split("referer: ")
                        .nth(1)
                        .and_then(|rest| rest.split("\r\n").next())
                        .map(|value| value.trim().to_string())
                        .unwrap_or_default();
                    let has_range = range.is_some();
                    // (响应头, 响应体)
                    let (head, body): (String, Vec<u8>) = match path.as_str() {
                        // 只认「媒体自身域名根」作为 Referer 的 CDN
                        "/media-origin.mp4" => {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let expected = format!("{origin}/");
                            if referer != expected {
                                (
                                    "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        .to_string(),
                                    Vec::new(),
                                )
                            } else {
                                let body = if is_head { Vec::new() } else { vec![b'o'; 64] };
                                let declared = if is_head { 64 } else { body.len() };
                                (
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
                                    ),
                                    body,
                                )
                            }
                        }
                        "/index.m3u8" => {
                            let text = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg.ts\n";
                            let body = if is_head { Vec::new() } else { text.as_bytes().to_vec() };
                            (
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                ),
                                body,
                            )
                        }
                        // 支持任意单区间 Range 的定长文件，用于分块缓存验收
                        "/big.mp4" => {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let (start, end) = parse_range_spec(range.as_deref())
                                .unwrap_or((0, BIG_SIZE - 1));
                            let body: Vec<u8> = if is_head {
                                Vec::new()
                            } else {
                                (start..=end).map(big_byte).collect()
                            };
                            let ranged = has_range && !is_head;
                            let status = if ranged { "206 Partial Content" } else { "200 OK" };
                            let content_range = if ranged {
                                format!("Content-Range: bytes {start}-{end}/{BIG_SIZE}\r\n")
                            } else {
                                String::new()
                            };
                            // HEAD 只回头：声明整文件长度，探测阶段据此判断可用性
                            let declared = if is_head { BIG_SIZE } else { body.len() };
                            (
                                format!(
                                    "HTTP/1.1 {status}\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\n{content_range}Content-Length: {declared}\r\nConnection: close\r\n\r\n"
                                ),
                                body,
                            )
                        }
                        "/video.mp4" if range.as_deref() == Some("bytes=0-3") => (
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 0-3/100\r\nContent-Length: 4\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                                .to_string(),
                            b"0123".to_vec(),
                        ),
                        "/video.mp4" => {
                            let body = if is_head { Vec::new() } else { vec![b'x'; 100] };
                            let declared = if is_head { 100 } else { body.len() };
                            (
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {declared}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                ),
                                body,
                            )
                        }
                        _ => (
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string(),
                            Vec::new(),
                        ),
                    };
                    let _ = socket.write_all(head.as_bytes()).await;
                    if !body.is_empty() {
                        let _ = socket.write_all(&body).await;
                    }
                });
            }
        });
        (format!("http://{}", addr), hits)
    }

    /// 解析 `bytes=A-B` / `bytes=A-` 形式的单区间（按 BIG_SIZE 收敛）
    fn parse_range_spec(spec: Option<&str>) -> Option<(usize, usize)> {
        let spec = spec?.strip_prefix("bytes=")?;
        if spec.contains(',') {
            return None;
        }
        let (first, last) = spec.split_once('-')?;
        let start = first.parse::<usize>().ok()?;
        if start >= BIG_SIZE {
            return None;
        }
        let end = if last.is_empty() {
            BIG_SIZE - 1
        } else {
            last.parse::<usize>().ok()?.min(BIG_SIZE - 1)
        };
        (end >= start).then_some((start, end))
    }

    async fn ensure_proxy() -> (u16, String) {
        static ONCE: tokio::sync::OnceCell<(u16, String)> = tokio::sync::OnceCell::const_new();
        ONCE.get_or_init(|| async {
            if let (Some(port), Some(token)) = (PROXY_PORT.get().copied(), get_token()) {
                if port != 0 && !token.is_empty() {
                    return (port, token);
                }
            }
            // 代理必须跑在独立线程的 runtime 上：每个 #[tokio::test] 结束都会
            // 关闭自己的 runtime，若代理 task 挂在测试 runtime 上会被一起回收。
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("proxy test runtime");
                rt.block_on(async move {
                    let _ = start().await;
                    let _ = ready_tx.send(());
                    std::future::pending::<()>().await;
                });
            });
            let _ = ready_rx.await;
            (
                PROXY_PORT.get().copied().unwrap_or(0),
                get_token().unwrap_or_default(),
            )
        })
        .await
        .clone()
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .build()
            .unwrap()
    }

    fn proxy_request_url(port: u16, target: &str, token: Option<&str>) -> String {
        let mut url = format!(
            "http://127.0.0.1:{}/proxy?url={}&ref={}",
            port,
            urlencoding(target),
            urlencoding("https://ref.example.com/")
        );
        if let Some(token) = token {
            url.push_str("&tok=");
            url.push_str(token);
        }
        url
    }

    #[tokio::test]
    async fn rejects_missing_or_wrong_token() {
        let (port, token) = ensure_proxy().await;
        let (upstream, _) = spawn_upstream().await;
        let target = format!("{upstream}/video.mp4");
        let client = test_client();

        let resp = client
            .get(proxy_request_url(port, &target, None))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 403);

        let resp = client
            .get(proxy_request_url(port, &target, Some("wrong-token")))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 403);

        // 正确 token 可访问（测试环境放宽了本机目标限制）
        let resp = client
            .get(proxy_request_url(port, &target, Some(&token)))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn forwards_range_head_and_rewrites_m3u8() {
        let (port, token) = ensure_proxy().await;
        let (upstream, _) = spawn_upstream().await;
        let client = test_client();

        // Range 请求透传 206 / Content-Range / 响应体
        let target = format!("{upstream}/video.mp4");
        let resp = client
            .get(proxy_request_url(port, &target, Some(&token)))
            .header("Range", "bytes=0-3")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 206);
        assert_eq!(
            resp.headers().get("content-range").and_then(|v| v.to_str().ok()),
            Some("bytes 0-3/100")
        );
        assert_eq!(resp.bytes().await.unwrap().as_ref(), b"0123");

        // HEAD 只回头不回体
        let resp = client
            .request(Method::HEAD, proxy_request_url(port, &target, Some(&token)))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(
            resp.headers().get("content-length").and_then(|v| v.to_str().ok()),
            Some("100")
        );
        assert!(resp.bytes().await.unwrap().is_empty());

        // m3u8 里的分片与 KEY 都改写成带 token 的代理地址
        let target = format!("{upstream}/index.m3u8");
        let body = client
            .get(proxy_request_url(port, &target, Some(&token)))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(body.contains("/proxy?url="), "清单未改写: {body}");
        assert!(body.contains("tok="), "改写后的地址缺少 token: {body}");
        assert!(body.contains("seg.ts"), "分片地址缺失: {body}");
        assert!(body.contains("key.bin"), "KEY 地址缺失: {body}");
    }

    /// 首个 Range 触发对齐分块回源；同文件后续区间直接由块缓存拼装，不再回源
    #[tokio::test]
    async fn serves_followup_ranges_from_block_cache() {
        let (port, token) = ensure_proxy().await;
        let (upstream, hits) = spawn_upstream().await;
        let client = test_client();
        let url = proxy_request_url(port, &format!("{upstream}/big.mp4"), Some(&token));
        let before = hits.load(Ordering::SeqCst);

        // 起播时播放器的探测请求：只取 2 字节，但代理按 512KB 对齐回源
        let resp = client
            .get(&url)
            .header("Range", "bytes=0-1")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 206);
        assert_eq!(
            resp.headers().get("content-range").and_then(|v| v.to_str().ok()),
            Some("bytes 0-1/600000")
        );
        let first = resp.bytes().await.unwrap();
        assert_eq!(first.as_ref(), &[big_byte(0), big_byte(1)]);
        assert_eq!(hits.load(Ordering::SeqCst), before + 1);

        // 拖动到同一块内的另一区间：零回源
        let resp = client
            .get(&url)
            .header("Range", "bytes=1000-1999")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 206);
        let body = resp.bytes().await.unwrap();
        assert_eq!(body.len(), 1000);
        assert_eq!(body.first(), Some(&big_byte(1000)));
        assert_eq!(body.last(), Some(&big_byte(1999)));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            before + 1,
            "已缓存的分块不应回源"
        );

        // 跨块边界：补齐缺失块后同样按 206 返回正确内容
        let resp = client
            .get(&url)
            .header("Range", "bytes=524287-524288")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 206);
        let tail = resp.bytes().await.unwrap();
        assert_eq!(tail.as_ref(), &[big_byte(524287), big_byte(524288)]);
    }

    /// 竞速：可用线路排在前面，并带回探测到的长度与状态
    #[tokio::test]
    async fn races_media_lines_and_ranks_by_usability() {
        let (upstream, _) = spawn_upstream().await;
        let lines = vec![
            LineSpec {
                url: format!("{upstream}/missing.mp4"),
                referer: String::new(),
                hdr: None,
            },
            LineSpec {
                url: format!("{upstream}/big.mp4"),
                referer: String::new(),
                hdr: None,
            },
        ];
        let ranks = race_lines(lines, None).await;
        assert_eq!(ranks.len(), 2);
        assert_eq!(ranks[0].index, 1, "可用线路应排在失效线路之前");
        assert!(ranks[0].ok);
        assert_eq!(ranks[0].size, BIG_SIZE as u64);
        assert!(ranks[0].accept_ranges);
        assert!(!ranks[1].ok);
        assert_eq!(ranks[1].status, 404);

        // 统计接口能读到端口与主机记录（分块缓存由别的用例填充，这里不假设其状态）
        let stats = stats();
        assert!(stats.port > 0);
        assert!(!stats.hosts.is_empty());
    }

    /// CDN 拒绝调用方 Referer 时自动退化为「媒体自身域名根」，并按主机记住该策略
    #[tokio::test]
    async fn retries_with_media_origin_referer_and_remembers() {
        let (port, token) = ensure_proxy().await;
        let (upstream, hits) = spawn_upstream().await;
        let client = test_client();
        let target = format!("{upstream}/media-origin.mp4");
        let before = hits.load(Ordering::SeqCst);

        // 第一次 HEAD：调用方 Referer 被 403，退化到媒体自身域名后成功
        let resp = client
            .request(Method::HEAD, proxy_request_url(port, &target, Some(&token)))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            before + 2,
            "首次应经历一次 403 再重试成功"
        );

        // 第二次 HEAD：直接使用记住的策略，只打一次上游
        let resp = client
            .request(Method::HEAD, proxy_request_url(port, &target, Some(&token)))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            before + 3,
            "学过策略后不应再吃 403"
        );
    }
}
