// ═══════════════════════════════════════════════════════════════════════════════
// Park 宿主能力实现（精简版）
//
// 对应官方 NativeHost 的最小可用子集：仅实现只读视频源所需的
//   - request : 发起 HTTP GET/POST（直连优先，不通才退回系统代理）
//   - persist : 插件私有状态写入（落 SQLite，重启保留）
// 不实现 browser / cookies / chatRequest（本项目的 4 个 AI 短剧站均为 native）。
//
// 安全约束：
//   - source 归属校验（调用者不能伪造源标识）
//   - 目标域名白名单：插件 manifest 声明的 domains，后续调用只允许访问这些域名
//     （及其子域），防止插件代码把宿主当任意网络跳板
//   - 证书默认严格校验，失败且用户允许回落时用宽松客户端重试
// ═══════════════════════════════════════════════════════════════════════════════

use crate::park::engine::{Capabilities, Error, Invocation};
use base64::prelude::{Engine, BASE64_STANDARD};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use url::Url;

/// 一次请求走的网络通道
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    /// 强制直连（no_proxy）
    Direct,
    /// 尊重系统 / 环境变量代理
    Proxy,
}

/// 各插件已验证可用的通道：记住一次，后续请求不再重复试错。
/// 否则每个请求都要先白等一次直连超时（首屏能慢好几秒）。
static LEARNED_CHANNELS: OnceLock<Mutex<HashMap<String, Channel>>> = OnceLock::new();

fn learned_channels() -> &'static Mutex<HashMap<String, Channel>> {
    LEARNED_CHANNELS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember_channel(owner: &str, channel: Channel) {
    if let Ok(mut map) = learned_channels().lock() {
        map.insert(owner.to_string(), channel);
    }
}

fn learnt_channel(owner: &str) -> Option<Channel> {
    learned_channels()
        .lock()
        .ok()
        .and_then(|map| map.get(owner).copied())
}

/// 该插件当前该按什么顺序试通道。
///
/// 原则是「能直连就绝不绕代理」：没学过就先试直连，代理只作为兜底；
/// manifest 标了 vpnHint 的反过来（先代理，省一次必然的直连超时），
/// 但两者都保留另一条通道回退 —— 站点是否真的需要代理是网络事实，
/// 不该由接入时写死的一句提示永久决定。
fn attempt_order(owner: &str, prefers_proxy: bool, proxy_available: bool) -> Vec<Channel> {
    let hint = if prefers_proxy { Channel::Proxy } else { Channel::Direct };
    let mut order = match learnt_channel(owner) {
        Some(known) => vec![known, other(known)],
        None => vec![hint, other(hint)],
    };
    order.dedup();
    if !proxy_available {
        // 根本没检测到代理时，代理客户端与直连行为一致，不必重复试
        order.retain(|channel| *channel != Channel::Proxy);
        if order.is_empty() {
            order.push(Channel::Direct);
        }
    }
    order
}

fn other(channel: Channel) -> Channel {
    match channel {
        Channel::Direct => Channel::Proxy,
        Channel::Proxy => Channel::Direct,
    }
}

fn client_for(channel: Channel, permissive: bool) -> &'static reqwest::Client {
    match (channel, permissive) {
        (Channel::Direct, false) => &fm_core::client::PARK_DIRECT_STRICT,
        (Channel::Direct, true) => &fm_core::client::PARK_DIRECT_INSECURE,
        (Channel::Proxy, false) => &fm_core::client::PARK_CLIENT_STRICT,
        (Channel::Proxy, true) => &fm_core::client::PARK_CLIENT_INSECURE,
    }
}

pub struct ParkHost {
    owner: String,
    io: tokio::runtime::Runtime,
    /// 插件 manifest 声明的允许访问域名（空 = 未配置，不限制）
    allowed_domains: Mutex<Vec<String>>,
    /// manifest 标了 vpnHint：先试代理，但**仍然保留直连回退**，
    /// 因为「必须代理」常常只是接入者当时的网络环境，不是站点属性
    prefers_proxy: AtomicBool,
}

impl ParkHost {
    pub fn new(owner: &str) -> Result<Self, Error> {
        let io = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| Error::Network)?;
        Ok(Self {
            owner: owner.to_owned(),
            io,
            allowed_domains: Mutex::new(Vec::new()),
            prefers_proxy: AtomicBool::new(false),
        })
    }

    /// 读取上次运行持久化的插件状态
    pub fn persisted_state(&self) -> Option<Value> {
        fm_core::storage::park_state_get(&self.owner)
            .and_then(|text| serde_json::from_str(&text).ok())
    }

    fn prefers_proxy(&self) -> bool {
        self.prefers_proxy.load(Ordering::Relaxed)
    }

    /// 记录 manifest 里声明的域名白名单
    fn set_allowed_domains(&self, manifest: &Value) {
        let mut domains: Vec<String> = Vec::new();
        let mut add = |raw: &str| {
            let d = raw.trim().trim_start_matches("*.").to_ascii_lowercase();
            if !d.is_empty() && !domains.contains(&d) {
                domains.push(d);
            }
        };
        if let Some(list) = manifest["domains"].as_array() {
            for v in list {
                if let Some(s) = v.as_str() {
                    add(s);
                }
            }
        }
        if let Some(list) = manifest["network"]["domains"].as_array() {
            for v in list {
                if let Some(s) = v.as_str() {
                    add(s);
                }
            }
        }
        if let Ok(mut guard) = self.allowed_domains.lock() {
            *guard = domains;
        }
    }

    fn domain_allowed(&self, url: &str) -> bool {
        let guard = match self.allowed_domains.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        if guard.is_empty() {
            return true; // 插件未声明任何域名时不做限制（保持兼容）
        }
        let Some(host) = Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        else {
            return false;
        };
        guard
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
    }

    fn request(&self, args: &Value, call: &Invocation) -> Result<Value, Error> {
        // 浏览器会话模式不可用：明确返回 Unsupported，让运行时按原生路径降级。
        if args["mode"].as_str() == Some("browser") {
            return Err(Error::Unsupported);
        }
        call.check()?;
        let url = args["url"].as_str().ok_or(Error::Config)?.to_string();
        if !self.domain_allowed(&url) {
            return Err(Error::Blocked);
        }
        let method = args["method"].as_str().unwrap_or("GET").to_ascii_uppercase();
        let timeout = Duration::from_millis(args["timeout"].as_u64().unwrap_or(30_000))
            .min(call.remaining());

        let reqwest_method =
            reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| Error::Config)?;

        // 构造请求（客户端每次尝试都重新 build）
        let build = |client: &reqwest::Client| {
            let mut req = client
                .request(reqwest_method.clone(), &url)
                .timeout(timeout);
            if let Some(headers) = args["headers"].as_object() {
                for (name, value) in headers {
                    if let Some(s) = value.as_str() {
                        req = req.header(name, s);
                    }
                }
            }
            if let Some(body) = args["body"].as_str() {
                req = req.body(body.to_string());
            } else if let Some(encoded) = args["bodyBase64"].as_str() {
                if encoded.len() > 2_796_204 {
                    return Err(Error::Config);
                }
                let bytes = BASE64_STANDARD
                    .decode(encoded)
                    .map_err(|_| Error::Config)?;
                req = req.body(bytes);
            }
            Ok::<_, Error>(req)
        };

        call.check()?;
        // 依次试「已学到的通道 → 另一条通道」，每条再分严格 / 宽松证书。
        // 只有传输层失败才换通道：HTTP 403/500 原样交回插件，由它自己判断
        let proxy_available = fm_core::net::proxy_is_enabled();
        let allow_insecure = fm_core::client::allow_insecure_tls();
        let order = attempt_order(&self.owner, self.prefers_proxy(), proxy_available);
        let mut last_error: Option<(Channel, reqwest::Error)> = None;
        let mut response: Option<(reqwest::Response, Channel)> = None;
        for channel in order {
            let strict = build(client_for(channel, false))?;
            match self.io.block_on(async { strict.send().await }) {
                Ok(resp) => {
                    response = Some((resp, channel));
                    break;
                }
                Err(error) => last_error = Some((channel, error)),
            }
            if !allow_insecure {
                continue;
            }
            let permissive = build(client_for(channel, true))?;
            match self.io.block_on(async { permissive.send().await }) {
                Ok(resp) => {
                    response = Some((resp, channel));
                    break;
                }
                Err(error) => last_error = Some((channel, error)),
            }
        }
        let (response, used) = match response {
            Some(pair) => pair,
            None => {
                let (channel, error) = match last_error {
                    Some(pair) => pair,
                    None => return Err(Error::Network),
                };
                eprintln!(
                    "[park] {} 请求失败（通道 {channel:?}）: {error}",
                    self.owner
                );
                return Err(classify(error));
            }
        };
        remember_channel(&self.owner, used);
        let status = response.status().as_u16();
        let final_url = response.url().to_string();
        let headers: Map<String, Value> = response
            .headers()
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_string(), json!(s))))
            .collect();
        let response_type_base64 = args["responseType"].as_str() == Some("base64");
        let bytes = self
            .io
            .block_on(async { response.bytes().await })
            .map_err(|_| Error::Network)?;
        let body = if response_type_base64 {
            BASE64_STANDARD.encode(&bytes)
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        call.check()?;
        Ok(json!({
            "status": status,
            "url": final_url,
            "body": body,
            "headers": Value::Object(headers),
        }))
    }
}

fn classify(err: reqwest::Error) -> Error {
    if err.is_timeout() {
        Error::Timeout
    } else if err.is_connect() {
        Error::Connection
    } else {
        Error::Network
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 通道试序是全局表驱动，用例各用独立 owner 键，避免并行互相污染

    #[test]
    fn unlearned_source_tries_direct_first() {
        let order = attempt_order("t-direct-first", false, true);
        assert_eq!(order, vec![Channel::Direct, Channel::Proxy]);
    }

    #[test]
    fn vpn_hint_tries_proxy_first_but_keeps_direct_fallback() {
        let order = attempt_order("t-vpn-hint", true, true);
        assert_eq!(order, vec![Channel::Proxy, Channel::Direct]);
    }

    #[test]
    fn no_proxy_means_direct_only() {
        // 用户没开代理时，「开了代理反而看不到直连资源」这类问题不应存在
        assert_eq!(attempt_order("t-no-proxy", true, false), vec![Channel::Direct]);
        assert_eq!(attempt_order("t-no-proxy2", false, false), vec![Channel::Direct]);
    }

    #[test]
    fn learned_channel_overrides_hint() {
        remember_channel("t-learned", Channel::Direct);
        // 学过直连可用之后，即便 manifest 标了 vpnHint 也先走直连，不再白等代理
        assert_eq!(attempt_order("t-learned", true, true), vec![Channel::Direct, Channel::Proxy]);
    }

    #[test]
    fn each_channel_has_its_own_client() {
        let direct = client_for(Channel::Direct, false);
        let proxy = client_for(Channel::Proxy, false);
        let insecure = client_for(Channel::Direct, true);
        assert!(!std::ptr::eq(direct, proxy), "直连与代理必须不是同一个客户端");
        assert!(!std::ptr::eq(direct, insecure), "严格与宽松证书必须不是同一个客户端");
    }
}

impl Capabilities for ParkHost {
    fn call(
        &self,
        source: &str,
        operation: &str,
        args: Value,
        call: &Invocation,
    ) -> Result<Value, Error> {
        call.check()?;
        if source != self.owner {
            return Err(Error::Blocked);
        }
        match operation {
            "request" => self.request(&args, call),
            "persist" => {
                // 运行时传入的是插件 data 快照；按初始 state 结构包装后落库，
                // 下次启动时 persisted_state() 的 data/settings 结构才完整。
                if let Some(data) = args.get("data") {
                    let settings = fm_core::storage::park_state_get(&self.owner)
                        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                        .and_then(|value| value.get("settings").cloned())
                        .unwrap_or_else(|| json!({}));
                    let wrapped = json!({ "data": data, "settings": settings });
                    fm_core::storage::park_state_set(&self.owner, &wrapped.to_string());
                }
                Ok(Value::Null)
            }
            // 本项目的只读视频源不需要加密、Cookie、聊天等能力
            _ => Err(Error::Unsupported),
        }
    }

    fn configure(&self, manifest: &Value) {
        self.set_allowed_domains(manifest);
        self.prefers_proxy.store(
            manifest["network"]["vpnHint"].as_bool().unwrap_or(false),
            Ordering::Relaxed,
        );
    }
}
