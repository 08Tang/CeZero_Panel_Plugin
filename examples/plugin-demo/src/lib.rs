//! 辞零面版插件开发示例。
//!
//! 本文件演示如何用 Rust 编写一个插件动态库，包含：
//!
//! - 导出入口函数 `cezero_plugin_entry`
//! - 实现 `init` / `start` / `stop` / `status` / `action` / `shutdown`
//! - 通过 `HostApi` 回调宿主写日志、读设置
//! - 用全局状态在多次调用之间保持数据
//!
//! # 编译
//!
//! ```bash
//! # 在仓库根目录
//! cargo build -p cezero-plugin-demo --release
//! ```
//!
//! 产物：`target/release/cezero_plugin_demo.dll`（Windows）
//! 或 `libcezero_plugin_demo.so`（Linux）。
//!
//! 把产物改名为 `demo.dll`（与 plugin.toml 的 `[lib] file` 一致），
//! 连同 `plugin.toml` 一起放进 `plugins/demo/`，然后在面板里启用即可。
//!
//! # 关键约束
//!
//! 1. **只用 C ABI**：所有导出函数都是 `extern "C"`，结构体是 `#[repr(C)]`。
//! 2. **不跨边界传 Rust 容器**：不能返回 `String` / `Vec`，否则宿主和插件
//!    各自用不同的分配器释放，必然崩溃。返回字符串用 [`Str`]（指针+长度）。
//! 3. **返回的字符串必须 `'static`**：用 `Str::from_static`，不要返回局部变量。
//! 4. **状态用全局变量**：宿主可能在不同时间点调用各个函数，需要用
//!    `Mutex` / `OnceLock` 之类的全局容器保存状态。
//! 5. **不要在 `Drop` 里做事**：DLL 卸载时全局变量不保证被析构，
//!    清理逻辑写在 `shutdown` 回调里。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::sync::OnceLock;

use cezero_plugin_abi::{
    caps, Code, DialogResult, HostApi, Outcome, PluginVtable, Status, Str, ABI_VERSION,
};

/// 一次进行中的选择请求。
struct PendingPick {
    /// 发起时间（用于插件自己的超时判断）
    started: std::time::Instant,
    /// 这个请求是干什么的，方便日志
    label: &'static str,
    /// 弹窗类请求的用途（选择类为 `None`）
    ///
    /// 宿主回传时：
    /// - 选择类：`path` 是选中的路径
    /// - 弹窗类：`path` 是**被点击按钮的序号**（"0" / "1" / …）
    dialog: Option<DialogKind>,
}

/// 弹窗用途。用户点了哪个按钮，据此决定下一步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogKind {
    /// 确认弹窗：点了最后一个按钮才算确认
    Confirm,
    /// 提示弹窗：只有一个「知道了」，点哪个都一样
    Notice,
    /// 三选一：0 = 取消，1 = 稍后，2 = 立即
    Choice,
}

/// 插件全局状态。
struct DemoState {
    /// 宿主回调（init 时由宿主传入）
    host: OnceLock<HostApi>,
    /// 服务是否在运行
    running: AtomicBool,
    /// 累计启动次数（演示自定义动作能读写状态）
    start_count: AtomicU32,
    /// 进行中的选择请求：`request_id -> 请求信息`
    ///
    /// 宿主回调 `on_dialog_result` 时用它找到对应的请求。
    pending: Mutex<Vec<(u64, PendingPick)>>,
    /// 最近一次选择结果，供 `pick_result` 动作查看
    last_result: Mutex<String>,
    /// 最近一次启动时间（算运行时长）
    started_at: Mutex<Option<std::time::Instant>>,
}

impl DemoState {
    const fn new() -> Self {
        Self {
            host: OnceLock::new(),
            running: AtomicBool::new(false),
            start_count: AtomicU32::new(0),
            pending: Mutex::new(Vec::new()),
            last_result: Mutex::new(String::new()),
            started_at: Mutex::new(None),
        }
    }
}

/// 插件自己的等待上限。
///
/// 宿主会在 10 分钟时清理请求并回调 `Expired`，
/// 但**插件不该依赖宿主的节奏** —— 这里自己定 60 秒，
/// 超时后就当作用户放弃，不再关心后续回调。
const PICK_TIMEOUT_SECS: u32 = 60;

/// 插件版本，与 `plugin.toml` 的 `version` 保持一致。
const PLUGIN_VERSION: &str = env!("CARGO_PKG_VERSION");

static STATE: DemoState = DemoState::new();

/// 把字符串转义成可以安全塞进 JSON 双引号里的形式。
///
/// 面板的动作接口只给一个 `message` 字符串，查询类动作只能自己拼 JSON。
/// 拼之前必须转义，否则路径里的反斜杠（`C:\a\b`）会把 JSON 弄坏。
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

/// 通过宿主回调写日志。
///
/// 这是插件上报信息的推荐方式：日志会自动带上前缀 `plugin:demo`
/// 并落盘到 `logs/plugins/demo.log`，也会出现在面板的日志页。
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

/// 读取宿主保存的插件设置。
///
/// 用户在面板里填写的设置会通过这个接口传给插件。
fn get_setting(key: &str) -> Option<String> {
    let host = STATE.host.get()?;
    let f = host.get_setting?;
    let mut buf = vec![0u8; 1024];
    let n = unsafe { f(host.ctx, Str::new(key), buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    String::from_utf8(buf).ok()
}

/// 读取布尔设置。
///
/// **别用 `get_setting(k) == Some("1")` 判断布尔值。**
///
/// 面板把设置存成 JSON，bool 经 `to_string()` 传给插件时是 `"true"` /
/// `"false"`，不是 `"1"` / `"0"`。只有插件自己用 `set_setting` 写的值
/// 才可能是 `"1"`。
///
/// 这就是「禁止关闭插件」一开始不生效的原因：设置页把 `lock_disable`
/// 存成 JSON `true`，插件读到的字符串是 `"true"`，而代码拿它跟 `"1"`
/// 比，永远不相等，于是钩子一直放行。
///
/// 所以这里两种写法都认：`1` / `true` / `on` / `yes` 都算真。
fn get_bool(key: &str) -> bool {
    match get_setting(key) {
        Some(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        None => false,
    }
}

/* ------------------------------ ABI 回调 ------------------------------ */

/// 初始化：宿主在启用插件、加载 DLL 后立即调用一次。
///
/// 适合在这里读取设置、准备资源。不要在这里启动耗时任务。
unsafe extern "C" fn demo_init(host: *const HostApi) -> Outcome {
    if !host.is_null() {
        // 保存宿主回调，后续调用都要用
        let _ = STATE.host.set(unsafe { *host });
    }
    log("info", "示例插件已初始化");

    // 演示读取设置：plugin.toml 里声明的 greeting 默认值
    if let Some(greeting) = get_setting("greeting") {
        log("info", &format!("读取到设置 greeting = {greeting}"));
    }
    Outcome::ok_msg("初始化完成")
}

/// 启动服务。
///
/// 真实插件在这里拉起自己的服务（起线程监听端口、启动子进程等）。
/// 本示例只维护一个状态标志。
unsafe extern "C" fn demo_start() -> Outcome {
    if STATE.running.load(Ordering::SeqCst) {
        return Outcome::err(Code::AlreadyRunning, "服务已在运行");
    }
    let n = STATE.start_count.fetch_add(1, Ordering::SeqCst) + 1;
    STATE.running.store(true, Ordering::SeqCst);
    if let Ok(mut t) = STATE.started_at.lock() {
        *t = Some(std::time::Instant::now());
    }
    log("info", &format!("示例服务已启动（第 {n} 次）"));
    Outcome::ok_msg("启动成功")
}

/// 停止服务。
unsafe extern "C" fn demo_stop() -> Outcome {
    if !STATE.running.load(Ordering::SeqCst) {
        return Outcome::err(Code::NotRunning, "服务未运行");
    }
    STATE.running.store(false, Ordering::SeqCst);
    if let Ok(mut t) = STATE.started_at.lock() {
        *t = None;
    }
    log("info", "示例服务已停止");
    Outcome::ok_msg("已停止")
}

/// 重启服务（不实现时宿主会提示「不支持」）。
unsafe extern "C" fn demo_restart() -> Outcome {
    log("info", "重启中……");
    STATE.running.store(false, Ordering::SeqCst);
    STATE.running.store(true, Ordering::SeqCst);
    Outcome::ok_msg("已重启")
}

/// 重载配置。
unsafe extern "C" fn demo_reload() -> Outcome {
    log("info", "重载配置");
    Outcome::ok_msg("配置已重载")
}

/// 查询状态。
///
/// 宿主会定期调用它来显示「运行中 / 已停止」。
/// `pid` 与 `port` 填 0 表示不适用。
unsafe extern "C" fn demo_status() -> Status {
    if STATE.running.load(Ordering::SeqCst) {
        Status {
            running: 1,
            pid: 0,
            port: 0,
            uptime_secs: 0,
            message: Str::from_static("运行中 · 示例插件"),
        }
    } else {
        Status::stopped()
    }
}

/// 执行自定义动作。
///
/// `action` 是 plugin.toml 里 `[[actions]]` 的 id，`kind = "custom"` 的动作
/// 会走这里。可以据此实现「清理缓存」「导出配置」等插件特有操作。
unsafe extern "C" fn demo_action(action: Str) -> Outcome {
    let Some(id) = (unsafe { action.as_str() }) else {
        return Outcome::err(Code::InvalidArg, "动作名不是合法 UTF-8");
    };
    match id {
        "hello" => {
            let name = get_setting("name").unwrap_or_else(|| "世界".to_string());
            let msg = format!("你好，{name}！");
            log("info", &msg);
            Outcome::ok_msg("已打招呼")
        }
        // ---- 给插件页面用的数据接口 ----
        //
        // 面板的动作接口没有请求体，也拿不到返回值结构，
        // 所以约定：查询类动作把结果序列化成 JSON 塞进 message，
        // 插件页面自己 JSON.parse。
        "info" => {
            let running = STATE.running.load(Ordering::SeqCst);
            let start_count = STATE.start_count.load(Ordering::SeqCst);
            let greeting = get_setting("greeting").unwrap_or_default();
            let name = get_setting("name").unwrap_or_default();
            let last = STATE
                .last_result
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default();
            let uptime = STATE
                .started_at
                .lock()
                .ok()
                .and_then(|t| t.map(|i| i.elapsed().as_secs()))
                .unwrap_or(0);

            Outcome::ok_owned(format!(
                "{{\"running\":{},\"start_count\":{},\"greeting\":\"{}\",\"name\":\"{}\",\"last_result\":\"{}\",\"uptime\":{},\"version\":\"{}\"}}",
                running,
                start_count,
                json_escape(&greeting),
                json_escape(&name),
                json_escape(&last),
                uptime,
                PLUGIN_VERSION,
            ))
        }
        "stats" => {
            let n = STATE.start_count.load(Ordering::SeqCst);
            log("info", &format!("累计启动 {n} 次"));
            Outcome::ok_msg("统计已输出")
        }
        // ---- 弹窗演示（异步，和文件选择同一套机制） ----
        //
        // 发起后立即返回，用户点完按钮通过 on_dialog_result 回传序号。
        "dialog_confirm" => {
            match begin_dialog(
                DialogKind::Confirm,
                "确认操作",
                "这是一个确认弹窗。\n\n点击「确定」会写一条日志，点「取消」什么也不做。\n\n注意：点击弹窗外面不会关闭它。",
                "取消|确定",
                "确认弹窗",
            ) {
                Some(id) => {
                    log("info", &format!("已发起确认弹窗 #{id}"));
                    Outcome::ok_msg("请在弹出的窗口中确认")
                }
                None => Outcome::err(Code::Internal, "发起弹窗失败（面板可能未打开）"),
            }
        }
        "dialog_notice" => {
            match begin_dialog(
                DialogKind::Notice,
                "提示",
                &format!(
                    "这是一条提示。\n\n当前问候语：{}\n累计启动次数：{}",
                    get_setting("greeting").unwrap_or_else(|| "（未设置）".into()),
                    STATE.start_count.load(Ordering::SeqCst)
                ),
                "知道了",
                "提示弹窗",
            ) {
                Some(id) => {
                    log("info", &format!("已发起提示弹窗 #{id}"));
                    Outcome::ok_msg("请查看弹窗")
                }
                None => Outcome::err(Code::Internal, "发起弹窗失败（面板可能未打开）"),
            }
        }
        "dialog_choice" => {
            match begin_dialog(
                DialogKind::Choice,
                "选择一个选项",
                "这个弹窗有三个按钮，演示如何区分用户点了哪个。\n\n点完会写日志告诉你结果。",
                "取消|稍后|立即",
                "三选一弹窗",
            ) {
                Some(id) => {
                    log("info", &format!("已发起三选一弹窗 #{id}"));
                    Outcome::ok_msg("请在弹窗中选择")
                }
                None => Outcome::err(Code::Internal, "发起弹窗失败（面板可能未打开）"),
            }
        }
        // ---- 对接示例：文件 / 目录选择（异步） ----
        //
        // 发起后**立即返回**，用户选完通过 on_dialog_result 回调送回。
        // 动作本身只报告「请求已发起」，不报告用户选了什么。
        "pick_file" => {
            match begin_pick_file("选择要读取的文件", "文本文件|*.txt;*.md;*.log|所有文件|*.*")
            {
                Some(id) => {
                    log("info", &format!("已发起选择文件请求 #{id}"));
                    Outcome::ok()
                }
                None => Outcome::err(Code::Internal, "发起选择失败（面板可能未打开）"),
            }
        }
        "pick_dir" => match begin_pick_dir("选择工作目录") {
            Some(id) => {
                log("info", &format!("已发起选择目录请求 #{id}"));
                Outcome::ok()
            }
            None => Outcome::err(Code::Internal, "发起选择失败（面板可能未打开）"),
        },
        "save_file" => {
            // 异步发起：拿到请求 ID 就返回，真正写文件在回调里做
            match begin_save_file(
                "保存示例文件",
                "demo-output.txt",
                "文本文件|*.txt|所有文件|*.*",
            ) {
                Some(id) => {
                    log("info", &format!("已发起保存文件请求 #{id}"));
                    Outcome::ok()
                }
                None => Outcome::err(Code::Internal, "发起保存失败（面板可能未打开）"),
            }
        }
        // 查看当前进行中的选择请求（演示插件自己的超时判断）
        "pick_status" => {
            let expired = sweep_timeouts();
            for (label, id) in &expired {
                log(
                    "warn",
                    &format!("{label} #{id} 已超过 {PICK_TIMEOUT_SECS} 秒，插件自行放弃"),
                );
            }
            let pending = STATE
                .pending
                .lock()
                .map(|l| {
                    l.iter()
                        .map(|(id, p)| {
                            format!("{} #{} ({}s)", p.label, id, p.started.elapsed().as_secs())
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            if pending.is_empty() {
                log("info", "没有进行中的选择请求");
            } else {
                for s in &pending {
                    log("info", &format!("进行中: {s}"));
                }
            }
            let extra = if expired.is_empty() {
                String::new()
            } else {
                format!("，本次清理 {} 个超时", expired.len())
            };
            Outcome::ok_owned(format!("进行中 {} 个{extra}", pending.len()))
        }
        // 查看最近一次选择的结果
        "pick_result" => {
            let last = STATE
                .last_result
                .lock()
                .map(|s| s.clone())
                .unwrap_or_default();
            if last.is_empty() {
                Outcome::ok_msg("还没有选择结果")
            } else {
                log("info", &format!("最近一次结果: {last}"));
                Outcome::ok_owned(last)
            }
        }
        "paths" => {
            let data = data_dir().unwrap_or_else(|| "（未获取）".into());
            let own = plugin_dir().unwrap_or_else(|| "（未获取）".into());
            log("info", &format!("数据目录: {data}"));
            log("info", &format!("插件目录: {own}"));
            Outcome::ok_msg("路径已输出")
        }
        // ---- 对接示例：读写设置 ----
        "set_greeting" => {
            let next = if get_setting("greeting").as_deref() == Some("你好") {
                "您好"
            } else {
                "你好"
            };
            match set_setting("greeting", next) {
                true => {
                    log("info", &format!("问候语已改为「{next}」"));
                    Outcome::ok_msg("设置已更新")
                }
                false => Outcome::err(Code::Internal, "写入设置失败"),
            }
        }
        // ---- 生命周期钩子示例 ----
        //
        // 面板启用 / 停用插件前会调这里，插件可以**拒绝**（返回非 Ok）。
        // 这是演示「插件有权说不」的最小例子：
        // 页面上的「禁止关闭插件」按钮会把 lock_disable 设成 1，
        // 之后停用请求就会被这里拦下来。
        "before_disable" => {
            let locked = get_bool("lock_disable");
            if locked {
                log("warn", "停用被拒绝：用户开启了「禁止关闭插件」");
                Outcome::err(
                    Code::Denied,
                    "插件已被设为禁止关闭。请先在插件页面点「允许关闭」再试。",
                )
            } else {
                log("info", "停用检查通过");
                Outcome::ok_msg("可以停用")
            }
        }

        "before_enable" => {
            log("info", "启用检查通过");
            Outcome::ok_msg("可以启用")
        }

        // 切换「禁止关闭」开关（给页面按钮用）
        "toggle_lock" => {
            let next = !get_bool("lock_disable");
            if set_setting("lock_disable", if next { "1" } else { "0" }) {
                log(
                    "info",
                    &format!("禁止关闭插件：{}", if next { "已开启" } else { "已关闭" }),
                );
                Outcome::ok_msg(if next {
                    "已禁止关闭插件，现在停用会被拒绝"
                } else {
                    "已允许关闭插件"
                })
            } else {
                Outcome::err(Code::Internal, "保存设置失败")
            }
        }

        // ---- 对接示例：环境信息 ----
        "env" => {
            log("info", &format!("操作系统: {}", std::env::consts::OS));
            log("info", &format!("架构: {}", std::env::consts::ARCH));
            log(
                "info",
                &format!("临时目录: {}", std::env::temp_dir().display()),
            );
            Outcome::ok_msg("环境信息已输出")
        }
        // ---- 对接示例：插件专属存储（沙箱） ----
        "storage_dir" => match storage_dir() {
            Some(d) => {
                log("info", &format!("专属存储目录: {d}"));
                // 把路径放进 message，插件页面要用
                Outcome::ok_owned(d)
            }
            None => Outcome::err(Code::Internal, "无法获取存储目录"),
        },
        "save_config" => {
            let name = get_setting("name").unwrap_or_else(|| "世界".into());
            let greeting = get_setting("greeting").unwrap_or_else(|| "你好".into());
            let json = format!("{{\"name\":\"{name}\",\"greeting\":\"{greeting}\"}}");
            if write_file("config.json", json.as_bytes()) {
                log(
                    "info",
                    &format!("配置已保存到专属目录: config.json ({json})"),
                );
                Outcome::ok_msg("配置已保存")
            } else {
                Outcome::err(Code::Internal, "写入失败")
            }
        }
        "load_config" => match read_file("config.json") {
            Some(text) => {
                log("info", &format!("读取到配置: {text}"));
                Outcome::ok_msg("配置已读取")
            }
            None => {
                log("warn", "专属目录里还没有 config.json，请先点「保存配置」");
                Outcome::err(Code::NotFound, "配置文件不存在")
            }
        },
        "save_data" => {
            let content = format!(
                "辞零面版插件示例数据\n启动次数: {}\n",
                STATE.start_count.load(Ordering::SeqCst)
            );
            if write_file("data/note.txt", content.as_bytes()) {
                log("info", "数据已写入 data/note.txt（子目录自动创建）");
                Outcome::ok_msg("数据已保存")
            } else {
                Outcome::err(Code::Internal, "写入失败")
            }
        }
        "read_data" => match read_file("data/note.txt") {
            Some(text) => {
                log("info", &format!("读取到数据: {text}"));
                Outcome::ok_msg("数据已读取")
            }
            None => {
                log("warn", "还没有 data/note.txt，请先点「保存数据」");
                Outcome::err(Code::NotFound, "数据文件不存在")
            }
        },
        "storage_info" => {
            let dir = storage_dir().unwrap_or_else(|| "（未获取）".into());
            let size = file_size("config.json");
            log("info", &format!("存储目录: {dir}"));
            if size == u64::MAX {
                log("info", "config.json: 不存在");
            } else {
                log("info", &format!("config.json: {size} 字节"));
            }
            Outcome::ok_msg("存储信息已输出")
        }
        "delete_config" => {
            if remove_file("config.json") {
                log("info", "config.json 已删除");
                Outcome::ok_msg("配置已删除")
            } else {
                Outcome::err(Code::NotFound, "删除失败（文件可能不存在）")
            }
        }
        other => {
            log("warn", &format!("未知动作: {other}"));
            Outcome::err(Code::Unsupported, "未知动作")
        }
    }
}

/* ---------------------- 宿主能力封装（安全包装） ---------------------- */

/// 发起「选择文件」请求，立即返回请求 ID。
///
/// **注意**：返回非 0 只代表宿主受理了请求，
/// 用户选了什么要通过 [`on_dialog_result`] 回调得知。
fn begin_pick_file(title: &str, filter: &str) -> Option<u64> {
    let host = STATE.host.get()?;
    let f = host.pick_file?;
    // 超时时长由插件决定，宿主到点回调 DialogResult::Timeout
    let id = unsafe {
        f(
            host.ctx,
            Str::new(title),
            Str::new(filter),
            PICK_TIMEOUT_SECS,
        )
    };
    if id == 0 {
        return None;
    }
    STATE.pending.lock().ok()?.push((
        id,
        PendingPick {
            started: std::time::Instant::now(),
            label: "选择文件",
            dialog: None,
        },
    ));
    Some(id)
}

/// 发起「选择目录」请求，立即返回请求 ID。
fn begin_pick_dir(title: &str) -> Option<u64> {
    let host = STATE.host.get()?;
    let f = host.pick_dir?;
    let id = unsafe { f(host.ctx, Str::new(title), PICK_TIMEOUT_SECS) };
    if id == 0 {
        return None;
    }
    STATE.pending.lock().ok()?.push((
        id,
        PendingPick {
            started: std::time::Instant::now(),
            label: "选择目录",
            dialog: None,
        },
    ));
    Some(id)
}

/// 发起「保存文件」请求，立即返回请求 ID。
fn begin_save_file(title: &str, default_name: &str, filter: &str) -> Option<u64> {
    let host = STATE.host.get()?;
    let f = host.save_file?;
    let id = unsafe {
        f(
            host.ctx,
            Str::new(title),
            Str::new(default_name),
            Str::new(filter),
            PICK_TIMEOUT_SECS,
        )
    };
    if id == 0 {
        return None;
    }
    STATE.pending.lock().ok()?.push((
        id,
        PendingPick {
            started: std::time::Instant::now(),
            label: "保存文件",
            dialog: None,
        },
    ));
    Some(id)
}

/// 发起「提示弹窗」请求，立即返回请求 ID。
///
/// 弹窗**点击外部不会关闭** —— 这是宿主的保证，必须显式点按钮。
/// 用户点完后，`on_dialog_result` 的 `path` 参数是**按钮序号**
/// （从 0 开始，字符串形式）。
///
/// - `buttons`：用 `|` 分隔，最后一个视为「确认 / 主要操作」
fn begin_dialog(
    kind: DialogKind,
    title: &str,
    body: &str,
    buttons: &str,
    label: &'static str,
) -> Option<u64> {
    let host = STATE.host.get()?;
    let f = host.show_dialog?;
    let id = unsafe {
        f(
            host.ctx,
            Str::new(title),
            Str::new(body),
            Str::new(buttons),
            PICK_TIMEOUT_SECS,
        )
    };
    if id == 0 {
        return None;
    }
    STATE.pending.lock().ok()?.push((
        id,
        PendingPick {
            started: std::time::Instant::now(),
            label,
            dialog: Some(kind),
        },
    ));
    Some(id)
}

/// 检查进行中的请求是否已超过插件自己的等待上限。
///
/// 超时的直接从表里摘掉 —— 之后再收到宿主的回调就直接忽略。
fn sweep_timeouts() -> Vec<(&'static str, u64)> {
    let mut expired = Vec::new();
    if let Ok(mut list) = STATE.pending.lock() {
        let limit = std::time::Duration::from_secs(PICK_TIMEOUT_SECS as u64);
        list.retain(|(id, p)| {
            if p.started.elapsed() >= limit {
                expired.push((p.label, *id));
                false
            } else {
                true
            }
        });
    }
    expired
}

/// 读取宿主数据目录。
fn data_dir() -> Option<String> {
    let host = STATE.host.get()?;
    let f = host.data_dir?;
    let mut buf = vec![0u8; 4096];
    let n = unsafe { f(host.ctx, buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    String::from_utf8(buf).ok()
}

/// 读取插件自身目录。
fn plugin_dir() -> Option<String> {
    let host = STATE.host.get()?;
    let f = host.plugin_dir?;
    let mut buf = vec![0u8; 4096];
    let n = unsafe { f(host.ctx, buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    String::from_utf8(buf).ok()
}

/// 写入设置项。
fn set_setting(key: &str, value: &str) -> bool {
    let Some(host) = STATE.host.get() else {
        return false;
    };
    let Some(f) = host.set_setting else {
        return false;
    };
    unsafe { f(host.ctx, Str::new(key), Str::new(value)) == 1 }
}

/* ---------------------- 专属存储（沙箱）封装 ---------------------- */

/// 插件专属存储目录（`config/plugins/<id>/`）。
///
/// 插件**不需要自己拼路径**，直接用它即可；
/// 即使想写别处也会被宿主拒绝。
fn storage_dir() -> Option<String> {
    let host = STATE.host.get()?;
    let f = host.storage_dir?;
    let mut buf = vec![0u8; 4096];
    let n = unsafe { f(host.ctx, buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    String::from_utf8(buf).ok()
}

/// 从专属目录读文件（`name` 为相对路径）。
fn read_file(name: &str) -> Option<String> {
    let host = STATE.host.get()?;
    let f = host.read_file?;
    let mut buf = vec![0u8; 256 * 1024];
    let n = unsafe { f(host.ctx, Str::new(name), buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    String::from_utf8(buf).ok()
}

/// 往专属目录写文件（覆盖，父目录自动创建）。
fn write_file(name: &str, data: &[u8]) -> bool {
    let Some(host) = STATE.host.get() else {
        return false;
    };
    let Some(f) = host.write_file else {
        return false;
    };
    unsafe { f(host.ctx, Str::new(name), data.as_ptr(), data.len()) == 1 }
}

/// 删除专属目录内的文件。
fn remove_file(name: &str) -> bool {
    let Some(host) = STATE.host.get() else {
        return false;
    };
    let Some(f) = host.remove_file else {
        return false;
    };
    unsafe { f(host.ctx, Str::new(name)) == 1 }
}

/// 查询专属目录内文件大小；不存在返回 `u64::MAX`。
fn file_size(name: &str) -> u64 {
    let Some(host) = STATE.host.get() else {
        return u64::MAX;
    };
    let Some(f) = host.file_size else {
        return u64::MAX;
    };
    unsafe { f(host.ctx, Str::new(name)) }
}

/// 简易时间戳（不引入 chrono，用系统时间格式化）。
fn chrono_like_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("Unix {secs}")
}

/// 释放资源：宿主在停用插件、卸载 DLL 前调用一次。
///
/// 真实插件应在这里关闭线程、释放句柄、flush 文件等。
unsafe extern "C" fn demo_shutdown() {
    log("info", "示例插件正在关闭");
    STATE.running.store(false, Ordering::SeqCst);
}

/// 插件 vtable（静态实例，生命周期与 DLL 相同）。
static VTABLE: PluginVtable = PluginVtable {
    id: Str::from_static("demo"),
    version: Str::from_static("0.2.0"),
    abi_version: ABI_VERSION,
    capabilities: caps::START
        | caps::STOP
        | caps::RESTART
        | caps::RELOAD
        | caps::STATUS
        | caps::ACTION,
    init: Some(demo_init),
    start: Some(demo_start),
    stop: Some(demo_stop),
    restart: Some(demo_restart),
    reload: Some(demo_reload),
    status: Some(demo_status),
    action: Some(demo_action),
    on_dialog_result: Some(demo_on_dialog_result),
    shutdown: Some(demo_shutdown),
};

/// 宿主把选择结果送回来了。
///
/// # 什么时候会被调用
///
/// - 用户选定了路径 → `result = Picked`，`path` 有效
/// - 用户主动取消 → `result = Cancelled`，`path` 为空
/// - 到了插件指定的超时 → `result = Timeout`，`path` 为空
///
/// # 返回值
///
/// 返回的 [`Outcome`] 会被宿主显示成**右下角弹窗**：
///
/// - `Outcome::ok()` —— 不弹窗
/// - `Outcome::ok_msg("已导入")` —— 弹成功提示
/// - `Outcome::err(Code::NotFound, "文件已删除")` —— 弹错误提示
///
/// 所以插件可以借这个回调告诉用户「选完了，正在处理」之类的消息，
/// 不必让用户去翻日志。
///
/// # 要注意的事
///
/// 1. 宿主**可能从任意线程**调用，这里必须自己加锁。
/// 2. 插件自己也会超时（[`PICK_TIMEOUT_SECS`]）。超时后我们已把请求
///    从表里摘掉，此时再收到回调就直接忽略 —— 这就是「插件自己的判断」。
/// 3. 回调里不要做耗时操作，否则会拖住宿主。
unsafe extern "C" fn demo_on_dialog_result(request_id: u64, result: i32, path: Str) -> Outcome {
    let path = unsafe { path.as_str() }.unwrap_or("").to_string();
    let kind = DialogResult::from_i32(result);

    // 顺带清理插件自己判定超时的请求
    let _ = sweep_timeouts();

    // 找这个请求；找不到说明插件自己已经超时放弃了
    let (label, dialog_kind) = {
        let Ok(mut list) = STATE.pending.lock() else {
            return Outcome::ok();
        };
        match list.iter().position(|(id, _)| *id == request_id) {
            Some(i) => {
                let (_, p) = list.remove(i);
                (p.label, p.dialog)
            }
            None => {
                log(
                    "warn",
                    &format!("收到未知/已超时请求 #{request_id} 的结果，忽略"),
                );
                // 静默忽略：不弹窗打扰用户
                return Outcome::ok();
            }
        }
    };

    // 这次要返回给宿主的提示（None = 不弹窗）
    let mut notice: Option<Outcome> = None;

    // ---- 弹窗类：path 是按钮序号 ----
    //
    // 约定：**最后一个按钮是确认/主要操作**，其余都算取消或次要。
    if let Some(dk) = dialog_kind {
        let idx: usize = path.trim().parse().unwrap_or(usize::MAX);
        let summary = match kind {
            Some(DialogResult::Picked) => {
                let text = match dk {
                    DialogKind::Confirm => {
                        if idx == 1 {
                            log("info", "确认弹窗：用户点了「确定」");
                            notice = Some(Outcome::ok_msg("你点了「确定」"));
                            "确认（按钮 1）".to_string()
                        } else {
                            log("info", "确认弹窗：用户点了「取消」");
                            notice = Some(Outcome::err_owned(
                                Code::Cancelled,
                                "你点了「取消」".to_string(),
                            ));
                            "取消（按钮 0）".to_string()
                        }
                    }
                    DialogKind::Notice => {
                        log("info", &format!("提示弹窗：用户点了按钮 {idx}"));
                        notice = Some(Outcome::ok_msg("已关闭提示"));
                        format!("已读（按钮 {idx}）")
                    }
                    DialogKind::Choice => {
                        let word = match idx {
                            0 => "取消",
                            1 => "稍后",
                            2 => "立即",
                            _ => "未知",
                        };
                        log("info", &format!("三选一弹窗：用户选了「{word}」"));
                        if idx == 2 {
                            notice = Some(Outcome::ok_msg("你选了「立即」"));
                        } else {
                            notice =
                                Some(Outcome::err_owned(Code::Cancelled, format!("你选了「{word}」")));
                        }
                        format!("选择「{word}」（按钮 {idx}）")
                    }
                };
                text
            }
            Some(DialogResult::Cancelled) => {
                log("info", &format!("{label} #{request_id} 被用户取消"));
                notice = Some(Outcome::err_owned(
                    Code::Cancelled,
                    format!("{label}已取消"),
                ));
                format!("{label}已取消")
            }
            Some(DialogResult::Timeout) => {
                log("warn", &format!("{label} #{request_id} 超时"));
                notice = Some(Outcome::err_owned(
                    Code::Internal,
                    format!("{label}已超时，请重新操作"),
                ));
                format!("{label}已超时，请重新操作")
            }
            None => {
                log(
                    "warn",
                    &format!("{label} #{request_id} 返回了未知结果 {result}"),
                );
                "未知结果".to_string()
            }
        };

        if let Ok(mut last) = STATE.last_result.lock() {
            *last = summary;
        }
        return notice.unwrap_or_else(Outcome::ok);
    }

    // ---- 选择类：path 是选中的路径 ----
    let summary = match kind {
        Some(DialogResult::Picked) => {
            log("info", &format!("{label} #{request_id} 完成: {path}"));
            // 「保存文件」的请求：拿到路径后真的写进去
            if label == "保存文件" && !path.is_empty() {
                let content = format!(
                    "辞零面版插件示例\n导出时间: {}\n累计启动次数: {}\n",
                    chrono_like_now(),
                    STATE.start_count.load(Ordering::SeqCst)
                );
                match std::fs::write(&path, &content) {
                    Ok(()) => {
                        log("info", &format!("已写入: {path}"));
                        // 返回带消息的 Outcome → 宿主弹右下角提示
                        notice = Some(Outcome::ok_owned(format!("已导出到 {path}")));
                    }
                    Err(e) => {
                        log("error", &format!("写入失败: {e}"));
                        notice = Some(Outcome::err_owned(Code::Denied, format!("写入失败: {e}")));
                    }
                }
            } else {
                notice = Some(Outcome::ok_owned(format!("{label}完成")));
            }
            format!("{label}完成: {path}")
        }
        Some(DialogResult::Cancelled) => {
            log("info", &format!("{label} #{request_id} 被用户取消"));
            // 取消用 Cancelled 码：既不是成功也不是故障，宿主显示成黄色提示
            notice = Some(Outcome::err_owned(
                Code::Cancelled,
                format!("{label}已取消"),
            ));
            format!("{label}已取消")
        }
        Some(DialogResult::Timeout) => {
            log("warn", &format!("{label} #{request_id} 超时"));
            notice = Some(Outcome::err_owned(
                Code::Internal,
                format!("{label}已超时，请重新操作"),
            ));
            format!("{label}已超时，请重新操作")
        }
        None => {
            log(
                "warn",
                &format!("{label} #{request_id} 返回了未知结果 {result}"),
            );
            "未知结果".to_string()
        }
    };

    if let Ok(mut last) = STATE.last_result.lock() {
        *last = summary;
    }

    notice.unwrap_or_else(Outcome::ok)
}

/// **入口函数**：宿主加载 DLL 后第一个调用的函数。
///
/// 必须用 `#[no_mangle]` + `extern "C"` 导出，名字必须与
/// `plugin.toml` 的 `[lib] entry` 一致（默认 `cezero_plugin_entry`）。
#[no_mangle]
pub extern "C" fn cezero_plugin_entry() -> *const PluginVtable {
    &VTABLE as *const _
}
