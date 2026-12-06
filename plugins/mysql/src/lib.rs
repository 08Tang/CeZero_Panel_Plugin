//! 辞零面版 · MySQL 插件
//!
//! 便携版 MySQL 的安装、初始化、启停与账号管理。
//!
//! # 设计要点
//!
//! **不写系统服务。** 全部通过直接拉起 `mysqld.exe` 实现，
//! 数据目录在插件自己的 `runtime/` 里。用户删掉插件目录就等于
//! 彻底卸载，不留残留。
//!
//! **安装 = 解压 + 初始化两步。** 解压只是把 zip 铺开，
//! `initialize` 才真正执行 `mysqld --initialize-insecure`（或
//! `--initialize`）生成数据目录。分开做是因为初始化很慢（几十秒），
//! 而且失败时用户能清楚看到卡在哪一步。
//!
//! **初始密码。** MySQL 8.4 用 `--initialize` 会生成随机 root 密码，
//! 写在数据目录的 `*.err` 日志里。我们读出来加密保存，用户随时能看。
//!
//! # 目录布局
//!
//! ```text
//! plugins/mysql/
//! ├── mysql.dll
//! ├── plugin.toml
//! ├── runtime/               ← 插件自己管，卸载时按用户选择删
//! │   ├── base/             ← 解压出来的 MySQL（bin/mysqld.exe 等）
//! │   ├── data/             ← 数据目录
//! │   ├── my.ini            ← 配置（端口、basedir、datadir）
//! │   └── logs/
//! └── ui/
//! ```

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use cezero_plugin_abi::{Code, HostApi, Outcome, PluginVtable, Status, Str};

mod ini;
mod password;
mod proc;
mod zip;

/* ============================ 常量 ============================ */

/// 默认端口。
const DEFAULT_PORT: u16 = 3306;

/// 支持的最低/最高版本（主版本号）。
///
/// 目前只适配 8.4。以后要支持 5.7 / 8.0 时在这里放宽，
/// 并在 `version::profile()` 里加对应的配置差异。
const SUPPORTED_MAJOR: &str = "8.4";

/// 插件作者，显示在概览的信息格里。
///
/// 和 `plugin.toml` 的 `author` 保持一致。插件运行时读不到自己的
/// manifest，所以这里硬编码一份 —— 改作者名记得两边都改。
const AUTHOR: &str = "TKexig";

/* ============================ 全局状态 ============================ */

struct State {
    host: OnceLock<HostApi>,
    /// mysqld 进程 pid（0 = 未运行）
    pid: AtomicU32,
    /// 是否已初始化数据目录
    initialized: AtomicBool,
    /// 启动时刻（用于算运行时长；0 = 未记录）
    started_at: Mutex<Option<std::time::Instant>>,
}

static STATE: State = State {
    host: OnceLock::new(),
    pid: AtomicU32::new(0),
    initialized: AtomicBool::new(false),
    started_at: Mutex::new(None),
};

fn host() -> Option<&'static HostApi> {
    STATE.host.get()
}

/* ============================ 路径 ============================ */

/// 插件根目录（`plugins/mysql/`）。
fn plugin_root() -> Option<PathBuf> {
    let h = host()?;
    let f = h.plugin_dir?;
    let mut buf = vec![0u8; 2048];
    let n = unsafe { f(h.ctx, buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    String::from_utf8(buf).ok().map(PathBuf::from)
}

/// 运行时根目录（`plugins/mysql/runtime/`）。
fn runtime_dir() -> Option<PathBuf> {
    plugin_root().map(|p| p.join("runtime"))
}

/// 解压出来的 MySQL 根（`runtime/base/`）。
fn base_dir() -> Option<PathBuf> {
    runtime_dir().map(|p| p.join("base"))
}

/// 数据目录（`runtime/data/`）。
fn data_dir() -> Option<PathBuf> {
    runtime_dir().map(|p| p.join("data"))
}

/// 配置文件（`runtime/my.ini`）。
fn ini_path() -> Option<PathBuf> {
    runtime_dir().map(|p| p.join("my.ini"))
}

/// 日志目录（`runtime/logs/`）。
fn logs_dir() -> Option<PathBuf> {
    runtime_dir().map(|p| p.join("logs"))
}

/// mysqld 可执行文件。
fn mysqld_exe() -> Option<PathBuf> {
    base_dir().map(|p| p.join("bin").join(if cfg!(windows) {
        "mysqld.exe"
    } else {
        "mysqld"
    }))
}

/// mysql 客户端可执行文件。
fn mysql_exe() -> Option<PathBuf> {
    base_dir().map(|p| p.join("bin").join(if cfg!(windows) {
        "mysql.exe"
    } else {
        "mysql"
    }))
}

/* ============================ 设置读写 ============================ */

/// 读设置。
fn get_setting(key: &str) -> Option<String> {
    let h = host()?;
    let f = h.get_setting?;
    let mut buf = vec![0u8; 4096];
    let n = unsafe { f(h.ctx, Str::new(key), buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    String::from_utf8(buf).ok()
}

/// 写设置。
fn set_setting(key: &str, value: &str) -> bool {
    let Some(h) = host() else { return false };
    let Some(f) = h.set_setting else {
        return false;
    };
    unsafe { f(h.ctx, Str::new(key), Str::new(value)) != 0 }
}

/// 读布尔设置。
///
/// **别用 `get_setting(k) == Some("1")` 判断布尔值。**
/// 面板把设置存成 JSON，bool 经 `to_string()` 传给插件时是 `"true"` /
/// `"false"`，不是 `"1"` / `"0"`。只有插件自己 `set_setting` 写的值
/// 才可能是 `"1"`。两种都认。
fn get_bool(key: &str) -> bool {
    match get_setting(key) {
        Some(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        None => false,
    }
}

/// 读端口设置（无效值回落到默认）。
fn get_port() -> u16 {
    get_setting("port")
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|p| *p > 0)
        .unwrap_or(DEFAULT_PORT)
}

/* ============================ 状态查询 ============================ */

/// 是否已解压 MySQL。
fn is_installed() -> bool {
    mysqld_exe().map(|p| p.exists()).unwrap_or(false)
}

/// 数据目录是否已初始化。
///
/// MySQL 初始化后会生成 `mysql/` 子目录（系统库），
/// 用它判断比看 `data/` 是否存在更准 —— 空目录不算初始化完成。
fn is_initialized() -> bool {
    data_dir()
        .map(|d| d.join("mysql").is_dir())
        .unwrap_or(false)
}

/// 当前运行的 mysqld pid（0 = 未运行）。
///
/// 优先看缓存的 pid，其次扫描进程表 —— 用户可能在插件外
/// 手动拉起过 mysqld，那时缓存是空的。
/// 进程存活正结果缓存：`(PID, 记录时间)`。
static ALIVE_CACHE: Mutex<Option<(u32, std::time::Instant)>> = Mutex::new(None);
/// 进程扫描负结果缓存：上次扫描时间（没找到时记录）。
static SCAN_CACHE: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// 「正在跑临时实例」标志。
///
/// 初始化、补建账号、强制改密这些操作都会临时起一个 mysqld，
/// 和真实例同名（都叫 mysqld.exe），靠进程名分不出来。
///
/// 临时实例活着的时候，`running_pid` 扫到的可能是它 —— 页面就会显示
/// 「运行中」，用户以为能改密，实际服务没起来；概览页同时显示「已停止」，
/// 两个页面打架。
///
/// 所以临时实例运行期间把它置 true，`running_pid` 直接返回 0
/// （对用户来说服务确实没起来）。结束后置回 false。
static TEMP_INSTANCE: AtomicBool = AtomicBool::new(false);

/// 标记临时实例开始 / 结束。
fn set_temp_instance(on: bool) {
    TEMP_INSTANCE.store(on, Ordering::SeqCst);
}

/// 等某个 pid 从进程表里消失，最多等 `timeout_ms`。返回是否已消失。
///
/// `proc::kill()` 只是发终止信号，进程真正退出、以及 `tasklist` 不再
/// 列出它，还要一小会儿（实测 mysqld 约 1.5 秒）。临时实例用完之后
/// 必须等它彻底消失，否则紧接着的状态查询会把它当成主实例。
fn wait_gone(pid: u32, timeout_ms: u64) -> bool {
    if pid == 0 {
        return true;
    }
    let mut waited = 0u64;
    while waited < timeout_ms {
        if !proc::alive(pid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        waited += 200;
    }
    !proc::alive(pid)
}

/// 找正在运行的 mysqld 进程 PID。
///
/// # 性能
///
/// 判断进程存活要跑 `tasklist`，单次 **250~350ms**。概览页每 10 秒
/// 问一次状态，如果每次都扫，页面会明显卡顿（实测 info 从 1ms
/// 涨到 263ms）。
///
/// 所以三级处理：
///
/// 1. `ALIVE_CACHE` —— 2 秒内查过且结论是「活着」，直接返回。
///    这是最常走的路径，开销 <1ms。
/// 2. `STATE.pid` —— 已知 PID 且进程活着。
/// 3. 真去扫 `tasklist`，结果（含「没找到」）缓存起来。
///
/// 2 秒的缓存意味着 mysqld 崩了最多 2 秒才被发现。对 10 秒轮询的
/// 概览页完全够用，用户不会察觉。
fn running_pid() -> u32 {
    const ALIVE_TTL: std::time::Duration = std::time::Duration::from_secs(2);
    const NEGATIVE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

    // 临时实例在跑：对用户来说服务没起来，直接当未运行。
    // 否则会扫到那个临时 mysqld，页面显示「运行中」而实际连不上。
    if TEMP_INSTANCE.load(Ordering::SeqCst) {
        return 0;
    }

    // 1. 2 秒内确认过活着，直接返回
    if let Ok(g) = ALIVE_CACHE.lock() {
        if let Some((pid, at)) = *g {
            if at.elapsed() < ALIVE_TTL {
                return pid;
            }
        }
    }

    // 2. 已知 PID，验证一下还活着
    let cached = STATE.pid.load(Ordering::SeqCst);
    if cached != 0 && proc::alive(cached) {
        if let Ok(mut g) = ALIVE_CACHE.lock() {
            *g = Some((cached, std::time::Instant::now()));
        }
        return cached;
    }

    // 3. 刚扫过且没找到，短期内不再扫
    if let Ok(g) = SCAN_CACHE.lock() {
        if let Some(at) = *g {
            if at.elapsed() < NEGATIVE_TTL {
                return 0;
            }
        }
    }

    let pids = proc::find_by_name("mysqld");
    if let Some(&p) = pids.first() {
        STATE.pid.store(p, Ordering::SeqCst);
        if let Ok(mut g) = ALIVE_CACHE.lock() {
            *g = Some((p, std::time::Instant::now()));
        }
        if let Ok(mut g) = SCAN_CACHE.lock() {
            *g = None;
        }
        return p;
    }
    STATE.pid.store(0, Ordering::SeqCst);
    if let Ok(mut g) = ALIVE_CACHE.lock() {
        *g = None;
    }
    if let Ok(mut g) = SCAN_CACHE.lock() {
        *g = Some(std::time::Instant::now());
    }
    0
}

/// 清掉进程缓存。
///
/// 启动、停止之后调用 —— 状态刚变，不该让用户等 2 秒缓存过期
/// 才看到新状态。
fn invalidate_pid_cache() {
    STATE.pid.store(0, Ordering::SeqCst);
    match ALIVE_CACHE.lock() {
        Ok(mut g) => *g = None,
        Err(p) => *p.into_inner() = None,
    }
    match SCAN_CACHE.lock() {
        Ok(mut g) => *g = None,
        Err(p) => *p.into_inner() = None,
    }
}

fn is_running() -> bool {
    running_pid() != 0
}

/* ============================ 版本 ============================ */

/// 从解压出来的目录读 MySQL 版本。
///
/// 优先跑 `mysqld --version`（最准），失败则回落到目录名 / 设置里记的值。
fn detect_version() -> Option<String> {
    if let Some(v) = get_setting("installed_version") {
        let t = v.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    let exe = mysqld_exe()?;
    if !exe.exists() {
        return None;
    }
    let out = proc::run_capture(&exe, &["--version"], 5000)?;
    // 输出形如：mysqld  Ver 8.4.13 for Win64 on x86_64 (MySQL Community Server - GPL)
    parse_version(&out)
}

/// 从 `mysqld --version` 的输出里提取版本号。
fn parse_version(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let t = token.trim();
        // 形如 8.4.13 或 8.4.13.1
        if t.starts_with(|c: char| c.is_ascii_digit()) && t.contains('.') {
            let core = t.trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.');
            let parts: Vec<&str> = core.split('.').collect();
            if parts.len() >= 2 && parts.iter().all(|p| p.parse::<u32>().is_ok()) {
                return Some(core.to_string());
            }
        }
    }
    None
}

/// 取版本号的主次版本，如 `8.4.13.1` → `8.4`。
fn major_of(version: &str) -> String {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() >= 2 {
        format!("{}.{}", parts[0], parts[1])
    } else {
        version.to_string()
    }
}

/// 管理器版本判定：`auto` 时按实际版本归类。
///
/// 返回值形如 `"8.4"`，用于选择配置模板。
fn manager_version() -> String {
    let chosen = get_setting("manager_version").unwrap_or_else(|| "auto".into());
    let chosen = chosen.trim().to_string();
    if chosen != "auto" && !chosen.is_empty() {
        return chosen;
    }
    match detect_version() {
        Some(v) => major_of(&v),
        None => SUPPORTED_MAJOR.to_string(),
    }
}

/// 安装前的版本适配检查。
///
/// 「自动」模式下按压缩包里的版本号判定该用哪套配置模板。判不出来
/// （包不是 8.4.x）就**不允许安装** —— 用错的模板写出来的 `my.ini`
/// 会让 mysqld 直接拒绝启动，装了也是白装，不如当场拦住。
///
/// 想强行装的话，用户可以在「管理器版本」里手动选一个固定版本，
/// 那表示「我知道自己在干什么」。
fn check_install_compatible(zip: &Path) -> Result<(), String> {
    let choice = get_setting("manager_version").unwrap_or_else(|| "auto".into());
    let choice = choice.trim().to_string();

    // 手动指定了固定版本 → 放行，由用户自己承担后果
    if !choice.is_empty() && choice != "auto" {
        return Ok(());
    }

    let ver = match zip::peek_version(zip) {
        Some(v) => v,
        None => {
            return Err(
                "无法识别压缩包里的 MySQL 版本，请在「管理器版本」里手动选择".to_string(),
            )
        }
    };
    let major = major_of(&ver);
    if major != SUPPORTED_MAJOR {
        return Err(format!(
            "自动模式找不到适配的版本：压缩包是 MySQL {major}，当前只适配 {SUPPORTED_MAJOR}。\
             请在「管理器版本」里手动选择一个固定版本后再安装。"
        ));
    }
    Ok(())
}

/* ============================ 日志 ============================ */

/// 写一条插件日志。
///
/// ABI 不导出独立的 `log` 函数 —— 日志走宿主回调。
/// 宿主没提供回调时静默丢弃（调试期可以改成写文件）。
fn logger(level: &str, msg: &str) {
    let Some(h) = host() else { return };
    let Some(f) = h.log else { return };
    unsafe {
        f(h.ctx, Str::new(level), Str::new(msg));
    }
}

/* ============================ 配置写入 ============================ */

/// 生成 `my.ini`。
///
/// 不同版本的配置项不同，这里按管理器版本分支。
/// 8.4 是目前唯一支持的版本，配置项见 `ini::build_ini`。
fn write_ini() -> Result<(), String> {
    let base = base_dir().ok_or("无法定位插件目录")?;
    let data = data_dir().ok_or("无法定位插件目录")?;
    let path = ini_path().ok_or("无法定位插件目录")?;
    let logs = logs_dir().ok_or("无法定位插件目录")?;

    std::fs::create_dir_all(&logs).map_err(|e| format!("创建日志目录失败: {e}"))?;

    let port = get_port();
    let ver = manager_version();
    let content = ini::build_ini(&base, &data, &logs, port, &ver);
    std::fs::write(&path, content).map_err(|e| format!("写入 my.ini 失败: {e}"))?;
    logger("info", &format!("已写入配置 {} (端口 {port})", path.display()));
    Ok(())
}

/* ============================ 初始化 ============================ */

/// 初始化数据目录。
///
/// MySQL 8.4 的 `--initialize` 会生成一个随机 root 密码，写在
/// 数据目录里的 `*.err` 日志中，形如：
///
/// ```text
/// [Note] A temporary password is generated for root@localhost: xY9!kLm2#pQw
/// ```
///
/// 我们用 `--initialize` 而不是 `--initialize-insecure`，
/// 因为随机密码更安全；读出来加密保存后交给用户。
fn do_initialize() -> Outcome {
    if !is_installed() {
        return Outcome::err(Code::NotInitialized, "MySQL 尚未安装，请先安装");
    }
    if is_initialized() {
        return Outcome::err(Code::AlreadyRunning, "数据目录已初始化，无需重复操作");
    }
    if is_running() {
        return Outcome::err(Code::AlreadyRunning, "MySQL 正在运行，请先停止");
    }

    let data = match data_dir() {
        Some(d) => d,
        None => return Outcome::err(Code::Internal, "无法定位插件目录"),
    };
    // 初始化要求 data 目录为空（不存在也可以）
    if data.exists() {
        if let Ok(mut it) = std::fs::read_dir(&data) {
            if it.next().is_some() {
                return Outcome::err(
                    Code::InvalidArg,
                    "数据目录非空。请先清空 runtime/data 再初始化",
                );
            }
        }
    }
    std::fs::create_dir_all(&data).ok();

    if let Err(e) = write_ini() {
        return Outcome::err_owned(Code::Internal, e);
    }

    let exe = match mysqld_exe() {
        Some(p) => p,
        None => return Outcome::err(Code::Internal, "无法定位 mysqld"),
    };
    let ini = match ini_path() {
        Some(p) => p,
        None => return Outcome::err(Code::Internal, "无法定位 my.ini"),
    };

    logger("info", "开始初始化数据目录（可能需要几十秒）…");
    let ini_arg = format!("--defaults-file={}", ini.display());
    let arg_refs = [ini_arg.as_str(), "--initialize"];

    // 初始化很慢，给 3 分钟
    let result = proc::run_capture_status(&exe, &arg_refs, 180_000);
    match result {
        Some((ok, out)) => {
            if !ok {
                logger("error", &format!("初始化失败: {out}"));
                return Outcome::err_owned(Code::Internal, format!("初始化失败: {}", tail(&out, 400)));
            }
        }
        None => {
            return Outcome::err(Code::Internal, "初始化超时或无法启动 mysqld");
        }
    }

    // 从错误日志里找随机密码
    let found = password::extract_temp_password(&data);
    match found {
        Some(pw) => {
            // 加密保存，页面上可以随时「查看」
            if password::store_password(&pw) {
                logger("info", "已读取并加密保存初始 root 密码");
            } else {
                logger("warn", "读取到初始密码但保存失败");
            }
            STATE.initialized.store(true, Ordering::SeqCst);
            set_setting("initialized", "1");

            // 补建 root@127.0.0.1 账号。
            //
            // MySQL 初始化只建 root@localhost。用户从面板或命令行用
            // 127.0.0.1 连接时，如果主机名没被反解成 localhost，
            // 就会匹配不到账号（ERROR 1130）。
            //
            // 这一步是「尽力而为」：失败不影响初始化结果，只记日志。
            ensure_tcp_account(&pw);

            Outcome::ok_msg("初始化完成。初始 root 密码已加密保存，可在「账号」页查看")
        }
        None => {
            logger(
                "warn",
                "初始化完成，但没在错误日志里找到随机密码（可能版本行为不同）",
            );
            STATE.initialized.store(true, Ordering::SeqCst);
            set_setting("initialized", "1");
            Outcome::ok_msg("初始化完成，但未找到随机密码。请尝试用空密码登录或强制改密")
        }
    }
}

/// 尽力补建 `root@127.0.0.1` 账号。
///
/// 启动一个临时实例（skip-networking 关闭，走 TCP），用初始密码登录，
/// 建出 127.0.0.1 的账号副本，然后关掉。
///
/// 为什么要这么做：MySQL 初始化只建 `root@localhost`，而从面板/命令行
/// 用 `127.0.0.1` 连接时主机匹配规则不同，容易报 ERROR 1130。
/// 建一份副本能彻底避免这类问题。
fn ensure_tcp_account(password: &str) {
    let Some(exe) = mysqld_exe() else { return };
    let Some(ini) = ini_path() else { return };
    if !exe.exists() {
        return;
    }

    // 起一个临时实例（正常模式，监听端口但换个端口避免冲突）
    // port 最大 65535，saturating_add 已保证不越界，无需再 min。
    let tmp_port = get_port().saturating_add(1);
    let ini_arg = format!("--defaults-file={}", ini.display());
    let port_arg = format!("--port={tmp_port}");
    let args = [ini_arg.as_str(), "--standalone", port_arg.as_str()];

    logger("info", "正在补建 root@127.0.0.1 账号…");
    // 标记临时实例开始：期间 running_pid 一律返回 0
    set_temp_instance(true);
    let Some(pid) = proc::spawn_background(&exe, &args) else {
        set_temp_instance(false);
        logger("warn", "临时实例启动失败，跳过账号补建");
        return;
    };
    // 等它起来
    if !proc::wait_port(tmp_port, 20_000) {
        set_temp_instance(false);
        logger("warn", "临时实例未在 20 秒内就绪，跳过账号补建");
        proc::kill(pid);
        return;
    }

    // 激活初始密码 + 补建 root@127.0.0.1。
    //
    // 两件事合成一次 SQL：初始密码是 expired 状态，必须先 ALTER 成
    // 同一个密码才能清掉过期标记，否则之后 shutdown / 改密全都会报
    // ERROR 1820。
    let ok = password::activate_initial_password(tmp_port, password);
    proc::kill(pid);
    if !wait_gone(pid, 10_000) {
        proc::kill_force(pid);
        wait_gone(pid, 3_000);
    }

    // 临时实例已经关掉，先解除标记再清缓存 ——
    // 顺序反了的话 running_pid 仍会因标记而返回 0，清缓存也白清。
    //
    // 另外还必须清掉进程缓存，否则 running_pid 可能缓存着这个临时
    // 实例的 PID，接下来用户点「启动」会被误判成「已在运行」。
    set_temp_instance(false);
    // 等进程从进程表里彻底消失再清缓存。
    //
    // kill() 只是发终止信号，mysqld 真正退出（以及 tasklist 不再列出它）
    // 还要一小会儿。这里如果立刻 invalidate，下一次 running_pid 扫描
    // 会扫到这个正在退出的临时实例，把它当成主实例 —— 页面显示
    // 「运行中」，用户以为能改密，实际服务没起来。实测约 1.5 秒。
    wait_gone(pid, 5_000);
    invalidate_pid_cache();

    if ok {
        logger("info", "已补建 root@127.0.0.1 账号");
    } else {
        logger("warn", "账号补建失败（不影响使用 localhost 连接）");
    }
}
/// 取文本末尾若干字符（错误提示用）。
fn tail(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.len() <= n {
        return t.to_string();
    }
    let mut start = t.len() - n;
    while start < t.len() && !t.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &t[start..])
}

/* ============================ 选包 ============================ */

/// 让用户选 MySQL 压缩包。
///
/// 宿主的 `pick_file` 是**异步**的：调用后立即返回请求 ID，
/// 用户选完宿主通过 `on_dialog_result` 回调把路径送回来。
/// 所以这个动作只负责「发起」，结果由回调处理。
fn do_pick_zip() -> Outcome {
    let Some(h) = host() else {
        return Outcome::err(Code::Internal, "宿主未就绪");
    };
    let Some(f) = h.pick_file else {
        return Outcome::err(Code::Unsupported, "宿主不支持文件选择");
    };

    let title = "选择 MySQL 压缩包 (zip)";
    let filter = "MySQL 压缩包|*.zip|所有文件|*.*";
    let id = unsafe { f(h.ctx, Str::new(title), Str::new(filter), 600) };
    if id == 0 {
        return Outcome::err(Code::Internal, "发起文件选择失败");
    }
    logger("info", &format!("已发起文件选择请求 #{id}"));
    Outcome::ok_owned(format!("{id}"))
}

/// 宿主把选择结果送回来时调用。
unsafe extern "C" fn mysql_on_dialog_result(
    request_id: u64,
    result: i32,
    path: Str,
) -> Outcome {
    let picked = path.as_str().unwrap_or("").to_string();
    match result {
        // Picked
        0 => {
            let p = picked.trim().to_string();
            if p.is_empty() {
                return Outcome::err(Code::InvalidArg, "路径为空");
            }
            set_setting("__zip", &p);
            // 每次选完都递增序号。页面靠它判断「这次选择已经有结果了」——
            // 比对比路径可靠：用户重新选同一个文件时路径不变，
            // 只比路径会永远等不到。
            let seq = get_setting("__zip_seq")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0)
                .saturating_add(1);
            set_setting("__zip_seq", &seq.to_string());
            let ver = zip::peek_version(Path::new(&p)).unwrap_or_default();
            logger("info", &format!("请求 #{request_id} 选中 {p} (版本 {ver})"));
            Outcome::ok_owned(p)
        }
        // Cancelled
        1 => {
            logger("info", &format!("请求 #{request_id} 用户取消"));
            Outcome::err(Code::Cancelled, "已取消")
        }
        // Timeout
        2 => {
            logger("warn", &format!("请求 #{request_id} 超时"));
            Outcome::err(Code::Cancelled, "选择超时，请重新操作")
        }
        _ => Outcome::err(Code::InvalidArg, "未知的选择结果"),
    }
}

/* ============================ 安装 ============================ */

/// 安装：从面板选中的 zip 解压到 `runtime/base/`。
///
/// zip 路径由页面通过设置临时键 `__zip` 传进来 —— **只认用户选的**。
///
/// 以前这里会「插件目录里没设置就自动找一个 mysql-*.zip」，看起来很
/// 贴心，实际很坑：用户把包丢进插件目录后，页面会显示一个他没选过的
/// 路径，点安装就装了，完全绕过了「选择安装包」这一步。现在没有显式
/// 路径就直接拒绝，让用户自己去选。
fn do_install() -> Outcome {
    let zip_path = match get_setting("__zip") {
        Some(p) if !p.trim().is_empty() => p.trim().to_string(),
        _ => {
            return Outcome::err(Code::InvalidArg, "请先选择 MySQL 压缩包（zip）");
        }
    };

    let src = PathBuf::from(&zip_path);
    if !src.exists() {
        return Outcome::err_owned(Code::NotFound, format!("压缩包不存在: {zip_path}"));
    }

    let base = match base_dir() {
        Some(b) => b,
        None => return Outcome::err(Code::Internal, "无法定位插件目录"),
    };

    if is_running() {
        return Outcome::err(Code::AlreadyRunning, "MySQL 正在运行，请先停止再安装");
    }

    // 版本适配检查：自动模式判不出适配版本就不让装
    if let Err(msg) = check_install_compatible(&src) {
        return Outcome::err_owned(Code::Unsupported, msg);
    }

    // 已安装则先清掉旧 base（保留 data）
    if base.exists() {
        logger("info", "检测到旧版本，先清理 runtime/base");
        if let Err(e) = std::fs::remove_dir_all(&base) {
            return Outcome::err_owned(Code::Internal, format!("清理旧版本失败: {e}"));
        }
    }
    if let Err(e) = std::fs::create_dir_all(&base) {
        return Outcome::err_owned(Code::Internal, format!("创建目录失败: {e}"));
    }

    logger("info", &format!("开始解压 {}", src.display()));
    match zip::extract(&src, &base) {
        Ok(count) => {
            logger("info", &format!("解压完成，共 {count} 个文件"));
        }
        Err(e) => {
            logger("error", &format!("解压失败: {e}"));
            return Outcome::err_owned(Code::Internal, format!("解压失败: {e}"));
        }
    }

    // 解压后校验 mysqld 是否真的在
    if !is_installed() {
        return Outcome::err(
            Code::Internal,
            "解压完成但没找到 bin/mysqld.exe，请确认压缩包是 MySQL 便携版",
        );
    }

    // 记版本
    if let Some(v) = detect_version() {
        set_setting("installed_version", &v);
        logger("info", &format!("检测到 MySQL 版本 {v}"));
    }

    // 写配置（端口用当前设置）
    if let Err(e) = write_ini() {
        logger("warn", &format!("写配置失败（可稍后重试）: {e}"));
    }

    set_setting("installed", "1");
    let ver = detect_version().unwrap_or_else(|| "未知".into());
    Outcome::ok_owned(format!("MySQL {ver} 已解压到 runtime/base"))
}

/* ============================ 启停 ============================ */

fn do_start() -> Outcome {
    if !is_installed() {
        return Outcome::err(Code::NotInitialized, "MySQL 尚未安装");
    }
    if !is_initialized() {
        return Outcome::err(
            Code::NotInitialized,
            "数据目录未初始化，请先在「安装」页点初始化",
        );
    }
    if is_running() {
        // 光有进程还不够 —— 那个进程可能监听在别的端口（比如补建账号
        // 时起的临时实例用 port+1）。要确认目标端口真的被占用了，
        // 否则会误报「已在运行」而实际上端口没人听。
        if proc::port_listening(get_port()) {
            return Outcome::err(Code::AlreadyRunning, "MySQL 已在运行");
        }
        logger(
            "warn",
            "检测到 mysqld 进程但目标端口未监听，按未运行处理",
        );
    }

    let exe = match mysqld_exe() {
        Some(p) => p,
        None => return Outcome::err(Code::Internal, "无法定位 mysqld"),
    };
    let ini = match ini_path() {
        Some(p) => p,
        None => return Outcome::err(Code::Internal, "无法定位 my.ini"),
    };

    logger("info", "正在启动 mysqld…");
    let ini_arg = format!("--defaults-file={}", ini.display());
    let arg_refs = [ini_arg.as_str(), "--standalone"];

    match proc::spawn_background(&exe, &arg_refs) {
        Some(pid) => {
            STATE.pid.store(pid, Ordering::SeqCst);
            logger("info", &format!("mysqld 已启动，pid={pid}"));
            // 给它一点时间真正监听端口
            proc::wait_port(get_port(), 15_000);
            // 状态刚变，清缓存让下次查询立刻反映（而不是等 2 秒 TTL）
            invalidate_pid_cache();
            mark_started();
            STATE.pid.store(pid, Ordering::SeqCst);
            Outcome::ok_owned(format!("MySQL 已启动（pid {pid}）"))
        }
        None => Outcome::err(Code::Internal, "启动 mysqld 失败，详见日志"),
    }
}

fn do_stop() -> Outcome {
    let pid = running_pid();
    if pid == 0 {
        return Outcome::err(Code::NotRunning, "MySQL 未在运行");
    }
    logger("info", &format!("正在停止 mysqld (pid={pid})…"));

    // 优先用 mysqladmin shutdown 优雅关闭。
    //
    // 为什么不直接 taskkill：面板以 Windows 服务运行时，它拉起的
    // mysqld 继承服务账户权限，普通权限的进程**杀不掉**它
    // （Access is denied）。而 mysqladmin 走 MySQL 协议发关闭命令，
    // 是 mysqld 自己退出，不需要进程权限。
    //
    // 只有 mysqladmin 失败时才退回 taskkill。
    if password::shutdown_via_admin(get_port()) {
        logger("info", "已通过 mysqladmin 关闭");
    } else {
        logger("warn", "mysqladmin 关闭失败，尝试结束进程");
        if !proc::kill(pid) {
            logger("error", "结束进程也被拒绝（可能权限不足）");
        }
    }

    // 等它真正退出。
    //
    // 正常情况下 `SHUTDOWN` 语句 1~3 秒内就退干净了，所以先用
    // `wait_gone` 快速等 8 秒（内部 200ms 一次，比原来的 250ms 密）。
    // 8 秒还没退才认为卡住了，强制结束。
    //
    // 原来这里等 15 秒，加上前面的失败重试，实测停止要 24 秒 ——
    // 面板整个卡住，用户以为死了。
    if !wait_gone(pid, 8_000) {
        logger("warn", "mysqld 未在 8 秒内退出，尝试强制结束");
        proc::kill_force(pid);
        wait_gone(pid, 3_000);
    }

    if proc::alive(pid) {
        STATE.pid.store(0, Ordering::SeqCst);
        return Outcome::err_owned(
            Code::Denied,
            "mysqld 无法停止：面板以服务运行时拉起的进程权限更高。请用管理员身份操作，或在「配置」页查看日志".to_string(),
        );
    }

    STATE.pid.store(0, Ordering::SeqCst);
    // 清缓存，避免下次查询还报「运行中」（2 秒 TTL 内）
    invalidate_pid_cache();
    clear_started();
    Outcome::ok_msg("MySQL 已停止")
}

fn do_restart() -> Outcome {
    if is_running() {
        let r = do_stop();
        if r.code != Code::Ok as i32 {
            return r;
        }
        std::thread::sleep(std::time::Duration::from_millis(600));
    }
    do_start()
}

/* ============================ 端口 / 密码 ============================ */

/// 设置端口：写 my.ini，需要重启生效。
fn do_set_port() -> Outcome {
    let raw = get_setting("__port").unwrap_or_default();
    let port: u16 = match raw.trim().parse() {
        Ok(p) if p > 0 => p,
        _ => return Outcome::err(Code::InvalidArg, "端口无效"),
    };
    if !set_setting("port", &port.to_string()) {
        return Outcome::err(Code::Internal, "保存端口失败");
    }
    if is_installed() {
        if let Err(e) = write_ini() {
            return Outcome::err_owned(Code::Internal, e);
        }
    }
    let need = if is_running() { "，重启后生效" } else { "" };
    Outcome::ok_owned(format!("端口已设为 {port}{need}"))
}

/// 修改密码（知道当前密码）。
fn do_change_password() -> Outcome {
    let old = get_setting("__old_password").unwrap_or_default();
    let new = get_setting("__new_password").unwrap_or_default();
    if new.trim().is_empty() {
        return Outcome::err(Code::InvalidArg, "新密码不能为空");
    }
    change_password_with(&old, &new)
}

/// 强制修改密码：不知道当前密码时用。
///
/// 做法是临时以 `--skip-grant-tables` 启动一个实例，改完再正常重启。
/// 这是 MySQL 官方的密码找回流程，代价是需要停服一次。
fn do_force_change_password() -> Outcome {
    let new = get_setting("__new_password").unwrap_or_default();
    if new.trim().is_empty() {
        return Outcome::err(Code::InvalidArg, "新密码不能为空");
    }

    let exe = match mysqld_exe() {
        Some(p) => p,
        None => return Outcome::err(Code::Internal, "无法定位 mysqld"),
    };
    let ini = match ini_path() {
        Some(p) => p,
        None => return Outcome::err(Code::Internal, "无法定位 my.ini"),
    };

    logger("info", "强制改密：先停止现有实例");
    let was_running = is_running();
    if was_running {
        let r = do_stop();
        if r.code != Code::Ok as i32 {
            return r;
        }
    }

    logger("info", "以 --skip-grant-tables 模式临时启动");
    // `--skip-grant-tables` 会**强制关闭 TCP**，日志里能看到：
    //   ready for connections ... port: 0
    //   [ERROR] TCP/IP, --shared-memory, or --named-pipe should be
    //           configured on NT OS
    //   Aborting
    //
    // 加 --port / --skip-networking=0 都没用 —— 这个选项就是要把
    // 网络关掉。所以 Windows 上必须显式打开命名管道，
    // 客户端再走 --protocol=PIPE 连进来。
    let ini_arg = format!("--defaults-file={}", ini.display());
    let arg_refs = [
        ini_arg.as_str(),
        "--skip-grant-tables",
        "--enable-named-pipe",
        "--standalone",
    ];
    let Some(pid) = proc::spawn_background(&exe, &arg_refs) else {
        return Outcome::err(Code::Internal, "临时实例启动失败");
    };
    // 标记临时实例：期间 running_pid 一律返回 0，避免页面把它
    // 当成主实例在跑
    set_temp_instance(true);
    // 管道没有端口可探测，给它固定时间把系统表加载完
    std::thread::sleep(std::time::Duration::from_secs(8));
    if !proc::alive(pid) {
        set_temp_instance(false);
        logger("error", "临时实例启动后立即退出，详见错误日志");
        return Outcome::err(Code::Internal, "临时实例启动失败，详见日志");
    }

    let result = password::reset_password_skip_grant(&new);
    logger("info", "关闭临时实例");
    proc::kill(pid);
    for _ in 0..40 {
        if !proc::alive(pid) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    if proc::alive(pid) {
        proc::kill_force(pid);
    }
    // 临时实例已关：先解除标记再清进程缓存（否则会被误判成主实例还在跑）
    set_temp_instance(false);
    invalidate_pid_cache();

    match result {
        Ok(()) => {
            // 新密码加密保存
            password::store_password(&new);
            set_setting("password_forced", "1");
            if was_running {
                std::thread::sleep(std::time::Duration::from_millis(800));
                let _ = do_start();
            }
            Outcome::ok_msg("密码已强制修改，并已加密保存")
        }
        Err(e) => Outcome::err_owned(Code::Internal, format!("强制改密失败: {e}")),
    }
}

/// 用当前密码改密码（走 mysql 客户端）。
fn change_password_with(old: &str, new: &str) -> Outcome {
    if !is_running() {
        return Outcome::err(Code::NotRunning, "MySQL 未运行，无法在线改密");
    }
    match password::alter_password(get_port(), old, new) {
        Ok(()) => {
            password::store_password(new);
            Outcome::ok_msg("密码已修改，并已加密保存")
        }
        Err(e) => Outcome::err_owned(Code::Internal, format!("改密失败: {e}")),
    }
}

/// 查看初始密码（解密后返回）。
fn do_reveal_password() -> Outcome {
    match password::load_password() {
        Some(pw) => Outcome::ok_owned(pw),
        None => Outcome::err(Code::NotFound, "没有保存的密码"),
    }
}

/* ============================ 信息 ============================ */

/// 汇总状态，JSON 给页面用。
///
/// # 不再包含数据目录大小
///
/// 原来这里有 `data_size`，靠递归遍历 `runtime/data` 统计 —— 227MB、
/// 上万个文件，单次 1.5~2 秒。虽然加了缓存，但概览页本来也不该显示
/// 这个数字（Nginx 的概览也没有），所以直接去掉统计逻辑，页面也
/// 不再渲染它。
fn info_json() -> String {
    let installed = is_installed();
    let initialized = is_initialized();
    let pid = running_pid();
    let running = pid != 0;
    let port = get_port();
    // 只有进程活着才值得探测端口。
    //
    // 未运行时探测毫无意义（一定连不上），而 Windows 对未监听端口
    // 的失败连接要等 ~2 秒 —— 这是 info 慢的另一个主要原因。
    let listening = running && proc::port_listening(port);
    let version = detect_version().unwrap_or_default();
    let manager = manager_version();
    let uptime = uptime_secs(running);
    // 账号页要显示「有没有保存的密码」—— 这不是概览的指标，
    // 但 info 是页面唯一的取数入口，所以一并带上。
    let has_pw = password::has_password();
    let forced = get_bool("password_forced");
    let runtime = runtime_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();

    format!(
        "{{\"installed\":{installed},\"initialized\":{initialized},\
\"running\":{running},\"pid\":{pid},\"port\":{port},\"listening\":{listening},\
\"version\":\"{}\",\"manager_version\":\"{}\",\"manager_choice\":\"{}\",\
\"supported\":\"{}\",\
\"uptime\":{uptime},\"has_password\":{has_pw},\"password_forced\":{forced},\
\"author\":\"{AUTHOR}\",\
\"runtime\":\"{}\",\"exe\":\"{}\"}}",
        json_escape(&version),
        json_escape(&manager),
        json_escape(&manager_choice()),
        SUPPORTED_MAJOR,
        json_escape(&runtime),
        json_escape(
            &mysqld_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        ),
    )
}

/// 用户在「管理器版本」里选的原值（`auto` 或具体版本）。
///
/// 和 `manager_version()` 的区别：后者是**实际生效**的版本，auto 时
/// 会被解析成 "8.4"。页面判断「是不是自动模式」必须用这个。
fn manager_choice() -> String {
    let v = get_setting("manager_version").unwrap_or_else(|| "auto".into());
    let v = v.trim().to_string();
    if v.is_empty() { "auto".to_string() } else { v }
}

/// 已运行秒数。
///
/// 只在本次进程生命周期内记录 —— 插件重启后计时会从头开始。
/// 想更准可以查进程启动时间，但那要走 WMI，太慢，不值当。
fn uptime_secs(running: bool) -> u64 {
    if !running {
        return 0;
    }
    match STATE.started_at.lock() {
        Ok(g) => g.map(|t| t.elapsed().as_secs()).unwrap_or(0),
        Err(p) => p.into_inner().map(|t| t.elapsed().as_secs()).unwrap_or(0),
    }
}

/// 记录启动时刻。
fn mark_started() {
    match STATE.started_at.lock() {
        Ok(mut g) => *g = Some(std::time::Instant::now()),
        Err(p) => *p.into_inner() = Some(std::time::Instant::now()),
    }
}

/// 清掉启动时刻。
fn clear_started() {
    match STATE.started_at.lock() {
        Ok(mut g) => *g = None,
        Err(p) => *p.into_inner() = None,
    }
}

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

/* ============================ 探测 ============================ */

/// 探测：安装包是否可读、版本、可用的管理器版本。
fn do_probe() -> Outcome {
    let zip = get_setting("__zip").unwrap_or_default();
    let zip = zip.trim().to_string();
    let mut parts: Vec<String> = Vec::new();

    parts.push(format!("\"supported\":\"{SUPPORTED_MAJOR}\""));

    if !zip.is_empty() && Path::new(&zip).exists() {
        match zip::peek_version(Path::new(&zip)) {
            Some(v) => {
                parts.push(format!("\"zip_version\":\"{}\"", json_escape(&v)));
                let major = major_of(&v);
                parts.push(format!("\"zip_major\":\"{}\"", json_escape(&major)));
                parts.push(format!(
                    "\"compatible\":{}",
                    if major == SUPPORTED_MAJOR { "true" } else { "false" }
                ));
            }
            None => {
                parts.push("\"zip_version\":\"\"".to_string());
                parts.push("\"compatible\":false".to_string());
            }
        }
        parts.push(format!(
            "\"zip_size\":{}",
            std::fs::metadata(&zip).map(|m| m.len()).unwrap_or(0)
        ));
    } else {
        parts.push("\"zip_version\":\"\"".to_string());
    }

    // 当前生效的压缩包路径 —— **只来自用户选择**。
    //
    // 以前这里会回退到「插件目录里扫到的 mysql-*.zip」，导致用户明明
    // 没选过包，页面却显示一个路径。现在只认 __zip。
    let local = get_setting("__zip")
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    parts.push(format!("\"local_zip\":\"{}\"", json_escape(&local)));

    // 选择序号：每次 on_dialog_result 成功都会 +1。
    // 页面用它判断「这次文件选择是否已经有结果」—— 只比路径的话，
    // 用户重新选同一个文件时会永远等不到。
    let seq = get_setting("__zip_seq")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    parts.push(format!("\"zip_seq\":{seq}"));

    // 自动模式能不能装。
    //
    // 页面用它决定「自动」这个选项怎么显示（自动(MySQL 8.4.x) /
    // 自动(当前找不到适配的版本)）以及安装按钮是否可点。
    // 判定逻辑和 do_install 里的一致，避免两边说法不一样。
    let auto_ok = if local.is_empty() {
        // 还没选包：谈不上适配与否，按「能装」处理，让安装按钮的
        // 禁用理由落在「请先选择压缩包」而不是版本上。
        true
    } else {
        check_install_compatible(Path::new(&local)).is_ok()
    };
    parts.push(format!("\"auto_supported\":{auto_ok}"));

    parts.push(format!(
        "\"installed_version\":\"{}\"",
        json_escape(&detect_version().unwrap_or_default())
    ));
    // manager_version 是**实际生效**的版本（auto 会被解析成具体版本），
    // manager_choice 才是用户在下拉框里选的原值。页面要判断「是不是自动」
    // 必须用后者 —— 用前者会永远得到 "8.4"。
    parts.push(format!("\"manager_version\":\"{}\"", json_escape(&manager_version())));
    parts.push(format!("\"manager_choice\":\"{}\"", json_escape(&manager_choice())));

    Outcome::ok_owned(format!("{{{}}}", parts.join(",")))
}

/* ============================ 日志读取 ============================ */

fn do_logs() -> Outcome {
    let Some(dir) = logs_dir() else {
        return Outcome::err(Code::Internal, "无法定位日志目录");
    };
    let lines: usize = get_setting("__log_lines")
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(200);

    // 优先插件自己的 error.log，其次是数据目录里的 *.err
    let mut candidates: Vec<PathBuf> = Vec::new();
    let own = dir.join("error.log");
    if own.exists() {
        candidates.push(own);
    }
    if let Some(d) = data_dir() {
        if let Ok(it) = std::fs::read_dir(&d) {
            for e in it.flatten() {
                let p = e.path();
                if p.extension().map(|x| x == "err").unwrap_or(false) {
                    candidates.push(p);
                }
            }
        }
    }

    if candidates.is_empty() {
        return Outcome::ok_msg("（暂无日志）");
    }

    let mut out = String::new();
    for p in candidates.iter().take(2) {
        if let Ok(text) = std::fs::read_to_string(p) {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            out.push_str(&format!("===== {name} =====\n"));
            let all: Vec<&str> = text.lines().collect();
            let start = all.len().saturating_sub(lines);
            for line in &all[start..] {
                out.push_str(line);
                out.push('\n');
            }
            out.push('\n');
        }
    }
    if out.is_empty() {
        Outcome::ok_msg("（暂无日志）")
    } else {
        Outcome::ok_owned(out)
    }
}

/* ============================ 卸载运行时 ============================ */

fn do_uninstall_runtime() -> Outcome {
    if is_running() {
        return Outcome::err(Code::AlreadyRunning, "MySQL 正在运行，请先停止");
    }
    let Some(rt) = runtime_dir() else {
        return Outcome::err(Code::Internal, "无法定位插件目录");
    };
    if !rt.exists() {
        return Outcome::ok_msg("运行时目录不存在，无需清理");
    }
    match std::fs::remove_dir_all(&rt) {
        Ok(()) => {
            password::clear_password();
            set_setting("installed", "0");
            set_setting("initialized", "0");
            STATE.initialized.store(false, Ordering::SeqCst);
            logger("info", "运行时目录已删除");
            Outcome::ok_msg("已删除 runtime/（含数据目录）")
        }
        Err(e) => Outcome::err_owned(Code::Internal, format!("删除失败: {e}")),
    }
}

/* ============================ ABI 回调 ============================ */

unsafe extern "C" fn mysql_init(host: *const HostApi) -> Outcome {
    if !host.is_null() {
        let _ = STATE.host.set(unsafe { *host });
    }
    logger("info", "MySQL 插件已初始化");

    if is_installed() {
        let v = detect_version().unwrap_or_else(|| "未知".into());
        logger("info", &format!("检测到已安装的 MySQL {v}"));
    }
    if is_initialized() {
        STATE.initialized.store(true, Ordering::SeqCst);
    }

    // 面板重启后如果 mysqld 还在跑（用户开了「继续运行」），接上它
    let pid = running_pid();
    if pid != 0 {
        logger("info", &format!("发现已在运行的 mysqld (pid={pid})"));
        return Outcome::ok();
    }

    // 「面板启动时自动启动 MySQL」
    //
    // 只在用户勾了选项、且已经装好并初始化过时才自动拉起来。
    // 注意这里是面板**加载插件**的时机（面板启动 / 启用插件），
    // 不是开机自启 —— 便携版不写系统服务，所以没有开机自启的概念。
    if get_bool("auto_start") && is_installed() && is_initialized() {
        logger("info", "已开启自动启动，正在拉起 mysqld…");
        let r = do_start();
        if r.code == Code::Ok as i32 {
            logger("info", "自动启动成功");
        } else {
            let msg = unsafe { r.message.as_str() }.unwrap_or("未知错误").to_string();
            logger("warn", &format!("自动启动失败: {msg}"));
        }
    }

    Outcome::ok()
}

unsafe extern "C" fn mysql_start() -> Outcome {
    do_start()
}

unsafe extern "C" fn mysql_stop() -> Outcome {
    do_stop()
}

unsafe extern "C" fn mysql_restart() -> Outcome {
    do_restart()
}

unsafe extern "C" fn mysql_status() -> Status {
    let pid = running_pid();
    let port = get_port();
    // 同 info_json：未运行时不探测端口，省掉 2 秒的失败连接等待。
    let listening = pid != 0 && proc::port_listening(port);
    // Status 的 message 是 Str（'static），动态文案需要 leak。
    // 状态查询很频繁（首页每 10 秒一次），所以尽量复用静态串，
    // 只有「运行中 (pid N)」这种带变量的才分配。
    let message = if pid != 0 {
        Str::from_static(Box::leak(format!("运行中 (pid {pid})").into_boxed_str()))
    } else if is_initialized() {
        Str::from_static("已停止")
    } else if is_installed() {
        Str::from_static("已安装，未初始化")
    } else {
        Str::from_static("未安装")
    };
    Status {
        running: u8::from(pid != 0),
        pid,
        port: if listening { port } else { 0 },
        uptime_secs: 0,
        message,
    }
}

unsafe extern "C" fn mysql_shutdown() {
    // 插件被停用/面板退出时调用。
    //
    // 用户如果勾了「面板退出后继续运行」就不动它，
    // 否则把 mysqld 一起停掉，避免留下孤儿进程占端口。
    if get_bool("keep_running_on_exit") {
        logger("info", "保留 mysqld 运行（用户已设置继续运行）");
        return;
    }
    let pid = running_pid();
    if pid != 0 {
        logger("info", &format!("插件关闭，停止 mysqld (pid={pid})"));
        // 用 SHUTDOWN 语句优雅关闭，不要 taskkill。
        //
        // 面板以 Windows 服务运行时拉起的 mysqld 权限更高，taskkill
        // 会被拒绝（Access is denied），进程就留在那儿占着 3306。
        // 走 MySQL 协议发关闭命令是 mysqld 自己退出，不需要进程权限。
        //
        // 这是面板退出的最后一步，没法再等很久，所以给个短超时；
        // 关不掉也不阻塞退出 —— 面板已经要走了，卡住只会让用户
        // 以为程序死了。
        if password::shutdown_via_admin(get_port()) {
            logger("info", "已通过 SHUTDOWN 语句关闭 mysqld");
            wait_gone(pid, 5_000);
        } else {
            logger("warn", "优雅关闭失败，尝试结束进程");
            proc::kill(pid);
        }
    }
}

unsafe extern "C" fn mysql_action(action: Str) -> Outcome {
    let name = unsafe { action.as_str() }.unwrap_or("").to_string();
    match name.as_str() {
        "pick_zip" => do_pick_zip(),
        "install" => do_install(),
        "initialize" => do_initialize(),
        "start" => do_start(),
        "stop" => do_stop(),
        "restart" => do_restart(),
        "info" => Outcome::ok_owned(info_json()),
        "probe" => do_probe(),
        "set_port" => do_set_port(),
        "change_password" => do_change_password(),
        "force_change_password" => do_force_change_password(),
        "reveal_password" => do_reveal_password(),
        "logs" => do_logs(),
        "uninstall_runtime" => do_uninstall_runtime(),

        // 生命周期钩子
        "before_enable" => Outcome::ok_msg("MySQL 插件已就绪"),
        "before_disable" => {
            let pid = running_pid();
            if pid == 0 {
                return Outcome::ok_msg("MySQL 未在运行，无需停止");
            }
            logger("info", "停用插件前先停止 mysqld");
            let r = do_stop();
            if r.code == Code::Ok as i32 {
                Outcome::ok_msg("已停止 MySQL")
            } else {
                // 停不掉也放行：拒绝停用会让用户卡在「想禁用但禁用不了」
                Outcome::ok_msg("MySQL 停止失败，但仍继续停用插件")
            }
        }

        other => {
            logger("warn", &format!("未知动作: {other}"));
            Outcome::err(Code::Unsupported, "未知动作")
        }
    }
}

/* ============================ 入口 ============================ */

static VTABLE: PluginVtable = PluginVtable {
    id: Str::from_static("mysql"),
    version: Str::from_static("0.1.0"),
    abi_version: cezero_plugin_abi::ABI_VERSION,
    capabilities: 0,
    init: Some(mysql_init),
    start: Some(mysql_start),
    stop: Some(mysql_stop),
    restart: Some(mysql_restart),
    reload: None,
    status: Some(mysql_status),
    action: Some(mysql_action),
    on_dialog_result: Some(mysql_on_dialog_result),
    shutdown: Some(mysql_shutdown),
};

#[no_mangle]
pub extern "C" fn cezero_plugin_entry() -> *const PluginVtable {
    &VTABLE
}
