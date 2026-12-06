//! 进程与端口操作。
//!
//! 插件不依赖任何 crate，只用标准库 + Windows API 的少量调用。
//! Windows 下判断进程存活用 `tasklist`（简单可靠，不必自己调
//! `OpenProcess`），Linux 下走 `/proc`。

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// 让子进程不弹控制台窗口。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 起一个不挂窗口的子进程。
fn hidden(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/* ============================ 运行并收集输出 ============================ */

/// 运行命令并收集 stdout+stderr，超时返回 None。
pub fn run_capture(exe: &Path, args: &[&str], timeout_ms: u64) -> Option<String> {
    let (ok, out) = run_capture_status(exe, args, timeout_ms)?;
    let _ = ok;
    Some(out)
}

/// 运行命令，返回 `(是否成功, 输出)`。
///
/// 超时或启动失败返回 `None` —— 调用方要能区分「失败但有输出」
/// 和「压根没跑起来」。
pub fn run_capture_status(exe: &Path, args: &[&str], timeout_ms: u64) -> Option<(bool, String)> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hidden(&mut cmd);

    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    // 轮询等它结束：标准库没有带超时的 wait
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = child.wait_with_output().ok()?;
                let mut text = String::from_utf8_lossy(&out.stdout).to_string();
                let err = String::from_utf8_lossy(&out.stderr);
                if !err.trim().is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&err);
                }
                return Some((status.success(), text));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(_) => return None,
        }
    }
}

/* ============================ 后台启动 ============================ */

/// 后台启动一个进程，返回 pid。
///
/// 不等它退出 —— mysqld 是常驻进程。stdout/stderr 都丢弃，
/// 它自己的日志写到 `log-error` 指定的文件。
pub fn spawn_background(exe: &Path, args: &[&str]) -> Option<u32> {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    hidden(&mut cmd);
    let child = cmd.spawn().ok()?;
    Some(child.id())
}

/* ============================ 进程存活 ============================ */

/// 进程是否还活着。
pub fn alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        // tasklist 的输出是本地代码页，用 lossy 避免乱码报错
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout);
                // 没有匹配时输出 "INFO: No tasks..."，有匹配时是 "name","pid",...
                text.contains(&format!("\"{pid}\"")) || text.contains(&format!(",{pid},"))
            }
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
}

/// 按进程名找 pid 列表（不区分大小写，忽略扩展名）。
pub fn find_by_name(name: &str) -> Vec<u32> {
    let want = name.to_ascii_lowercase();
    let mut found = Vec::new();

    #[cfg(windows)]
    {
        let out = Command::new("tasklist")
            .args(["/NH", "/FO", "CSV"])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let Ok(o) = out else { return found };
        let text = String::from_utf8_lossy(&o.stdout);
        for line in text.lines() {
            // "mysqld.exe","1234","Console","1","50,000 K"
            let mut it = line.split("\",\"");
            let Some(img) = it.next() else { continue };
            let img = img.trim_matches('"').to_ascii_lowercase();
            let stem = img.strip_suffix(".exe").unwrap_or(&img);
            if stem != want {
                continue;
            }
            if let Some(pid_str) = it.next() {
                if let Ok(pid) = pid_str.trim_matches('"').parse::<u32>() {
                    found.push(pid);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(it) = std::fs::read_dir("/proc") {
            for e in it.flatten() {
                let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                let comm = format!("/proc/{pid}/comm");
                if let Ok(name) = std::fs::read_to_string(&comm) {
                    if name.trim().eq_ignore_ascii_case(&want) {
                        found.push(pid);
                    }
                }
            }
        }
    }

    found
}

/// 温和停止（Windows 上是 `taskkill` 不带 `/F`）。
pub fn kill(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T"])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        matches!(out, Ok(o) if o.status.success())
    }
    #[cfg(not(windows))]
    {
        Command::new("kill")
            .arg(pid.to_string())
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/// 强制结束。
pub fn kill_force(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        matches!(out, Ok(o) if o.status.success())
    }
    #[cfg(not(windows))]
    {
        Command::new("kill")
            .args(["-9", &pid.to_string()])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/* ============================ 端口 ============================ */

/// 端口是否在监听。
///
/// 直接尝试 TCP 连接：能连上就说明有服务在听。
/// 这比解析 netstat 简单，也不受权限限制。
///
/// # 为什么超时是 120ms 而不是 400ms
///
/// Windows 连接**未监听**的 localhost 端口时不会立刻 RST，而是重试
/// SYN 大约 2 秒才失败（实测 2100ms）。`connect_timeout` 是**上限**，
/// 设 400ms 时实测仍会等到 2 秒才返回 —— 它不强制中断内核的重试。
///
/// 所以超时设得越短越好：真在监听的端口 1ms 内就握手完成，
/// 120ms 绰绰有余；没监听的会在这个上限内放弃。
pub fn port_listening(port: u16) -> bool {
    use std::net::{SocketAddr, TcpStream};
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok()
}

/// 等端口开始监听，最多等 `timeout_ms`。
///
/// mysqld 从启动到能接受连接有一两秒延迟，启动后等一下
/// 能让前端立刻看到「运行中」，而不是先看到「已停止」再刷新。
pub fn wait_port(port: u16, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if port_listening(port) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}
