//! 辞零面版 · Nginx 插件
//!
//! 把 Windows 便携版 Nginx 包装成一个面板插件：
//!
//! - **安装**：把 `nginx-*.zip` 解压到 `plugins/nginx/runtime/`
//! - **启动 / 停止 / 重启**：直接控制 `nginx.exe` 进程
//! - **重载配置**：`nginx -s reload`（不中断连接）
//! - **状态**：探测进程 + 端口，给出 PID / 端口 / 运行时长
//! - **日志**：实时读取 `logs/error.log`、`logs/access.log`
//! - **配置**：读写 `conf/nginx.conf`，并用 `nginx -t` 校验语法
//!
//! # 数据通道
//!
//! 面板只提供两类接口给插件页面：`action(id)` 与 `status()`。
//! `action` **没有请求体**，所以「带参数」的调用（比如保存配置内容）
//! 只能把参数编码进 action id 里，例如：
//!
//! ```text
//! save_config:<base64 编码的配置内容>
//! read_log:<行数>
//! ```
//!
//! 返回值同样受限：只有 [`Outcome::message`] 能带回数据，
//! 插件页面拿 `message` 当 JSON 解析。所以这里约定：
//!
//! - **查询类动作**（`info` / `read_config` / `read_log` …）返回 JSON
//! - **操作类动作**（`start` / `stop` …）返回一句人话
//!
//! 这样面板其它地方（插件卡片、日志页）看到的提示仍然正常，
//! 而插件页面能拿到结构化数据。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use cezero_plugin_abi::{
    caps, Code, DialogResult, HostApi, Outcome, PluginVtable, Status, Str, ABI_VERSION,
};

/* ============================ 子模块 ============================ */

/// 极简 JSON 解析（站点数据用，避免引 serde 撑大 DLL）。
mod json;
/// 站点管理（虚拟主机）。
mod sites;

/* ============================ 常量 ============================ */

/// 插件 id，必须与 plugin.toml 一致。
const PLUGIN_ID: &str = "nginx";
/// 插件版本。
const PLUGIN_VERSION: &str = "1.3.0";
/// 面板版本（仅用于页面展示；面板升级时手动同步）。
pub(crate) const PANEL_VERSION: &str = "3.11.2";

/// 安装包在插件目录下的候选文件名（按顺序尝试）。
const PACKAGE_NAMES: &[&str] = &[
    "nginx.zip",
    "nginx-1.31.10.zip",
    "nginx-1.30.0.zip",
    "nginx-1.29.0.zip",
    "nginx-1.28.0.zip",
];

/// 解压后的运行时目录名（相对插件目录）。
const RUNTIME_DIR: &str = "runtime";

/// 读取日志时最多返回的字节数，防止一次拖回上百 MB。
const LOG_MAX_BYTES: u64 = 256 * 1024;

/// 等待进程退出的最长时间。
const STOP_WAIT: Duration = Duration::from_secs(15);

/// 等待用户选择安装包的超时（秒）。0 表示用宿主默认值。
const PICK_TIMEOUT_SECS: u32 = 300;

/* ============================ 全局状态 ============================ */

/// 插件全局状态。
///
/// DLL 里的全局变量在卸载时**不保证**被析构，所以清理逻辑放在 `shutdown`。
struct NginxState {
    /// 宿主回调（init 时由宿主传入）
    host: OnceLock<HostApi>,
    /// 插件自身目录（init 时缓存，避免每次调宿主）
    plugin_dir: OnceLock<PathBuf>,
    /// 我们启动的子进程句柄
    ///
    /// 只有在**本插件启动**的情况下才有值。如果 Nginx 是用户自己从
    /// 命令行启动的，这里为 `None`，停止时走 `nginx -s quit`。
    child: Mutex<Option<Child>>,
    /// 最近一次启动时间（用于算运行时长）
    started_at: Mutex<Option<Instant>>,
    /// 进行中的选择请求：`request_id -> 选择完成后要做什么`
    ///
    /// 宿主的 `pick_file` 是异步的：发起后立即返回请求 ID，用户选完
    /// 才通过 `on_dialog_result` 回调把路径送回来。这里记住「这次选择
    /// 是为了干什么」，回调到达时才知道该装还是该重装。
    pending: Mutex<Vec<(u64, PendingAction)>>,
    /// 待写入的证书：`站点 id -> (证书 PEM, 私钥 PEM)`
    ///
    /// 宿主不接受动作请求体，页面只能把证书内容塞进设置里传进来。
    /// 站点数据先到（走 `__site`），证书随后到（走 `__cert`/`__key`），
    /// 两者在同一动作里合并。这个表就是它们之间的桥。
    pending_cert: Mutex<Vec<(String, String, String)>>,
    /// 是否已初始化
    ready: AtomicBool,
}

/// 一次选择请求的目的。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingAction {
    /// 首次安装（选完直接解压）
    Install,
    /// 重装（先卸载再解压）
    Reinstall,
    /// 卸载前的二次确认（回调里带按钮序号）
    ConfirmUninstall,
}

impl NginxState {
    const fn new() -> Self {
        Self {
            host: OnceLock::new(),
            plugin_dir: OnceLock::new(),
            child: Mutex::new(None),
            started_at: Mutex::new(None),
            pending: Mutex::new(Vec::new()),
            pending_cert: Mutex::new(Vec::new()),
            ready: AtomicBool::new(false),
        }
    }
}

static STATE: NginxState = NginxState::new();

/* ============================ 宿主能力 ============================ */

/// 写日志到面板（落盘到 `logs/plugins/nginx.log`，也出现在日志页）。
fn log(level: &str, message: &str) {
    let Some(host) = STATE.host.get() else {
        return;
    };
    if let Some(f) = host.log {
        unsafe {
            f(host.ctx, Str::new(level), Str::new(message));
        }
    }
}

/// 读取一个设置项。
fn get_setting(key: &str) -> Option<String> {
    let host = STATE.host.get()?;
    let f = host.get_setting?;
    let mut buf = vec![0u8; 4096];
    let n = unsafe { f(host.ctx, Str::new(key), buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    String::from_utf8(buf).ok()
}

/// 从 `conf/nginx.conf` 里解析实际的监听端口。
///
/// # 为什么不用设置项
///
/// 端口是**配置文件的真相**：用户可能直接改 `nginx.conf`，也可能在插件页
/// 里编辑保存。如果单独存一份设置，两边就会不同步。
///
/// 这里直接从配置文件读，只认最外层的 `listen` 指令：
///
/// ```nginx
/// server {
///     listen       8080;          ← 取这个
///     listen       [::]:8080;
///     server_name  localhost;
/// }
/// ```
///
/// 解析失败（没装、没配置、格式怪）时退回 80。
fn listen_port() -> u16 {
    let Some(path) = config_path() else {
        return 80;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return 80;
    };
    let text = decode_text(&bytes);

    for line in text.lines() {
        let l = line.trim();
        // 跳过注释
        if l.starts_with('#') {
            continue;
        }
        // 匹配 `listen <port>;` 或 `listen <ip>:<port>;`
        let Some(rest) = l.strip_prefix("listen") else {
            continue;
        };
        let rest = rest.trim_start();
        if rest.is_empty() || !rest.contains(';') {
            continue;
        }
        // 去掉结尾的 `;` 和参数（如 `default_server`）
        let token = rest
            .split(';')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("");
        if token.is_empty() {
            continue;
        }
        // 取冒号后面的端口，或整个 token
        let port_str = token.rsplit(':').next().unwrap_or(token);
        if let Ok(p) = port_str.parse::<u16>() {
            if p > 0 {
                return p;
            }
        }
    }
    80
}

/// 写入一个设置项（会持久化到 panel.toml）。
fn set_setting(key: &str, value: &str) -> bool {
    let Some(host) = STATE.host.get() else {
        return false;
    };
    let Some(f) = host.set_setting else {
        return false;
    };
    unsafe { f(host.ctx, Str::new(key), Str::new(value)) == 1 }
}

/// 读取一个布尔型选项（存成 "1"/"0"）。
///
/// 未设置时按 `false` 处理 —— 两个开关都是「用户主动开启」的语义，
/// 默认关闭才不会出现「装好就自己跑起来」的意外。
fn opt_on(key: &str) -> bool {
    get_setting(key).as_deref() == Some("1")
}

/// 插件自身目录。
fn plugin_dir() -> Option<PathBuf> {
    if let Some(d) = STATE.plugin_dir.get() {
        return Some(d.clone());
    }
    let host = STATE.host.get()?;
    let f = host.plugin_dir?;
    let mut buf = vec![0u8; 4096];
    let n = unsafe { f(host.ctx, buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    let s = String::from_utf8(buf).ok()?;
    let p = PathBuf::from(s);
    let _ = STATE.plugin_dir.set(p.clone());
    Some(p)
}

/* ============================ 路径 ============================ */

/// Nginx 运行时根目录：`<插件目录>/runtime`。
fn runtime_dir() -> Option<PathBuf> {
    Some(plugin_dir()?.join(RUNTIME_DIR))
}

/// 面板根目录（`cezero-panel/`）。
///
/// 插件目录是 `<面板根>/plugins/nginx`，往上两级就是面板根。
/// 站点根目录放在这里而不是插件目录下，是为了让用户能在面板目录里
/// 直接找到自己的网站文件 —— 卸载/重装 Nginx 不会连带删掉站点内容。
pub(crate) fn panel_root() -> Option<PathBuf> {
    let pd = plugin_dir()?;
    // plugins/nginx -> plugins -> <面板根>
    pd.parent()?.parent().map(|p| p.to_path_buf())
}

/// 站点文件根目录：`<面板根>/www`。
///
/// 取不到面板根时退回 `<插件目录>/runtime/www`，保证功能不中断。
pub(crate) fn sites_www_dir() -> Option<PathBuf> {
    match panel_root() {
        Some(root) => Some(root.join("www")),
        None => runtime_dir().map(|rt| rt.join("www")),
    }
}

/// `nginx.exe` 的路径。
fn nginx_exe() -> Option<PathBuf> {
    let exe = runtime_dir()?.join("nginx.exe");
    if exe.is_file() {
        Some(exe)
    } else {
        None
    }
}

/// 配置文件路径：`runtime/conf/nginx.conf`。
fn config_path() -> Option<PathBuf> {
    Some(runtime_dir()?.join("conf").join("nginx.conf"))
}

/// 日志目录：`runtime/logs`。
fn logs_dir() -> Option<PathBuf> {
    Some(runtime_dir()?.join("logs"))
}

/// 是否已安装（`nginx.exe` 存在）。
fn is_installed() -> bool {
    nginx_exe().is_some()
}

/* ============================ 进程控制 ============================ */

/// 在 Nginx 运行时目录下构造命令。
///
/// `nginx.exe` 用**相对路径**定位 conf/logs，所以必须把工作目录设成
/// runtime 根目录，否则它会去找编译时的默认路径（通常是
/// `C:\nginx\conf`）而启动失败。
fn nginx_command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    if let Some(dir) = runtime_dir() {
        cmd.current_dir(dir);
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：不要弹出黑框
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 执行一次「短命令」并拿到输出（用于 `-t`、`-s reload` 等）。
pub(crate) fn run_nginx(args: &[&str]) -> Result<(bool, String), String> {
    let exe = nginx_exe().ok_or_else(|| "Nginx 尚未安装".to_string())?;
    let mut cmd = nginx_command(&exe);
    cmd.args(args);
    // 这些命令要拿输出，重新打开管道
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = cmd.output().map_err(|e| format!("执行 nginx 失败: {e}"))?;

    let mut text = String::new();
    // Nginx 的错误输出可能是 GBK，先按 UTF-8 试，失败再按 GBK
    text.push_str(&decode_console(&out.stdout));
    text.push_str(&decode_console(&out.stderr));
    Ok((out.status.success(), text.trim().to_string()))
}

/// 解码控制台输出。
///
/// Windows 版 Nginx 的输出是**当前 ANSI 代码页**（中文系统上是 GBK），
/// 直接当 UTF-8 解会变成乱码，所以这里做一次回退。
fn decode_console(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    gbk_to_utf8(bytes).unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
}

/// GBK → UTF-8。
///
/// 中文 Windows 上 Nginx 的输出和配置文件都是 GBK 编码，
/// 直接当 UTF-8 解会变成乱码。这里走 `MultiByteToWideChar` 转一次。
///
/// 插件不引第三方 crate（`encoding_rs` 会显著增大 DLL），
/// 所以直接声明 Win32 函数。
#[cfg(windows)]
fn gbk_to_utf8(bytes: &[u8]) -> Option<String> {
    /// 中文简体代码页
    const CP_GBK: u32 = 936;

    #[link(name = "kernel32")]
    extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            dw_flags: u32,
            lp_multi_byte_str: *const u8,
            cb_multi_byte: i32,
            lp_wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }

    if bytes.is_empty() {
        return Some(String::new());
    }

    // 先问需要多少 wchar
    let len = unsafe {
        MultiByteToWideChar(
            CP_GBK,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            std::ptr::null_mut(),
            0,
        )
    };
    if len <= 0 {
        return None;
    }
    let mut wide = vec![0u16; len as usize];
    let n = unsafe {
        MultiByteToWideChar(
            CP_GBK,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            wide.as_mut_ptr(),
            len,
        )
    };
    if n <= 0 {
        return None;
    }
    wide.truncate(n as usize);
    String::from_utf16(&wide).ok()
}

#[cfg(not(windows))]
fn gbk_to_utf8(_bytes: &[u8]) -> Option<String> {
    None
}

/// 列出正在运行的 nginx 进程（PID）。
///
/// 走 `tasklist`，不引第三方 crate —— 插件里依赖越少越好。
pub(crate) fn nginx_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    let Ok(out) = Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq nginx.exe", "/FO", "CSV", "/NH"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags_no_window()
        .output()
    else {
        return pids;
    };
    let text = decode_console(&out.stdout);
    // CSV 每行形如： "nginx.exe","1234","Console","1","12,345 K"
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('"') {
            continue;
        }
        let mut parts = line.split("\",\"");
        let _name = parts.next();
        if let Some(pid) = parts.next().and_then(|p| p.trim_matches('"').parse::<u32>().ok()) {
            pids.push(pid);
        }
    }
    pids
}

/// 给 `Command` 加上「不弹窗」标志（Windows）。
trait NoWindow {
    fn creation_flags_no_window(&mut self) -> &mut Self;
}

impl NoWindow for Command {
    fn creation_flags_no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

/// 端口是否被占用（有进程在监听）。
fn port_listening(port: u16) -> bool {
    if port == 0 {
        return false;
    }
    // netstat -ano | findstr :PORT
    let Ok(out) = Command::new("netstat")
        .args(["-ano", "-p", "TCP"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags_no_window()
        .output()
    else {
        return false;
    };
    let text = decode_console(&out.stdout);
    let needle = format!(":{port}");
    for line in text.lines() {
        let l = line.trim();
        if !l.contains("LISTENING") {
            continue;
        }
        // 本地地址列里带 :PORT 才算
        let cols: Vec<&str> = l.split_whitespace().collect();
        if cols.len() >= 2 && cols[1].ends_with(&needle) {
            return true;
        }
    }
    false
}

/// 让用户挑一个 Nginx 安装包（zip）。
///
/// 宿主的 `pick_file` 是**异步**的：这里只发起请求、记下目的，然后
/// 立即返回。用户选完后宿主会调 `on_dialog_result`，那里再真正安装。
///
/// 返回 `Outcome` 只表示「请求有没有发出去」，不代表安装结果。
fn begin_pick_package(purpose: PendingAction) -> Outcome {
    // 先做前置检查，别让用户白选一趟安装包
    match purpose {
        PendingAction::Install if is_installed() => {
            return Outcome::err(Code::AlreadyRunning, "Nginx 已安装，如需重装请用「重装」");
        }
        PendingAction::Reinstall if !is_installed() => {
            return Outcome::err(Code::NotRunning, "Nginx 尚未安装，请用「安装 Nginx」");
        }
        _ => {}
    }

    let Some(host) = STATE.host.get() else {
        return Outcome::err(Code::NotInitialized, "插件尚未初始化");
    };
    let Some(pick) = host.pick_file else {
        return Outcome::err(Code::Unsupported, "宿主不支持文件选择");
    };

    let title = match purpose {
        PendingAction::Install => "选择 Nginx 安装包",
        PendingAction::Reinstall => "选择 Nginx 安装包（将覆盖现有安装）",
        // 确认类不该走到这里（它们用 begin_confirm）
        PendingAction::ConfirmUninstall => "确认",
    };
    let filter = "Nginx 安装包|*.zip|所有文件|*.*";

    let id = unsafe {
        pick(
            host.ctx,
            Str::new(title),
            Str::new(filter),
            PICK_TIMEOUT_SECS,
        )
    };

    if id == 0 {
        log("error", "发起文件选择失败（面板未打开？）");
        return Outcome::err(
            Code::Internal,
            "无法打开选择窗口，请确认面板页面处于打开状态",
        );
    }

    if let Ok(mut list) = STATE.pending.lock() {
        list.push((id, purpose));
    }
    log("info", &format!("等待用户选择安装包 #{id}"));

    Outcome::ok_owned("请在弹出的窗口中选择 Nginx 安装包（nginx-*.zip）".to_string())
}

/// 弹出一个确认弹窗，用户点「确认」后继续执行。
///
/// 和 `begin_pick_package` 一样是**异步**的：这里只发起请求，
/// 用户点完按钮宿主会调 `on_dialog_result`，那里再真正执行。
///
/// 弹窗**点外部不会关闭** —— 这是宿主的保证，避免用户误触。
fn begin_confirm(purpose: PendingAction, title: &str, body: &str, ok_text: &str) -> Outcome {
    let Some(host) = STATE.host.get() else {
        return Outcome::err(Code::NotInitialized, "插件尚未初始化");
    };
    let Some(show) = host.show_dialog else {
        return Outcome::err(Code::Unsupported, "宿主不支持弹窗");
    };

    // 按钮：第一个是取消，第二个（最后一个）是确认
    let buttons = format!("取消|{ok_text}");

    let id = unsafe {
        show(
            host.ctx,
            Str::new(title),
            Str::new(body),
            Str::new(&buttons),
            PICK_TIMEOUT_SECS,
        )
    };

    if id == 0 {
        log("error", "发起确认弹窗失败（面板未打开？）");
        return Outcome::err(
            Code::Internal,
            "无法弹出确认窗口，请确认面板页面处于打开状态",
        );
    }

    if let Ok(mut list) = STATE.pending.lock() {
        list.push((id, purpose));
    }
    log("info", &format!("等待用户确认 #{id}"));

    Outcome::ok_owned("请在弹出的窗口中确认".to_string())
}

/* ============================ 安装 / 卸载 ============================ */

/// 找到插件目录下的安装包。
fn find_package() -> Option<PathBuf> {
    let dir = plugin_dir()?;
    for name in PACKAGE_NAMES {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    // 退一步：任何 nginx-*.zip
    let entries = std::fs::read_dir(&dir).ok()?;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with("nginx") && name.ends_with(".zip") {
            return Some(e.path());
        }
    }
    None
}

/// 解压 zip 到目标目录。
///
/// 用 Windows 自带的 `tar`（bsdtar，Win10 1803+ 内置），
/// 不引入 zip 解析依赖。
fn extract_zip(zip: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("创建目录失败: {e}"))?;

    // bsdtar 会自动识别 zip
    let out = Command::new("tar")
        .args(["-xf"])
        .arg(zip)
        .arg("-C")
        .arg(dest)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags_no_window()
        .output()
        .map_err(|e| format!("调用 tar 失败: {e}"))?;

    if !out.status.success() {
        let msg = decode_console(&out.stderr);
        return Err(format!("解压失败: {}", msg.trim()));
    }
    Ok(())
}

/// 安装：解压安装包到 runtime 目录。
/// 安装：解压用户选定的安装包到 runtime 目录。
///
/// `pkg` 是用户在选取器里选中的 zip 路径。早期版本会自动去插件目录
/// 里找 `nginx*.zip`，但那样用户根本不知道插件到底用了哪个包；现在
/// 一律由用户显式选择。
fn do_install(pkg: &Path) -> Outcome {
    if is_installed() {
        return Outcome::err(Code::AlreadyRunning, "Nginx 已安装，如需重装请先卸载");
    }
    if !pkg.is_file() {
        log("error", &format!("安装包不存在: {}", pkg.display()));
        return Outcome::err_owned(
            Code::NotFound,
            format!("安装包不存在：{}", pkg.display()),
        );
    }
    let Some(rt) = runtime_dir() else {
        return Outcome::err(Code::Internal, "无法确定插件目录");
    };

    log("info", &format!("开始安装：{}", pkg.display()));

    // 先解压到临时目录，成功后再改名 —— 避免解压到一半失败留下残缺 runtime
    let staging = rt.with_file_name("runtime.installing");
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(e) = extract_zip(pkg, &staging) {
        log("error", &e);
        let _ = std::fs::remove_dir_all(&staging);
        return Outcome::err_owned(Code::Internal, e);
    }

    // 压缩包里通常有一层 `nginx-1.31.10/`，把它当成真正的 runtime
    let root = find_extracted_root(&staging).unwrap_or_else(|| staging.clone());

    // 清掉旧的 runtime，再把解压结果搬过去
    let _ = std::fs::remove_dir_all(&rt);
    if let Err(e) = std::fs::rename(&root, &rt) {
        // 跨盘/占用时退回复制
        if let Err(e2) = copy_dir(&root, &rt) {
            log("error", &format!("安装失败: {e} / {e2}"));
            let _ = std::fs::remove_dir_all(&staging);
            return Outcome::err_owned(Code::Internal, format!("安装失败: {e2}"));
        }
    }
    let _ = std::fs::remove_dir_all(&staging);

    if !is_installed() {
        log("error", "解压完成但没找到 nginx.exe");
        return Outcome::err(Code::NotFound, "解压完成但没找到 nginx.exe，压缩包结构可能不对");
    }

    // 准备 logs / temp 目录（Nginx 需要）
    if let Some(rt) = runtime_dir() {
        let _ = std::fs::create_dir_all(rt.join("logs"));
        let _ = std::fs::create_dir_all(rt.join("temp"));
    }

    // 用面板的默认配置替换官方那份。
    //
    // 官方配置有两个问题：自带的 `listen 80` localhost 站点会和用户站点
    // 抢端口；而且没有 `include vhost/*.conf`，面板建的站点不会被加载。
    let port = listen_port();
    match apply_default_config(port) {
        Ok(()) => log("info", &format!("已写入默认配置（端口 {port}）")),
        Err(e) => log("warn", &format!("写入默认配置失败，退回只改端口: {e}")),
    }
    // 站点目录也一并建好，省得用户第一次进站点管理还要点「初始化」
    let _ = sites::ensure_dirs();

    // 校验一次配置
    match run_nginx(&["-t"]) {
        Ok((true, _)) => log("info", "配置语法校验通过"),
        Ok((false, msg)) => log("warn", &format!("配置校验有问题: {msg}")),
        Err(e) => log("warn", &e),
    }

    log("info", &format!("Nginx 安装完成：{}", rt.display()));
    Outcome::ok_owned(format!("Nginx 已安装到 {}", rt.display()))
}

/// 用面板默认配置覆盖 `conf/nginx.conf`。
///
/// 安装时调用。原文件会先备份成 `nginx.conf.orig`，方便用户对照
/// 官方配置 —— `.bak` 会被后续保存反复覆盖，不适合当原始快照。
fn apply_default_config(port: u16) -> Result<(), String> {
    let path = config_path().ok_or_else(|| "无法确定配置文件路径".to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    // 官方原版只备份一次，不覆盖
    if path.is_file() {
        let orig = path.with_extension("conf.orig");
        if !orig.is_file() {
            let _ = std::fs::copy(&path, &orig);
        }
    }
    std::fs::write(&path, default_main_conf(port).as_bytes())
        .map_err(|e| format!("写入默认配置失败: {e}"))
}

/// 在解压结果里找真正的 Nginx 根目录（含 `nginx.exe` 的那一层）。
fn find_extracted_root(staging: &Path) -> Option<PathBuf> {
    if staging.join("nginx.exe").is_file() {
        return Some(staging.to_path_buf());
    }
    let entries = std::fs::read_dir(staging).ok()?;
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() && p.join("nginx.exe").is_file() {
            return Some(p);
        }
    }
    None
}

/// 递归复制目录。
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)?.flatten() {
        let src = entry.path();
        let dst = to.join(entry.file_name());
        if src.is_dir() {
            copy_dir(&src, &dst)?;
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// 卸载：停止服务并删除 runtime 目录。
fn do_uninstall() -> Outcome {
    if !is_installed() {
        return Outcome::err(Code::NotFound, "Nginx 尚未安装");
    }
    // 先停
    if !nginx_pids().is_empty() {
        let _ = do_stop();
        std::thread::sleep(Duration::from_millis(800));
    }
    let Some(rt) = runtime_dir() else {
        return Outcome::err(Code::Internal, "无法确定运行时目录");
    };
    match std::fs::remove_dir_all(&rt) {
        Ok(()) => {
            log("info", "Nginx 已卸载");
            Outcome::ok_msg("Nginx 已卸载")
        }
        Err(e) => {
            log("error", &format!("卸载失败: {e}"));
            Outcome::err_owned(Code::Internal, format!("删除运行时目录失败: {e}"))
        }
    }
}

/* ============================ 启动 / 停止 ============================ */

/// 启动 Nginx。
fn do_start() -> Outcome {
    let Some(exe) = nginx_exe() else {
        return Outcome::err(Code::NotFound, "Nginx 尚未安装，请先点「安装 Nginx」");
    };

    // 已经在跑就别重复启动（nginx 自己也会拒绝，但这里给更清楚的提示）
    let existing = nginx_pids();
    if !existing.is_empty() {
        return Outcome::err_owned(
            Code::AlreadyRunning,
            format!("Nginx 已在运行（PID {}）", existing[0]),
        );
    }

    // 端口预检：端口被别的程序占用时，nginx 会启动失败但只写日志，
    // 面板这边看起来像「启动成功」，所以先查一下。
    let port = listen_port();
    if port_listening(port) {
        log("warn", &format!("端口 {port} 已被其它程序占用"));
        return Outcome::err_owned(
            Code::InvalidArg,
            format!("端口 {port} 已被其它程序占用，请先改端口或停掉占用程序"),
        );
    }

    log("info", &format!("启动 Nginx（端口 {port}）"));
    let mut cmd = nginx_command(&exe);
    match cmd.spawn() {
        Ok(child) => {
            if let Ok(mut slot) = STATE.child.lock() {
                *slot = Some(child);
            }
            if let Ok(mut t) = STATE.started_at.lock() {
                *t = Some(Instant::now());
            }
            // 等它真的起来（Nginx 是 master/worker 模型，spawn 返回不代表监听成功）
            if wait_listening(port, Duration::from_secs(8)) {
                let pids = nginx_pids();
                let pid = pids.first().copied().unwrap_or(0);
                log("info", &format!("Nginx 已启动（PID {pid}，端口 {port}）"));
                Outcome::ok_owned(format!("已启动 · 端口 {port}"))
            } else {
                log("error", "Nginx 启动后端口未监听，请查看 error.log");
                Outcome::err_owned(
                    Code::Internal,
                    format!("启动失败：端口 {port} 未监听，请查看运行日志"),
                )
            }
        }
        Err(e) => {
            log("error", &format!("启动失败: {e}"));
            Outcome::err_owned(Code::Internal, format!("启动失败: {e}"))
        }
    }
}

/// 等端口进入监听状态。
fn wait_listening(port: u16, max: Duration) -> bool {
    let deadline = Instant::now() + max;
    while Instant::now() < deadline {
        if port_listening(port) {
            return true;
        }
        // 进程都没了就别等了
        if nginx_pids().is_empty() && Instant::now() > deadline - max + Duration::from_secs(2) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

/// 停止 Nginx。
///
/// 优先 `nginx -s quit`（优雅退出，处理完现有请求），
/// 超时还在就 `taskkill` 强制结束。
fn do_stop() -> Outcome {
    if !is_installed() {
        return Outcome::err(Code::NotFound, "Nginx 尚未安装");
    }
    let pids = nginx_pids();
    if pids.is_empty() {
        return Outcome::err(Code::NotRunning, "Nginx 未在运行");
    }

    log("info", &format!("停止 Nginx（PID {:?}）", pids));

    // 1. 优雅退出
    let _ = run_nginx(&["-s", "quit"]);

    // 2. 等进程消失
    if wait_pids_gone(&pids, STOP_WAIT) {
        cleanup_child();
        log("info", "Nginx 已停止");
        return Outcome::ok_msg("已停止");
    }

    // 3. 强制结束
    log("warn", "优雅退出超时，强制结束进程");
    for pid in &pids {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags_no_window()
            .output();
    }
    if wait_pids_gone(&pids, Duration::from_secs(5)) {
        cleanup_child();
        log("info", "Nginx 已强制停止");
        Outcome::ok_msg("已强制停止")
    } else {
        let left = nginx_pids();
        log("error", &format!("仍有进程未退出: {left:?}"));
        Outcome::err_owned(
            Code::Internal,
            format!("停止失败，仍有进程在运行: {left:?}"),
        )
    }
}

/// 等这些 PID 全部消失。
fn wait_pids_gone(pids: &[u32], max: Duration) -> bool {
    let deadline = Instant::now() + max;
    while Instant::now() < deadline {
        let now = nginx_pids();
        if pids.iter().all(|p| !now.contains(p)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    false
}

/// 回收子进程句柄，避免僵尸进程。
fn cleanup_child() {
    if let Ok(mut slot) = STATE.child.lock() {
        if let Some(mut child) = slot.take() {
            let _ = child.wait();
        }
    }
    if let Ok(mut t) = STATE.started_at.lock() {
        *t = None;
    }
}

/* ============================ 配置 ============================ */

/// 面板生成的默认主配置。
///
/// 相比 Nginx 官方自带的那份，这里做了三件事：
///
/// 1. **预留站点 include** —— `include vhost/*.conf;` 必须写在 `http{}` 内，
///    否则面板建的站点根本不会被加载。
/// 2. **去掉自带的 server 块** —— 官方配置里有个 `listen 80` 的
///    localhost 站点，会和用户自己的站点抢同一个端口。
/// 3. **补上日志目录** —— `logs/` 由插件创建，配置里直接引用。
///
/// 端口用 `{port}` 占位，安装时按实际端口替换。
const DEFAULT_MAIN_CONF: &str = r#"# ============================================================
# 辞零面版 · Nginx 主配置
#
# 这份配置由面板在安装 Nginx 时自动生成。
# 如果你不小心改坏了，可以在「配置文件」页点「恢复默认」还原。
#
# 站点配置不写在这里 —— 每个站点是 conf/vhost/<域名>.conf 一个文件，
# 由面板的「站点管理」页维护。
# ============================================================

worker_processes  auto;

# 错误日志：相对路径以 runtime 为基准
error_log  logs/error.log  warn;
pid        logs/nginx.pid;

events {
    worker_connections  1024;
}

http {
    include       mime.types;
    default_type  application/octet-stream;

    # —— 日志格式 ——
    log_format  main  '$remote_addr - $remote_user [$time_local] "$request" '
                      '$status $body_bytes_sent "$http_referer" '
                      '"$http_user_agent" "$http_x_forwarded_for"';
    access_log  logs/access.log  main;

    # —— 传输优化 ——
    sendfile        on;
    tcp_nopush      on;
    tcp_nodelay     on;
    keepalive_timeout  65;
    server_tokens   off;

    # —— 压缩 ——
    # 站点里也可以单独开关，这里是全局兜底
    gzip  on;
    gzip_min_length  1k;
    gzip_comp_level  5;
    gzip_types  text/plain text/css application/json application/javascript
                text/xml application/xml application/xml+rss image/svg+xml;
    gzip_vary  on;

    # —— 上传体积 ——
    client_max_body_size  100m;
    client_body_buffer_size  128k;

    # —— 默认站点 ——
    # 没匹配到任何 server_name 时的兜底，返回 444（直接断连），
    # 避免暴露默认页面或把请求漏给别人的站点。
    server {
        listen       {port} default_server;
        server_name  _;
        return       444;
    }

    # ========================================================
    # 面板管理的站点
    #
    # 下面这行会加载 conf/vhost/ 下所有站点配置。
    # 删掉它的话，站点管理里建的站点都不会生效。
    # ========================================================
    # >>> 站点配置（由面板管理，请勿删除本行）
    include vhost/*.conf;
    # <<< 站点配置
}
"#;

/// 生成默认主配置（把端口替换进去）。
fn default_main_conf(port: u16) -> String {
    DEFAULT_MAIN_CONF.replace("{port}", &port.to_string())
}

/// 读取 `conf/nginx.conf`。
fn read_config_text() -> Result<String, String> {
    let path = config_path().ok_or_else(|| "无法确定配置文件路径".to_string())?;
    std::fs::read(&path)
        .map_err(|e| format!("读取失败: {e}"))
        .map(|bytes| decode_text(&bytes))
}

/// 解码文本文件：优先 UTF-8，失败按 GBK。
fn decode_text(bytes: &[u8]) -> String {
    // 去 BOM
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    decode_console(bytes)
}

/// 写入配置（保留一份 `.bak` 备份）。
fn write_config_text(text: &str) -> Result<(), String> {
    let path = config_path().ok_or_else(|| "无法确定配置文件路径".to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    // 备份原文件
    if path.is_file() {
        let bak = path.with_extension("conf.bak");
        let _ = std::fs::copy(&path, &bak);
    }
    // Nginx 在 Windows 上对 UTF-8 路径/内容都能处理，这里统一写 UTF-8
    std::fs::write(&path, text.as_bytes()).map_err(|e| format!("写入失败: {e}"))
}

/* ============================ 日志 ============================ */

/// 读取日志文件尾部若干行。
///
/// 只读文件末尾 [`LOG_MAX_BYTES`] 字节，避免把整个日志读进内存。
fn read_log_tail(name: &str, lines: usize) -> Result<String, String> {
    let dir = logs_dir().ok_or_else(|| "无法确定日志目录".to_string())?;
    let path = dir.join(name);
    if !path.is_file() {
        return Err(format!("日志文件不存在: {}", path.display()));
    }
    let mut file = std::fs::File::open(&path).map_err(|e| format!("打开日志失败: {e}"))?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = size.saturating_sub(LOG_MAX_BYTES);
    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .map_err(|e| format!("定位失败: {e}"))?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|e| format!("读取失败: {e}"))?;

    let text = decode_text(&buf);
    // 从 start 开始读的话，第一行可能是半截
    let skip_first = start > 0;
    let mut all: Vec<&str> = text.lines().collect();
    if skip_first && !all.is_empty() {
        all.remove(0);
    }
    let take = lines.clamp(1, 5000);
    let from = all.len().saturating_sub(take);
    Ok(all[from..].join("\n"))
}

/* ============================ 信息汇总 ============================ */

/// 生成运行信息 JSON（插件页面用）。
fn info_json() -> String {
    let installed = is_installed();
    let pids = nginx_pids();
    let running = !pids.is_empty();
    let port = listen_port();
    let listening = port_listening(port);
    let rt = runtime_dir().map(|p| p.to_string_lossy().into_owned());
    let conf = config_path().map(|p| p.to_string_lossy().into_owned());
    let exe = nginx_exe().map(|p| p.to_string_lossy().into_owned());
    let uptime = nginx_uptime_secs(&pids);
    let version = nginx_version();
    let sites = sites::sites_summary();
    let auto_start = opt_on("auto_start");
    let stop_with_panel = opt_on("stop_with_panel");

    format!(
        "{{\"installed\":{installed},\"running\":{running},\"listening\":{listening},\
\"pids\":{pids_json},\"port\":{port},\"uptime\":{uptime},\
\"version\":\"{version}\",\"runtime\":{rt_json},\"config\":{conf_json},\"exe\":{exe_json},\
\"sites\":{sites},\"opts\":{{\"auto_start\":{auto_start},\"stop_with_panel\":{stop_with_panel}}}}}",
        pids_json = json_u32_array(&pids),
        version = json_escape(&version),
        rt_json = json_opt(&rt),
        conf_json = json_opt(&conf),
        exe_json = json_opt(&exe),
    )
}

/// Nginx 已运行秒数。
///
/// # 为什么不用插件的 started_at
///
/// 那个值只在插件初始化时设置。面板重启后插件会重新加载，
/// `started_at` 变成 None，但 Nginx 进程其实还活着 —— 于是
/// 「运行时长」会莫名其妙消失。
///
/// 这里改成看 `logs/nginx.pid` 的修改时间：这个文件由 nginx 在
/// 启动时写入，mtime 就是它的启动时刻。面板重启多少次都不影响。
/// 取不到再退回插件的记录值。
fn nginx_uptime_secs(_pids: &[u32]) -> u64 {
    if let Some(secs) = pid_file_uptime() {
        return secs;
    }
    STATE
        .started_at
        .lock()
        .ok()
        .and_then(|t| *t)
        .map(|t| t.elapsed().as_secs())
        .unwrap_or(0)
}

/// 从 `logs/nginx.pid` 的 mtime 推算运行秒数。
fn pid_file_uptime() -> Option<u64> {
    let path = logs_dir()?.join("nginx.pid");
    let meta = std::fs::metadata(&path).ok()?;
    let mtime = meta.modified().ok()?;
    mtime.elapsed().ok().map(|d| d.as_secs())
}

/// `nginx -v` 的版本号。
fn nginx_version() -> String {
    if !is_installed() {
        return String::new();
    }
    match run_nginx(&["-v"]) {
        // nginx -v 把版本打到 stderr：nginx/1.31.10
        Ok((_, msg)) => msg
            .split_whitespace()
            .find(|s| s.contains('/'))
            .map(|s| s.trim_start_matches("nginx/").to_string())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// JSON 字符串转义。
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// 可选字符串 → JSON 值。
fn json_opt(v: &Option<String>) -> String {
    match v {
        Some(s) => format!("\"{}\"", json_escape(s)),
        None => "null".to_string(),
    }
}

/// u32 数组 → JSON。
fn json_u32_array(v: &[u32]) -> String {
    let items: Vec<String> = v.iter().map(|n| n.to_string()).collect();
    format!("[{}]", items.join(","))
}

/* ============================ 站点辅助 ============================ */

/// 当前 Unix 时间戳（字符串形式）。
///
/// 不引 chrono：只要一个秒数，标准库的 `SystemTime` 就够。
fn now_unix_string() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".to_string())
}

/// 暂存一份待写入的证书。
pub(crate) fn stash_cert(id: &str, cert: &str, key: &str) {
    if let Ok(mut list) = STATE.pending_cert.lock() {
        // 同站点覆盖，避免堆积
        list.retain(|(i, _, _)| i != id);
        list.push((id.to_string(), cert.to_string(), key.to_string()));
    }
}

/// 取出并移除某站点的待写证书。
pub(crate) fn take_pending_cert(id: &str) -> Option<(String, String)> {
    let mut list = STATE.pending_cert.lock().ok()?;
    let idx = list.iter().position(|(i, _, _)| i == id)?;
    let (_, c, k) = list.remove(idx);
    Some((c, k))
}

/* ============================ base64（配置内容传输） ============================ */

/// 标准 base64 编码（带 padding）。
fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(T[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 标准 base64 解码。
///
/// 目前只有单元测试在用（配置内容改走 settings 通道后不再需要解码），
/// 保留它是为了将来宿主支持动作请求体时能直接用。
#[cfg(test)]
fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut table = [255u8; 256];
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for (i, c) in T.iter().enumerate() {
        table[*c as usize] = i as u8;
    }
    let bytes: Vec<u8> = s
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .take_while(|b| *b != b'=')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for b in bytes {
        let v = table[b as usize];
        if v == 255 {
            return None;
        }
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/* ============================ 动作分发 ============================ */

/// 把动作 id 拆成 `(名称, 参数)`。
///
/// 宿主的动作 id 是**精确匹配**，所以插件页面基本只传固定 id。
/// 但保留这个函数，方便将来宿主支持前缀匹配时扩展。
fn split_action(id: &str) -> (&str, Option<&str>) {
    match id.split_once(':') {
        Some((name, arg)) => (name, Some(arg)),
        None => (id, None),
    }
}

/// 从设置里取日志读取参数（文件名 + 行数）。
fn log_params_from_settings() -> (&'static str, usize) {
    let file = match get_setting("__log_file").as_deref() {
        Some("access") => "access.log",
        _ => "error.log",
    };
    let lines = get_setting("__log_lines")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|n| *n > 0 && *n <= 5000)
        .unwrap_or(500);
    (file, lines)
}

/// 保存一个布尔选项。
///
/// 走插件的 `set_setting`（宿主侧是**合并**写入，只动这一个键），
/// 不会影响另一个开关。
fn set_opt_impl(key: &str, on: bool) -> Outcome {
    let name = match key {
        "auto_start" => "auto_start",
        "stop_with_panel" => "stop_with_panel",
        _ => return Outcome::err(Code::InvalidArg, "未知的选项"),
    };
    if !set_setting(name, if on { "1" } else { "0" }) {
        return Outcome::err(Code::Internal, "保存设置失败");
    }
    log(
        "info",
        &format!(
            "{}已{}",
            if name == "auto_start" {
                "开机自动启动"
            } else {
                "随面板退出停止"
            },
            if on { "开启" } else { "关闭" }
        ),
    );
    Outcome::ok_owned(format!("{{\"ok\":true,\"{name}\":{on}}}"))
}

/// 统一入口：执行一个动作。
fn dispatch_action(id: &str) -> Outcome {
    let (name, _arg) = split_action(id);
    match name {
        /* ---- 安装 / 卸载 ---- */
        //
        // 安装不再自己去插件目录找 zip，而是弹窗让用户挑：
        // 这样用户清楚知道装的是哪个包，也能装到别处的包。
        "install" => begin_pick_package(PendingAction::Install),
        "reinstall" => begin_pick_package(PendingAction::Reinstall),
        // 卸载是不可逆操作（删配置和日志），走确认弹窗
        "uninstall" => {
            if !is_installed() {
                return Outcome::err(Code::NotRunning, "Nginx 尚未安装");
            }
            begin_confirm(
                PendingAction::ConfirmUninstall,
                "卸载 Nginx",
                "将停止 Nginx 并删除整个 runtime/ 目录。\n\n配置文件和运行日志都会丢失，这个操作不可撤销。",
                "卸载",
            )
        }

        /* ---- 环境检测 ---- */
        "check" => {
            let installed = is_installed();
            let pids = nginx_pids();
            let port = listen_port();
            let pkg = find_package().is_some();
            let msg = format!(
                "安装={} 运行={} 进程={:?} 端口={} 监听={} 安装包={}",
                if installed { "是" } else { "否" },
                if pids.is_empty() { "否" } else { "是" },
                pids,
                port,
                if port_listening(port) { "是" } else { "否" },
                if pkg { "有" } else { "无" },
            );
            log("info", &msg);
            Outcome::ok_owned(msg)
        }

        /* ---- 插件页数据接口（返回 JSON） ---- */
        "info" => Outcome::ok_owned(info_json()),

        "read_config" => match read_config_text() {
            Ok(text) => {
                // 返回 JSON：内容用 base64，避免换行/引号破坏 JSON
                let enc = b64_encode(text.as_bytes());
                let path = config_path()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                Outcome::ok_owned(format!(
                    "{{\"ok\":true,\"path\":\"{}\",\"content\":\"{}\"}}",
                    json_escape(&path),
                    enc
                ))
            }
            Err(e) => Outcome::ok_owned(format!(
                "{{\"ok\":false,\"error\":\"{}\"}}",
                json_escape(&e)
            )),
        },

        "save_config" => {
            // 宿主不接受动作请求体，所以配置内容走「设置」通道：
            //   插件页先 POST /api/plugins/nginx/settings 把内容写进 `__conf`，
            //   再调本动作，这里从设置里取出来落盘。
            let Some(raw) = get_setting("__conf") else {
                return Outcome::ok_owned(
                    "{\"ok\":false,\"error\":\"没有待保存的配置内容\"}".to_string(),
                );
            };
            if raw.is_empty() {
                return Outcome::ok_owned(
                    "{\"ok\":false,\"error\":\"待保存的配置内容为空\"}".to_string(),
                );
            }
            // 保存前先备份原内容：语法不过就写回去
            let old = read_config_text().ok();
            match write_config_text(&raw) {
                Ok(()) => {
                    // 保存后立刻校验语法
                    let (valid, detail) = match run_nginx(&["-t"]) {
                        Ok((true, _)) => (true, String::new()),
                        Ok((false, msg)) => (false, msg),
                        Err(e) => (false, e),
                    };
                    let _ = set_setting("__conf", "");

                    if !valid {
                        // 校验失败 → 回退到保存前的内容
                        log("warn", &format!("配置校验未通过，已回退: {detail}"));
                        let mut restored = String::new();
                        if let Some(text) = old {
                            if write_config_text(&text).is_ok() {
                                restored = b64_encode(text.as_bytes());
                            }
                        }
                        return Outcome::ok_owned(format!(
                            "{{\"ok\":false,\"error\":\"{}\",\"content\":\"{}\"}}",
                            json_escape(&format!("配置校验未通过，已回退到修改前：{detail}")),
                            restored
                        ));
                    }

                    log("info", "配置文件已保存（原文件备份为 nginx.conf.bak）");
                    // 校验通过 → 如果 Nginx 在跑就重载，让改动立刻生效
                    let reloaded = if nginx_pids().is_empty() {
                        false
                    } else {
                        matches!(run_nginx(&["-s", "reload"]), Ok((true, _)))
                    };
                    Outcome::ok_owned(format!(
                        "{{\"ok\":true,\"valid\":true,\"detail\":\"\",\"reloaded\":{},\"content\":\"{}\"}}",
                        reloaded,
                        b64_encode(raw.as_bytes())
                    ))
                }
                Err(e) => Outcome::ok_owned(format!(
                    "{{\"ok\":false,\"error\":\"{}\"}}",
                    json_escape(&e)
                )),
            }
        }

        // 恢复默认主配置。
        //
        // 用户手改配置改坏了（比如删掉 include vhost 那行导致站点全失效），
        // 用这个一键还原。走「备份 → 写 → 校验 → 失败回退」，
        // 和保存配置同一套保护。
        "reset_config" => {
            if !is_installed() {
                return Outcome::ok_owned(
                    "{\"ok\":false,\"error\":\"Nginx 尚未安装\"}".to_string(),
                );
            }
            let old = read_config_text().ok();
            let port = listen_port();
            if let Err(e) = apply_default_config(port) {
                return Outcome::ok_owned(format!(
                    "{{\"ok\":false,\"error\":\"{}\"}}",
                    json_escape(&e)
                ));
            }
            // 站点目录一并补齐（用户可能把 vhost 目录也删了）
            let _ = sites::ensure_dirs();

            let (valid, detail) = match run_nginx(&["-t"]) {
                Ok((true, _)) => (true, String::new()),
                Ok((false, msg)) => (false, msg),
                Err(e) => (false, e),
            };

            if !valid {
                // 理论上默认配置一定合法；真出问题就退回原文件
                log("warn", &format!("默认配置校验失败，已回退: {detail}"));
                if let Some(text) = old {
                    let _ = write_config_text(&text);
                }
                return Outcome::ok_owned(format!(
                    "{{\"ok\":false,\"error\":\"{}\"}}",
                    json_escape(&format!("默认配置校验未通过，已回退：{detail}"))
                ));
            }

            let reloaded = if nginx_pids().is_empty() {
                false
            } else {
                matches!(run_nginx(&["-s", "reload"]), Ok((true, _)))
            };
            log("info", "主配置已恢复默认");
            Outcome::ok_owned(format!(
                "{{\"ok\":true,\"valid\":true,\"reloaded\":{},\"content\":\"{}\"}}",
                reloaded,
                b64_encode(default_main_conf(port).as_bytes())
            ))
        }

        "test_config" => {
            if !is_installed() {
                return Outcome::ok_owned(
                    "{\"ok\":false,\"error\":\"Nginx 尚未安装\"}".to_string(),
                );
            }
            match run_nginx(&["-t"]) {
                Ok((ok, msg)) => {
                    if ok {
                        log("info", "配置校验通过");
                    } else {
                        log("warn", &format!("配置校验未通过: {msg}"));
                    }
                    Outcome::ok_owned(format!(
                        "{{\"ok\":{},\"detail\":\"{}\"}}",
                        ok,
                        json_escape(&msg)
                    ))
                }
                Err(e) => Outcome::ok_owned(format!(
                    "{{\"ok\":false,\"error\":\"{}\"}}",
                    json_escape(&e)
                )),
            }
        }

        "read_log" => {
            let (file, lines) = log_params_from_settings();
            match read_log_tail(file, lines) {
                Ok(text) => Outcome::ok_owned(format!(
                    "{{\"ok\":true,\"file\":\"{}\",\"lines\":{},\"content\":\"{}\"}}",
                    json_escape(file),
                    text.lines().count(),
                    json_escape(&text)
                )),
                Err(e) => Outcome::ok_owned(format!(
                    "{{\"ok\":false,\"file\":\"{}\",\"error\":\"{}\"}}",
                    json_escape(file),
                    json_escape(&e)
                )),
            }
        }

        "clear_log" => {
            let Some(dir) = logs_dir() else {
                return Outcome::err(Code::Internal, "无法确定日志目录");
            };
            let mut cleared = 0;
            for name in ["error.log", "access.log"] {
                let p = dir.join(name);
                if p.is_file() && std::fs::write(&p, b"").is_ok() {
                    cleared += 1;
                }
            }
            log("info", &format!("已清空 {cleared} 个日志文件"));
            Outcome::ok_owned(format!("{{\"ok\":true,\"cleared\":{cleared}}}"))
        }

        /* ---- 站点管理 ---- */
        //
        // 数据通道的限制：宿主动作接口没有请求体，所以参数一律走
        // 「设置」中转（`__site` / `__site_id` / `__enabled` / `__cert` …）。
        // 页面先 POST settings，再调动作，插件从设置里取。
        "sites_list" => sites::action_list(),
        "sites_get" => sites::action_get(),
        "sites_save" => sites::action_save(),
        "sites_delete" => sites::action_delete(),
        "sites_toggle" => sites::action_toggle(),
        "sites_cert" => sites::action_cert(),
        "sites_init" => sites::action_init(),
        "sites_read_file" => sites::action_read_file(),

        // 生命周期钩子：面板停用插件前调用。
        //
        // Nginx 在跑就先停掉 —— 停用插件会让面板卸载 nginx.dll，
        // 而 nginx.exe 是插件拉起的子进程，不停掉会一直占着端口。
        //
        // 注意这里**不返回拒绝**：停用 Nginx 插件本来就意味着
        // 「不要这个 Web 服务了」，拦住它没有意义。
        "before_disable" => {
            let pids = nginx_pids();
            if pids.is_empty() {
                return Outcome::ok_msg("Nginx 未在运行，无需停止");
            }
            log("info", "停用插件前先停止 Nginx");
            let o = do_stop();
            if o.code == Code::Ok as i32 {
                Outcome::ok_msg("已停止 Nginx")
            } else {
                // 停不掉也放行：拒绝停用会让用户卡在「想禁用但禁用不了」，
                // 比留个残留进程更糟
                Outcome::ok_msg("Nginx 停止失败，但仍继续停用插件")
            }
        }

        // 生命周期钩子：面板启用插件前调用。
        //
        // 首次启用时插件还没加载，面板根本调不到这里（DLL 不在内存里）。
        // 只有「已加载状态下重复启用」才会走到。这里什么都不做 ——
        // 启用插件不该顺手把 Nginx 拉起来，那是「自动启动」开关的职责。
        "before_enable" => Outcome::ok_msg("Nginx 插件已就绪"),

        // 保存一个开关（自动启动 / 随面板退出）。
        //
        // 参数走 `__opt` / `__val`：页面先 POST /settings 写入这两个键，
        // 再调本动作。面板侧 save_settings 是合并语义，所以写这两个
        // 临时键不会冲掉另一个开关的真实值。
        "set_opt" => {
            let key = get_setting("__opt").unwrap_or_default();
            let on = get_setting("__val").as_deref() == Some("1");
            set_opt_impl(&key, on)
        }

        other => {
            log("warn", &format!("未知动作: {other}"));
            Outcome::err(Code::Unsupported, "未知动作")
        }
    }
}

/* ============================ ABI 回调 ============================ */

/// 初始化。
unsafe extern "C" fn nginx_init(host: *const HostApi) -> Outcome {
    if host.is_null() {
        return Outcome::err(Code::InvalidArg, "宿主传入了空指针");
    }
    let _ = STATE.host.set(unsafe { *host });

    // 缓存插件目录
    if let Some(d) = plugin_dir() {
        let _ = STATE.plugin_dir.set(d);
    }
    STATE.ready.store(true, Ordering::SeqCst);

    let installed = is_installed();
    let port = listen_port();
    log(
        "info",
        &format!(
            "Nginx 插件已初始化（版本 {PLUGIN_VERSION}，已安装={}，端口={port}）",
            if installed { "是" } else { "否" }
        ),
    );

    // 按用户设置决定是否自动拉起。
    //
    // 默认不自动启动 —— 面板重启不该悄悄把 Web 服务拉起来。
    // 只有用户在「Nginx 管理」里显式开了开关才这么做。
    if installed && opt_on("auto_start") && nginx_pids().is_empty() {
        log("info", "已开启自动启动，正在拉起 Nginx");
        let o = do_start();
        if o.code == Code::Ok as i32 {
            log("info", "自动启动成功");
        } else {
            let msg = unsafe { o.message.as_str() }.unwrap_or("未知原因");
            log("warn", &format!("自动启动失败: {msg}"));
        }
    }

    Outcome::ok()
}

/// 启动。
unsafe extern "C" fn nginx_start() -> Outcome {
    do_start()
}

/// 停止。
unsafe extern "C" fn nginx_stop() -> Outcome {
    do_stop()
}

/// 重启。
unsafe extern "C" fn nginx_restart() -> Outcome {
    log("info", "重启 Nginx");
    let stop = do_stop();
    // 没在运行时停止会返回 NotRunning，这不算失败
    if !stop.is_ok() && stop.code != Code::NotRunning as i32 {
        return stop;
    }
    std::thread::sleep(Duration::from_millis(500));
    do_start()
}

/// 重载配置。
unsafe extern "C" fn nginx_reload() -> Outcome {
    if !is_installed() {
        return Outcome::err(Code::NotFound, "Nginx 尚未安装");
    }
    if nginx_pids().is_empty() {
        return Outcome::err(Code::NotRunning, "Nginx 未在运行，无法重载");
    }
    // 先校验，避免用坏配置把服务搞挂
    match run_nginx(&["-t"]) {
        Ok((false, msg)) => {
            log("warn", &format!("配置有问题，取消重载: {msg}"));
            return Outcome::err_owned(Code::InvalidArg, format!("配置校验未通过: {msg}"));
        }
        Err(e) => return Outcome::err_owned(Code::Internal, e),
        Ok((true, _)) => {}
    }
    match run_nginx(&["-s", "reload"]) {
        Ok((true, _)) => {
            log("info", "配置已重载");
            Outcome::ok_msg("配置已重载")
        }
        Ok((false, msg)) => {
            log("error", &format!("重载失败: {msg}"));
            Outcome::err_owned(Code::Internal, format!("重载失败: {msg}"))
        }
        Err(e) => Outcome::err_owned(Code::Internal, e),
    }
}

/// 状态查询。
unsafe extern "C" fn nginx_status() -> Status {
    let installed = is_installed();
    if !installed {
        return Status {
            running: 0,
            pid: 0,
            port: 0,
            uptime_secs: 0,
            message: Str::from_static("未安装"),
        };
    }
    let pids = nginx_pids();
    let port = listen_port();
    if pids.is_empty() {
        return Status {
            running: 0,
            pid: 0,
            port,
            uptime_secs: 0,
            message: Str::from_static("已停止"),
        };
    }
    let uptime = nginx_uptime_secs(&pids);
    let pid = pids[0];
    let msg = if uptime > 0 {
        format!("运行中 · 端口 {port} · PID {pid} · 已运行 {}", fmt_duration(uptime))
    } else {
        format!("运行中 · 端口 {port} · PID {pid}")
    };
    Status {
        running: 1,
        pid,
        port,
        uptime_secs: uptime,
        message: Str::from_static(Box::leak(msg.into_boxed_str())),
    }
}

/// 把秒数格式化成「1 小时 2 分」这种。
fn fmt_duration(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs} 秒");
    }
    let m = secs / 60;
    if m < 60 {
        return format!("{m} 分 {} 秒", secs % 60);
    }
    let h = m / 60;
    format!("{h} 小时 {} 分", m % 60)
}

/// 自定义动作。
unsafe extern "C" fn nginx_action(action: Str) -> Outcome {
    let Some(id) = (unsafe { action.as_str() }) else {
        return Outcome::err(Code::InvalidArg, "动作名不是合法 UTF-8");
    };
    dispatch_action(id)
}

/// 选择结果回调。
///
/// 用户选完安装包后，宿主通过这里把路径送回来。我们据此继续执行
/// 之前发起的操作（首次安装 / 重装）。
///
/// 这个回调在**宿主的线程**上执行，不是我们的动作线程，所以这里
/// 直接做安装（解压可能耗时几秒）是安全的。
unsafe extern "C" fn nginx_on_dialog_result(request_id: u64, result: i32, path: Str) -> Outcome {
    // 先摘出这次请求的目的，顺便把记录删掉（一次性）
    let purpose = {
        let Ok(mut list) = STATE.pending.lock() else {
            return Outcome::err(Code::Internal, "状态锁失败");
        };
        let idx = list.iter().position(|(id, _)| *id == request_id);
        idx.map(|i| list.remove(i).1)
    };

    let Some(purpose) = purpose else {
        // 不是我们发起的请求（可能是上次运行遗留的），忽略
        log("warn", &format!("收到未知的选择结果 #{request_id}"));
        return Outcome::ok();
    };

    let path = unsafe { path.as_str() }.unwrap_or("");

    match DialogResult::from_i32(result) {
        Some(DialogResult::Picked) => {
            match purpose {
                // —— 安装类：path 是 zip 路径 ——
                PendingAction::Install | PendingAction::Reinstall => {
                    if path.trim().is_empty() {
                        log("warn", "选择结果为空路径");
                        return Outcome::err(Code::InvalidArg, "没有选择安装包");
                    }
                    log("info", &format!("已选择安装包：{path}"));
                    let pkg = PathBuf::from(path);
                    if purpose == PendingAction::Reinstall {
                        let _ = do_uninstall();
                    }
                    do_install(&pkg)
                }

                // —— 确认类：path 是被点击按钮的序号 ——
                //
                // 约定：**最后一个按钮是确认**，其余都算取消。
                // begin_confirm 里按钮拼的是「取消|卸载」，所以
                // 确认的序号是 1（buttons.len() - 1）。
                PendingAction::ConfirmUninstall => {
                    if path.trim() != "1" {
                        log("info", &format!("用户取消了卸载（点了按钮 {path}）"));
                        return Outcome::err(Code::Cancelled, "已取消卸载");
                    }
                    log("info", "用户确认卸载");
                    do_uninstall()
                }
            }
        }
        Some(DialogResult::Cancelled) => {
            log("info", "用户取消了操作");
            Outcome::err(Code::Cancelled, "已取消")
        }
        Some(DialogResult::Timeout) => {
            log("warn", "等待用户操作超时");
            Outcome::err(Code::Cancelled, "操作超时，请重新发起")
        }
        None => Outcome::ok(),
    }
}

/// 释放资源。
unsafe extern "C" fn nginx_shutdown() {
    log("info", "Nginx 插件正在卸载");

    // 按用户设置决定要不要把 Nginx 一起停掉。
    //
    // 默认**不停** —— 面板退出不该把用户的 Web 服务一起关掉，
    // 否则面板一崩，站点全挂。用户想要「一起停」的语义才停。
    if opt_on("stop_with_panel") && !nginx_pids().is_empty() {
        log("info", "已开启随面板退出，正在停止 Nginx");
        let _ = do_stop();
    }

    STATE.ready.store(false, Ordering::SeqCst);
    cleanup_child();
}

/* ============================ vtable ============================ */

/// 插件 vtable。
static VTABLE: PluginVtable = PluginVtable {
    id: Str::from_static(PLUGIN_ID),
    version: Str::from_static(PLUGIN_VERSION),
    abi_version: ABI_VERSION,
    capabilities: caps::START
        | caps::STOP
        | caps::RESTART
        | caps::RELOAD
        | caps::STATUS
        | caps::ACTION,
    init: Some(nginx_init),
    start: Some(nginx_start),
    stop: Some(nginx_stop),
    restart: Some(nginx_restart),
    reload: Some(nginx_reload),
    status: Some(nginx_status),
    action: Some(nginx_action),
    on_dialog_result: Some(nginx_on_dialog_result),
    shutdown: Some(nginx_shutdown),
};

/// 入口函数。
#[no_mangle]
pub extern "C" fn cezero_plugin_entry() -> *const PluginVtable {
    &VTABLE as *const _
}

/* ============================ 单元测试 ============================ */

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        for case in [
            "".as_bytes(),
            b"a",
            b"ab",
            b"abc",
            "中文配置 listen 80;".as_bytes(),
        ] {
            let enc = b64_encode(case);
            let dec = b64_decode(&enc).expect("解码失败");
            assert_eq!(dec, case, "往返不一致: {case:?} → {enc}");
        }
    }

    #[test]
    fn base64_known_vectors() {
        assert_eq!(b64_encode(b"a"), "YQ==");
        assert_eq!(b64_encode(b"ab"), "YWI=");
        assert_eq!(b64_encode(b"abc"), "YWJj");
        assert_eq!(b64_decode("YWJj").unwrap(), b"abc");
    }

    #[test]
    fn split_action_works() {
        assert_eq!(split_action("start"), ("start", None));
        assert_eq!(split_action("save_config:YWJj"), ("save_config", Some("YWJj")));
        // 参数里还有冒号时只按第一个拆
        assert_eq!(
            split_action("read_log:error:100"),
            ("read_log", Some("error:100"))
        );
    }

    #[test]
    fn json_escape_handles_specials() {
        assert_eq!(json_escape("a\"b"), "a\\\"b");
        assert_eq!(json_escape("a\\b"), "a\\\\b");
        assert_eq!(json_escape("a\nb"), "a\\nb");
        assert_eq!(json_escape("中文"), "中文");
    }

    #[test]
    fn json_opt_works() {
        assert_eq!(json_opt(&None), "null");
        assert_eq!(json_opt(&Some("x".into())), "\"x\"");
    }

    #[test]
    fn duration_format() {
        assert_eq!(fmt_duration(5), "5 秒");
        assert_eq!(fmt_duration(65), "1 分 5 秒");
        assert_eq!(fmt_duration(3700), "1 小时 1 分");
    }

    #[test]
    fn pids_parse_from_tasklist_csv() {
        // 模拟 tasklist 输出
        let sample = "\"nginx.exe\",\"1234\",\"Console\",\"1\",\"12,345 K\"\r\n\
\"nginx.exe\",\"5678\",\"Console\",\"1\",\"9,876 K\"\r\n";
        let mut pids = Vec::new();
        for line in sample.lines() {
            let line = line.trim();
            if !line.starts_with('"') {
                continue;
            }
            let mut parts = line.split("\",\"");
            let _name = parts.next();
            if let Some(pid) = parts.next().and_then(|p| p.trim_matches('"').parse::<u32>().ok()) {
                pids.push(pid);
            }
        }
        assert_eq!(pids, vec![1234, 5678]);
    }

    #[test]
    fn decode_text_strips_bom() {
        let with_bom = b"\xEF\xBB\xBFhello";
        assert_eq!(decode_text(with_bom), "hello");
    }

    #[test]
    fn decode_text_plain_utf8() {
        assert_eq!(decode_text("中文".as_bytes()), "中文");
    }

    /// listen 指令解析：从配置文本里取端口。
    fn parse_port_from(text: &str) -> u16 {
        for line in text.lines() {
            let l = line.trim();
            if l.starts_with('#') {
                continue;
            }
            let Some(rest) = l.strip_prefix("listen") else { continue };
            let rest = rest.trim_start();
            if rest.is_empty() || !rest.contains(';') {
                continue;
            }
            let token = rest.split(';').next().unwrap_or("").split_whitespace().next().unwrap_or("");
            if token.is_empty() {
                continue;
            }
            let port_str = token.rsplit(':').next().unwrap_or(token);
            if let Ok(p) = port_str.parse::<u16>() {
                if p > 0 {
                    return p;
                }
            }
        }
        80
    }

    #[test]
    fn parses_listen_port() {
        // 标准写法
        assert_eq!(parse_port_from("listen       8080;"), 8080);
        // 带 IP
        assert_eq!(parse_port_from("listen       127.0.0.1:9000;"), 9000);
        // 带 default_server
        assert_eq!(parse_port_from("listen       8080 default_server;"), 8080);
        // IPv6
        assert_eq!(parse_port_from("listen       [::]:8080;"), 8080);
        // 注释要跳过
        assert_eq!(parse_port_from("# listen 9999;\nlisten 7000;"), 7000);
        // 没有 listen → 默认 80
        assert_eq!(parse_port_from("server { server_name localhost; }"), 80);
    }
}
