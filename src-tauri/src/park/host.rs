// ═══════════════════════════════════════════════════════════════════════════════
// Park 宿主能力实现（精简版）
//
// 对应官方 NativeHost 的最小可用子集：仅实现只读视频源所需的
//   - request : 发起 HTTP GET/POST（复用项目 reqwest 客户端，尊重系统代理）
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
use std::sync::Mutex;
use std::time::Duration;
use url::Url;

pub struct ParkHost {
    owner: String,
    io: tokio::runtime::Runtime,
    /// 插件 manifest 声明的允许访问域名（空 = 未配置，不限制）
    allowed_domains: Mutex<Vec<String>>,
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
        })
    }

    /// 读取上次运行持久化的插件状态
    pub fn persisted_state(&self) -> Option<Value> {
        fm_core::storage::park_state_get(&self.owner)
            .and_then(|text| serde_json::from_str(&text).ok())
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
        let strict_req = build(&fm_core::client::PARK_CLIENT_STRICT)?;
        let response = match self.io.block_on(async { strict_req.send().await }) {
            Ok(resp) => resp,
            Err(first_error) => {
                if !fm_core::client::allow_insecure_tls() {
                    return Err(classify(first_error));
                }
                let fallback_req = build(&fm_core::client::PARK_CLIENT_INSECURE)?;
                self.io
                    .block_on(async { fallback_req.send().await })
                    .map_err(classify)?
            }
        };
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
    }
}
