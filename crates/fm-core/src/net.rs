// ═══════════════════════════════════════════════════════════════════════════════
// 网络环境探测与目标地址校验
//
// 1. 代理探测：环境变量 / TUN 虚拟网卡 / macOS 系统代理（scutil）。
//    采集源访问与弹幕/插件源访问对代理的需求相反，必须分别判断。
// 2. 目标地址校验：本地视频代理只允许访问公网 http(s) 地址，
//    防止清单里的恶意地址把代理当成访问本机/内网的跳板（SSRF）。
// ═══════════════════════════════════════════════════════════════════════════════

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use url::{Host, Url};

// ─── 代理探测 ────────────────────────────────────────────────────────────────

/// TUN 探测结果缓存时长。
///
/// 探测本身要 spawn 系统进程（Windows 上是 `ipconfig /all`，约 200 ms），而插件每个
/// 请求都会问一次「当前有没有代理」。不缓存的话：①每秒创建十几个进程，CPU 与磁盘
/// 白白被吃掉；②Windows 上每次 spawn 都会创建一个控制台窗口，界面上就表现为黑框
/// 一闪一闪。缓存 15 s 足以跟上网卡/代理的切换速度，又不会把探测打满。
const TUN_PROBE_TTL: Duration = Duration::from_secs(15);

static TUN_PROBE_CACHE: LazyLock<Mutex<Option<(Instant, bool)>>> =
    LazyLock::new(|| Mutex::new(None));

/// 检测是否存在虚拟网卡模式的代理（Clash TUN / Surge / V2Ray / WireGuard 等）
///
/// 结果按 [`TUN_PROBE_TTL`] 缓存，同一时间窗内的高频调用只真正探测一次。
pub fn detect_tun_proxy() -> bool {
    if let Ok(cache) = TUN_PROBE_CACHE.lock() {
        if let Some((at, hit)) = *cache {
            if at.elapsed() < TUN_PROBE_TTL {
                return hit;
            }
        }
    }
    let hit = detect_tun_proxy_uncached();
    if let Ok(mut cache) = TUN_PROBE_CACHE.lock() {
        *cache = Some((Instant::now(), hit));
    }
    hit
}

fn detect_tun_proxy_uncached() -> bool {
    #[cfg(target_os = "macos")]
    {
        let Ok(output) = std::process::Command::new("ifconfig").output() else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        // 检测有 IPv4 地址的 utun 接口（代理 TUN 激活的标志）
        // 系统服务创建的 utun 通常只有 IPv6，代理才有 IPv4
        let lines: Vec<&str> = stdout.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if line.starts_with("utun") && line.contains(": flags=") {
                i += 1;
                while i < lines.len() {
                    let next = lines[i];
                    if !next.starts_with(' ') && !next.starts_with('\t') {
                        break; // 下一个接口开始了
                    }
                    if next.trim_start().starts_with("inet ") {
                        return true;
                    }
                    i += 1;
                }
                continue;
            }
            i += 1;
        }
        false
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(output) = std::process::Command::new("ifconfig").output() else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout.lines().filter(|l| l.starts_with("tun")).count() > 0
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        /// CREATE_NO_WINDOW：不给子进程分配控制台。
        /// 不加这个标志时，`ipconfig` 会新建一个控制台窗口（window class
        /// `ConsoleWindowClass`），在 Tauri 界面上就是那个反复闪现的黑色命令行框。
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        // ipconfig /all 会列出网卡描述，代理的虚拟网卡通常带有这些关键字
        let Ok(output) = std::process::Command::new("ipconfig")
            .arg("/all")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        else {
            return false;
        };
        let stdout = String::from_utf8_lossy(&output.stdout).to_lowercase();
        [
            "tap-windows",
            "wintun",
            "wireguard",
            "openvpn",
            "clash",
            "tun",
        ]
        .iter()
        .any(|keyword| stdout.contains(keyword))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// 是否设置了 HTTP(S)_PROXY 环境变量
pub fn has_env_proxy() -> bool {
    ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"]
        .iter()
        .any(|k| std::env::var(k).map(|v| !v.is_empty()).unwrap_or(false))
}

#[cfg(target_os = "macos")]
fn scutil_proxy_output() -> Option<String> {
    // App 可能以精简 PATH 启动，优先用绝对路径，避免找不到 scutil
    for bin in ["/usr/sbin/scutil", "scutil"] {
        if let Ok(output) = std::process::Command::new(bin).arg("--proxy").output() {
            if output.status.success() {
                return Some(String::from_utf8_lossy(&output.stdout).into_owned());
            }
        }
    }
    None
}

/// 解析系统代理配置：返回（是否启用代理, 可用于 reqwest 的代理地址）。
///
/// 仅 macOS 有系统级代理读取通道（`scutil --proxy`）；其它平台依赖环境变量，
/// reqwest 会自动读取，故返回 (false, None)。
#[cfg(target_os = "macos")]
pub fn system_proxy_config() -> (bool, Option<String>) {
    let Some(text) = scutil_proxy_output() else {
        return (false, None);
    };
    let field = |key: &str| {
        text.lines().find_map(|line| {
            let line = line.trim();
            if line.starts_with(key) {
                line.split_once(':').map(|(_, v)| v.trim().to_string())
            } else {
                None
            }
        })
    };
    let on = |key: &str| field(key).as_deref() == Some("1");
    let enabled = on("HTTPEnable") || on("HTTPSEnable") || on("SOCKSEnable");
    // reqwest 仅接受 http 代理；优先 HTTPS，其次 HTTP（Clash 两者同时开启）
    let url = if on("HTTPSEnable") {
        match (field("HTTPSProxy"), field("HTTPSPort")) {
            (Some(host), Some(port)) => Some(format!("http://{host}:{port}")),
            _ => None,
        }
    } else if on("HTTPEnable") {
        match (field("HTTPProxy"), field("HTTPPort")) {
            (Some(host), Some(port)) => Some(format!("http://{host}:{port}")),
            _ => None,
        }
    } else {
        None
    };
    (enabled, url)
}

#[cfg(not(target_os = "macos"))]
pub fn system_proxy_config() -> (bool, Option<String>) {
    (false, None)
}

/// 是否检测到代理（环境变量 / TUN / macOS 系统代理）。
pub fn proxy_is_enabled() -> bool {
    let has_env = has_env_proxy();
    let has_tun = detect_tun_proxy();
    let (has_system, url) = system_proxy_config();
    let enabled = has_env || has_tun || has_system;
    eprintln!("[proxy] env={has_env} tun={has_tun} system={has_system} url={url:?} => {enabled}");
    enabled
}

/// 可供 reqwest 直接使用的系统代理地址（无则 None）。
pub fn system_proxy_url() -> Option<String> {
    system_proxy_config().1
}

// ─── 目标地址校验 ────────────────────────────────────────────────────────────

/// 本地代理 / 预取拒绝访问的目标地址：
/// - 非 http(s) 协议
/// - 指向本机、内网、链路本地、组播/保留段（IPv4/IPv6）
pub fn is_forbidden_target(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw) else {
        return true;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return true;
    }
    match url.host() {
        Some(Host::Domain(domain)) => {
            let d = domain.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost" || d.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => is_forbidden_v4(ip),
        Some(Host::Ipv6(ip)) => is_forbidden_v6(ip),
        None => true,
    }
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.octets()[0] == 0
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    let seg = ip.segments();
    // 链路本地 fe80::/10
    if (seg[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // 唯一本地地址 fc00::/7
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // IPv4 映射地址（::ffff:a.b.c.d）按 IPv4 规则判断
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_v4(v4);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_local_and_private_targets() {
        for url in [
            "http://localhost/x",
            "http://127.0.0.1:8080/x",
            "http://10.0.0.5/x",
            "http://192.168.1.1/x",
            "http://172.16.3.4/x",
            "http://169.254.169.254/latest/meta-data",
            "http://0.0.0.0/x",
            "http://[::1]/x",
            "http://[fc00::1]/x",
            "http://[fe80::1]/x",
            "http://[::ffff:127.0.0.1]/x",
            "http://foo.localhost/x",
            "file:///etc/passwd",
            "ftp://example.com/a",
            "not a url",
        ] {
            assert!(is_forbidden_target(url), "应拦截: {url}");
        }
    }

    #[test]
    fn allows_public_targets() {
        for url in [
            "https://cdn.example.com/video.m3u8",
            "http://8.8.8.8/a.ts",
            "https://localhost.example.com/a",
        ] {
            assert!(!is_forbidden_target(url), "不应拦截: {url}");
        }
    }
}
