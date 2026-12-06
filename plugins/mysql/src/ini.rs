//! `my.ini` 生成。
//!
//! # 为什么按版本分支
//!
//! MySQL 各版本的配置项差异不小：
//!
//! - **8.4** 移除了 `query_cache_*` 全部参数，还默认开了
//!   `mysql_native_password` 的弃用警告；`character-set-server`
//!   仍可用。
//! - **8.0** 还有 query cache（虽然默认关），且 `default_authentication_plugin`
//!   是有效项。
//! - **5.7** 用 `innodb_file_format`、`query_cache_size` 等，8.x 全删了。
//!
//! 所以这里按 `manager_version()` 的结果选模板。写错版本专属的项会让
//! mysqld **直接启动失败**（unknown variable），不能一股脑全塞进去。
//!
//! 目前只适配 8.4。

use std::path::Path;

/// 生成 8.4 的配置内容。
fn build_84(base: &Path, data: &Path, logs: &Path, port: u16) -> String {
    // 路径里的反斜杠在 ini 里要保留原样（MySQL 认 Windows 路径），
    // 但正斜杠在 Windows 上也能用，且不用担心转义 —— 统一换成 /。
    let b = norm(base);
    let d = norm(data);
    let l = norm(logs);

    format!(
        r#"# 辞零面版 · MySQL 配置
# 由插件自动生成，手动修改会在下次写配置时被覆盖。
#
# 目标版本：MySQL 8.4.x
# 这是便携版配置：不注册系统服务，数据目录在插件自己的 runtime/ 下。

[mysqld]
# ---- 路径 ----
basedir = {b}
datadir = {d}
log-error = {l}/error.log
pid-file  = {d}/mysqld.pid

# ---- 网络 ----
port = {port}
# 只监听本机。要对外提供服务请显式改成 0.0.0.0，并自行评估风险。
bind-address = 127.0.0.1
mysqlx = OFF

# ---- 字符集 ----
# utf8mb4 是唯一正确的选择：真正的 4 字节 UTF-8，能存 emoji。
character-set-server = utf8mb4
collation-server = utf8mb4_0900_ai_ci

# ---- 存储引擎 ----
default-storage-engine = InnoDB
# 8.4 默认就是 8，写出来是为了明确意图
innodb_buffer_pool_size = 128M
innodb_log_file_size = 64M

# ---- 8.4 专属说明 ----
# 8.4 已移除 query_cache_* 全部参数，写进来会报 unknown variable。
# 8.4 默认认证插件是 caching_sha2_password，不要写
# default_authentication_plugin（该项在 8.4 已弃用，会打警告）。

# ---- 便携版调整 ----
# 注意：**不要**加 skip-name-resolve。
#
# MySQL 初始化只建 root@localhost 账号。加了 skip-name-resolve 后，
# 从 127.0.0.1 发起的 TCP 连接会被当成主机名 "127.0.0.1"，
# 匹配不到 localhost，直接报 ERROR 1130 Host is not allowed to connect。
# 这个坑实测踩过，写在这里防止以后「优化」时加回去。
#
# 允许本地文件导入（LOAD DATA LOCAL）
local-infile = 1
# 最大连接数：单机面板够用
max_connections = 151

[client]
port = {port}
default-character-set = utf8mb4

[mysql]
default-character-set = utf8mb4
"#
    )
}

/// 未知版本时的保守配置：只写最基本的项。
///
/// 宁可少写，也不要写一个该版本不认识的项导致启动失败。
fn build_fallback(base: &Path, data: &Path, logs: &Path, port: u16) -> String {
    let b = norm(base);
    let d = norm(data);
    let l = norm(logs);
    format!(
        r#"# 辞零面版 · MySQL 配置（通用模板）
# 未能识别具体版本，只写入各版本都支持的项。

[mysqld]
basedir = {b}
datadir = {d}
log-error = {l}/error.log
pid-file  = {d}/mysqld.pid
port = {port}
bind-address = 127.0.0.1
character-set-server = utf8mb4

[client]
port = {port}
default-character-set = utf8mb4
"#
    )
}

/// 按版本生成配置。
pub fn build_ini(base: &Path, data: &Path, logs: &Path, port: u16, version: &str) -> String {
    let major = version.trim();
    if major.starts_with("8.4") {
        build_84(base, data, logs, port)
    } else {
        build_fallback(base, data, logs, port)
    }
}

/// 路径统一成正斜杠，去掉 Windows 的 `\\?\` 前缀。
fn norm(p: &Path) -> String {
    let s = p.display().to_string();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    s.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn paths() -> (PathBuf, PathBuf, PathBuf) {
        (
            PathBuf::from(r"C:\panel\plugins\mysql\runtime\base"),
            PathBuf::from(r"C:\panel\plugins\mysql\runtime\data"),
            PathBuf::from(r"C:\panel\plugins\mysql\runtime\logs"),
        )
    }

    #[test]
    fn eighty_four_has_no_query_cache() {
        // 8.4 移除了 query_cache_*，写进去 mysqld 会拒绝启动。
        //
        // 注意只看**配置项**（行首非 # 的 key = value），不能全文搜 ——
        // 文件里有一段注释解释「为什么不写 query_cache」，那不算配置项。
        let (b, d, l) = paths();
        let ini = build_ini(&b, &d, &l, 3306, "8.4");
        for line in ini.lines() {
            let t = line.trim();
            if t.is_empty() || t.starts_with('#') || t.starts_with('[') {
                continue;
            }
            let key = t.split('=').next().unwrap_or("").trim();
            assert!(
                !key.starts_with("query_cache"),
                "8.4 配置不该含 query_cache 项，但出现了: {t}"
            );
            assert_ne!(
                key, "default_authentication_plugin",
                "8.4 配置不该含已弃用的 default_authentication_plugin"
            );
        }
    }

    #[test]
    fn eighty_four_uses_forward_slashes() {
        let (b, d, l) = paths();
        let ini = build_ini(&b, &d, &l, 3306, "8.4");
        assert!(ini.contains("basedir = C:/panel/plugins/mysql/runtime/base"));
        assert!(!ini.contains('\\'), "ini 里不该出现反斜杠");
    }

    #[test]
    fn port_is_written() {
        let (b, d, l) = paths();
        let ini = build_ini(&b, &d, &l, 13306, "8.4");
        assert!(ini.contains("port = 13306"));
    }

    #[test]
    fn unknown_version_falls_back() {
        let (b, d, l) = paths();
        let ini = build_ini(&b, &d, &l, 3306, "9.9");
        assert!(ini.contains("通用模板"));
        assert!(ini.contains("basedir"));
    }

    #[test]
    fn no_skip_name_resolve() {
        // 加了 skip-name-resolve 后，从 127.0.0.1 发起的 TCP 连接
        // 会匹配不到 root@localhost，直接 ERROR 1130 连不上。
        //
        // 这个坑实测踩过：初始化成功、密码也对，就是登不进去。
        // 所以配置项里不能出现它（注释里说明原因是可以的）。
        let (b, d, l) = paths();
        for ver in ["8.4", "9.9"] {
            let ini = build_ini(&b, &d, &l, 3306, ver);
            for line in ini.lines() {
                let t = line.trim();
                if t.is_empty() || t.starts_with('#') || t.starts_with('[') {
                    continue;
                }
                assert!(
                    !t.starts_with("skip-name-resolve"),
                    "{ver} 配置不该启用 skip-name-resolve: {t}"
                );
            }
        }
    }
}
