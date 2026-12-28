//! Linux 系统信息提供器：fontconfig/目录字体枚举、`/etc/os-release` 版本读取与磁盘文件校验。
//!
//! `fc-list` 带超时，结果按 TTL 缓存，避免设置页字体下拉反复卡住在 Loading。

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hare_plugin_api::services::system::SystemInfoProvider;
use tracing::{debug, warn};

const CACHE_TTL: Duration = Duration::from_secs(60);
const FC_LIST_TIMEOUT: Duration = Duration::from_secs(3);
/// `fc-list` 标准输出读取字节上限（8 MiB），防止异常输出耗尽内存。
const MAX_FC_LIST_STDOUT_BYTES: u64 = 8 * 1024 * 1024;
/// 回退字体目录递归扫描最大深度，防止深层目录造成栈溢出。
const MAX_FONT_SCAN_DEPTH: usize = 16;

type FontCacheEntry = (Instant, HashSet<String>);
type FontCache = Mutex<Option<FontCacheEntry>>;

static FONT_CACHE: FontCache = Mutex::new(None);

/// Linux 系统信息提供器实现。
///
/// 通过 `fc-list`/字体目录扫描枚举系统字体、解析 `/etc/os-release` 读取发行版信息，
/// 并通过 `File::metadata` 判定句柄是否为普通文件。仅由 `linux_platform_services()` 装配并经 `PlatformServices` 暴露。
pub struct LinuxSystemInfoProvider;

impl Default for LinuxSystemInfoProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxSystemInfoProvider {
    /// 构造 Linux 系统信息提供器实例。
    /// 参数：无。
    /// 返回：`LinuxSystemInfoProvider`。
    pub fn new() -> Self {
        Self
    }
}

impl SystemInfoProvider for LinuxSystemInfoProvider {
    /// 枚举当前 Linux 系统已安装的字体家族名称（去重、非空且排序）。
    /// 参数：无。
    /// 返回：字体家族名称列表；枚举失败时返回空列表。
    fn list_system_fonts(&self) -> Vec<String> {
        let mut fonts: Vec<String> = get_fonts().into_iter().collect();
        fonts.sort();
        fonts
    }

    /// 读取 `/etc/os-release`（回退 `/usr/lib/os-release`）获取 Linux 发行版名称与版本。
    /// 参数：无。
    /// 返回：解析成功返回 `Some(...)`，文件不可读或缺少有效字段时返回 `None`。
    fn os_version(&self) -> Option<String> {
        let content = std::fs::read_to_string("/etc/os-release")
            .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
            .ok()?;
        parse_os_release(&content)
    }

    /// 校验已打开文件句柄是否为普通磁盘文件（排除目录、FIFO、设备与套接字）。
    /// 参数：`file` - 已打开的标准库文件句柄。
    /// 返回：文件元数据确认是普通文件时返回 `true`，否则返回 `false`。
    fn is_regular_disk_file(&self, file: &File) -> bool {
        file.metadata().map(|m| m.is_file()).unwrap_or(false)
    }
}

/// 解析 `/etc/os-release` 内容提取发行版可读版本字符串。
/// 参数：`content` - `os-release` 文件文本内容。
/// 返回：优先返回 `PRETTY_NAME`，缺失时拼接 `NAME` 与 `VERSION`/`VERSION_ID`，均无效返回 `None`。
fn parse_os_release(content: &str) -> Option<String> {
    let mut pretty_name: Option<String> = None;
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    let mut version_id: Option<String> = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let val = unquote_os_release_value(raw_val.trim());
        if val.is_empty() {
            continue;
        }
        match key.trim() {
            "PRETTY_NAME" => pretty_name = Some(val),
            "NAME" => name = Some(val),
            "VERSION" => version = Some(val),
            "VERSION_ID" => version_id = Some(val),
            _ => {}
        }
    }

    if let Some(pretty) = pretty_name {
        return Some(pretty);
    }
    match (name, version.or(version_id)) {
        (Some(n), Some(v)) => Some(format!("{n} {v}")),
        (Some(n), None) => Some(n),
        (None, _) => None,
    }
}

/// 去除 `os-release` 字段值首尾成对引号并还原常见转义符。
/// 参数：`raw` - 等号右侧去除首尾空白后的原始值片段。
/// 返回：去引号及空白后的字段值。
fn unquote_os_release_value(raw: &str) -> String {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(raw);
    inner
        .replace("\\\"", "\"")
        .replace("\\'", "'")
        .replace("\\\\", "\\")
        .trim()
        .to_string()
}

/// 枚举当前系统已安装的字体家族名称（尽力而为；带进程内缓存）。
/// 参数：无。
/// 返回：去重后的字体家族名称集合。
fn get_fonts() -> HashSet<String> {
    if let Ok(guard) = FONT_CACHE.lock()
        && let Some((at, fonts)) = guard.as_ref()
        && at.elapsed() < CACHE_TTL
    {
        return fonts.clone();
    }

    let fonts = get_fonts_uncached();
    if let Ok(mut guard) = FONT_CACHE.lock() {
        *guard = Some((Instant::now(), fonts.clone()));
    }
    fonts
}

/// 不走进程内缓存枚举字体：优先 `fc-list`，超时或不可用时回退字体目录扫描。
/// 参数：无。
/// 返回：去重后的字体家族名称集合。
fn get_fonts_uncached() -> HashSet<String> {
    if let Some(fonts) = run_fc_list_with_timeout()
        && !fonts.is_empty()
    {
        debug!("fontconfig 枚举到 {} 个字体家族", fonts.len());
        return fonts;
    }

    let mut result = HashSet::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".fonts"));
        dirs.push(home.join(".local/share/fonts"));
    }
    dirs.push(PathBuf::from("/usr/share/fonts"));
    dirs.push(PathBuf::from("/usr/local/share/fonts"));

    for dir in dirs {
        collect_font_names(&dir, 0, &mut result);
    }
    result
}

/// 解析 `fc-list : family` 的原始标准输出字节，提取去重后的非空字体家族名。
/// 参数：`stdout` - `fc-list` 输出的字节切片。
/// 返回：去重后的字体家族名称集合。
fn parse_fc_list_output(stdout: &[u8]) -> HashSet<String> {
    let mut result = HashSet::new();
    for line in String::from_utf8_lossy(stdout).lines() {
        for part in line.split(',') {
            let name = part.trim();
            if !name.is_empty() {
                result.insert(name.to_string());
            }
        }
    }
    result
}

/// 带超时执行 `fc-list : family` 并解析字体家族名称。
///
/// 子进程拉起后立即接管 stdout 管道并在独立读取线程中有界排空，避免输出超过系统管道缓冲区时
/// 与父进程 `try_wait()` 死锁；超时或异常时强制终止并回收子进程且 join 读取线程。
/// 参数：无。
/// 返回：命令成功完成返回 `Some(集合)`；无法启动、超时或退出失败返回 `None`。
fn run_fc_list_with_timeout() -> Option<HashSet<String>> {
    let mut child = Command::new("fc-list")
        .args([":", "family"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };

    let reader = match std::thread::Builder::new()
        .name("hare-fc-list-reader".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.take(MAX_FC_LIST_STDOUT_BYTES).read_to_end(&mut buf);
            buf
        }) {
        Ok(handle) => handle,
        Err(err) => {
            warn!("创建 fc-list 输出读取线程失败: {err}");
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    };

    let started = Instant::now();
    let exited_ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if started.elapsed() >= FC_LIST_TIMEOUT {
                    warn!(
                        "fc-list 超过 {:?} 未返回，终止并回退目录扫描",
                        FC_LIST_TIMEOUT
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                warn!("等待 fc-list 失败: {err}");
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };

    let stdout_bytes = reader.join().unwrap_or_default();
    if !exited_ok {
        return None;
    }

    Some(parse_fc_list_output(&stdout_bytes))
}

/// 递归扫描字体目录下的常见字体文件，提取文件名 stem 作为回退字体名称。
///
/// 通过 `DirEntry::file_type()`（不跟随符号链接）防止符号链接环导致栈溢出，
/// 并通过 `depth` 将目录递归深度限制在 `MAX_FONT_SCAN_DEPTH` 以内。
/// 参数：`dir` - 字体根目录；`depth` - 当前递归深度（从 0 开始）；`out` - 收集去重结果的集合。
/// 返回：无。
fn collect_font_names(dir: &Path, depth: usize, out: &mut HashSet<String>) {
    if depth > MAX_FONT_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            collect_font_names(&path, depth + 1, out);
            continue;
        }
        if !ft.is_file() && !(ft.is_symlink() && path.is_file()) {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !matches!(
            ext.to_ascii_lowercase().as_str(),
            "ttf" | "otf" | "ttc" | "woff" | "woff2"
        ) {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            let trimmed = stem.trim();
            if !trimmed.is_empty() {
                out.insert(trimmed.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn get_fonts_is_cached_within_ttl() {
        let first = get_fonts();
        let second = get_fonts();
        assert_eq!(first, second);
    }

    #[test]
    fn parse_os_release_prefers_pretty_name_and_falls_back_to_name_version() {
        let ubuntu = "NAME=\"Ubuntu\"\nVERSION=\"24.04.1 LTS (Noble Numbat)\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n";
        assert_eq!(
            parse_os_release(ubuntu).as_deref(),
            Some("Ubuntu 24.04.1 LTS")
        );

        let fallback = "# comment\nNAME='Arch Linux'\nVERSION_ID=rolling\n";
        assert_eq!(
            parse_os_release(fallback).as_deref(),
            Some("Arch Linux rolling")
        );

        assert_eq!(parse_os_release(""), None);
    }

    #[test]
    fn parse_fc_list_output_splits_and_trims_families() {
        let raw = b"Noto Sans, Noto Sans CJK SC\nDejaVu Sans\n  ,  \nUbuntu\n";
        let parsed = parse_fc_list_output(raw);
        assert!(parsed.contains("Noto Sans"));
        assert!(parsed.contains("Noto Sans CJK SC"));
        assert!(parsed.contains("DejaVu Sans"));
        assert!(parsed.contains("Ubuntu"));
        assert_eq!(parsed.len(), 4);
    }

    #[test]
    fn collect_font_names_ignores_symlink_dir_loops_and_caps_depth() {
        let root = make_temp_dir("hare-font-scan");
        std::fs::write(root.join("TopFont.ttf"), b"fake").expect("write top font");
        symlink(&root, root.join("loop-back")).expect("create symlink loop");

        let mut deep = root.clone();
        for level in 0..=(MAX_FONT_SCAN_DEPTH + 2) {
            deep = deep.join(format!("d{level}"));
            std::fs::create_dir_all(&deep).expect("create nested dir");
        }
        std::fs::write(deep.join("TooDeepFont.ttf"), b"fake").expect("write deep font");

        let mut fonts = HashSet::new();
        collect_font_names(&root, 0, &mut fonts);

        assert!(fonts.contains("TopFont"));
        assert!(!fonts.contains("TooDeepFont"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
