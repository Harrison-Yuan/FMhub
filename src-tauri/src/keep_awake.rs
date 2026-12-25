// ═══════════════════════════════════════════════════════════════════════════════
// 播放期间防休眠
//
// 桌面端用系统自带能力：macOS caffeinate、Linux systemd-inhibit、Windows
// SetThreadExecutionState；Android 等平台由前端 Wake Lock 兜底，这里不报错。
// 只保留一个活跃线程，重复开启/关闭是幂等的。
// ═══════════════════════════════════════════════════════════════════════════════

use std::sync::{Arc, Condvar, Mutex, OnceLock};

struct ActiveGuard {
    stop: Arc<(Mutex<bool>, Condvar)>,
}

static ACTIVE: OnceLock<Mutex<Option<ActiveGuard>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<ActiveGuard>> {
    ACTIVE.get_or_init(|| Mutex::new(None))
}

/// 开启/关闭防休眠（重复调用幂等）
pub fn set_active(enable: bool) {
    let Ok(mut current) = slot().lock() else {
        return;
    };
    if enable {
        if current.is_some() {
            return;
        }
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let worker = stop.clone();
        std::thread::spawn(move || run(worker));
        *current = Some(ActiveGuard { stop });
    } else if let Some(active) = current.take() {
        let (lock, cvar) = &*active.stop;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
    }
}

fn wait_stop(stop: &Arc<(Mutex<bool>, Condvar)>) {
    let (lock, cvar) = &**stop;
    let Ok(mut stopped) = lock.lock() else {
        return;
    };
    while !*stopped {
        let Ok(next) = cvar.wait(stopped) else {
            return;
        };
        stopped = next;
    }
}

fn run(stop: Arc<(Mutex<bool>, Condvar)>) {
    #[cfg(target_os = "macos")]
    {
        // -w 绑定主进程 pid：应用意外退出时 caffeinate 也会自行退出
        let pid = std::process::id().to_string();
        run_child("/usr/bin/caffeinate", &["-d", "-i", "-w", &pid], &stop);
    }

    #[cfg(target_os = "linux")]
    {
        run_child(
            "systemd-inhibit",
            &[
                "--what=idle:sleep",
                "--who=FM",
                "--why=正在播放视频",
                "--mode=block",
                "tail",
                "-f",
                "/dev/null",
            ],
            &stop,
        );
    }

    #[cfg(target_os = "windows")]
    {
        run_windows(&stop);
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        wait_stop(&stop);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn run_child(program: &str, args: &[&str], stop: &Arc<(Mutex<bool>, Condvar)>) {
    if let Ok(mut child) = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        wait_stop(stop);
        let _ = child.kill();
        let _ = child.wait();
    } else {
        wait_stop(stop);
    }
}

#[cfg(target_os = "windows")]
const ES_CONTINUOUS: u32 = 0x8000_0000;
#[cfg(target_os = "windows")]
const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
#[cfg(target_os = "windows")]
const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
extern "system" {
    fn SetThreadExecutionState(flags: u32) -> u32;
}

#[cfg(target_os = "windows")]
fn run_windows(stop: &Arc<(Mutex<bool>, Condvar)>) {
    // 该标记是线程级的：必须在同一线程设置并恢复
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
    }
    wait_stop(stop);
    unsafe {
        SetThreadExecutionState(ES_CONTINUOUS);
    }
}
