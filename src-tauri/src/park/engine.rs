// ═══════════════════════════════════════════════════════════════════════════════
// Park 运行时引擎（精简版）
//
// 来源：Hentai-Park / native/park-runtime/src/engine.rs（官方实现）。
// 精简点（针对本项目的只读视频源场景）：
//   1. 移除 park-net 的 ReadScope（读作用域 / 重放审计），本项目不需要。
//   2. 移除 park-storage 的 declared_domains，改为从 manifest 直接推导域名。
// 保持与官方完全一致的 JS 运行时（park_runtime.js）与宿主桥（host.js），
// 以确保 Hentai-Park 插件脚本原样可用。
//
// 本文件按「与官方逐行可对照」为原则移植，因此保留少量本项目暂未用到的
// 错误分支与调试接口（inspect / cancel 等），统一豁免 dead_code 警告。
// ═══════════════════════════════════════════════════════════════════════════════

#![allow(dead_code)]

use base64::prelude::{Engine, BASE64_STANDARD};
use rquickjs::{Context, Ctx, Function, Persistent, Promise, Runtime};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("CANCELLED")]
    Cancelled,
    #[error("TIMEOUT")]
    Timeout,
    #[error("PARSE")]
    Script,
    #[error("CONFIG")]
    Config,
    #[error("UNSUPPORTED")]
    Unsupported,
    #[error("NETWORK")]
    Network,
    #[error("NETWORK")]
    Connection,
    #[error("NETWORK")]
    Dns,
    #[error("NETWORK")]
    ReceiveTimeout,
    #[error("LIMIT")]
    Limit,
    #[error("BLOCKED")]
    Blocked,
    #[error("STORAGE")]
    Storage,
}

#[derive(Clone)]
pub struct Invocation {
    pub(crate) cancelled: CancellationToken,
    deadline: Instant,
}

impl Invocation {
    pub fn new(timeout: Duration) -> Self {
        Self {
            cancelled: CancellationToken::new(),
            deadline: Instant::now() + timeout,
        }
    }
    pub fn cancel(&self) {
        self.cancelled.cancel()
    }
    pub fn check(&self) -> Result<(), Error> {
        if self.cancelled.is_cancelled() {
            Err(Error::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(Error::Timeout)
        } else {
            Ok(())
        }
    }
    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

/// 由宿主实施能力授权和域限制。归属来自实例，调用者不能覆盖。
pub trait Capabilities: 'static {
    fn call(
        &self,
        source: &str,
        operation: &str,
        args: Value,
        invocation: &Invocation,
    ) -> Result<Value, Error>;

    /// manifest 解析完成后回调，宿主据此建立目标域名白名单
    fn configure(&self, _manifest: &Value) {}

    /// 插件上次持久化的状态（作为初始化 state 注入）
    fn persisted_state(&self) -> Option<Value> {
        None
    }
}

fn settle<'js>(
    ctx: &Ctx<'js>,
    promise: Promise<'js>,
    timers: &Function<'js>,
    budget: &Invocation,
    finish_invocation: bool,
) -> rquickjs::Result<String> {
    loop {
        if budget.check().is_err() {
            return Err(rquickjs::Error::WouldBlock);
        }
        if ctx.execute_pending_job() {
            continue;
        }
        if let Some(result) = promise.result() {
            if finish_invocation {
                timers.call::<_, i32>((true,))?;
            }
            return result;
        }
        let delay: i32 = timers.call((false,))?;
        if delay < 0 {
            return Err(rquickjs::Error::WouldBlock);
        }
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay as u64));
        }
    }
}

fn decode_text(label: String, bytes: String, fatal: bool, ignore_bom: bool) -> Option<String> {
    let encoding = encoding_rs::Encoding::for_label_no_replacement(label.as_bytes())?;
    let bytes = BASE64_STANDARD.decode(bytes).ok()?;
    let (text, invalid) = if ignore_bom {
        encoding.decode_without_bom_handling(&bytes)
    } else {
        encoding.decode_with_bom_removal(&bytes)
    };
    if fatal && invalid {
        None
    } else {
        Some(text.into_owned())
    }
}

fn base64_encode(text: String) -> Option<String> {
    let bytes = text
        .chars()
        .map(|v| u8::try_from(v as u32).ok())
        .collect::<Option<Vec<_>>>()?;
    Some(BASE64_STANDARD.encode(bytes))
}

/// 从 manifest 推导声明域名（官方由 park-storage 提供，这里做等价精简）。
fn declared_domains(manifest: &Value) -> Vec<String> {
    fn host_of(raw: &str) -> Option<String> {
        url::Url::parse(raw)
            .ok()?
            .host_str()
            .map(|h| h.to_ascii_lowercase())
            .filter(|h| !h.is_empty())
    }
    let mut out: Vec<String> = Vec::new();
    {
        let mut add = |value: String| {
            if !value.is_empty() && !out.contains(&value) {
                out.push(value);
            }
        };
        if let Some(list) = manifest["domains"].as_array() {
            for v in list {
                if let Some(s) = v.as_str() {
                    add(s.trim().to_ascii_lowercase());
                }
            }
        }
        if let Some(h) = manifest["homepage"].as_str().and_then(host_of) {
            add(h);
        }
        if let Some(h) = manifest["network"]["origin"].as_str().and_then(host_of) {
            add(h);
        }
    }
    out
}

pub struct SourceRuntime {
    timers: Persistent<Function<'static>>,
    reusable: bool,
    context: Context,
    runtime: Runtime,
    active: Rc<RefCell<Invocation>>,
    key: String,
    manifest: Value,
    _lease: crate::park::pool::EngineLease,
}

impl SourceRuntime {
    /// 只做静态检查：执行插件脚本并返回其 manifest，不发起任何网络请求。
    pub fn inspect(
        key: &str,
        script: &str,
        browser_apis: &str,
        call: Invocation,
    ) -> Result<Value, Error> {
        Self::inspect_script(Some(key), script, browser_apis, call)
    }

    pub fn inspect_script(
        expected: Option<&str>,
        script: &str,
        browser_apis: &str,
        call: Invocation,
    ) -> Result<Value, Error> {
        struct NoCapabilities;
        impl Capabilities for NoCapabilities {
            fn call(&self, _: &str, _: &str, _: Value, _: &Invocation) -> Result<Value, Error> {
                Err(Error::Blocked)
            }
        }
        Ok(Self::create(
            expected,
            script,
            browser_apis,
            &Value::Null,
            Rc::new(NoCapabilities),
            call,
            None,
        )?
        .manifest
        .clone())
    }

    pub fn open(
        key: &str,
        script: &str,
        browser_apis: &str,
        state: &Value,
        host: Rc<dyn Capabilities>,
        call: Invocation,
        install: bool,
    ) -> Result<Self, Error> {
        Self::create(
            Some(key),
            script,
            browser_apis,
            state,
            host,
            call,
            Some(install),
        )
    }

    fn create(
        expected: Option<&str>,
        script: &str,
        browser_apis: &str,
        state: &Value,
        host: Rc<dyn Capabilities>,
        call: Invocation,
        install: Option<bool>,
    ) -> Result<Self, Error> {
        if expected.is_some_and(|key| !crate::park::source_key(key))
            || (install.is_some() && expected.is_none())
        {
            return Err(Error::Config);
        }
        let key = expected.unwrap_or("");
        let lease = crate::park::pool::EngineLease::acquire(&call)?;
        let runtime = Runtime::new().map_err(|_| Error::Script)?;
        runtime.set_memory_limit(if install.is_some() {
            384 * 1024 * 1024
        } else {
            96 * 1024 * 1024
        });
        runtime.set_max_stack_size(2 * 1024 * 1024);
        let active = Rc::new(RefCell::new(call));
        let interrupt = active.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || interrupt.borrow().check().is_err())));
        let context = Context::full(&runtime).map_err(|_| Error::Script)?;
        let owner = key.to_owned();
        let budget = active.clone();
        // host 会被 dispatch 闭包拿走，留一个引用用于 manifest 解析后的域名配置
        let host_for_config = host.clone();
        let result = context.with(|ctx| -> rquickjs::Result<_> {
            let global = ctx.globals();
            let dispatch = move |op: String, args: String| {
                let call = budget.borrow().clone();
                let response = call.check().and_then(|_| {
                    let input = serde_json::from_str(&args).map_err(|_| Error::Config)?;
                    let value = host.call(&owner, &op, input, &call)?;
                    call.check()?;
                    Ok(value)
                });
                match response {
                    Ok(value) => json!({"ok": true,"value":value}),
                    Err(error) => {
                        let reason = match error {
                            Error::Connection => Some("CONNECTION"),
                            Error::Dns => Some("DNS"),
                            Error::ReceiveTimeout => Some("RECEIVE_TIMEOUT"),
                            _ => None,
                        };
                        json!({"ok":false,"code":error.to_string(),"diagnostics":reason.map(|reason| json!({"reason":reason}))})
                    }
                }
                .to_string()
            };
            global.set("parkHostCall", Function::new(ctx.clone(), dispatch)?)?;
            global.set("parkBase64Decode", Function::new(ctx.clone(), |s: String| -> Option<String> {
                Some(BASE64_STANDARD.decode(s).ok()?.into_iter().map(char::from).collect())
            })?)?;
            global.set("parkBase64Encode", Function::new(ctx.clone(), base64_encode)?)?;
            global.set("parkDecodeText", Function::new(ctx.clone(), decode_text)?)?;
            global.set("parkEncoding", Function::new(ctx.clone(), |label:String| {
                encoding_rs::Encoding::for_label_no_replacement(label.as_bytes()).map(|enc| enc.name().to_ascii_lowercase())
            })?)?;
            global.set("parkRandom", Function::new(ctx.clone(), |length:u32| -> Option<String> {
                if length > 65536 { return None; }
                let mut bytes=vec![0;length as usize];
                getrandom::fill(&mut bytes).ok()?;
                Some(BASE64_STANDARD.encode(bytes))
            })?)?;
            let start=Instant::now();
            global.set("parkMonotonic", Function::new(ctx.clone(),move || start.elapsed().as_secs_f64()*1000.0)?)?;
            let timers:Function = ctx.eval(include_str!("host.js"))?;
            ctx.eval::<(),_>(browser_apis)?;
            ctx.eval::<(),_>(include_str!("park_runtime.js"))?;
            ctx.eval::<(),_>(script)?;
            let value=if let Some(wait)=install {
                let setup:Function=ctx.eval("(key,state,install) => { if (Park.__pending?.key !== key) throw Error(); return Park.setup(key, JSON.parse(state), {waitForInit:install}).then(JSON.stringify) }")?;
                let promise:Promise=setup.call((key,state.to_string(),wait))?;
                settle(&ctx,promise,&timers,&active.borrow(),wait)?
            }else{
                let manifest:Function=ctx.eval("expected => {const key=Park.__pending?.key;if(!key||(expected && key!==expected))throw Error();return JSON.stringify(Park.manifest(key))}")?;
                manifest.call((key,))?
            };
            Ok((value,Persistent::save(&ctx,timers)))
        });
        active.borrow().check()?;
        let (value, timers) = result.map_err(|_| Error::Script)?;
        let mut manifest: Value = serde_json::from_str(&value).map_err(|_| Error::Script)?;
        if manifest["domains"].as_array().is_some_and(Vec::is_empty) {
            manifest["domains"] = json!(declared_domains(&manifest));
        }
        host_for_config.configure(&manifest);
        let key = manifest["key"]
            .as_str()
            .filter(|k| crate::park::source_key(k) && expected.is_none_or(|e| e == *k))
            .ok_or(Error::Config)?
            .to_owned();
        Ok(Self {
            timers,
            reusable: true,
            context,
            runtime,
            active,
            key,
            manifest,
            _lease: lease,
        })
    }

    pub fn manifest(&self) -> &Value {
        &self.manifest
    }

    pub fn invoke(
        &mut self,
        method: &str,
        args: &[Value],
        call: Invocation,
    ) -> Result<Value, Error> {
        call.check()?;
        if !self.reusable {
            return Err(Error::Cancelled);
        }
        *self.active.borrow_mut() = call.clone();
        let result = self.context.with(|ctx| -> rquickjs::Result<String> {
            let invoke: Function =
                ctx.eval("(k,m,args) => Park.invoke(k,m,JSON.parse(args)).then(JSON.stringify)")?;
            let promise: Promise = invoke.call((
                self.key.as_str(),
                method,
                Value::Array(args.to_vec()).to_string(),
            ))?;
            settle(
                &ctx,
                promise,
                &self.timers.clone().restore(&ctx)?,
                &call,
                true,
            )
        });
        self.reusable = result.is_ok() && call.check().is_ok();
        call.check()?;
        serde_json::from_str(&result.map_err(|_| Error::Script)?).map_err(|_| Error::Script)
    }

    pub fn flush(&mut self, call: Invocation) -> Result<(), Error> {
        call.check()?;
        if !self.reusable {
            return Err(Error::Cancelled);
        }
        *self.active.borrow_mut() = call.clone();
        let outcome = self.context.with(|ctx| -> rquickjs::Result<String> {
            let flush: Function = ctx.eval("() => Park.__pending.store.flush().then(() => 'ok')")?;
            settle(
                &ctx,
                flush.call(())?,
                &self.timers.clone().restore(&ctx)?,
                &call,
                true,
            )
        });
        self.reusable = outcome.is_ok() && call.check().is_ok();
        if self.reusable && self.runtime.memory_usage().malloc_size > 32 * 1024 * 1024 {
            self.runtime.run_gc();
        }
        call.check()?;
        outcome.map(|_| ()).map_err(|_| Error::Storage)
    }

    pub fn close(mut self, call: Invocation) -> Result<(), Error> {
        self.flush(call)
    }

    pub fn is_reusable(&self) -> bool {
        self.reusable
    }
}
