//! 辞零面版插件 ABI。
//!
//! 宿主（`cezero-core`）与插件 DLL 都依赖本 crate，保证双方的接口定义
//! 完全一致。接口刻意设计为 **纯 C ABI**：
//!
//! - 只用 `extern "C"` 函数与 `#[repr(C)]` 结构体；
//! - 不跨 DLL 边界传递 Rust 的 `String` / `Vec` / trait object，
//!   避免两套分配器互相释放导致崩溃；
//! - 字符串统一用「指针 + 长度」的 UTF-8 视图 [`Str`]，由 DLL 侧持有
//!   静态生命周期或由宿主回调分配。
//!
//! # 生命周期
//!
//! ```text
//! 宿主                          插件 DLL
//! ----                          --------
//! LoadLibrary / dlopen   ─────▶ cezero_plugin_entry()  取到 vtable
//! cezero_plugin_init     ─────▶ 初始化（读取设置、准备资源）
//! cezero_plugin_start    ─────▶ 启动服务
//! cezero_plugin_status   ─────▶ 查询状态
//! cezero_plugin_action   ─────▶ 执行自定义动作
//! cezero_plugin_stop     ─────▶ 停止服务
//! cezero_plugin_shutdown ─────▶ 释放资源
//! FreeLibrary / dlclose  ─────▶ 卸载
//! ```
//!
//! **DLL 只在插件被启用时加载，停用或退出时卸载。**

#![deny(missing_docs)]

/// ABI 版本。宿主会校验插件返回的版本必须完全相等。
///
/// 任何破坏兼容性的改动都必须递增此版本。
/// 插件接口版本。
///
/// # 版本历史
///
/// - **1**：`pick_file` / `pick_dir` / `save_file` 是**阻塞**调用，
///   宿主一直等到用户选择或超时才返回结果。
/// - **2**：改为**异步**。发起选择立刻返回请求 ID，结果通过
///   [`PluginVtable::on_dialog_result`] 回调异步送回。
///
/// 为什么要改：阻塞式会让插件的整个动作卡住（用户可能几分钟都不选），
/// 而插件无法区分「用户还在挑」和「已经放弃了」。
/// 改成异步后，插件自己决定等多久、超时怎么处理，宿主只负责把
/// 「已选择 / 已取消 / 已过期」如实送回来。
pub const ABI_VERSION: u32 = 2;

/// 跨边界字符串视图：UTF-8 字节指针 + 长度（**不含**结尾 NUL）。
///
/// 指针由提供方保证在其声明的作用域内有效。宿主调用插件时传的字符串
/// 由宿主保证在调用期间有效；插件返回的字符串应为 `'static`。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Str {
    /// UTF-8 字节起始地址，可为空指针（配合 `len = 0` 表示空串）
    pub ptr: *const u8,
    /// 字节长度
    pub len: usize,
}

impl Str {
    /// 空字符串。
    pub const EMPTY: Str = Str {
        ptr: std::ptr::null(),
        len: 0,
    };

    /// 从 `'static` 字符串常量构造（插件侧返回字符串时使用）。
    pub const fn from_static(s: &'static str) -> Self {
        Self {
            ptr: s.as_ptr(),
            len: s.len(),
        }
    }

    /// 从字符串切片构造。调用方需保证切片在跨边界使用期间存活。
    pub fn new(s: &str) -> Self {
        Self {
            ptr: s.as_ptr(),
            len: s.len(),
        }
    }

    /// 转为 `&str`。空指针或非 UTF-8 时返回 `None`。
    ///
    /// # Safety
    ///
    /// 调用方必须保证 `ptr` 指向至少 `len` 字节的可读内存。
    pub unsafe fn as_str(&self) -> Option<&str> {
        if self.ptr.is_null() || self.len == 0 {
            return Some("");
        }
        let bytes = unsafe { std::slice::from_raw_parts(self.ptr, self.len) };
        std::str::from_utf8(bytes).ok()
    }
}

/// 把 `&str` 转成 [`Str`]。
impl From<&str> for Str {
    fn from(s: &str) -> Self {
        Str::new(s)
    }
}

/// 插件能力位标志。
pub mod caps {
    /// 支持启动服务
    pub const START: u32 = 1 << 0;
    /// 支持停止服务
    pub const STOP: u32 = 1 << 1;
    /// 支持重启
    pub const RESTART: u32 = 1 << 2;
    /// 支持重载配置
    pub const RELOAD: u32 = 1 << 3;
    /// 支持状态探测
    pub const STATUS: u32 = 1 << 4;
    /// 支持自定义动作
    pub const ACTION: u32 = 1 << 5;
}

/// 插件返回的状态码。
///
/// 状态码是**规范**，前端据此决定怎么展示（绿色 / 黄色 / 红色）；
/// [`Outcome::message`] 只是可选的补充说明。
///
/// | 码 | 名称 | 含义 | 前端表现 |
/// |---|---|---|---|
/// | `0` | `Ok` | 成功 | 绿色 |
/// | `-1` | `NotInitialized` | 插件未初始化 | 红色 |
/// | `-2` | `AlreadyRunning` | 服务已在运行 | 红色 |
/// | `-3` | `NotRunning` | 服务未运行 | 红色 |
/// | `-4` | `Unsupported` | 不支持该操作 | 红色 |
/// | `-5` | `InvalidArg` | 参数非法 | 红色 |
/// | `-6` | `Internal` | 内部错误 | 红色 |
/// | `-7` | `NotFound` | 文件 / 资源不存在 | 红色 |
/// | `-8` | `Denied` | 权限不足 | 红色 |
/// | `-9` | `Cancelled` | 用户主动取消 | **黄色** |
///
/// # 消息可以留空
///
/// [`Outcome::ok`] 不带消息。宿主**不会**替你编一句「动作已执行」，
/// 前端直接按状态码显示「成功」。要说什么由插件决定。
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    /// 成功
    Ok = 0,
    /// 未初始化
    NotInitialized = -1,
    /// 已在运行
    AlreadyRunning = -2,
    /// 未在运行
    NotRunning = -3,
    /// 不支持该操作
    Unsupported = -4,
    /// 参数非法
    InvalidArg = -5,
    /// 内部错误
    Internal = -6,
    /// 文件 / 资源不存在
    NotFound = -7,
    /// 权限不足（例如被沙箱拒绝）
    Denied = -8,
    /// 操作被取消（用户主动放弃，**不算错误**）
    ///
    /// 用于「用户点了取消」这类场景：既不是成功，也不是故障。
    /// 宿主会把它显示成黄色警告提示，而不是红色错误。
    Cancelled = -9,
}

impl Code {
    /// 从 C 侧传入的整数还原；未知值返回 `None`。
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Ok),
            -1 => Some(Self::NotInitialized),
            -2 => Some(Self::AlreadyRunning),
            -3 => Some(Self::NotRunning),
            -4 => Some(Self::Unsupported),
            -5 => Some(Self::InvalidArg),
            -6 => Some(Self::Internal),
            -7 => Some(Self::NotFound),
            -8 => Some(Self::Denied),
            -9 => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// 转为可读文案。
    pub fn message(self) -> &'static str {
        match self {
            Code::Ok => "成功",
            Code::NotInitialized => "插件未初始化",
            Code::AlreadyRunning => "服务已在运行",
            Code::NotRunning => "服务未运行",
            Code::Unsupported => "插件不支持该操作",
            Code::InvalidArg => "参数非法",
            Code::Internal => "插件内部错误",
            Code::NotFound => "文件或资源不存在",
            Code::Denied => "权限不足或路径被拒绝",
            Code::Cancelled => "操作已取消",
        }
    }
}

/// 操作结果：结果码 + 附带消息。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Outcome {
    /// 结果码
    pub code: i32,
    /// 附加说明（失败原因 / 提示），可为空
    pub message: Str,
}

impl Outcome {
    /// 成功，无附加消息。
    pub const fn ok() -> Self {
        Self {
            code: Code::Ok as i32,
            message: Str::EMPTY,
        }
    }

    /// 成功并附带消息。
    pub const fn ok_msg(msg: &'static str) -> Self {
        Self {
            code: Code::Ok as i32,
            message: Str::from_static(msg),
        }
    }

    /// 成功并附带**运行时构造**的消息。
    ///
    /// 与 [`Outcome::ok_msg`] 的区别：那个只收 `&'static str`（编译期常量），
    /// 这个可以传 `format!` 出来的字符串。
    ///
    /// # 注意
    ///
    /// 字符串会被 `Box::leak` 成静态引用，**每次调用泄漏一小块内存**。
    /// 动作返回值只被宿主读一次，量很小可以接受；
    /// 但不要在循环里反复调用（比如每秒上千次）。
    pub fn ok_owned(msg: String) -> Self {
        Self {
            code: Code::Ok as i32,
            message: Str::from_static(Box::leak(msg.into_boxed_str())),
        }
    }

    /// 失败并附带**运行时构造**的消息。
    ///
    /// 内存语义同 [`Outcome::ok_owned`]。
    pub fn err_owned(code: Code, msg: String) -> Self {
        Self {
            code: code as i32,
            message: Str::from_static(Box::leak(msg.into_boxed_str())),
        }
    }

    /// 失败。
    pub const fn err(code: Code, msg: &'static str) -> Self {
        Self {
            code: code as i32,
            message: Str::from_static(msg),
        }
    }

    /// 是否成功。
    pub fn is_ok(&self) -> bool {
        self.code == Code::Ok as i32
    }
}

/// 插件运行状态。
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Status {
    /// 1 = 运行中，0 = 已停止
    pub running: u8,
    /// 进程 PID（0 表示无）
    pub pid: u32,
    /// 监听端口（0 表示无）
    pub port: u16,
    /// 已运行秒数（0 表示未知）
    pub uptime_secs: u64,
    /// 展示文案，例如「运行中 · 端口 8080」
    pub message: Str,
}

impl Status {
    /// 已停止。
    pub const fn stopped() -> Self {
        Self {
            running: 0,
            pid: 0,
            port: 0,
            uptime_secs: 0,
            message: Str::from_static("已停止"),
        }
    }

    /// 运行中。
    pub const fn running(pid: u32, port: u16) -> Self {
        Self {
            running: 1,
            pid,
            port,
            uptime_secs: 0,
            message: Str::from_static("运行中"),
        }
    }

    /// 是否运行中。
    pub fn is_running(&self) -> bool {
        self.running != 0
    }
}

/// 宿主提供给插件的回调（写日志、读设置）。
///
/// 插件通过它向面板上报日志、读取用户在面板里填写的设置值，
/// 而不必自己处理日志文件与配置存储。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostApi {
    /// 上下文指针，宿主自用，插件不得解引用
    pub ctx: *mut core::ffi::c_void,

    /// 写日志。`level` 取 `"info"` / `"warn"` / `"error"` / `"debug"`。
    pub log: Option<unsafe extern "C" fn(ctx: *mut core::ffi::c_void, level: Str, message: Str)>,

    /// 读取设置项，返回值为插件提供的缓冲区（由宿主写入）。
    ///
    /// 找到时返回 1 并把 UTF-8 内容写入 `buf`（容量 `cap`，含结尾 NUL），
    /// 返回实际写入的字节数（不含 NUL）；找不到或缓冲区不足返回 0。
    pub get_setting: Option<
        unsafe extern "C" fn(
            ctx: *mut core::ffi::c_void,
            key: Str,
            buf: *mut u8,
            cap: usize,
        ) -> usize,
    >,

    /// 设置设置项（写回面板配置）。
    ///
    /// 成功返回 1，失败返回 0。
    pub set_setting:
        Option<unsafe extern "C" fn(ctx: *mut core::ffi::c_void, key: Str, value: Str) -> i32>,

    /* ---------------- 文件 / 目录选择（异步） ----------------
     *
     * 这三个函数**立即返回**，不等用户选择：
     *
     *   1. 插件调用 `pick_file(...)`，拿到一个非空请求 ID
     *   2. 宿主把请求交给前端，用户开始浏览
     *   3. 用户点了「确定」或「取消」，或者到了插件指定的超时时间，
     *      宿主调用 `PluginVtable::on_dialog_result(request_id, result, path)`
     *   4. 插件在回调里按 ID 找到自己的请求并处理结果
     *
     * 返回 0 表示**发起失败**（比如面板没打开、没有可用前端）。
     * 返回非 0 只代表「请求已受理」，**不代表用户选了什么**。
     *
     * # 超时由插件决定
     *
     * `timeout_secs` 是插件希望等多久（秒）。宿主到点后：
     *
     * - 回调 `DialogResult::Timeout`
     * - 把这个 ID 从待处理表里删掉（之后这个 ID 不再有效）
     *
     * **自动续期**：如果到 50% 时用户还在浏览（前端一直在轮询、
     * 选取器还开着），宿主会自动把截止时间再延长一个完整的
     * `timeout_secs`。这样用户慢慢挑不会被打断，
     * 而真正没人管的时候又能及时清理。
     *
     * `timeout_secs` 传 0 表示用宿主默认值（600 秒）。
     */
    /// 发起「选择文件」请求，立即返回请求 ID。
    ///
    /// - `title`：对话框标题
    /// - `filter`：文件过滤器，格式 `"文本文件|*.txt;*.md|所有文件|*.*"`，可为空
    /// - `timeout_secs`：插件希望等多久（秒），0 表示用宿主默认值
    ///
    /// 返回请求 ID（非 0 表示已受理，0 表示发起失败）。
    /// 结果通过 [`PluginVtable::on_dialog_result`] 回调送回。
    pub pick_file: Option<
        unsafe extern "C" fn(
            ctx: *mut core::ffi::c_void,
            title: Str,
            filter: Str,
            timeout_secs: u32,
        ) -> u64,
    >,

    /// 发起「选择目录」请求，立即返回请求 ID。
    ///
    /// 返回值语义同 [`HostApi::pick_file`]。
    pub pick_dir: Option<
        unsafe extern "C" fn(ctx: *mut core::ffi::c_void, title: Str, timeout_secs: u32) -> u64,
    >,

    /// 发起「保存文件」请求，立即返回请求 ID。
    ///
    /// - `default_name`：默认文件名，可为空
    ///
    /// 返回值语义同 [`HostApi::pick_file`]。
    pub save_file: Option<
        unsafe extern "C" fn(
            ctx: *mut core::ffi::c_void,
            title: Str,
            default_name: Str,
            filter: Str,
            timeout_secs: u32,
        ) -> u64,
    >,

    /// 读取宿主数据目录（插件可在此存放自己的数据）。
    ///
    /// 返回值语义同 [`HostApi::pick_file`]。
    pub data_dir: Option<
        unsafe extern "C" fn(ctx: *mut core::ffi::c_void, buf: *mut u8, cap: usize) -> usize,
    >,

    /// 读取插件自身所在目录。
    ///
    /// 返回值语义同 [`HostApi::pick_file`]。
    pub plugin_dir: Option<
        unsafe extern "C" fn(ctx: *mut core::ffi::c_void, buf: *mut u8, cap: usize) -> usize,
    >,

    /* ---------------- 提示弹窗 ----------------
     *
     * 插件想让用户「确认一件事」时用这个：弹出面板风格的美观弹窗，
     * 里面是插件给的标题 / 正文 / 按钮。
     *
     * 和 `pick_file` 一样是**异步**的：发起后立即返回请求 ID，
     * 用户点完按钮才通过 [`PluginVtable::on_dialog_result`] 回调
     * 把「点了哪个按钮」送回来。这样插件不会阻塞宿主线程。
     *
     * 弹窗**点击外部不会关闭** —— 必须显式点某个按钮，
     * 避免用户误触把正在进行的操作丢掉。
     */
    /// 发起「提示弹窗」请求，立即返回请求 ID。
    ///
    /// - `title`：弹窗标题
    /// - `body`：正文（纯文本，换行用 `\n`）
    /// - `buttons`：按钮文字，用 `|` 分隔，如 `"取消|确定"`
    ///   第一个按钮视为「取消/次要」，最后一个视为「确认/主要」
    /// - `timeout_secs`：插件希望等多久（秒），0 表示用宿主默认值
    ///
    /// 返回值语义同 [`HostApi::pick_file`]。
    ///
    /// 回调到达时 `path` 参数是**被点击按钮的序号**（从 0 开始，
    /// 字符串形式），用户没点按钮就超时则 `result = Timeout`。
    pub show_dialog: Option<
        unsafe extern "C" fn(
            ctx: *mut core::ffi::c_void,
            title: Str,
            body: Str,
            buttons: Str,
            timeout_secs: u32,
        ) -> u64,
    >,

    /* ---------------- 插件专属存储（沙箱） ----------------
     *
     * 以下四个回调把插件的文件读写限制在
     * `<数据目录>/config/plugins/<插件id>/` 之内，
     * 插件无法通过 `..` 或绝对路径逃出该目录。
     *
     * 这样插件既不需要自己拼路径，也不会污染面板其它文件。
     */
    /// 获取插件专属存储目录（绝对路径）。
    ///
    /// 形如 `<数据目录>/config/plugins/<插件id>/`，宿主保证已创建。
    /// 返回值语义同 [`HostApi::pick_file`]。
    pub storage_dir: Option<
        unsafe extern "C" fn(ctx: *mut core::ffi::c_void, buf: *mut u8, cap: usize) -> usize,
    >,

    /// 从插件专属目录读取文件。
    ///
    /// - `name`：相对路径（如 `"data.txt"`、`"sub/a.json"`），
    ///   不允许 `..`、绝对路径、盘符
    /// - `buf` / `cap`：读出的内容写入此缓冲区
    ///
    /// 成功返回读到的字节数；文件不存在、越界或缓冲区不足返回 0。
    pub read_file: Option<
        unsafe extern "C" fn(
            ctx: *mut core::ffi::c_void,
            name: Str,
            buf: *mut u8,
            cap: usize,
        ) -> usize,
    >,

    /// 向插件专属目录写入文件（覆盖）。
    ///
    /// `name` 规则同 [`HostApi::read_file`]。父目录会自动创建。
    /// 成功返回 1，失败返回 0。
    pub write_file: Option<
        unsafe extern "C" fn(
            ctx: *mut core::ffi::c_void,
            name: Str,
            data: *const u8,
            len: usize,
        ) -> i32,
    >,

    /// 删除插件专属目录内的文件。
    ///
    /// 成功返回 1，失败返回 0。
    pub remove_file: Option<unsafe extern "C" fn(ctx: *mut core::ffi::c_void, name: Str) -> i32>,

    /// 查询插件专属目录内某个文件的大小（字节）。
    ///
    /// 文件不存在返回 `u64::MAX`。
    pub file_size: Option<unsafe extern "C" fn(ctx: *mut core::ffi::c_void, name: Str) -> u64>,
}

impl HostApi {
    /// 空实现（测试用）。
    pub const fn empty() -> Self {
        Self {
            ctx: core::ptr::null_mut(),
            log: None,
            get_setting: None,
            set_setting: None,
            pick_file: None,
            pick_dir: None,
            save_file: None,
            show_dialog: None,
            data_dir: None,
            plugin_dir: None,
            storage_dir: None,
            read_file: None,
            write_file: None,
            remove_file: None,
            file_size: None,
        }
    }
}

// SAFETY: 这些结构体只承载函数指针与只读字符串视图。
// 裸指针（`ctx`、`Str::ptr`）指向的内存由宿主保证在其生命周期内有效，
// 且宿主对插件的所有调用都是串行的。
// 因此可以安全地跨线程共享。
unsafe impl Send for Str {}
unsafe impl Sync for Str {}
unsafe impl Send for HostApi {}
unsafe impl Sync for HostApi {}
unsafe impl Send for PluginVtable {}
unsafe impl Sync for PluginVtable {}
unsafe impl Send for Status {}
unsafe impl Sync for Status {}
unsafe impl Send for Outcome {}
unsafe impl Sync for Outcome {}

/// 插件实例的 vtable。
///
/// 由插件 DLL 以 `'static` 生命周期返回，宿主在 DLL 加载期间调用。
/// 所有函数指针都可为 `None`，表示插件不支持该操作。
#[repr(C)]
pub struct PluginVtable {
    /// 插件 ID（必须与 `plugin.toml` 的 `id` 一致）
    pub id: Str,
    /// 插件版本
    pub version: Str,
    /// ABI 版本，必须等于 [`ABI_VERSION`]
    pub abi_version: u32,
    /// 能力位标志（见 [`caps`]）
    pub capabilities: u32,

    /// 初始化。宿主在启用插件、加载 DLL 后立即调用一次。
    pub init: Option<unsafe extern "C" fn(host: *const HostApi) -> Outcome>,

    /// 启动服务。
    pub start: Option<unsafe extern "C" fn() -> Outcome>,

    /// 停止服务。
    pub stop: Option<unsafe extern "C" fn() -> Outcome>,

    /// 重启服务。
    pub restart: Option<unsafe extern "C" fn() -> Outcome>,

    /// 重载配置。
    pub reload: Option<unsafe extern "C" fn() -> Outcome>,

    /// 查询状态。
    pub status: Option<unsafe extern "C" fn() -> Status>,

    /// 执行自定义动作。`action` 为 `plugin.toml` 中声明的动作 id。
    pub action: Option<unsafe extern "C" fn(action: Str) -> Outcome>,

    /// 选择请求的结果回调（ABI 2 新增）。
    ///
    /// 宿主在以下时机调用：
    /// - 用户选定了路径 → `result = DialogResult::Picked`，`path` 有效
    /// - 用户主动取消 → `result = DialogResult::Cancelled`，`path` 为空
    /// - 到了插件指定的超时 → `result = DialogResult::Timeout`，`path` 为空
    ///
    /// `request_id` 是 [`HostApi::pick_file`] 等返回的那个 ID，
    /// 插件用它对应回自己的请求。
    ///
    /// # 返回值会显示成右下角弹窗
    ///
    /// - `Outcome::ok()` —— 不弹窗（静默处理完）
    /// - `Outcome::ok_msg("已导入 3 个文件")` —— 弹成功提示
    /// - `Outcome::err(Code::NotFound, "文件已被删除")` —— 弹错误提示
    ///
    /// 消息为空时不弹窗，所以不想打扰用户就返回 [`Outcome::ok`]。
    ///
    /// # 线程
    ///
    /// 宿主**可能**从任意线程调用，插件实现里要自己加锁。
    /// 回调里不要做耗时操作（会拖住宿主的清理流程）。
    ///
    /// 为 `None` 时宿主会直接丢弃结果，插件也就永远收不到通知 ——
    /// 所以要用异步选择的插件**必须**实现这个回调。
    pub on_dialog_result:
        Option<unsafe extern "C" fn(request_id: u64, result: i32, path: Str) -> Outcome>,

    /// 释放资源。宿主在停用插件、卸载 DLL 前调用一次。
    pub shutdown: Option<unsafe extern "C" fn()>,
}

/// 选择请求的最终结果。
///
/// 通过 [`PluginVtable::on_dialog_result`] 异步送回插件。
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogResult {
    /// 用户选定了路径，`path` 参数有效
    Picked = 0,
    /// 用户主动取消（点了取消 / 关掉选取器）
    Cancelled = 1,
    /// 请求超时（插件发起时指定的时长已到）
    ///
    /// 这是**通知**，不是「用户取消」。插件应当据此提示用户重新操作。
    Timeout = 2,
}

impl DialogResult {
    /// 从 C 侧传入的整数还原；未知值返回 `None`。
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Picked),
            1 => Some(Self::Cancelled),
            2 => Some(Self::Timeout),
            _ => None,
        }
    }

    /// 便于日志输出的短名称。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Picked => "picked",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
        }
    }
}

/// 插件 DLL 必须导出的入口函数名。
///
/// ```rust,ignore
/// #[no_mangle]
/// pub extern "C" fn cezero_plugin_entry() -> *const cezero_plugin_abi::PluginVtable {
///     // 返回插件自己的 vtable 静态实例
///     std::ptr::addr_of!(MY_VTABLE)
/// }
/// ```
pub const ENTRY_SYMBOL: &str = "cezero_plugin_entry";

/// 入口函数签名。
pub type EntryFn = unsafe extern "C" fn() -> *const PluginVtable;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn str_roundtrip() {
        let s = Str::from_static("你好");
        assert_eq!(unsafe { s.as_str() }, Some("你好"));
        assert_eq!(unsafe { Str::EMPTY.as_str() }, Some(""));
    }

    #[test]
    fn outcome_codes() {
        assert!(Outcome::ok().is_ok());
        assert!(!Outcome::err(Code::Internal, "boom").is_ok());
        assert_eq!(Code::Unsupported as i32, -4);
    }

    #[test]
    fn status_helpers() {
        assert!(!Status::stopped().is_running());
        assert!(Status::running(123, 8080).is_running());
    }
}
