// ═══════════════════════════════════════════════════════════════════════════════
// Park 宿主能力实现（精简版）
//
// 对应官方 NativeHost 的最小可用子集：仅实现只读视频源所需的
//   - request : 发起 HTTP GET/POST（复用项目 reqwest 客户端，尊重系统代理）
//   - persist : 插件私有状态写入（内存态，进程内有效）
// 不实现 browser / cookies / chatRequest（本项目的 4 个 AI 短剧站均为 native）。
// 任何不支持的能力返回 Unsupported，由插件运行时降级处理。
// ═══════════════════════════════════════════════════════════════════════════════

use crate::park::engine::{Capabilities, Error, Invocation};
use base64::prelude::{Engine, BASE64_STANDARD};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

pub struct ParkHost {
    owner: String,
    io: tokio::runtime::Runtime,
    /// 插件通过 native().persist 写入的私有数据（按 source 键保存）
    persisted: Mutex<HashMap<String, Value>>,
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
            persisted: Mutex::new(HashMap::new()),
        })
    }

    fn request(&self, args: &Value, call: &Invocation) -> Result<Value, Error> {
        // 浏览器会话模式不可用：明确返回 Unsupported，让运行时按原生路径降级。
        if args["mode"].as_str() == Some("browser") {
            return Err(Error::Unsupported);
        }
        call.check()?;
        let url = args["url"].as_str().ok_or(Error::Config)?.to_string();
        let method = args["method"].as_str().unwrap_or("GET").to_ascii_uppercase();
        let timeout = Duration::from_millis(args["timeout"].as_u64().unwrap_or(30_000))
            .min(call.remaining());

        let reqwest_method =
            reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| Error::Config)?;
        let mut req = crate::client::PARK_CLIENT.request(reqwest_method, &url).timeout(timeout);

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

        call.check()?;
        let resp = self
            .io
            .block_on(async { req.send().await })
            .map_err(classify)?;
        let status = resp.status().as_u16();
        let final_url = resp.url().to_string();
        let headers: Map<String, Value> = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_string(), json!(s))))
            .collect();
        let response_type_base64 = args["responseType"].as_str() == Some("base64");
        let bytes = self
            .io
            .block_on(async { resp.bytes().await })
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
                if let Some(data) = args.get("data") {
                    if let Ok(mut guard) = self.persisted.lock() {
                        guard.insert(self.owner.clone(), data.clone());
                    }
                }
                Ok(Value::Null)
            }
            // 本项目的只读视频源不需要加密、Cookie、聊天等能力
            _ => Err(Error::Unsupported),
        }
    }
}
