//! 站点管理（虚拟主机）。
//!
//! # 目录布局
//!
//! ```text
//! runtime/conf/
//! ├── nginx.conf              主配置（末尾 include vhost/*.conf）
//! ├── vhost/
//! │   ├── example.com.conf    每个站点一个文件
//! │   └── test.local.conf
//! ├── cert/
//! │   └── example.com/
//! │       ├── fullchain.pem
//! │       └── privkey.pem
//! └── rewrite/
//!     └── example.com.conf    伪静态规则
//! ```
//!
//! # 为什么一个站点一个文件
//!
//! 主配置末尾 `include vhost/*.conf`，新增/修改站点只动自己的文件，
//! 不会因为一次写入失败把其它站点一起弄坏。宝塔也是这个思路。
//!
//! # 元数据
//!
//! Nginx 的 conf 是纯文本，没有地方存「站点标题」「创建时间」这类信息。
//! 所以另存一份 `<站点>.json` 到 vhost 目录旁边，conf 从它生成。
//! 这样页面读到的是结构化数据，不用去解析 conf 文本。

use std::path::{Path, PathBuf};

use cezero_plugin_abi::Outcome;

use crate::{config_path, json_escape, log, run_nginx, runtime_dir, set_setting};

/* ============================ 数据模型 ============================ */

/// 一条反向代理规则。
///
/// 一个站点可以配多条：`/api` 转后端 A、`/img` 转后端 B，
/// 其余走静态。路径按前缀匹配。
#[derive(Debug, Clone)]
pub struct ProxyRule {
    /// 匹配路径，如 `/`、`/api`
    pub path: String,
    /// 目标地址，如 `http://127.0.0.1:3000`
    pub pass: String,
}

impl ProxyRule {
    pub fn new(path: &str, pass: &str) -> Self {
        Self {
            path: path.to_string(),
            pass: pass.to_string(),
        }
    }

    /// 匹配路径规范化：空 → `/`，没有前导斜杠就补上。
    pub fn normalized_path(&self) -> String {
        let p = self.path.trim();
        if p.is_empty() {
            "/".to_string()
        } else if p.starts_with('/') {
            p.to_string()
        } else {
            format!("/{p}")
        }
    }

    pub fn is_valid(&self) -> bool {
        !self.pass.trim().is_empty()
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"path\":\"{}\",\"pass\":\"{}\"}}",
            json_escape(&self.normalized_path()),
            json_escape(self.pass.trim())
        )
    }
}

/// 一个站点的完整配置。
///
/// 字段全部可选/有默认值，方便从 JSON 反序列化时容忍缺字段。
#[derive(Debug, Clone)]
pub struct Site {
    /// 站点标识，也是 conf 文件名（不含扩展名）。
    ///
    /// 用主域名，比如 `example.com`。改名等于删旧建新。
    pub id: String,
    /// 备注名，显示在列表里。空则用 `id`。
    pub name: String,
    /// 是否启用（停用 = 文件改名为 `.conf.disabled`）
    pub enabled: bool,
    /// 绑定的域名，第一个是主域名
    pub domains: Vec<String>,
    /// 监听端口
    pub port: u16,
    /// 是否同时监听 HTTPS
    pub ssl: bool,
    /// HTTPS 端口（默认 443）
    pub ssl_port: u16,
    /// 站点根目录（空 = 默认 `<exe 目录>/www/<站点>`）
    pub root: String,
    /// 是否启用 PHP
    pub php: bool,
    /// PHP-FPM 端口（默认 9000）
    pub php_port: u16,
    /// 首页文件顺序
    pub index: Vec<String>,
    /// 伪静态规则名（空 = 不启用）
    pub rewrite: String,
    /// 是否开启 gzip
    pub gzip: bool,
    /// 静态资源缓存天数（0 = 不设置）
    pub expires_days: u32,
    /// 客户端最大上传体积（如 `50m`，空 = 不设置）
    pub client_max_body_size: String,
    /// 强制 HTTPS
    pub force_https: bool,
    /// 自定义 404 页面（开关）
    pub error_404: bool,
    /// 404 页面文件名（默认 `404.html`）
    pub error_404_page: String,
    /// 自定义 502 页面（开关）
    pub error_502: bool,
    /// 502 页面文件名（默认 `502.html`）
    pub error_502_page: String,
    /// 反向代理规则（可多条，按顺序生成 location）
    pub proxies: Vec<ProxyRule>,
    /// 反代时是否转发真实 IP 头
    pub proxy_headers: bool,
    /// 访问日志路径（空 = 用默认）
    pub access_log: String,
    /// 错误日志路径（空 = 用默认）
    pub error_log: String,
    /// 证书文件路径（相对 runtime/conf 或绝对路径）
    pub ssl_cert: String,
    /// 私钥文件路径
    pub ssl_key: String,
    /// 创建时间（Unix 秒，字符串形式方便直接塞 JSON）
    pub created_at: String,
    /// 备注
    pub remark: String,
}

impl Site {
    /// 从 JSON 文本解析。
    ///
    /// 手写解析器：插件不能依赖 serde（会增加 DLL 体积和编译时间），
    /// 而且这里的结构很简单，没必要上完整 JSON 库。
    pub fn from_json(text: &str) -> Result<Self, String> {
        let v = crate::json::parse(text)?;
        let obj = v.as_object().ok_or("站点数据必须是 JSON 对象")?;

        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if id.is_empty() {
            return Err("缺少站点标识 id".into());
        }

        Ok(Self {
            id,
            name: obj.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            enabled: obj.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
            domains: obj
                .get("domains")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            port: obj
                .get("port")
                .and_then(|v| v.as_u64())
                .unwrap_or(80)
                .clamp(1, 65535) as u16,
            ssl: obj.get("ssl").and_then(|v| v.as_bool()).unwrap_or(false),
            ssl_port: obj
                .get("ssl_port")
                .and_then(|v| v.as_u64())
                .unwrap_or(443)
                .clamp(1, 65535) as u16,
            root: obj.get("root").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            php: obj.get("php").and_then(|v| v.as_bool()).unwrap_or(false),
            php_port: obj
                .get("php_port")
                .and_then(|v| v.as_u64())
                .unwrap_or(9000)
                .clamp(1, 65535) as u16,
            index: obj
                .get("index")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_else(|| vec!["index.html".into(), "index.htm".into()]),
            rewrite: obj.get("rewrite").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            gzip: obj.get("gzip").and_then(|v| v.as_bool()).unwrap_or(true),
            expires_days: obj
                .get("expires_days")
                .and_then(|v| v.as_u64())
                .unwrap_or(30) as u32,
            client_max_body_size: obj
                .get("client_max_body_size")
                .and_then(|v| v.as_str())
                .unwrap_or("50m")
                .to_string(),
            force_https: obj.get("force_https").and_then(|v| v.as_bool()).unwrap_or(false),
            error_404: obj.get("error_404").and_then(|v| v.as_bool()).unwrap_or(true),
            error_404_page: obj
                .get("error_404_page")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            error_502: obj.get("error_502").and_then(|v| v.as_bool()).unwrap_or(false),
            error_502_page: obj
                .get("error_502_page")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            proxies: obj
                .get("proxies")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| {
                            let o = x.as_object()?;
                            let path = o.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                            let pass = o.get("pass").and_then(|v| v.as_str()).unwrap_or("");
                            if pass.trim().is_empty() {
                                return None;
                            }
                            Some(ProxyRule::new(path, pass))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            proxy_headers: obj
                .get("proxy_headers")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
            access_log: obj.get("access_log").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            error_log: obj.get("error_log").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            ssl_cert: obj.get("ssl_cert").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            ssl_key: obj.get("ssl_key").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            created_at: obj
                .get("created_at")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            remark: obj.get("remark").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        })
    }

    /// 序列化成 JSON（单行），用于**持久化**。
    ///
    /// 注意这里存的是 `root` 的**原始值**，不是 `effective_root()`。
    /// 用户留空时存空字符串，读回来再算默认目录 —— 这样换安装位置
    /// 站点目录能自动跟着走。如果这里存算好的绝对路径，就等于把
    /// 「跟随默认」变成了「写死」。
    ///
    /// 要展示给前端时用 [`Site::to_json_view`]。
    pub fn to_json(&self) -> String {
        let domains = self
            .domains
            .iter()
            .map(|d| format!("\"{}\"", json_escape(d)))
            .collect::<Vec<_>>()
            .join(",");
        let index = self
            .index
            .iter()
            .map(|d| format!("\"{}\"", json_escape(d)))
            .collect::<Vec<_>>()
            .join(",");

        format!(
            concat!(
                "{{",
                "\"id\":\"{id}\",",
                "\"name\":\"{name}\",",
                "\"enabled\":{enabled},",
                "\"domains\":[{domains}],",
                "\"port\":{port},",
                "\"ssl\":{ssl},",
                "\"ssl_port\":{ssl_port},",
                "\"root\":\"{root}\",",
                "\"php\":{php},",
                "\"php_port\":{php_port},",
                "\"index\":[{index}],",
                "\"rewrite\":\"{rewrite}\",",
                "\"gzip\":{gzip},",
                "\"expires_days\":{expires},",
                "\"client_max_body_size\":\"{cmbs}\",",
                "\"force_https\":{force_https},",
                "\"error_404\":{error_404},",
                "\"error_404_page\":\"{error_404_page}\",",
                "\"error_502\":{error_502},",
                "\"error_502_page\":\"{error_502_page}\",",
                "\"proxies\":[{proxies}],",
                "\"proxy_headers\":{proxy_headers},",
                "\"access_log\":\"{access_log}\",",
                "\"error_log\":\"{error_log}\",",
                "\"ssl_cert\":\"{ssl_cert}\",",
                "\"ssl_key\":\"{ssl_key}\",",
                "\"created_at\":\"{created_at}\",",
                "\"remark\":\"{remark}\"",
                "}}"
            ),
            id = json_escape(&self.id),
            name = json_escape(&self.name),
            enabled = self.enabled,
            domains = domains,
            port = self.port,
            ssl = self.ssl,
            ssl_port = self.ssl_port,
            root = json_escape(&self.root),
            php = self.php,
            php_port = self.php_port,
            index = index,
            rewrite = json_escape(&self.rewrite),
            gzip = self.gzip,
            expires = self.expires_days,
            cmbs = json_escape(&self.client_max_body_size),
            force_https = self.force_https,
            error_404 = self.error_404,
            error_404_page = json_escape(&self.error_404_page),
            error_502 = self.error_502,
            error_502_page = json_escape(&self.error_502_page),
            proxies = self
                .proxies
                .iter()
                .map(|p| p.to_json())
                .collect::<Vec<_>>()
                .join(","),
            proxy_headers = self.proxy_headers,
            access_log = json_escape(&self.access_log),
            error_log = json_escape(&self.error_log),
            ssl_cert = json_escape(&self.ssl_cert),
            ssl_key = json_escape(&self.ssl_key),
            created_at = json_escape(&self.created_at),
            remark = json_escape(&self.remark),
        )
    }

    /// 序列化成 JSON 供**前端展示**用。
    ///
    /// 与 [`Site::to_json`] 的区别只有一个：`root` 给的是
    /// `effective_root()`（实际生效的目录），这样编辑页面能显示站点
    /// 到底在用哪个文件夹，而不是一个空输入框。
    ///
    /// 同时附上 `root_raw`（用户真正填过的值，可能为空），页面保存时
    /// 用它来判断用户有没有改过、要不要继续跟随默认目录。
    ///
    /// 绝不能拿这个方法的输出直接落盘 —— 那会把默认目录写死。
    pub fn to_json_view(&self) -> String {
        // 先拿到持久化形态，再把其中的 "root" 字段替换成实际生效值。
        //
        // 用替换而不是重新拼一遍整串：字段太多，重复维护迟早漏。
        // `to_json` 里的 root 字段格式固定是 `"root":"<转义后的值>"`，
        // 且 root 是结构体里唯一以 `"root":` 开头的键（root_raw 不存在
        // 于 to_json 里），所以定位是唯一的。
        let base = self.to_json();
        let raw_escaped = json_escape(&self.root);
        let eff_escaped = json_escape(&self.effective_root());
        let needle = format!("\"root\":\"{raw_escaped}\"");
        let replaced = base.replacen(
            &needle,
            &format!("\"root\":\"{eff_escaped}\",\"root_raw\":\"{raw_escaped}\""),
            1,
        );
        // 兜底：万一没匹配上（字段格式变了），至少别把 root 弄丢
        if replaced == base {
            let trimmed = base.trim_end_matches('}');
            return format!("{trimmed},\"root_raw\":\"{raw_escaped}\"}}");
        }
        replaced
    }

    /// 主域名（`domains` 的第一个），列表里用它排序。
    pub fn primary_domain(&self) -> &str {
        self.domains.first().map(|s| s.as_str()).unwrap_or(&self.id)
    }

    /// 显示名：有备注名用备注名，否则主域名。
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            self.primary_domain()
        } else {
            &self.name
        }
    }

    /// 实际生效的站点根目录。
    ///
    /// 没填就用默认值：`<runtime>/www/<站点标识>`，也就是 nginx.exe
    /// 同级的 `www` 目录。这样新建站点不用先建目录就能跑起来。
    pub fn effective_root(&self) -> String {
        if self.root.trim().is_empty() {
            default_site_root(&self.id)
        } else {
            self.root.trim().to_string()
        }
    }

    /// 实际生效的首页顺序。
    ///
    /// 开了 PHP 就把 `index.php` 插到最前面 —— 否则 Nginx 会先命中
    /// `index.html`，PHP 根本没机会执行。
    pub fn effective_index(&self) -> Vec<String> {
        let mut list = self.index.clone();
        if self.php {
            list.retain(|x| !x.eq_ignore_ascii_case("index.php"));
            list.insert(0, "index.php".to_string());
        }
        list
    }

    /// 有效（填了目标地址）的反代规则。
    pub fn active_proxies(&self) -> Vec<&ProxyRule> {
        self.proxies.iter().filter(|p| p.is_valid()).collect()
    }

    /// 实际生效的 404 页面路径（带前导斜杠）。
    ///
    /// 空则用默认 `404.html`。用户可能填 `404.html` 也可能填 `/404.html`，
    /// 统一补上前导斜杠 —— `error_page` 的最后一个参数必须是 URI。
    pub fn effective_404_page(&self) -> String {
        normalize_page_uri(&self.error_404_page, "404.html")
    }

    /// 实际生效的 502 页面路径。
    pub fn effective_502_page(&self) -> String {
        normalize_page_uri(&self.error_502_page, "502.html")
    }

    /// 是否整站反代（存在匹配 `/` 的规则）。
    ///
    /// 整站反代时不再生成静态 `location /`，否则会冲突。
    pub fn proxies_whole_site(&self) -> bool {
        self.active_proxies()
            .iter()
            .any(|p| p.normalized_path() == "/")
    }

    /// 默认证书路径（相对 `runtime/conf`）：`cert/<站点>.pem`。
    pub fn default_cert_path(&self) -> String {
        format!("cert/{}.pem", self.id)
    }

    /// 默认私钥路径（相对 `runtime/conf`）：`cert/<站点>.key`。
    pub fn default_key_path(&self) -> String {
        format!("cert/{}.key", self.id)
    }

    /// 实际生效的证书路径。
    pub fn effective_cert(&self) -> String {
        if self.ssl_cert.trim().is_empty() {
            self.default_cert_path()
        } else {
            self.ssl_cert.trim().to_string()
        }
    }

    /// 实际生效的私钥路径。
    pub fn effective_key(&self) -> String {
        if self.ssl_key.trim().is_empty() {
            self.default_key_path()
        } else {
            self.ssl_key.trim().to_string()
        }
    }
}

/// 把用户填的页面名规范成 `error_page` 能用的 URI。
///
/// - 空 → 默认文件名
/// - 补前导斜杠
/// - 去掉可能的反斜杠
fn normalize_page_uri(input: &str, default_name: &str) -> String {
    let s = input.trim().replace('\\', "/");
    let s = if s.is_empty() { default_name } else { s.as_str() };
    if s.starts_with('/') {
        s.to_string()
    } else {
        format!("/{s}")
    }
}

/// 站点默认根目录：`<面板根>/www/<站点标识>`。
///
/// 放在面板根目录下（而不是插件的 `runtime/` 里），用户能直接
/// 在面板文件夹里找到自己的网站文件；卸载/重装 Nginx 也不会
/// 连带删掉站点内容。
pub fn default_site_root(id: &str) -> String {
    match crate::sites_www_dir() {
        Some(dir) => dir.join(id).to_string_lossy().replace('\\', "/"),
        None => format!("www/{id}"),
    }
}

/// 站点文件根目录 `<面板根>/www`。
pub fn www_dir() -> Option<PathBuf> {
    crate::sites_www_dir()
}

/* ============================ 路径 ============================ */

/// `runtime/conf/vhost` 目录。
pub fn vhost_dir() -> Option<PathBuf> {
    Some(runtime_dir()?.join("conf").join("vhost"))
}

/// `runtime/conf/cert` 目录。
pub fn cert_dir() -> Option<PathBuf> {
    Some(runtime_dir()?.join("conf").join("cert"))
}

/// `runtime/conf/rewrite` 目录。
pub fn rewrite_dir() -> Option<PathBuf> {
    Some(runtime_dir()?.join("conf").join("rewrite"))
}

/// 站点 conf 路径。`enabled = false` 时加 `.disabled` 后缀。
fn site_conf_path(id: &str, enabled: bool) -> Option<PathBuf> {
    let name = if enabled {
        format!("{id}.conf")
    } else {
        format!("{id}.conf.disabled")
    };
    Some(vhost_dir()?.join(name))
}

/// 站点元数据 JSON 路径。
fn site_meta_path(id: &str) -> Option<PathBuf> {
    Some(vhost_dir()?.join(format!("{id}.json")))
}

/// 确保站点相关目录存在。
pub fn ensure_dirs() -> Result<(), String> {
    for dir in [vhost_dir(), cert_dir(), rewrite_dir(), www_dir()] {
        let Some(d) = dir else {
            return Err("无法确定运行时目录".into());
        };
        std::fs::create_dir_all(&d).map_err(|e| format!("创建目录 {} 失败: {e}", d.display()))?;
    }
    Ok(())
}

/* ============================ 校验 ============================ */

/// 站点标识是否合法。
///
/// 只允许域名安全字符：字母、数字、点、横线、下划线。
/// 这样既能当文件名，也不会出现路径穿越。
pub fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("站点标识不能为空".into());
    }
    if id.len() > 100 {
        return Err("站点标识过长（最多 100 字符）".into());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err("站点标识只能包含字母、数字、点、横线、下划线".into());
    }
    if id.starts_with('.') || id.ends_with('.') {
        return Err("站点标识不能以点开头或结尾".into());
    }
    Ok(())
}

/// 域名是否合法（宽松校验：允许通配符 `*.`）。
pub fn validate_domain(d: &str) -> Result<(), String> {
    if d.is_empty() {
        return Err("域名不能为空".into());
    }
    if d.len() > 253 {
        return Err(format!("域名过长: {d}"));
    }
    let body = d.strip_prefix("*.").unwrap_or(d);
    if body.is_empty() {
        return Err("域名不能只有通配符".into());
    }
    if !body
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err(format!("域名含非法字符: {d}"));
    }
    Ok(())
}

/* ============================ 读写 ============================ */

/// 列出所有站点（含停用的）。
///
/// 以 vhost 目录下的 `.json` 为准 —— conf 可能是手工改的，
/// 但元数据是面板写的，更能代表「面板认为有哪些站点」。
pub fn list_sites() -> Result<Vec<Site>, String> {
    let Some(dir) = vhost_dir() else {
        return Err("无法确定站点目录".into());
    };
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("读取站点目录失败: {e}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match Site::from_json(&text) {
            Ok(site) => out.push(site),
            Err(e) => log(
                "warn",
                &format!("站点元数据损坏，跳过 {}: {e}", path.display()),
            ),
        }
    }

    out.sort_by(|a, b| a.primary_domain().cmp(b.primary_domain()));
    Ok(out)
}

/// 读单个站点。
pub fn load_site(id: &str) -> Result<Site, String> {
    validate_id(id)?;
    let path = site_meta_path(id).ok_or("无法确定站点路径")?;
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("站点 {id} 不存在或无法读取: {e}"))?;
    Site::from_json(&text)
}

/// 保存站点：写元数据 + 生成 conf，校验失败自动回退。
///
/// 流程是「备份 → 写盘 → `nginx -t` → 通过就留、失败就回退」。
/// 这样用户改坏了配置也不会把线上站点搞挂。
pub fn save_site(site: &Site) -> Result<(), String> {
    validate_id(&site.id)?;
    if site.domains.is_empty() {
        return Err("至少要填一个域名".into());
    }
    for d in &site.domains {
        validate_domain(d)?;
    }
    ensure_dirs()?;

    // 根目录：没填就用默认位置；首次创建时顺便放两个占位页
    let root_dir = PathBuf::from(site.effective_root());
    let is_new = !root_dir.is_dir();
    if let Err(e) = std::fs::create_dir_all(&root_dir) {
        return Err(format!("创建站点根目录 {} 失败: {e}", root_dir.display()));
    }
    if is_new {
        seed_site_files(&root_dir, site);
    }

    // 反代规则：每条都得有目标地址
    for rule in &site.proxies {
        if rule.pass.trim().is_empty() && !rule.path.trim().is_empty() {
            return Err(format!(
                "反向代理规则 {} 缺少目标地址",
                rule.normalized_path()
            ));
        }
    }

    // 1. 生成 conf 内容（先不落盘，等备份做好）
    let conf = render_conf(site);
    let conf_path = site_conf_path(&site.id, site.enabled).ok_or("无法确定配置路径")?;
    let meta_path = site_meta_path(&site.id).ok_or("无法确定元数据路径")?;
    let meta_text = site.to_json();

    // 2. 备份现有文件，供校验失败时回退
    let backup = Backup::take(&[&conf_path, &meta_path])?;

    // 3. 写入
    if let Err(e) = std::fs::write(&conf_path, conf.as_bytes()) {
        backup.restore();
        return Err(format!("写入 {} 失败: {e}", conf_path.display()));
    }
    // 启用状态变了：删掉另一种后缀的文件，避免两份并存
    if let Some(p) = site_conf_path(&site.id, !site.enabled) {
        let _ = std::fs::remove_file(p);
    }
    if let Err(e) = std::fs::write(&meta_path, meta_text.as_bytes()) {
        backup.restore();
        return Err(format!("写入 {} 失败: {e}", meta_path.display()));
    }

    // 4. 伪静态规则（有就写，没有就删旧的）
    if let Some(p) = rewrite_dir().map(|d| d.join(format!("{}.conf", site.id))) {
        if site.rewrite.trim().is_empty() {
            let _ = std::fs::remove_file(&p);
        } else if let Some(body) = rewrite_body(&site.rewrite) {
            let _ = std::fs::write(&p, body.as_bytes());
        }
    }

    // 5. 校验语法：不过就回退，让用户的配置保持原样
    let (valid, detail) = check_config();
    if !valid {
        backup.restore();
        log("warn", &format!("站点 {} 配置校验失败，已回退", site.id));
        return Err(format!("配置校验未通过，已回退到修改前：{detail}"));
    }

    // 6. 校验通过 → 保留备份作为 .bak，然后重载
    backup.commit();
    log("info", &format!("站点 {} 已保存", site.id));
    Ok(())
}

/// 文件备份：保存前把原内容读进内存，失败时写回去。
///
/// 只备份站点自己的一两个小文件（conf + json），内存开销可忽略。
struct Backup {
    /// (路径, 原内容)。原文件不存在时内容为 `None`。
    items: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl Backup {
    fn take(paths: &[&PathBuf]) -> Result<Self, String> {
        let mut items = Vec::with_capacity(paths.len());
        for p in paths {
            let old = if p.is_file() {
                match std::fs::read(p) {
                    Ok(b) => Some(b),
                    Err(e) => return Err(format!("备份 {} 失败: {e}", p.display())),
                }
            } else {
                None
            };
            items.push(((*p).clone(), old));
        }
        Ok(Self { items })
    }

    /// 回退：有原内容就写回，原本不存在的就删掉。
    fn restore(&self) {
        for (path, old) in &self.items {
            match old {
                Some(bytes) => {
                    let _ = std::fs::write(path, bytes);
                }
                None => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }

    /// 提交：把原 conf 内容另存为 `.bak`，方便用户手动对照。
    fn commit(&self) {
        for (path, old) in &self.items {
            if path.extension().and_then(|s| s.to_str()) != Some("conf") {
                continue;
            }
            if let Some(bytes) = old {
                let bak = path.with_extension("conf.bak");
                let _ = std::fs::write(bak, bytes);
            }
        }
    }
}

/// 新建站点时往根目录放两个占位页。
///
/// 只在目录**原本不存在**时调用，不会覆盖用户已有文件。
fn seed_site_files(root: &Path, site: &Site) {
    let name = site.display_name().to_string();
    let domains = site.domains.join(" · ");
    let created = crate::now_unix_string();
    let date = format_unix_date(&created);

    let index = format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{name}</title>
<style>
  :root {{ color-scheme: dark; }}
  * {{ box-sizing: border-box; }}
  body {{
    margin: 0; min-height: 100vh;
    display: grid; place-items: center;
    background: radial-gradient(1200px 600px at 50% -10%, #1b2436 0%, #0c1017 60%);
    color: #e8ecf4;
    font: 15px/1.7 -apple-system, "Segoe UI", "Microsoft YaHei", sans-serif;
  }}
  .card {{
    max-width: 560px; padding: 44px 40px; text-align: center;
    border: 1px solid rgba(255,255,255,.09); border-radius: 28px;
    background: linear-gradient(180deg, rgba(30,38,54,.9), rgba(18,23,32,.9));
    box-shadow: 0 24px 64px rgba(0,0,0,.55);
  }}
  .dot {{
    width: 52px; height: 52px; margin: 0 auto 20px; border-radius: 50%;
    background: radial-gradient(circle at 32% 28%, #5eead4, #0ea5e9 62%, #4f46e5);
    box-shadow: 0 0 0 8px rgba(14,165,233,.12);
  }}
  h1 {{ margin: 0 0 8px; font-size: 21px; font-weight: 600; letter-spacing: .2px; }}
  p {{ margin: 6px 0; color: #94a3b8; font-size: 13.5px; }}
  code {{
    font-family: ui-monospace, Consolas, monospace; font-size: 12.5px;
    background: rgba(255,255,255,.06); padding: 2px 7px; border-radius: 6px;
    color: #cbd5e1;
  }}
  .meta {{
    margin-top: 26px; padding-top: 18px;
    border-top: 1px solid rgba(255,255,255,.07);
    font-size: 11.5px; color: #64748b; line-height: 2;
  }}
</style>
</head>
<body>
  <div class="card">
    <div class="dot"></div>
    <h1>站点创建成功</h1>
    <p>{domains}</p>
    <p>把网站文件放进 <code>{root}</code> 即可访问。</p>
    <div class="meta">
      创建时间 {date}<br>
      由 CeZero Panel 创建 · Nginx 驱动
    </div>
  </div>
</body>
</html>
"#,
        name = html_escape(&name),
        domains = html_escape(&domains),
        root = html_escape(&root.to_string_lossy()),
        date = date,
    );

    let not_found = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>404 · 页面不存在</title>
<style>
  :root { color-scheme: dark; }
  * { box-sizing: border-box; }
  body {
    margin: 0; min-height: 100vh;
    display: grid; place-items: center;
    background: radial-gradient(1200px 600px at 50% -10%, #1b2436 0%, #0c1017 60%);
    color: #e8ecf4;
    font: 15px/1.7 -apple-system, "Segoe UI", "Microsoft YaHei", sans-serif;
  }
  .card {
    max-width: 520px; padding: 44px 40px; text-align: center;
    border: 1px solid rgba(255,255,255,.09); border-radius: 28px;
    background: linear-gradient(180deg, rgba(30,38,54,.9), rgba(18,23,32,.9));
    box-shadow: 0 24px 64px rgba(0,0,0,.55);
  }
  .code {
    font-size: 68px; font-weight: 700; letter-spacing: -2px;
    background: linear-gradient(135deg, #67e8f9, #818cf8 60%, #c084fc);
    -webkit-background-clip: text; background-clip: text;
    -webkit-text-fill-color: transparent;
    line-height: 1.1; margin-bottom: 6px;
  }
  h1 { margin: 0 0 10px; font-size: 18px; font-weight: 600; }
  p { margin: 0; color: #94a3b8; font-size: 13.5px; }
  a {
    display: inline-block; margin-top: 22px; padding: 9px 20px;
    border-radius: 999px; text-decoration: none; font-size: 13px;
    color: #0c1017; background: linear-gradient(135deg, #7dd3fc, #a5b4fc);
    font-weight: 600;
  }
  .meta {
    margin-top: 26px; padding-top: 18px;
    border-top: 1px solid rgba(255,255,255,.07);
    font-size: 11.5px; color: #64748b;
  }
</style>
</head>
<body>
  <div class="card">
    <div class="code">404</div>
    <h1>页面不存在</h1>
    <p>你访问的地址没有找到对应的内容。</p>
    <a href="/">返回首页</a>
    <div class="meta">由 CeZero Panel 创建 · Nginx 驱动</div>
  </div>
</body>
</html>
"#;

    let _ = std::fs::write(root.join("index.html"), index.as_bytes());
    let _ = std::fs::write(root.join("404.html"), not_found.as_bytes());
}

/// 把 Unix 秒格式化成 `YYYY-MM-DD HH:MM:SS`（UTC+8）。
fn format_unix_date(unix: &str) -> String {
    let Ok(secs) = unix.trim().parse::<i64>() else {
        return String::new();
    };
    // 只做展示用，用简单的民用历算法，不引 chrono
    let local = secs + 8 * 3600;
    let days = local.div_euclid(86400);
    let rem = local.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 天数（1970-01-01 起）→ (年, 月, 日)。Howard Hinnant 的算法。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// HTML 转义（只处理放进标签体的场景）。
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 删除站点：conf + 元数据 + 伪静态 + 证书目录。
///
/// **不动站点根目录** —— 那是用户的数据，删了找不回来。
pub fn delete_site(id: &str) -> Result<(), String> {
    validate_id(id)?;
    let mut removed = 0;

    for enabled in [true, false] {
        if let Some(p) = site_conf_path(id, enabled) {
            if p.is_file() && std::fs::remove_file(&p).is_ok() {
                removed += 1;
            }
        }
    }
    if let Some(p) = site_meta_path(id) {
        if p.is_file() && std::fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    if let Some(p) = rewrite_dir().map(|d| d.join(format!("{id}.conf"))) {
        let _ = std::fs::remove_file(p);
    }
    // 证书是平铺的 `<id>.pem` / `<id>.key`
    if let Some(base) = cert_dir() {
        for ext in ["pem", "key"] {
            let _ = std::fs::remove_file(base.join(format!("{id}.{ext}")));
        }
        // 兼容旧版的 `cert/<id>/` 目录结构
        let legacy = base.join(id);
        if legacy.is_dir() {
            let _ = std::fs::remove_dir_all(legacy);
        }
    }

    if removed == 0 {
        return Err(format!("站点 {id} 不存在"));
    }
    log("info", &format!("站点 {id} 已删除"));
    Ok(())
}

/// 启用/停用站点。
pub fn toggle_site(id: &str, enabled: bool) -> Result<(), String> {
    let mut site = load_site(id)?;
    if site.enabled == enabled {
        return Ok(());
    }
    site.enabled = enabled;
    save_site(&site)
}

/* ============================ 证书 ============================ */

/// 写入证书文件，返回相对 `runtime/conf` 的路径。
///
/// 落盘位置是 `runtime/conf/cert/<站点>.pem` 和 `<站点>.key`，
/// 与 `Site::default_cert_path` / `default_key_path` 保持一致。
///
/// 用相对路径的好处：整个 runtime 目录搬走也能用，不会因为
/// 盘符或父目录变化失效。
pub fn write_cert(id: &str, cert_pem: &str, key_pem: &str) -> Result<(String, String), String> {
    validate_id(id)?;
    if cert_pem.trim().is_empty() || key_pem.trim().is_empty() {
        return Err("证书和私钥都不能为空".into());
    }
    if !cert_pem.contains("BEGIN CERTIFICATE") {
        return Err("证书内容看起来不是 PEM 格式（缺少 BEGIN CERTIFICATE）".into());
    }
    if !key_pem.contains("PRIVATE KEY") {
        return Err("私钥内容看起来不是 PEM 格式（缺少 PRIVATE KEY）".into());
    }

    let base = cert_dir().ok_or("无法确定证书目录")?;
    std::fs::create_dir_all(&base).map_err(|e| format!("创建证书目录失败: {e}"))?;

    let cert_path = base.join(format!("{id}.pem"));
    let key_path = base.join(format!("{id}.key"));
    std::fs::write(&cert_path, cert_pem.as_bytes()).map_err(|e| format!("写入证书失败: {e}"))?;
    std::fs::write(&key_path, key_pem.as_bytes()).map_err(|e| format!("写入私钥失败: {e}"))?;

    // 私钥收紧权限（Windows 上靠 ACL，这里尽力而为）
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
    }

    log("info", &format!("站点 {id} 证书已写入"));
    Ok((format!("cert/{id}.pem"), format!("cert/{id}.key")))
}

/* ============================ conf 生成 ============================ */

/// 生成站点 conf。
///
/// 结构参照宝塔的站点配置：监听 → 域名 → 根目录 → SSL →
/// 错误页 → 伪静态 → 安全规则 → 静态缓存 → 日志。
///
/// 不照抄宝塔的部分：`bt-stop.html`、`Monitor-Config`、
/// `syslog` 上报 —— 那些依赖宝塔自己的面板服务，我们不需要。
pub fn render_conf(site: &Site) -> String {
    let mut out = String::with_capacity(2048);

    out.push_str("# 由辞零面版 Nginx 插件生成\n");
    out.push_str(&format!("# 站点: {}\n", site.primary_domain()));
    if !site.remark.is_empty() {
        out.push_str(&format!("# 备注: {}\n", site.remark.replace('\n', " ")));
    }
    out.push_str("# 手工修改会在下次保存时被覆盖\n\n");

    out.push_str("server {\n");

    // —— 监听 ——
    out.push_str(&format!("    listen {};\n", site.port));
    if site.ssl {
        out.push_str(&format!("    listen {} ssl;\n", site.ssl_port));
        out.push_str("    http2 on;\n");
    }

    // —— 域名 ——
    let domains = site
        .domains
        .iter()
        .map(|d| d.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    out.push_str(&format!("    server_name {domains};\n"));

    // —— 根目录 / 首页 ——
    let root = site.effective_root();
    out.push_str(&format!("    root {};\n", root.replace('\\', "/")));
    let index = site.effective_index();
    if !index.is_empty() {
        out.push_str(&format!("    index {};\n", index.join(" ")));
    }

    // —— 上传体积 ——
    if !site.client_max_body_size.trim().is_empty() {
        out.push_str(&format!(
            "    client_max_body_size {};\n",
            site.client_max_body_size.trim()
        ));
    }

    // —— SSL ——
    if site.ssl {
        out.push('\n');
        out.push_str("    # SSL\n");
        let cert = normalize_conf_path(&site.effective_cert());
        let key = normalize_conf_path(&site.effective_key());
        out.push_str(&format!("    ssl_certificate     {cert};\n"));
        out.push_str(&format!("    ssl_certificate_key {key};\n"));
        out.push_str("    ssl_protocols TLSv1.2 TLSv1.3;\n");
        out.push_str(
            "    ssl_ciphers EECDH+CHACHA20:EECDH+AES128:RSA+AES128:EECDH+AES256:RSA+AES256:!MD5;\n",
        );
        out.push_str("    ssl_prefer_server_ciphers on;\n");
        out.push_str("    ssl_session_tickets on;\n");
        out.push_str("    ssl_session_cache shared:SSL:10m;\n");
        out.push_str("    ssl_session_timeout 10m;\n");
        out.push_str("    add_header Strict-Transport-Security \"max-age=31536000\";\n");
        out.push_str("    error_page 497 https://$host$request_uri;\n");
    }

    // —— 强制 HTTPS ——
    if site.force_https && site.ssl {
        out.push('\n');
        out.push_str("    # 强制 HTTPS\n");
        out.push_str("    if ($scheme = http) {\n");
        out.push_str("        return 301 https://$host$request_uri;\n");
        out.push_str("    }\n");
    }

    // —— 错误页 ——
    //
    // 404 默认开（站点建好就带 404.html），502 默认关（多数站点没有）。
    // 两个都允许自定义文件名。
    let e404 = site.error_404;
    let e502 = site.error_502;
    if e404 || e502 {
        out.push('\n');
        out.push_str("    # 错误页\n");
        if e404 {
            out.push_str(&format!(
                "    error_page 404 {};\n",
                site.effective_404_page()
            ));
        }
        if e502 {
            out.push_str(&format!(
                "    error_page 502 503 504 {};\n",
                site.effective_502_page()
            ));
        }
        // 错误页本身必须能直接访问，且不参与后续重写
        let pages: Vec<String> = [if e404 { Some(site.effective_404_page()) } else { None },
                                  if e502 { Some(site.effective_502_page()) } else { None }]
            .into_iter()
            .flatten()
            .collect();
        for page in &pages {
            out.push_str(&format!(
                "    location = {page} {{\n        internal;\n    }}\n"
            ));
        }
    }

    // —— 伪静态 ——
    if !site.rewrite.trim().is_empty() {
        out.push('\n');
        out.push_str(&format!("    # 伪静态: {}\n", site.rewrite));
        out.push_str(&format!("    include rewrite/{}.conf;\n", site.id));
    }

    // —— 敏感文件/目录防护 ——
    out.push('\n');
    out.push_str("    # 禁止访问敏感文件\n");
    out.push_str(
        "    location ~* (\\.user.ini|\\.htaccess|\\.htpasswd|\\.env.*|\\.git.*|\\.DS_Store|\\.sql(\\.gz)?)$ {\n",
    );
    out.push_str("        return 404;\n");
    out.push_str("    }\n");
    out.push_str("\n    # 禁止访问敏感目录\n");
    out.push_str(
        "    location ~* /(\\.git|\\.svn|\\.idea|\\.vscode|node_modules)/ {\n",
    );
    out.push_str("        return 404;\n");
    out.push_str("    }\n");

    // —— 主 location：反代 or 静态 ——
    out.push('\n');
    let proxies = site.active_proxies();
    if !proxies.is_empty() {
        out.push_str("    # 反向代理\n");
        for rule in &proxies {
            let path = rule.normalized_path();
            let target = rule.pass.trim();
            out.push_str(&format!("    location {path} {{\n"));
            out.push_str(&format!("        proxy_pass {target};\n"));
            if site.proxy_headers {
                out.push_str("        proxy_set_header Host $host;\n");
                out.push_str("        proxy_set_header X-Real-IP $remote_addr;\n");
                out.push_str(
                    "        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;\n",
                );
                out.push_str("        proxy_set_header X-Forwarded-Proto $scheme;\n");
            }
            out.push_str("        proxy_http_version 1.1;\n");
            out.push_str("        proxy_set_header Upgrade $http_upgrade;\n");
            out.push_str("        proxy_set_header Connection \"upgrade\";\n");
            out.push_str("    }\n");
        }
    }

    // —— PHP ——
    //
    // 只处理 `.php` 请求，其它静态文件仍由下面的 `location /` 处理。
    // `try_files $uri =404` 很关键：不然 Nginx 会把不存在的 .php 交给
    // PHP-FPM，后者按 `fix_pathinfo` 的配置可能执行任意脚本。
    if site.php {
        out.push('\n');
        out.push_str(&format!(
            "    # PHP（PHP-FPM 127.0.0.1:{}）\n",
            site.php_port
        ));
        out.push_str("    location ~ [^/]\\.php(/|$) {\n");
        out.push_str("        try_files $uri =404;\n");
        out.push_str("        fastcgi_pass 127.0.0.1:");
        out.push_str(&site.php_port.to_string());
        out.push_str(";\n");
        out.push_str("        fastcgi_index index.php;\n");
        out.push_str("        include fastcgi_params;\n");
        out.push_str("        fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;\n");
        out.push_str("        fastcgi_param PATH_INFO $fastcgi_path_info;\n");
        out.push_str("    }\n");
    }

    // —— 静态 ——
    //
    // 整站反代时不再生成，否则两个 location / 会冲突。
    if !site.proxies_whole_site() {
        out.push_str("    location / {\n");
        // 纯静态站点：找不到就 404，让 error_page 生效。
        //
        // 不能回落到 /index.html —— 那样任何路径都会返回首页内容
        // （状态码 200），自定义 404 页永远没机会出现。
        // 只有 SPA（伪静态选 vue）才需要回落到 index。
        let fallback = if site.php { "/index.php" } else { "=404" };
        out.push_str(&format!("        try_files $uri $uri/ {fallback};\n"));
        out.push_str("    }\n");
    }

    // —— 静态资源缓存 ——
    if site.expires_days > 0 {
        out.push('\n');
        out.push_str(&format!(
            "    # 静态资源缓存 {} 天\n",
            site.expires_days
        ));
        out.push_str("    location ~* \\.(gif|jpg|jpeg|png|bmp|webp|svg|ico|swf)$ {\n");
        out.push_str(&format!("        expires {}d;\n", site.expires_days));
        out.push_str("        access_log off;\n");
        out.push_str("    }\n");
        out.push_str("    location ~* \\.(js|css)$ {\n");
        out.push_str("        expires 12h;\n");
        out.push_str("        access_log off;\n");
        out.push_str("    }\n");
    }

    // —— gzip ——
    if site.gzip {
        out.push('\n');
        out.push_str("    # gzip\n");
        out.push_str("    gzip on;\n");
        out.push_str("    gzip_min_length 1k;\n");
        out.push_str("    gzip_comp_level 5;\n");
        out.push_str("    gzip_types text/plain text/css application/json application/javascript text/xml application/xml image/svg+xml;\n");
        out.push_str("    gzip_vary on;\n");
    }

    // —— 日志 ——
    out.push('\n');
    let access = if site.access_log.trim().is_empty() {
        default_log_path(&site.id, "access")
    } else {
        site.access_log.replace('\\', "/")
    };
    let error = if site.error_log.trim().is_empty() {
        default_log_path(&site.id, "error")
    } else {
        site.error_log.replace('\\', "/")
    };
    out.push_str(&format!("    access_log {access};\n"));
    out.push_str(&format!("    error_log {error};\n"));

    out.push_str("}\n");
    out
}

/// 默认日志路径：`logs/<站点>.<类型>.log`。
///
/// Nginx 用相对路径时是相对 `runtime/` 的（因为工作目录设在那里），
/// 所以写 `logs/...` 就能落到 `runtime/logs/`。
fn default_log_path(id: &str, kind: &str) -> String {
    format!("logs/{id}.{kind}.log")
}

/// 把用户填的路径规范成 Nginx 认的形式。
///
/// - 绝对路径（`C:\...` 或 `/...`）→ 反斜杠转正斜杠
/// - 相对路径 → 相对 `runtime/conf`，因为 conf 里的 include
///   和证书路径都是相对 conf 目录的
fn normalize_conf_path(p: &str) -> String {
    let s = p.trim().replace('\\', "/");
    if s.is_empty() {
        return String::new();
    }
    s
}

/// 内置伪静态规则。
///
/// 只放最常用的几个，够用就行 —— 用户可以自己在
/// `runtime/conf/rewrite/<站点>.conf` 里改。
fn rewrite_body(name: &str) -> Option<String> {
    let body = match name {
        "wordpress" => {
            r#"# WordPress 伪静态
location / {
    try_files $uri $uri/ /index.php?$args;
}
"#
        }
        "laravel" => {
            r#"# Laravel 伪静态
location / {
    try_files $uri $uri/ /index.php?$query_string;
}
"#
        }
        "thinkphp" => {
            r#"# ThinkPHP 伪静态
location / {
    if (!-e $request_filename) {
        rewrite ^(.*)$ /index.php?s=$1 last;
    }
}
"#
        }
        "vue" => {
            r#"# Vue / React SPA 伪静态
location / {
    try_files $uri $uri/ /index.html;
}
"#
        }
        "none" | "" => return None,
        _ => return None,
    };
    Some(body.to_string())
}

/* ============================ 主配置改造 ============================ */

/// 主配置里站点 include 那一行的标记。
///
/// 用注释包起来，方便识别和替换；用户手工删了也能重新加回去。
const INCLUDE_BEGIN: &str = "# >>> 站点配置（由面板管理，请勿删除本行）";
const INCLUDE_END: &str = "# <<< 站点配置";

/// 确保主配置末尾 include 了 `vhost/*.conf`。
///
/// 只做一次：已经有标记就不重复插入。返回是否做了修改。
pub fn ensure_main_include() -> Result<bool, String> {
    let path = config_path().ok_or("无法确定主配置路径")?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("读取主配置失败: {e}"))?;

    if text.contains(INCLUDE_BEGIN) {
        return Ok(false);
    }

    // 在 http {} 块结束前插入。
    //
    // 直接追加到文件末尾是错的 —— 那会跑到 http 块外面。
    // 这里用括号计数找 http 块的闭合位置。
    let Some(insert_at) = find_http_close(&text) else {
        return Err("主配置里找不到 http { } 块".into());
    };

    let block = format!(
        "\n    {INCLUDE_BEGIN}\n    include vhost/*.conf;\n    {INCLUDE_END}\n"
    );

    let mut out = String::with_capacity(text.len() + block.len());
    out.push_str(&text[..insert_at]);
    out.push_str(&block);
    out.push_str(&text[insert_at..]);

    // 备份一次
    let bak = path.with_extension("conf.bak");
    let _ = std::fs::write(&bak, text.as_bytes());

    std::fs::write(&path, out.as_bytes()).map_err(|e| format!("写入主配置失败: {e}"))?;
    log("info", "主配置已加入站点 include");
    Ok(true)
}

/// 找 `http {` 块闭合大括号的位置。
///
/// 分两步：先找到顶层的 `http` 块起点，再从那里开始配对括号。
/// 这样不会被 `events { }` 或 `stream { }` 的深度影响。
///
/// 需要一个能跳过注释和引号的小扫描器：注释里的 `}` 不算数，
/// 字符串里的 `}` 也不算数。
fn find_http_close(text: &str) -> Option<usize> {
    let open = find_http_open(text)?;
    close_of_block(text, open)
}

/// 找顶层 `http` 块的 `{` 位置。
///
/// 「顶层」= 当前深度为 0。这样 `stream { }` 里的同名块不会被误认。
fn find_http_open(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut in_comment = false;
    let mut in_quote: Option<u8> = None;
    // 上一个非空白 token 的起点，用来判断 `{` 前面是不是 http
    let mut last_word_start = 0usize;
    let mut last_word_end = 0usize;

    while i < bytes.len() {
        let c = bytes[i];

        if in_comment {
            if c == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        if let Some(q) = in_quote {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }

        match c {
            b'#' => in_comment = true,
            b'"' | b'\'' => in_quote = Some(c),
            b'{' => {
                if depth == 0 {
                    let word = text[last_word_start..last_word_end].trim();
                    if word == "http" {
                        return Some(i);
                    }
                }
                depth += 1;
            }
            b'}' => depth -= 1,
            c if c.is_ascii_alphabetic() || c == b'_' => {
                last_word_start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                {
                    i += 1;
                }
                last_word_end = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 从 `open`（指向 `{`）开始，返回配对 `}` 的位置。
fn close_of_block(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = open;
    let mut depth = 0i32;
    let mut in_comment = false;
    let mut in_quote: Option<u8> = None;

    while i < bytes.len() {
        let c = bytes[i];

        if in_comment {
            if c == b'\n' {
                in_comment = false;
            }
            i += 1;
            continue;
        }
        if let Some(q) = in_quote {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }

        match c {
            b'#' => in_comment = true,
            b'"' | b'\'' => in_quote = Some(c),
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/* ============================ 动作层 ============================ */

/// `sites_list`：返回所有站点。
pub fn action_list() -> Outcome {
    match list_sites() {
        Ok(sites) => {
            let items = sites
                .iter()
                .map(|s| {
                    // 列表里带上显示名、创建时间、可访问地址
                    format!(
                        "{},\"display\":\"{}\",\"created\":\"{}\",\"urls\":{}}}",
                        s.to_json_view().trim_end_matches('}'),
                        json_escape(s.display_name()),
                        json_escape(&format_unix_date(&s.created_at)),
                        site_urls_json(s)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            Outcome::ok_owned(format!(
                "{{\"ok\":true,\"sites\":[{items}],\"env\":{}}}",
                env_json()
            ))
        }
        Err(e) => Outcome::ok_owned(format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            json_escape(&e)
        )),
    }
}

/// 一个站点可以访问的地址列表。
///
/// 每个域名 × 每种可用协议各一条，带端口。页面用它做「打开网址」
/// 的下拉菜单：只有一个就直接开，多个就列出来选。
fn site_urls_json(site: &Site) -> String {
    let mut out = Vec::new();
    // HTTP 总是可用（除非开了强制跳转且没有其它域名）
    for d in &site.domains {
        out.push(format!(
            "{{\"scheme\":\"http\",\"url\":\"http://{}:{}\",\"label\":\"http://{}:{}\"}}",
            d, site.port, d, site.port
        ));
        if site.ssl {
            out.push(format!(
                "{{\"scheme\":\"https\",\"url\":\"https://{}:{}\",\"label\":\"https://{}:{}\"}}",
                d, site.ssl_port, d, site.ssl_port
            ));
        }
    }
    format!("[{}]", out.join(","))
}

/// 运行环境信息（版本号等），显示在页面底部。
fn env_json() -> String {
    format!(
        "{{\"panel\":\"{}\",\"nginx\":\"{}\",\"plugin\":\"{}\"}}",
        json_escape(crate::PANEL_VERSION),
        json_escape(&crate::nginx_version()),
        json_escape(crate::PLUGIN_VERSION),
    )
}

/// `sites_get`：读单个站点。参数走设置 `__site_id`。
pub fn action_get() -> Outcome {
    let Some(id) = crate::get_setting("__site_id") else {
        return Outcome::ok_owned("{\"ok\":false,\"error\":\"缺少站点标识\"}".into());
    };
    match load_site(&id) {
        Ok(site) => Outcome::ok_owned(format!("{{\"ok\":true,\"site\":{}}}", site.to_json_view())),
        Err(e) => Outcome::ok_owned(format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            json_escape(&e)
        )),
    }
}

/// `sites_save`：新建或更新。数据走设置 `__site`。
pub fn action_save() -> Outcome {
    let Some(raw) = crate::get_setting("__site") else {
        return Outcome::ok_owned("{\"ok\":false,\"error\":\"没有待保存的站点数据\"}".into());
    };
    let _ = set_setting("__site", "");

    let mut site = match Site::from_json(&raw) {
        Ok(s) => s,
        Err(e) => {
            return Outcome::ok_owned(format!(
                "{{\"ok\":false,\"error\":\"{}\"}}",
                json_escape(&e)
            ))
        }
    };

    // 新建时补创建时间
    if site.created_at.is_empty() {
        site.created_at = crate::now_unix_string();
    }

    // 开了 SSL：如果这次带了证书内容就落盘，否则沿用已有文件
    if site.ssl {
        if let Some(pair) = crate::take_pending_cert(&site.id) {
            match write_cert(&site.id, &pair.0, &pair.1) {
                Ok((c, k)) => {
                    site.ssl_cert = c;
                    site.ssl_key = k;
                }
                Err(e) => {
                    return Outcome::ok_owned(format!(
                        "{{\"ok\":false,\"error\":\"{}\"}}",
                        json_escape(&e)
                    ))
                }
            }
        } else {
            // 没带新证书：用默认路径。文件存在就直接用，
            // 不存在才报错（用户可能手动了证书路径）
            let cert = site.effective_cert();
            let key = site.effective_key();
            let base = cert_dir().ok_or("无法确定证书目录");
            let exists = match base {
                Ok(b) => {
                    b.join(format!("{}.pem", site.id)).is_file()
                        && b.join(format!("{}.key", site.id)).is_file()
                }
                Err(_) => false,
            };
            let custom = !site.ssl_cert.trim().is_empty();
            if !exists && !custom {
                return Outcome::ok_owned(format!(
                    "{{\"ok\":false,\"error\":\"{}\"}}",
                    json_escape("开启了 HTTPS 但没有证书，请上传证书文件")
                ));
            }
            site.ssl_cert = cert;
            site.ssl_key = key;
        }
    }

    match save_site(&site) {
        Ok(()) => {
            // 配置已经写盘且语法通过，让 Nginx 真正加载它
            let reloaded = reload_if_running();
            Outcome::ok_owned(format!(
                "{{\"ok\":true,\"id\":\"{}\",\"valid\":true,\"detail\":\"\",\"reloaded\":{}}}",
                json_escape(&site.id),
                reloaded
            ))
        }
        Err(e) => Outcome::ok_owned(format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            json_escape(&e)
        )),
    }
}

/// Nginx 在跑就重载配置，返回是否真的重载了。
///
/// 保存站点后必须重载，否则改了配置也不生效。没在跑就跳过 ——
/// 下次启动会自动读到新配置。
fn reload_if_running() -> bool {
    if crate::nginx_pids().is_empty() {
        return false;
    }
    match crate::run_nginx(&["-s", "reload"]) {
        Ok((true, _)) => {
            log("info", "配置已重载");
            true
        }
        Ok((false, msg)) => {
            log("warn", &format!("重载失败：{msg}"));
            false
        }
        Err(e) => {
            log("warn", &format!("重载失败：{e}"));
            false
        }
    }
}

/// `sites_delete`：删除站点。参数走设置 `__site_id`。
pub fn action_delete() -> Outcome {
    let Some(id) = crate::get_setting("__site_id") else {
        return Outcome::ok_owned("{\"ok\":false,\"error\":\"缺少站点标识\"}".into());
    };
    match delete_site(&id) {
        Ok(()) => {
            reload_if_running();
            Outcome::ok_owned(format!(
                "{{\"ok\":true,\"id\":\"{}\"}}",
                json_escape(&id)
            ))
        }
        Err(e) => Outcome::ok_owned(format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            json_escape(&e)
        )),
    }
}

/// `sites_toggle`：启用/停用。参数走设置 `__site_id` + `__enabled`。
pub fn action_toggle() -> Outcome {
    let Some(id) = crate::get_setting("__site_id") else {
        return Outcome::ok_owned("{\"ok\":false,\"error\":\"缺少站点标识\"}".into());
    };
    let enabled = crate::get_setting("__enabled")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(true);

    match toggle_site(&id, enabled) {
        Ok(()) => {
            let reloaded = reload_if_running();
            Outcome::ok_owned(format!(
                "{{\"ok\":true,\"id\":\"{}\",\"enabled\":{},\"valid\":true,\"detail\":\"\",\"reloaded\":{}}}",
                json_escape(&id),
                enabled,
                reloaded
            ))
        }
        Err(e) => Outcome::ok_owned(format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            json_escape(&e)
        )),
    }
}

/// `sites_cert`：上传证书。内容走设置 `__cert` / `__key`。
///
/// 两条路径：
/// - 站点已存在 → 立刻写入并更新它的配置
/// - 站点还不存在（正在新建）→ 先暂存，等 `sites_save` 时一起写
pub fn action_cert() -> Outcome {
    let Some(id) = crate::get_setting("__site_id") else {
        return Outcome::ok_owned("{\"ok\":false,\"error\":\"缺少站点标识\"}".into());
    };
    let cert = crate::get_setting("__cert").unwrap_or_default();
    let key = crate::get_setting("__key").unwrap_or_default();

    // 清掉，避免下次误用
    let _ = set_setting("__cert", "");
    let _ = set_setting("__key", "");

    if cert.trim().is_empty() || key.trim().is_empty() {
        return Outcome::ok_owned(
            "{\"ok\":false,\"error\":\"证书和私钥都不能为空\"}".into(),
        );
    }

    // 站点已存在：直接落盘并回写路径
    if load_site(&id).is_ok() {
        return match write_cert(&id, &cert, &key) {
            Ok((c, k)) => {
                if let Ok(mut site) = load_site(&id) {
                    site.ssl = true;
                    site.ssl_cert = c.clone();
                    site.ssl_key = k.clone();
                    let _ = save_site(&site);
                }
                Outcome::ok_owned(format!(
                    "{{\"ok\":true,\"stored\":true,\"cert\":\"{}\",\"key\":\"{}\"}}",
                    json_escape(&c),
                    json_escape(&k)
                ))
            }
            Err(e) => Outcome::ok_owned(format!(
                "{{\"ok\":false,\"error\":\"{}\"}}",
                json_escape(&e)
            )),
        };
    }

    // 站点还没保存：暂存，等 sites_save 时一起处理
    crate::stash_cert(&id, &cert, &key);
    log("info", &format!("站点 {id} 证书已暂存，保存站点时写入"));
    Outcome::ok_owned(format!(
        "{{\"ok\":true,\"stored\":false,\"pending\":true,\"id\":\"{}\"}}",
        json_escape(&id)
    ))
}

/// `sites_read_file`：读取一个文本文件的内容（用于证书上传后回填）。
///
/// 参数走设置 `__path`。只读文本，且有大小上限 —— 证书最多几百 KB，
/// 超过 1MB 基本可以确定选错文件了。
pub fn action_read_file() -> Outcome {
    let Some(path) = crate::get_setting("__path") else {
        return Outcome::ok_owned("{\"ok\":false,\"error\":\"缺少文件路径\"}".into());
    };
    let path = path.trim();
    if path.is_empty() {
        return Outcome::ok_owned("{\"ok\":false,\"error\":\"缺少文件路径\"}".into());
    }

    let p = PathBuf::from(path);
    let meta = match std::fs::metadata(&p) {
        Ok(m) => m,
        Err(e) => {
            return Outcome::ok_owned(format!(
                "{{\"ok\":false,\"error\":\"{}\"}}",
                json_escape(&format!("无法读取文件: {e}"))
            ))
        }
    };
    if !meta.is_file() {
        return Outcome::ok_owned("{\"ok\":false,\"error\":\"不是一个文件\"}".into());
    }
    const MAX: u64 = 1024 * 1024;
    if meta.len() > MAX {
        return Outcome::ok_owned(format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            json_escape("文件超过 1MB，看起来不是证书文件")
        ));
    }

    match std::fs::read_to_string(&p) {
        Ok(text) => Outcome::ok_owned(format!(
            "{{\"ok\":true,\"content\":\"{}\",\"name\":\"{}\"}}",
            json_escape(&text),
            json_escape(
                p.file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
                    .as_str()
            )
        )),
        Err(e) => Outcome::ok_owned(format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            json_escape(&format!("读取失败（可能不是文本文件）: {e}"))
        )),
    }
}

/// `sites_init`：初始化目录结构 + 主配置 include。
pub fn action_init() -> Outcome {
    if let Err(e) = ensure_dirs() {
        return Outcome::ok_owned(format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            json_escape(&e)
        ));
    }
    match ensure_main_include() {
        Ok(changed) => {
            let (valid, detail) = check_config();
            Outcome::ok_owned(format!(
                "{{\"ok\":true,\"changed\":{},\"valid\":{},\"detail\":\"{}\"}}",
                changed,
                valid,
                json_escape(&detail)
            ))
        }
        Err(e) => Outcome::ok_owned(format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            json_escape(&e)
        )),
    }
}

/// 跑一次 `nginx -t`，返回 (是否通过, 详情)。
fn check_config() -> (bool, String) {
    match run_nginx(&["-t"]) {
        Ok((true, _)) => (true, String::new()),
        Ok((false, msg)) => (false, msg),
        Err(e) => (false, e),
    }
}

/// 站点数据在 `runtime/conf/vhost` 下的可见性（给页面显示用）。
pub fn sites_summary() -> String {
    let dir = vhost_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let count = list_sites().map(|v| v.len()).unwrap_or(0);
    format!(
        "{{\"dir\":\"{}\",\"count\":{}}}",
        json_escape(&dir),
        count
    )
}

/* ============================ 测试 ============================ */

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Site {
        Site {
            id: "example.com".into(),
            name: "示例站".into(),
            enabled: true,
            domains: vec!["example.com".into(), "www.example.com".into()],
            port: 80,
            ssl: false,
            ssl_port: 443,
            root: r"C:\www\example".into(),
            php: false,
            php_port: 9000,
            index: vec!["index.html".into(), "index.htm".into()],
            rewrite: String::new(),
            gzip: true,
            expires_days: 30,
            client_max_body_size: "50m".into(),
            force_https: false,
            error_404: true,
            error_404_page: String::new(),
            error_502: false,
            error_502_page: String::new(),
            proxies: Vec::new(),
            proxy_headers: true,
            access_log: String::new(),
            error_log: String::new(),
            ssl_cert: String::new(),
            ssl_key: String::new(),
            created_at: "1700000000".into(),
            remark: String::new(),
        }
    }

    #[test]
    fn render_has_core_directives() {
        let c = render_conf(&sample());
        assert!(c.contains("server {"));
        assert!(c.contains("listen 80;"));
        assert!(c.contains("server_name example.com www.example.com;"));
        assert!(c.contains("root C:/www/example;"), "反斜杠应转成正斜杠: {c}");
        assert!(c.contains("index index.html index.htm;"));
        assert!(c.contains("access_log logs/example.com.access.log;"));
        assert!(c.contains("error_log logs/example.com.error.log;"));
        // 大括号必须配平，否则 nginx -t 一定报错
        assert_eq!(
            c.matches('{').count(),
            c.matches('}').count(),
            "大括号不配平"
        );
    }

    #[test]
    fn render_default_404_page() {
        // 默认开 404，文件名为空时用 404.html
        let s = sample();
        let c = render_conf(&s);
        assert!(c.contains("error_page 404 /404.html;"), "{c}");
        assert!(c.contains("location = /404.html {"), "{c}");
        assert!(c.contains("internal;"), "{c}");
        // 502 默认关，不该出现
        assert!(!c.contains("error_page 502"), "{c}");
    }

    #[test]
    fn render_custom_error_pages() {
        let mut s = sample();
        s.error_404_page = "notfound.html".into();
        s.error_502 = true;
        s.error_502_page = "/bad-gateway.html".into();
        let c = render_conf(&s);
        assert!(c.contains("error_page 404 /notfound.html;"), "{c}");
        // 用户填了带斜杠的，不该出现双斜杠
        assert!(c.contains("error_page 502 503 504 /bad-gateway.html;"), "{c}");
        assert!(!c.contains("//"), "不该出现双斜杠:\n{c}");
        assert!(c.contains("location = /notfound.html {"), "{c}");
        assert!(c.contains("location = /bad-gateway.html {"), "{c}");
    }

    #[test]
    fn error_pages_off() {
        let mut s = sample();
        s.error_404 = false;
        s.error_502 = false;
        let c = render_conf(&s);
        assert!(!c.contains("error_page 404"), "{c}");
        assert!(!c.contains("error_page 502"), "{c}");
    }

    #[test]
    fn page_uri_normalized() {
        assert_eq!(normalize_page_uri("", "404.html"), "/404.html");
        assert_eq!(normalize_page_uri("404.html", "x"), "/404.html");
        assert_eq!(normalize_page_uri("/404.html", "x"), "/404.html");
        assert_eq!(normalize_page_uri("  sub/404.html  ", "x"), "/sub/404.html");
        assert_eq!(normalize_page_uri(r"sub\404.html", "x"), "/sub/404.html");
    }

    #[test]
    fn error_page_json_roundtrip() {
        let mut s = sample();
        s.error_404 = true;
        s.error_404_page = "e404.html".into();
        s.error_502 = true;
        s.error_502_page = "e502.html".into();
        let back = Site::from_json(&s.to_json()).expect("应能解析");
        assert!(back.error_404);
        assert_eq!(back.error_404_page, "e404.html");
        assert!(back.error_502);
        assert_eq!(back.error_502_page, "e502.html");
    }

    #[test]
    fn render_ssl_block() {
        let mut s = sample();
        s.ssl = true;
        s.ssl_cert = "cert/example.com/fullchain.pem".into();
        s.ssl_key = "cert/example.com/privkey.pem".into();
        let c = render_conf(&s);
        assert!(c.contains("listen 443 ssl;"));
        assert!(c.contains("http2 on;"));
        assert!(c.contains("ssl_certificate     cert/example.com/fullchain.pem;"));
        assert!(c.contains("ssl_certificate_key cert/example.com/privkey.pem;"));
    }

    #[test]
    fn render_force_https_needs_ssl() {
        let mut s = sample();
        // 没开 SSL 时强制跳转没有意义，不该出现
        s.force_https = true;
        assert!(!render_conf(&s).contains("return 301"));

        s.ssl = true;
        s.ssl_cert = "a.pem".into();
        s.ssl_key = "b.pem".into();
        assert!(render_conf(&s).contains("return 301 https://"));
    }

    #[test]
    fn render_proxy_site() {
        let mut s = sample();
        s.proxies = vec![ProxyRule::new("/", "http://127.0.0.1:3000")];
        let c = render_conf(&s);
        assert!(c.contains("proxy_pass http://127.0.0.1:3000;"));
        assert!(c.contains("proxy_set_header Host $host;"));
        // 整站反代（路径 /）不该再写静态的 try_files
        assert!(!c.contains("try_files"), "整站反代不该有 try_files:\n{c}");
    }

    #[test]
    fn render_proxy_empty_rule_ignored() {
        // 只有路径没目标：不该生成反代
        let mut s = sample();
        s.proxies = vec![ProxyRule::new("/api", "")];
        let c = render_conf(&s);
        assert!(!c.contains("proxy_pass"), "空目标不该生成反代:\n{c}");
        assert!(c.contains("try_files $uri $uri/ =404;"));
    }

    #[test]
    fn render_proxy_sub_path() {
        // 只代理 /api 时，其余路径仍走静态
        let mut s = sample();
        s.proxies = vec![ProxyRule::new("/api", "http://127.0.0.1:3000")];
        let c = render_conf(&s);
        assert!(c.contains("location /api {"), "反代路径没生效:\n{c}");
        assert!(c.contains("location / {"), "子路径反代时仍需静态 location:\n{c}");
        assert!(c.contains("try_files $uri $uri/ =404;"));
    }

    #[test]
    fn render_multiple_proxies() {
        // 多条规则：各自生成 location，其余走静态
        let mut s = sample();
        s.proxies = vec![
            ProxyRule::new("/api", "http://127.0.0.1:3000"),
            ProxyRule::new("/img", "http://127.0.0.1:4000"),
        ];
        let c = render_conf(&s);
        assert!(c.contains("location /api {"), "{c}");
        assert!(c.contains("location /img {"), "{c}");
        assert!(c.contains("proxy_pass http://127.0.0.1:3000;"), "{c}");
        assert!(c.contains("proxy_pass http://127.0.0.1:4000;"), "{c}");
        assert!(c.contains("location / {"), "多条子路径仍需静态 location:\n{c}");
        // 大括号必须配平
        assert_eq!(c.matches('{').count(), c.matches('}').count(), "{c}");
    }

    #[test]
    fn proxy_path_gets_leading_slash() {
        assert_eq!(ProxyRule::new("api/v1", "x").normalized_path(), "/api/v1");
        assert_eq!(ProxyRule::new("  ", "x").normalized_path(), "/");
        assert_eq!(ProxyRule::new("", "x").normalized_path(), "/");
    }

    #[test]
    fn proxy_rule_json_roundtrip() {
        let mut s = sample();
        s.proxies = vec![
            ProxyRule::new("/api", "http://127.0.0.1:3000"),
            ProxyRule::new("/", "http://127.0.0.1:8080"),
        ];
        let back = Site::from_json(&s.to_json()).expect("应能解析回来");
        assert_eq!(back.proxies.len(), 2);
        assert_eq!(back.proxies[0].path, "/api");
        assert_eq!(back.proxies[0].pass, "http://127.0.0.1:3000");
        assert_eq!(back.proxies[1].path, "/");
    }

    #[test]
    fn php_prepends_index_php() {
        let mut s = sample();
        s.php = true;
        s.index = vec!["index.html".into(), "index.htm".into()];
        assert_eq!(s.effective_index()[0], "index.php");
        let c = render_conf(&s);
        assert!(c.contains("index index.php index.html index.htm;"), "{c}");
        assert!(c.contains("fastcgi_pass 127.0.0.1:9000;"), "{c}");
        assert!(c.contains("include fastcgi_params;"), "{c}");
        // 关键：不存在的 .php 必须直接 404，不能交给 PHP-FPM
        assert!(c.contains("try_files $uri =404;"), "{c}");
    }

    #[test]
    fn php_off_keeps_index_as_is() {
        let s = sample();
        assert_eq!(s.effective_index()[0], "index.html");
        assert!(!render_conf(&s).contains("fastcgi_pass"));
    }

    #[test]
    fn php_custom_port() {
        let mut s = sample();
        s.php = true;
        s.php_port = 9001;
        assert!(render_conf(&s).contains("fastcgi_pass 127.0.0.1:9001;"));
    }

    #[test]
    fn ssl_custom_port() {
        let mut s = sample();
        s.ssl = true;
        s.ssl_port = 8443;
        s.ssl_cert = "cert/a.pem".into();
        s.ssl_key = "cert/a.key".into();
        let c = render_conf(&s);
        assert!(c.contains("listen 8443 ssl;"), "{c}");
        assert!(!c.contains("listen 443 ssl;"));
    }

    #[test]
    fn default_root_and_cert_paths() {
        let mut s = sample();
        s.root = String::new();
        s.ssl = true;
        assert_eq!(s.effective_cert(), "cert/example.com.pem");
        assert_eq!(s.effective_key(), "cert/example.com.key");
        let c = render_conf(&s);
        // 没填根目录时应该落到 www/<站点>
        assert!(c.contains("www/example.com"), "默认根目录没生效:\n{c}");
    }

    #[test]
    fn custom_root_overrides_default() {
        let mut s = sample();
        s.root = r"D:\sites\demo".into();
        let c = render_conf(&s);
        assert!(c.contains("root D:/sites/demo;"));
    }

    #[test]
    fn render_rewrite_include() {
        let mut s = sample();
        s.rewrite = "wordpress".into();
        let c = render_conf(&s);
        assert!(c.contains("include rewrite/example.com.conf;"));
    }

    #[test]
    fn render_no_expires_when_zero() {
        let mut s = sample();
        s.expires_days = 0;
        assert!(!render_conf(&s).contains("expires"));
    }

    #[test]
    fn validate_id_rules() {
        assert!(validate_id("example.com").is_ok());
        assert!(validate_id("a-b_c").is_ok());
        assert!(validate_id("").is_err());
        assert!(validate_id("a b").is_err());
        assert!(validate_id("a/b").is_err(), "路径分隔符必须拒绝");
        assert!(validate_id("../etc").is_err(), "路径穿越必须拒绝");
        assert!(validate_id(".hidden").is_err());
        assert!(validate_id("x.").is_err());
    }

    #[test]
    fn validate_domain_rules() {
        assert!(validate_domain("example.com").is_ok());
        assert!(validate_domain("*.example.com").is_ok());
        assert!(validate_domain("").is_err());
        assert!(validate_domain("*.").is_err());
        assert!(validate_domain("a b.com").is_err());
    }

    #[test]
    fn site_json_roundtrip() {
        let s = sample();
        let back = Site::from_json(&s.to_json()).unwrap();
        assert_eq!(back.id, s.id);
        assert_eq!(back.domains, s.domains);
        assert_eq!(back.root, s.root);
        assert_eq!(back.port, s.port);
        assert_eq!(back.expires_days, s.expires_days);
        assert_eq!(back.gzip, s.gzip);
    }

    #[test]
    fn site_json_defaults() {
        // 只有 id 也应该能解析，其余走默认值
        let s = Site::from_json(r#"{"id":"a.com"}"#).unwrap();
        assert_eq!(s.port, 80);
        assert!(s.enabled);
        assert_eq!(s.expires_days, 30);
        assert_eq!(s.index, vec!["index.html", "index.htm"]);
    }

    #[test]
    fn site_json_rejects_bad_port() {
        // 端口越界要夹紧，不能原样写进 conf
        let s = Site::from_json(r#"{"id":"a.com","port":99999}"#).unwrap();
        assert_eq!(s.port, 65535);
        let s = Site::from_json(r#"{"id":"a.com","port":0}"#).unwrap();
        assert_eq!(s.port, 1);
    }

    #[test]
    fn rewrite_bodies_known() {
        assert!(rewrite_body("wordpress").unwrap().contains("try_files"));
        assert!(rewrite_body("vue").unwrap().contains("index.html"));
        assert!(rewrite_body("none").is_none());
        assert!(rewrite_body("").is_none());
        assert!(rewrite_body("unknown").is_none());
    }

    #[test]
    fn find_http_close_basic() {
        let text = "events {\n}\nhttp {\n    server {\n    }\n}\n";
        let pos = find_http_close(text).expect("应能找到 http 块闭合");
        // 位置应指向最后一个 }（http 的闭合）
        assert_eq!(&text[pos..pos + 1], "}");
        // pos 之后只剩空白
        assert!(text[pos + 1..].trim().is_empty(), "闭合后不该还有内容");
        // 开括号数 = events{ + http{ + server{ = 3
        assert_eq!(text[..pos].matches('{').count(), 3);
    }

    #[test]
    fn find_http_close_ignores_comments_and_quotes() {
        // 注释和字符串里的 } 不能干扰配对
        let text = "http {\n  # } 注释里的\n  log_format x \"}\";\n  server { }\n}\n";
        let pos = find_http_close(text).expect("应能找到");
        assert_eq!(text[..pos].matches('{').count(), 2);
    }

    #[test]
    fn find_http_close_missing() {
        assert!(find_http_close("events { }").is_none());
    }

    #[test]
    fn log_paths_relative() {
        // 相对路径相对 runtime/，Nginx 工作目录就在那里
        assert_eq!(default_log_path("a.com", "access"), "logs/a.com.access.log");
        assert_eq!(default_log_path("a.com", "error"), "logs/a.com.error.log");
    }
}
