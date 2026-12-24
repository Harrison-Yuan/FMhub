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

use std::collections::{HashMap, VecDeque};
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

// ── 分片缓存（内存 LRU） ──
const CACHE_TTL: Duration = Duration::from_secs(3600);
const CACHE_MAX_ENTRY: usize = 8 * 1024 * 1024;
const CACHE_MAX_TOTAL: usize = 128 * 1024 * 1024;

#[derive(Clone)]
struct CacheEntry {
    status: u16,
    headers: Vec<(String, String)>,
    body: Arc<Vec<u8>>,
}

struct CacheState {
    map: HashMap<String, (Instant, CacheEntry)>,
    order: VecDeque<String>,
    total: usize,
}

impl CacheState {
    fn new() -> Self {
        CacheState {
            map: HashMap::new(),
            order: VecDeque::new(),
            total: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<CacheEntry> {
        let now = Instant::now();
        match self.map.get(key) {
            Some((expires, _)) if *expires > now => {}
            Some(_) => {
                self.remove(key);
                return None;
            }
            None => return None,
        }
        let entry = self.map.get(key)?.1.clone();
        self.touch(key);
        Some(entry)
    }

    fn touch(&mut self, key: &str) {
        if let Some(pos) = self.order.iter().position(|item| item == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.to_string());
    }

    fn remove(&mut self, key: &str) {
        if let Some((_, entry)) = self.map.remove(key) {
            self.total = self.total.saturating_sub(entry.body.len());
        }
        if let Some(pos) = self.order.iter().position(|item| item == key) {
            self.order.remove(pos);
        }
    }

    fn put(&mut self, key: String, entry: CacheEntry) {
        let size = entry.body.len();
        if size == 0 || size > CACHE_MAX_ENTRY {
            return;
        }
        self.remove(&key);
        while self.total + size > CACHE_MAX_TOTAL {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old)) = self.map.remove(&oldest) {
                self.total = self.total.saturating_sub(old.body.len());
            }
        }
        self.total += size;
        self.map
            .insert(key.clone(), (Instant::now() + CACHE_TTL, entry));
        self.order.push_back(key);
    }
}

static PROXY_CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();

fn cache() -> &'static Mutex<CacheState> {
    PROXY_CACHE.get_or_init(|| Mutex::new(CacheState::new()))
}

fn cache_lookup(key: &str) -> Option<CacheEntry> {
    cache().lock().ok().and_then(|mut state| state.get(key))
}

fn cache_store(key: String, entry: CacheEntry) {
    if let Ok(mut state) = cache().lock() {
        state.put(key, entry);
    }
}

fn cache_key(target: &str, referer: &str, hdr: Option<&str>, range: Option<&str>) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        target,
        referer,
        hdr.unwrap_or(""),
        range.unwrap_or("")
    )
}

async fn serve_cached(writer: &mut OwnedWriteHalf, entry: &CacheEntry) -> std::io::Result<()> {
    write_head(writer, entry.status, &entry.headers, Some(entry.body.len())).await?;
    writer.write_all(&entry.body).await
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
    let origin_header = origin_of(&referer_header);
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

    // ── 命中分片缓存直接返回 ──
    if method == "GET" {
        if let Some(entry) = cache_lookup(&cache_key_value) {
            let _ = serve_cached(&mut writer, &entry).await;
            return;
        }
    }

    // ── 请求上游 ──
    let upstream_method = if method == "HEAD" {
        Method::HEAD
    } else {
        Method::GET
    };
    let resp = match send_with_tls_fallback(|client| {
        let mut request = client
            .request(upstream_method.clone(), &target_url)
            .header("Referer", &referer_header)
            .header("Origin", &origin_header)
            .header("Accept", "*/*")
            // 不做压缩协商：代理直接转发原始字节，避免忘记透传 Content-Encoding
            .header("Accept-Encoding", "identity");
        if let Some(range) = request_range.as_deref() {
            request = request.header("Range", range);
        }
        if let Some(if_range) = request_if_range.as_deref() {
            request = request.header("If-Range", if_range);
        }
        // 额外请求头（如 CDN 鉴权 x-cdn-auth / x-cdn-app）
        for (name, value) in &extra_headers {
            request = request.header(name.as_str(), value.as_str());
        }
        request
    })
    .await
    {
        Ok(response) => response,
        Err(error) => {
            eprintln!("[proxy] upstream error: {} ({})", target_url, error);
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
// 下一集预取：拉取清单，预热 KEY / MAP / 前两个分片
// ═══════════════════════════════════════════════════════════════════════════════

/// 预取入口（由 Tauri 命令调用，失败时静默忽略）
pub async fn prefetch_media(url: String, referer: Option<String>) {
    let url = url.trim().to_string();
    if url.is_empty() {
        return;
    }
    // 同一时间只跑一个预取；用户快速切集时直接跳过，避免请求堆积
    static PREFETCH_LOCK: OnceLock<TokioMutex<()>> = OnceLock::new();
    let Some(_guard) = PREFETCH_LOCK
        .get_or_init(|| TokioMutex::new(()))
        .try_lock()
        .ok()
    else {
        return;
    };
    let referer = referer
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            let mut origin = origin_of(&url);
            origin.push('/');
            origin
        });
    prefetch_media_inner(&url, &referer).await;
    eprintln!("[prefetch] done: {}", url);
}

async fn fetch_text(url: &str, referer: &str) -> Option<(String, Url)> {
    if !cfg!(test) && is_forbidden_target(url) {
        return None;
    }
    let resp = send_with_tls_fallback(|client| {
        client
            .request(Method::GET, url)
            .header("Referer", referer)
            .header("Origin", origin_of(referer))
            .header("Accept", "*/*")
            .header("Accept-Encoding", "identity")
    })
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

async fn fetch_cached(url: &str, referer: &str) -> Option<CacheEntry> {
    if m3u8::looks_like_m3u8(url) {
        return None;
    }
    if !cfg!(test) && is_forbidden_target(url) {
        return None;
    }
    let key = cache_key(url, referer, None, None);
    if let Some(entry) = cache_lookup(&key) {
        return Some(entry);
    }
    let resp = send_with_tls_fallback(|client| {
        client
            .request(Method::GET, url)
            .header("Referer", referer)
            .header("Origin", origin_of(referer))
            .header("Accept", "*/*")
            .header("Accept-Encoding", "identity")
    })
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

async fn prefetch_media_inner(root: &str, referer: &str) {
    let Some((text, base)) = fetch_text(root, referer).await else {
        return;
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
        warm_media_children(&text, &base, referer).await;
        return;
    }

    // 主清单：预取前两条线路的媒体清单
    for child in playlists {
        if let Some((text, base)) = fetch_text(&child.uri, referer).await {
            warm_media_children(&text, &base, referer).await;
        }
    }
}

async fn warm_media_children(text: &str, base: &Url, referer: &str) {
    let mut segments = 0;
    let mut warmed = 0;
    for child in m3u8::collect_children(text, base) {
        match child.kind {
            m3u8::M3u8Kind::Key | m3u8::M3u8Kind::Map => {
                if fetch_cached(&child.uri, referer).await.is_some() {
                    warmed += 1;
                }
            }
            m3u8::M3u8Kind::Segment => {
                if segments >= 2 {
                    continue;
                }
                segments += 1;
                if fetch_cached(&child.uri, referer).await.is_some() {
                    warmed += 1;
                }
            }
            m3u8::M3u8Kind::Playlist | m3u8::M3u8Kind::Alternate => {}
        }
    }
    if warmed > 0 {
        eprintln!("[prefetch] warmed {} resources", warmed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// 启动一个 mock 上游，返回其 base 地址
    async fn spawn_upstream() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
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
                    let has_range = request.to_ascii_lowercase().contains("range: bytes=0-3");
                    let response = match path.as_str() {
                        "/index.m3u8" => {
                            let body = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nseg.ts\n";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                if is_head { "" } else { body }
                            )
                        }
                        "/video.mp4" if has_range => {
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes 0-3/100\r\nContent-Length: 4\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n0123".to_string()
                        }
                        "/video.mp4" => {
                            let body = if is_head { String::new() } else { "x".repeat(100) };
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 100\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n{}",
                                body
                            )
                        }
                        _ => {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string()
                        }
                    };
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{}", addr)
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
        let upstream = spawn_upstream().await;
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
        let upstream = spawn_upstream().await;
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
}
