//! 日志系统模块
//!
//! 提供统一的日志管理功能，包括：
//! - 按本地日期 + 单文件体积上限双维滚动的缓冲写入器
//! - 启动期与运行期日志保留天数及总容量兜底清理
//! - 覆盖全工作区 crate 的可重载 `EnvFilter`
//! - 系统信息记录、Panic 处理与流式日志导出

use backtrace::Backtrace;
use chrono::{DateTime, Local, NaiveDate};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};
use tracing::{Level, debug, error, info, warn};
use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::fmt::format::{DefaultFields, DefaultVisitor};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, reload};

// ============================================================================
// 多 Layer 类型隔离包装
// ============================================================================

/// 包装 `DefaultFields` 以产生不同的泛型类型参数（仅限本文件内使用）。
///
/// 当 `file_layer` 和 `console_layer` 都使用默认的 `DefaultFields` 时，
/// 两个 layer 共享同一个 `FormattedFields<DefaultFields>` span extension。
/// `on_record` 被两个 layer 各调用一次，导致 `trace_id` 等运行时记录的字段被重复追加。
///
/// 此包装类型委托所有行为到 `DefaultFields`，但作为不同的泛型参数 `N`，
/// 使 `console_layer` 与 `file_layer` 存储在独立的 extension key 下，互不干扰。
#[derive(Debug, Default)]
struct ConsoleFormatFields(
    /// 委托格式化字段的默认访问器工厂。
    DefaultFields,
);

impl<'a> tracing_subscriber::field::MakeVisitor<tracing_subscriber::fmt::format::Writer<'a>>
    for ConsoleFormatFields
{
    type Visitor = DefaultVisitor<'a>;

    fn make_visitor(&self, target: tracing_subscriber::fmt::format::Writer<'a>) -> Self::Visitor {
        self.0.make_visitor(target)
    }
}

// ============================================================================
// 日志系统常量与生命周期守卫
// ============================================================================

/// 默认日志文件名前缀。
pub const DEFAULT_LOG_FILE_PREFIX: &str = "info";

/// 默认日志保留天数。
pub const DEFAULT_LOG_RETENTION_DAYS: i64 = 5;

/// 默认单日志文件体积上限（20 MiB）。
pub const DEFAULT_MAX_FILE_SIZE_BYTES: u64 = 20 * 1024 * 1024;

/// 默认单日同一前缀最多保留的文件数（含活动文件与 `.1..` 分片）。
pub const DEFAULT_MAX_DAILY_SHARDS: usize = 5;

/// 默认主日志文件总体积上限（100 MiB）。
pub const DEFAULT_MAX_TOTAL_SIZE_BYTES: u64 = 100 * 1024 * 1024;

/// 文件写缓冲大小（16 KiB），配合后台线程每批统一 `flush` 减少系统调用。
const LOG_BUF_CAPACITY: usize = 16 * 1024;

/// 非阻塞日志队列容量（行数），避免极端突发占用过多内存。
const NON_BLOCKING_BUFFERED_LINES: usize = 4_096;

/// 本地日期跨日检测节流间隔，避免每条日志都触发系统时钟查询。
const DATE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// 工作区内部全部 crate 的日志 target 列表（统一受用户日志级别配置控制）。
const WORKSPACE_LOG_TARGETS: [&str; 10] = [
    "hare_gpui",
    "hare_core",
    "hare_plugin_host",
    "hare_plugin_api",
    "hare_plugin_protocol",
    "hare_platform_windows",
    "hare_platform_linux",
    "filesearch_core",
    "filesearch_local",
    "filesearch_winfs",
];

/// 全局日志目录（在初始化时设置）。
static LOG_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 启动时注入的操作系统可读版本描述（未注入时回退 `std::env::consts::OS`）。
static OS_VERSION: OnceLock<String> = OnceLock::new();

/// 全局日志级别重载句柄。
static LOG_RELOAD_HANDLE: OnceLock<reload::Handle<EnvFilter, tracing_subscriber::Registry>> =
    OnceLock::new();

/// 主程序日志后台线程生命周期守卫。
///
/// 由 [`init_logging`] 返回，调用方必须在整个应用事件循环存活期间持有此守卫，
/// 退出时析构以触发文件（及开发态控制台）缓冲日志完整刷盘。
#[must_use]
#[derive(Debug)]
pub struct LoggingGuard {
    /// 文件非阻塞写入线程守卫。
    _file_guard: WorkerGuard,
    /// 可选控制台非阻塞写入线程守卫（仅 debug 构建启用控制台输出时为 `Some`）。
    _console_guard: Option<WorkerGuard>,
}

/// 日志系统配置。
///
/// 由应用启动入口构造并传入 [`init_logging`]，控制过滤级别、滚动上限、保留周期及控制台输出。
#[derive(Debug, Clone)]
pub struct LoggingConfig {
    /// 工作区内部 crate 的日志级别（默认 `INFO`，与 `general-config` 默认值一致）。
    pub level: Level,
    /// 日志文件保留天数（默认 5 天）。
    pub retention_days: i64,
    /// 是否在 debug 构建中启用控制台输出。
    pub enable_console: bool,
    /// 日志文件名前缀（默认 `"info"`）。
    pub log_file_prefix: String,
    /// 单日志文件体积上限（字节，默认 20 MiB）。
    pub max_file_size_bytes: u64,
    /// 单日同一前缀最多保留的文件数（含当前文件与 `.1..` 分片，默认 5）。
    pub max_daily_shards: usize,
    /// 主日志文件总体积上限（字节，默认 100 MiB）。
    pub max_total_size_bytes: u64,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: Level::INFO,
            retention_days: DEFAULT_LOG_RETENTION_DAYS,
            enable_console: true,
            log_file_prefix: DEFAULT_LOG_FILE_PREFIX.to_string(),
            max_file_size_bytes: DEFAULT_MAX_FILE_SIZE_BYTES,
            max_daily_shards: DEFAULT_MAX_DAILY_SHARDS,
            max_total_size_bytes: DEFAULT_MAX_TOTAL_SIZE_BYTES,
        }
    }
}

// ============================================================================
// 按日 + 按体积双维滚动缓冲写入器
// ============================================================================

/// 按本地日期与单文件体积双维滚动的缓冲日志写入器（仅限本文件内使用）。
///
/// 由 `tracing_appender::non_blocking` 后台线程独占调用，避免每条日志直接系统调用；
/// 跨日或单文件达到上限时自动滚动分片并执行保留天数 + 总容量清理。
/// 注意：本写入器内部绝不调用 `tracing::*` 宏，避免在日志后台线程中产生自递归。
struct RotatingLogWriter {
    /// 日志目录路径。
    log_dir: PathBuf,
    /// 日志文件前缀（如 `"info"`）。
    prefix: String,
    /// 单日志文件体积上限（字节，至少 1）。
    max_file_size_bytes: u64,
    /// 单日最多保留的文件数（至少 1，包含活动文件与同日历史分片）。
    max_daily_shards: usize,
    /// 主日志保留天数（用于运行期滚动时淘汰过期文件）。
    retention_days: i64,
    /// 主日志总容量上限（字节，超出时按修改时间从旧到新淘汰历史主日志）。
    max_total_size_bytes: u64,
    /// 当前活动文件对应的本地日期。
    current_date: NaiveDate,
    /// 上次检查本地日期的单调时刻，用于节流时钟查询。
    last_date_check: Instant,
    /// 当前活动文件路径。
    active_path: PathBuf,
    /// 带 16 KiB 缓冲的活动文件句柄；轮转重命名期间暂置 `None` 释放句柄。
    writer: Option<BufWriter<File>>,
    /// 当前活动文件已写入累计字节数。
    written_bytes: u64,
}

impl RotatingLogWriter {
    /// 构造并打开当日主日志文件。
    ///
    /// 参数：`log_dir` - 日志目录；`prefix` - 文件名前缀；`max_file_size_bytes` - 单文件上限；
    ///       `max_daily_shards` - 单日最大分片数；`retention_days` - 保留天数；
    ///       `max_total_size_bytes` - 主日志总容量上限。
    /// 返回：已就绪的轮转写入器；无法打开目标文件时返回 `io::Error`。
    fn new(
        log_dir: PathBuf,
        prefix: String,
        max_file_size_bytes: u64,
        max_daily_shards: usize,
        retention_days: i64,
        max_total_size_bytes: u64,
    ) -> io::Result<Self> {
        let today = Local::now().date_naive();
        Self::new_at_date(
            log_dir,
            prefix,
            max_file_size_bytes,
            max_daily_shards,
            retention_days,
            max_total_size_bytes,
            today,
        )
    }

    /// 在指定本地日期上构造并打开主日志文件（供 [`Self::new`] 与单元测试使用）。
    fn new_at_date(
        log_dir: PathBuf,
        prefix: String,
        max_file_size_bytes: u64,
        max_daily_shards: usize,
        retention_days: i64,
        max_total_size_bytes: u64,
        date: NaiveDate,
    ) -> io::Result<Self> {
        let active_path = daily_log_path(&log_dir, &prefix, date, None);
        let mut instance = Self {
            log_dir,
            prefix,
            max_file_size_bytes: max_file_size_bytes.max(1),
            max_daily_shards: max_daily_shards.max(1),
            retention_days: retention_days.max(0),
            max_total_size_bytes: max_total_size_bytes.max(1),
            current_date: date,
            last_date_check: Instant::now(),
            active_path,
            writer: None,
            written_bytes: 0,
        };
        instance.open_active_append()?;
        instance.prune_managed_logs(date);
        Ok(instance)
    }

    /// 以追加模式打开 `self.active_path` 并初始化已写入字节数。
    fn open_active_append(&mut self) -> io::Result<()> {
        let _ = std::fs::create_dir_all(&self.log_dir);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.active_path)?;
        self.written_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.writer = Some(BufWriter::with_capacity(LOG_BUF_CAPACITY, file));
        Ok(())
    }

    /// 若已跨过本地零点，则切换到新日期日志文件并触发运行期历史日志清理。
    fn maybe_rollover_date(&mut self, today: NaiveDate) -> io::Result<()> {
        if today == self.current_date {
            return Ok(());
        }
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.flush();
            drop(writer);
        }
        self.current_date = today;
        self.active_path = daily_log_path(&self.log_dir, &self.prefix, today, None);
        self.open_active_append()?;
        self.prune_managed_logs(today);
        Ok(())
    }

    /// 同一日期内达到单文件上限时滚动分片（`.{date}.log` → `.{date}.1.log` → ...），
    /// 重命名遭遇文件锁冲突或 `max_daily_shards == 1` 时降级原地截断，随后执行总容量清理。
    fn rotate_same_day(&mut self) -> io::Result<()> {
        if let Some(mut writer) = self.writer.take() {
            let _ = writer.flush();
            drop(writer);
        }

        let max_archives = self.max_daily_shards.saturating_sub(1);
        let file = if max_archives > 0 {
            let oldest = daily_log_path(
                &self.log_dir,
                &self.prefix,
                self.current_date,
                Some(max_archives),
            );
            let _ = std::fs::remove_file(&oldest);
            for shard in (1..max_archives).rev() {
                let src =
                    daily_log_path(&self.log_dir, &self.prefix, self.current_date, Some(shard));
                if src.exists() {
                    let dst = daily_log_path(
                        &self.log_dir,
                        &self.prefix,
                        self.current_date,
                        Some(shard + 1),
                    );
                    let _ = std::fs::remove_file(&dst);
                    let _ = std::fs::rename(&src, &dst);
                }
            }
            let first = daily_log_path(&self.log_dir, &self.prefix, self.current_date, Some(1));
            let _ = std::fs::remove_file(&first);
            match std::fs::rename(&self.active_path, &first) {
                Ok(()) => OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.active_path)?,
                Err(_) => OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&self.active_path)?,
            }
        } else {
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.active_path)?
        };

        self.written_bytes = 0;
        self.writer = Some(BufWriter::with_capacity(LOG_BUF_CAPACITY, file));
        self.prune_managed_logs(self.current_date);
        Ok(())
    }

    /// 清理本写入器管理的过期及超容主日志文件（绝不删除当前活动文件与第三方插件日志）。
    fn prune_managed_logs(&self, today: NaiveDate) {
        let Ok(entries) = std::fs::read_dir(&self.log_dir) else {
            return;
        };

        let mut remaining: Vec<(PathBuf, u64, SystemTime, String)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path == self.active_path || !path.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(file_date) = parse_managed_log_date(&name, &self.prefix) else {
                continue;
            };
            let age_days = (today - file_date).num_days();
            if age_days > self.retention_days {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                remaining.push((path, meta.len(), modified, name));
            }
        }

        // 为当前活动文件预留 max_file_size_bytes 配额，确保活动文件写满前磁盘总占用始终不超上限。
        let reserved_active = self.written_bytes.max(self.max_file_size_bytes);
        let mut total_bytes: u64 = reserved_active.saturating_add(
            remaining
                .iter()
                .map(|(_, size, _, _)| *size)
                .fold(0u64, u64::saturating_add),
        );
        if total_bytes <= self.max_total_size_bytes {
            return;
        }

        // 优先按修改时间从旧到新淘汰；修改时间相同时按文件名排序，确保测试与运行期行为确定。
        remaining.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.3.cmp(&b.3)));
        for (path, size, _, _) in remaining {
            if total_bytes <= self.max_total_size_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(size);
            }
        }
    }
}

impl Write for RotatingLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.last_date_check.elapsed() >= DATE_CHECK_INTERVAL {
            self.last_date_check = Instant::now();
            self.maybe_rollover_date(Local::now().date_naive())?;
        }
        if self.writer.is_none() {
            self.open_active_append()?;
        }
        if self.written_bytes > 0
            && self.written_bytes.saturating_add(buf.len() as u64) > self.max_file_size_bytes
        {
            self.rotate_same_day()?;
        }
        let written = match self.writer.as_mut() {
            Some(writer) => writer.write(buf)?,
            None => return Ok(0),
        };
        self.written_bytes = self.written_bytes.saturating_add(written as u64);
        if self.written_bytes >= self.max_file_size_bytes {
            self.rotate_same_day()?;
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(writer) = self.writer.as_mut() {
            writer.flush()?;
        }
        Ok(())
    }
}

/// 拼接按日（及可选同日分片号）命名的主日志路径。
///
/// 参数：`log_dir` - 日志目录；`prefix` - 文件前缀；`date` - 本地日期；`shard` - `None` 为活动文件，`Some(n)` 为第 `n` 号分片。
/// 返回：完整日志文件路径，如 `info.2026-12-21.log` 或 `info.2026-12-21.1.log`。
fn daily_log_path(log_dir: &Path, prefix: &str, date: NaiveDate, shard: Option<usize>) -> PathBuf {
    let date_str = date.format("%Y-%m-%d");
    let file_name = match shard {
        Some(index) => format!("{prefix}.{date_str}.{index}.log"),
        None => format!("{prefix}.{date_str}.log"),
    };
    log_dir.join(file_name)
}

/// 解析由 [`RotatingLogWriter`] 管理的主日志文件名并返回其日期。
///
/// 匹配 `{prefix}.YYYY-MM-DD.log` 与 `{prefix}.YYYY-MM-DD.<digits>.log`，避免误伤 `panic.log` 或第三方插件日志。
/// 参数：`file_name` - 文件名（不含目录）；`prefix` - 主日志前缀。
/// 返回：符合主日志命名格式时返回解析出的 `NaiveDate`，否则返回 `None`。
fn parse_managed_log_date(file_name: &str, prefix: &str) -> Option<NaiveDate> {
    let rest = file_name.strip_prefix(prefix)?.strip_prefix('.')?;
    let body = rest.strip_suffix(".log")?;
    let date_part = match body.split_once('.') {
        Some((date, shard)) if !shard.is_empty() && shard.bytes().all(|b| b.is_ascii_digit()) => {
            date
        }
        Some(_) => return None,
        None => body,
    };
    NaiveDate::parse_from_str(date_part, "%Y-%m-%d").ok()
}

/// 按目标级别构造覆盖全工作区 crate 的 `EnvFilter`（单一权威，供初始化与动态重载共用）。
///
/// 规则：
/// - 若显式提供非空且合法的 `rust_log_override`（如开发期设置 `RUST_LOG`），直接采纳；
/// - 否则第三方依赖默认收敛至 `warn`（当用户选择 `error` 时收敛至 `error`），
///   全部工作区内部 crate 统一应用 `level`。
///
/// 参数：`level` - 用户设置的日志级别；`rust_log_override` - 可选环境变量覆盖串。
/// 返回：可直接装载到 `reload::Layer` 的 `EnvFilter`。
fn build_env_filter_with_override(level: Level, rust_log_override: Option<&str>) -> EnvFilter {
    if let Some(raw) = rust_log_override {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && let Ok(filter) = EnvFilter::try_new(trimmed)
        {
            return filter;
        }
    }

    let root_level = match level {
        Level::ERROR => "error",
        _ => "warn",
    };
    let level_str = level.as_str().to_lowercase();
    let mut filter = EnvFilter::new(root_level);
    for target in WORKSPACE_LOG_TARGETS {
        if let Ok(directive) = format!("{target}={level_str}").parse() {
            filter = filter.add_directive(directive);
        }
    }
    filter
}

/// 初始化日志系统。
///
/// 参数：
/// - `log_dir` - 日志目录路径；
/// - `config` - 日志配置，`None` 时使用默认配置（`INFO`、20 MiB 单文件、100 MiB 总上限、保留 5 天）；
/// - `os_version` - 可选的操作系统版本描述（缺省或为空时回退 `std::env::consts::OS`）。
///
/// 返回：[`LoggingGuard`] 生命周期守卫，必须持有至程序退出以确保后台写线程正常落盘。
pub fn init_logging(
    log_dir: impl Into<PathBuf>,
    config: Option<LoggingConfig>,
    os_version: Option<&str>,
) -> LoggingGuard {
    let log_dir = log_dir.into();
    let config = config.unwrap_or_default();
    let os_display = resolve_os_display(os_version);

    // 设置全局日志目录与 OS 版本展示串
    let _ = LOG_DIR.set(log_dir.clone());
    let _ = OS_VERSION.set(os_display.clone());

    // 确保日志目录存在
    if let Err(e) = std::fs::create_dir_all(&log_dir) {
        // tracing 尚未初始化，此处只能用 eprintln
        eprintln!("创建日志目录失败: {}", e);
    }

    // 创建按日期 + 体积双维滚动的缓冲写入器
    let file_writer = RotatingLogWriter::new(
        log_dir.clone(),
        config.log_file_prefix.clone(),
        config.max_file_size_bytes,
        config.max_daily_shards,
        config.retention_days,
        config.max_total_size_bytes,
    )
    .expect("初始化日志文件写入器失败");

    // 创建有界非阻塞文件写入器
    let (non_blocking_file, file_guard) = NonBlockingBuilder::default()
        .buffered_lines_limit(NON_BLOCKING_BUFFERED_LINES)
        .lossy(true)
        .thread_name("hare-file-log")
        .finish(file_writer);

    // 创建可重载的过滤器（支持显式 RUST_LOG 覆盖，否则第三方默认 warn、工作区全 crate 应用配置级别）
    let rust_log = std::env::var("RUST_LOG").ok();
    let env_filter = build_env_filter_with_override(config.level, rust_log.as_deref());
    let (filter, reload_handle) = reload::Layer::new(env_filter);

    // 存储重载句柄
    let _ = LOG_RELOAD_HANDLE.set(reload_handle);

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking_file)
        .with_ansi(false)
        .with_target(true)
        .with_thread_ids(true)
        .with_file(false)
        .with_line_number(false);

    // 配置订阅者（仅 debug 构建且启用控制台时额外挂载非阻塞控制台层）
    let console_guard = if config.enable_console && cfg!(debug_assertions) {
        let (non_blocking_stdout, guard) = NonBlockingBuilder::default()
            .buffered_lines_limit(NON_BLOCKING_BUFFERED_LINES)
            .lossy(true)
            .thread_name("hare-console-log")
            .finish(io::stdout());

        let console_layer = tracing_subscriber::fmt::layer()
            .fmt_fields(ConsoleFormatFields::default())
            .with_writer(non_blocking_stdout)
            .with_ansi(true)
            .with_target(true)
            .with_thread_ids(false)
            .with_file(false)
            .with_line_number(false);

        tracing_subscriber::registry()
            .with(filter)
            .with(file_layer)
            .with(console_layer)
            .init();
        Some(guard)
    } else {
        tracing_subscriber::registry()
            .with(filter)
            .with(file_layer)
            .init();
        None
    };

    // tracing 已初始化，后续日志使用 info!/error! 等宏
    print_system_info(&log_dir, &os_display);

    setup_panic_hook();

    // 清理日志目录中超过保留天数的旧文件（含陈旧 panic.log 等）
    cleanup_old_logs(&log_dir, config.retention_days);

    info!(
        "日志系统初始化完成 (级别={:?}, 保留={}天, 单文件上限={}MiB, 总上限={}MiB)",
        config.level,
        config.retention_days,
        config.max_file_size_bytes / (1024 * 1024),
        config.max_total_size_bytes / (1024 * 1024),
    );

    LoggingGuard {
        _file_guard: file_guard,
        _console_guard: console_guard,
    }
}

/// 获取日志目录。
pub fn get_log_dir() -> Option<&'static PathBuf> {
    LOG_DIR.get()
}

// ============================================================================
// 日志导出
// ============================================================================

/// 日志归档错误 —— 把日志目录打包为 zip 时可能失败的内部原因。
///
/// 仅在 `logging` 模块内产生，供日志导出流程映射为用户可见错误；
/// 其他模块不应依赖此类型。
#[derive(Debug, thiserror::Error)]
pub enum LogArchiveError {
    /// 日志系统尚未初始化（启动顺序被破坏），没有可打包的日志目录。
    #[error("日志系统尚未初始化，无法导出日志")]
    NotInitialized,
    /// 遍历日志目录、读取日志文件或创建目标文件失败。
    #[error("访问日志文件失败: {0}")]
    Io(#[from] io::Error),
    /// 写入 zip 结构（条目头、压缩数据、中央目录）失败。
    #[error("写入日志压缩包失败: {0}")]
    Zip(#[from] zip::result::ZipError),
    /// 日志目录内没有任何文件，导出的压缩包没有内容。
    #[error("日志目录中没有可导出的文件")]
    Empty,
    /// 后台打包任务未能正常结束（线程 panic 或运行时关闭），由命令层填入错误文本。
    #[error("日志打包任务异常: {0}")]
    Task(String),
}

/// 把当前日志目录打包成 zip 写入 `dest`。
///
/// 参数：`dest` —— 目标 zip 路径；由前端保存对话框选定，父目录须已存在。
/// 返回：成功时 `Ok(())`；日志系统未初始化、目录为空或读写失败时返回 `LogArchiveError`。
/// 行为：目录内日志文件（含按日/体积滚动的历史文件与 panic.log）以 `logs/<文件名>` 为条目名；
///       目标文件已存在时直接覆盖（覆盖确认由保存对话框负责）。
pub fn export_log_archive(dest: &Path) -> Result<(), LogArchiveError> {
    let log_dir = get_log_dir().ok_or(LogArchiveError::NotInitialized)?;
    write_log_archive(log_dir, dest)
}

/// 把 `log_dir` 下的直接子文件流式打包写入 `dest`（避免整文件读入内存导致峰值内存暴涨）。
///
/// 参数：`log_dir` —— 日志目录；`dest` —— 目标 zip 路径。
/// 返回：成功时 `Ok(())`；目录为空返回 `Empty`，读写失败返回对应错误变体。
/// 条目按文件名排序，保证同一目录多次导出的 zip 结构稳定。
fn write_log_archive(log_dir: &Path, dest: &Path) -> Result<(), LogArchiveError> {
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(log_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push((format!("logs/{name}"), path));
        }
    }
    if entries.is_empty() {
        return Err(LogArchiveError::Empty);
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let file_count = entries.len();
    let mut writer = zip::ZipWriter::new(BufWriter::new(File::create(dest)?));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (entry_name, path) in entries {
        writer.start_file(entry_name, options)?;
        let mut src = File::open(&path)?;
        io::copy(&mut src, &mut writer)?;
    }
    // finish 写出中央目录后，BufWriter 仍需显式刷新才能落盘。
    let mut inner = writer.finish()?;
    inner.flush()?;

    info!("日志已导出: {}（{} 个文件）", dest.display(), file_count);
    Ok(())
}

/// 获取当前启用的 Cargo 特性列表。
fn collect_enabled_features() -> Vec<&'static str> {
    let mut features = Vec::new();

    if cfg!(feature = "portable") {
        features.push("portable");
    }

    features
}

/// 将启用的特性列表格式化为字符串。
fn format_enabled_features() -> String {
    let features = collect_enabled_features();
    if features.is_empty() {
        "无".to_string()
    } else {
        features.join(", ")
    }
}

/// 规范化传入的操作系统版本展示文本。
/// 参数：`os_version` - 可选的平台 OS 版本字符串。
/// 返回：非空版本字符串；缺省或空白时回退 `std::env::consts::OS`。
fn resolve_os_display(os_version: Option<&str>) -> String {
    os_version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| std::env::consts::OS.to_string())
}

/// 读取已缓存的操作系统版本展示文本。
/// 参数：无。
/// 返回：已初始化时返回缓存版本，否则回退 `std::env::consts::OS`。
fn current_os_display() -> &'static str {
    OS_VERSION
        .get()
        .map(String::as_str)
        .unwrap_or(std::env::consts::OS)
}

/// 打印系统信息。
fn print_system_info(log_dir: &Path, os_version: &str) {
    info!("=== Hare 系统信息 ===");
    info!("应用版本: {}", env!("CARGO_PKG_VERSION"));
    info!(
        "构建时间: {}",
        std::env::var("VERGEN_BUILD_TIMESTAMP").unwrap_or_else(|_| "未知".to_string())
    );
    info!("操作系统: {}", os_version);
    info!("系统架构: {}", std::env::consts::ARCH);
    info!(
        "Rust版本: {}",
        std::env::var("VERGEN_RUSTC_SEMVER").unwrap_or_else(|_| "未知".to_string())
    );

    let now = Local::now();
    info!("启动时间: {}", now.format("%Y-%m-%d %H:%M:%S"));

    if let Ok(current_dir) = std::env::current_dir() {
        info!("工作目录: {:?}", current_dir);
    }

    if let Ok(exe_path) = std::env::current_exe() {
        info!("可执行文件: {:?}", exe_path);
    }

    if let Ok(user) = std::env::var("USERNAME") {
        info!("当前用户: {}", user);
    }

    info!("日志目录: {}", log_dir.display());
    info!("启用特性: {}", format_enabled_features());
    info!("==============================");
}

/// 设置 panic 处理钩子。
fn setup_panic_hook() {
    panic::set_hook(Box::new(|panic_info| {
        let (location_file, location_line) = match panic_info.location() {
            Some(loc) => (loc.file(), loc.line()),
            None => ("<unknown>", 0),
        };
        let message = match panic_info.payload().downcast_ref::<&str>() {
            Some(s) => *s,
            None => match panic_info.payload().downcast_ref::<String>() {
                Some(s) => s.as_str(),
                None => "未知panic消息",
            },
        };

        // 尝试获取日志目录
        let log_dir = LOG_DIR.get().cloned().unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                .map(|d| d.join("logs"))
                .unwrap_or_else(|| PathBuf::from("."))
        });

        let panic_file_path = log_dir.join("panic.log");

        // 写入 panic 日志文件
        if let Ok(mut file) = File::create(&panic_file_path) {
            let now = Local::now();
            let _ = writeln!(
                file,
                "[{}] Panic发生在文件 '{}' 第{}行: {}",
                now.format("%Y-%m-%d %H:%M:%S"),
                location_file,
                location_line,
                message
            );

            let backtrace = Backtrace::new();
            let _ = writeln!(file, "\n堆栈跟踪:");
            let _ = writeln!(file, "{:?}", backtrace);

            let _ = writeln!(file, "\n系统信息:");
            let _ = writeln!(file, "应用版本: {}", env!("CARGO_PKG_VERSION"));
            let _ = writeln!(file, "操作系统: {}", current_os_display());
            let _ = writeln!(file, "系统架构: {}", std::env::consts::ARCH);

            if let Ok(current_dir) = std::env::current_dir() {
                let _ = writeln!(file, "工作目录: {:?}", current_dir);
            }
        }

        // 直接写 stderr，禁止在 panic hook 中调用 tracing::error!，
        // 避免 panic 发生在 tracing_subscriber 内部时引发重入死锁。
        let _ = writeln!(
            std::io::stderr(),
            "[PANIC] {} ({}:{})",
            message,
            location_file,
            location_line
        );
    }));
}

/// 清理旧的日志文件。
pub fn cleanup_old_logs(log_dir: impl AsRef<Path>, retention_days: i64) {
    let log_dir = log_dir.as_ref();
    debug!("开始清理旧日志文件，保留天数: {}", retention_days);

    let now: DateTime<Local> = Local::now();
    let mut cleaned_count = 0;
    let mut total_size_cleaned = 0u64;

    let entries = match std::fs::read_dir(log_dir) {
        Ok(entries) => entries,
        Err(e) => {
            error!("无法读取日志目录 '{:?}': {}", log_dir, e);
            return;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && let Ok(metadata) = std::fs::metadata(&path)
        {
            let file_size = metadata.len();

            if let Ok(modified) = metadata.modified() {
                let modified_datetime: DateTime<Local> = modified.into();
                let age = now.signed_duration_since(modified_datetime);

                if age.num_days() > retention_days {
                    match std::fs::remove_file(&path) {
                        Ok(_) => {
                            cleaned_count += 1;
                            total_size_cleaned += file_size;
                            info!(
                                "已删除旧日志文件: {:?} (大小: {} bytes, 年龄: {} 天)",
                                path,
                                file_size,
                                age.num_days()
                            );
                        }
                        Err(e) => {
                            error!("无法删除旧日志文件 '{:?}': {}", path, e);
                        }
                    }
                }
            }
        }
    }

    if cleaned_count > 0 {
        info!(
            "日志清理完成: 删除了 {} 个文件，释放了 {} bytes 空间",
            cleaned_count, total_size_cleaned
        );
    } else {
        debug!("没有需要清理的旧日志文件");
    }
}

/// 记录应用启动信息。
pub fn log_application_start() {
    info!("=== Hare 应用启动 ===");
    info!("应用版本: {}", env!("CARGO_PKG_VERSION"));
    info!("操作系统: {}", current_os_display());
    info!("系统架构: {}", std::env::consts::ARCH);

    let now = Local::now();
    info!("启动时间: {}", now.format("%Y-%m-%d %H:%M:%S"));

    if let Ok(current_dir) = std::env::current_dir() {
        info!("工作目录: {:?}", current_dir);
    }

    if let Ok(exe_path) = std::env::current_exe() {
        info!("可执行文件: {:?}", exe_path);
    }

    if let Ok(user) = std::env::var("USERNAME") {
        info!("当前用户: {}", user);
    }

    if let Some(log_dir) = LOG_DIR.get() {
        info!("日志目录: {}", log_dir.display());
    }
    info!("启用特性: {}", format_enabled_features());
    info!("==============================");
}

/// 记录应用关闭信息。
pub fn log_application_shutdown() {
    let now = Local::now();
    info!("=== Hare 应用关闭 ===");
    info!("关闭时间: {}", now.format("%Y-%m-%d %H:%M:%S"));
    info!("==============================");
}

/// 记录性能指标。
pub fn log_performance_metrics(operation: &str, duration_ms: u64) {
    if duration_ms > 1000 {
        warn!("性能警告: {} 耗时 {}ms", operation, duration_ms);
    } else {
        debug!("性能指标: {} 耗时 {}ms", operation, duration_ms);
    }
}

/// 记录错误信息。
pub fn log_error_with_context(error: &dyn std::error::Error, context: &str) {
    error!("错误发生在 {}: {}", context, error);

    let mut source = error.source();
    let mut level = 1;
    while let Some(err) = source {
        error!("  原因 {}: {}", level, err);
        source = err.source();
        level += 1;
    }
}

/// 动态更新日志级别（统一覆盖全部工作区 crate，第三方依赖保持 `warn`/`error`）。
pub fn update_log_level(new_level: Level) -> Result<(), String> {
    if let Some(handle) = LOG_RELOAD_HANDLE.get() {
        let new_filter = build_env_filter_with_override(new_level, None);
        handle
            .reload(new_filter)
            .map_err(|e| format!("更新日志级别失败: {}", e))?;
        info!("日志级别已更新为: {:?}", new_level);
        Ok(())
    } else {
        Err("日志系统尚未初始化或不支持动态更新".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LogArchiveError, LoggingConfig, RotatingLogWriter, build_env_filter_with_override,
        daily_log_path, parse_managed_log_date, write_log_archive,
    };
    use chrono::NaiveDate;
    use std::io::{Read, Write};
    use tracing::Level;

    /// 导出应把日志目录内全部文件流式打包并以 `logs/` 前缀写入 zip；空目录导出返回 `Empty`。
    #[test]
    fn write_log_archive_packs_all_files() {
        let root = tempfile::tempdir().unwrap();
        let log_dir = root.path().join("app-logs");
        std::fs::create_dir(&log_dir).unwrap();
        let large_payload = "log-line-0123456789abcdef\n".repeat(4096);
        std::fs::write(log_dir.join("info.2026-11-06.log"), &large_payload).unwrap();
        std::fs::write(log_dir.join("panic.log"), "boom").unwrap();
        let dest = root.path().join("hare-log.zip");

        write_log_archive(&log_dir, &dest).unwrap();

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&dest).unwrap()).unwrap();
        let mut names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["logs/info.2026-11-06.log", "logs/panic.log"]);
        let mut content = String::new();
        archive
            .by_name("logs/info.2026-11-06.log")
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        assert_eq!(content, large_payload);
        content.clear();
        archive
            .by_name("logs/panic.log")
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        assert_eq!(content, "boom");

        let empty_dir = root.path().join("empty");
        std::fs::create_dir(&empty_dir).unwrap();
        let err = write_log_archive(&empty_dir, &root.path().join("empty.zip")).unwrap_err();
        assert!(matches!(err, LogArchiveError::Empty));
    }

    /// 默认配置应为 `INFO` 级别，且 `EnvFilter` 应对全部工作区 crate 生效同时抑制第三方依赖 `INFO`。
    #[test]
    fn env_filter_applies_to_all_workspace_crates_and_quiets_third_party() {
        assert_eq!(LoggingConfig::default().level, Level::INFO);

        let info_filter = build_env_filter_with_override(Level::INFO, None).to_string();
        let info_parts: Vec<&str> = info_filter.split(',').collect();
        assert!(
            info_parts.contains(&"warn"),
            "第三方默认根过滤应为 warn，实际={info_filter}"
        );
        assert!(info_parts.contains(&"hare_gpui=info"));
        assert!(info_parts.contains(&"hare_core=info"));
        assert!(info_parts.contains(&"hare_platform_windows=info"));
        assert!(info_parts.contains(&"hare_plugin_host=info"));
        assert!(info_parts.contains(&"filesearch_local=info"));

        let error_filter = build_env_filter_with_override(Level::ERROR, None).to_string();
        let error_parts: Vec<&str> = error_filter.split(',').collect();
        assert!(
            error_parts.contains(&"error"),
            "ERROR 级别下第三方默认根过滤应为 error，实际={error_filter}"
        );
        assert!(error_parts.contains(&"hare_core=error"));
        assert!(error_parts.contains(&"hare_platform_windows=error"));

        let overridden =
            build_env_filter_with_override(Level::WARN, Some("hare_core=trace,wgpu=error"))
                .to_string();
        let override_parts: Vec<&str> = overridden.split(',').collect();
        assert!(override_parts.contains(&"hare_core=trace"));
        assert!(override_parts.contains(&"wgpu=error"));
    }

    /// 同日超体积应按分片上限轮转，跨日时自动切换日期并按保留天数与总容量淘汰历史主日志（不误删插件日志）。
    #[test]
    fn rotating_log_writer_rotates_by_size_and_date_and_enforces_caps() {
        let root = tempfile::tempdir().unwrap();
        let log_dir = root.path().join("logs");
        std::fs::create_dir(&log_dir).unwrap();

        let day1 = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        let day7 = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();

        // 预置第三方插件日志与过期主日志，验证只清理受管主日志。
        let plugin_log = log_dir.join("com.example.plugin.log");
        std::fs::write(&plugin_log, "plugin-stderr").unwrap();
        let expired_main = daily_log_path(&log_dir, "info", day1, None);
        std::fs::write(&expired_main, "expired-day1").unwrap();

        assert_eq!(
            parse_managed_log_date("info.2026-12-10.log", "info"),
            Some(day1)
        );
        assert_eq!(
            parse_managed_log_date("info.2026-12-10.2.log", "info"),
            Some(day1)
        );
        assert_eq!(
            parse_managed_log_date("com.example.plugin.log", "info"),
            None
        );
        assert_eq!(parse_managed_log_date("panic.log", "info"), None);

        // 单文件 16 字节、同日最多 3 份（活动 + .1 + .2）、保留 5 天、总容量上限 48 字节。
        let mut writer =
            RotatingLogWriter::new_at_date(log_dir.clone(), "info".into(), 16, 3, 5, 48, day7)
                .unwrap();

        // 过期主日志（6 天前 > 5 天）在初始化时被清理，插件日志必须保留。
        assert!(!expired_main.exists());
        assert!(plugin_log.exists());

        // 同日写入 4 个 16 字节块，触发 4 次分片轮转：同日最多保留 .1 / .2 两份归档。
        writer.write_all(b"shard-01-abcdef\n").unwrap();
        writer.write_all(b"shard-02-abcdef\n").unwrap();
        writer.write_all(b"shard-03-abcdef\n").unwrap();
        writer.write_all(b"live-day7\n").unwrap();
        writer.flush().unwrap();

        assert_eq!(
            std::fs::read_to_string(daily_log_path(&log_dir, "info", day7, None)).unwrap(),
            "live-day7\n"
        );
        assert_eq!(
            std::fs::read_to_string(daily_log_path(&log_dir, "info", day7, Some(1))).unwrap(),
            "shard-03-abcdef\n"
        );
        assert_eq!(
            std::fs::read_to_string(daily_log_path(&log_dir, "info", day7, Some(2))).unwrap(),
            "shard-02-abcdef\n"
        );
        assert!(!daily_log_path(&log_dir, "info", day7, Some(3)).exists());

        // 跨日切换到 day8，写入 20 字节以上触发总容量上限（48 字节）淘汰最旧历史分片。
        let day8 = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        writer.maybe_rollover_date(day8).unwrap();
        writer.write_all(b"day8-block-1234\n").unwrap(); // 16 字节 -> 轮转至 day8.1
        writer.write_all(b"day8-live\n").unwrap();
        writer.flush().unwrap();

        let total_main_bytes: u64 = std::fs::read_dir(&log_dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| parse_managed_log_date(n, "info"))
                    .is_some()
            })
            .map(|e| e.metadata().unwrap().len())
            .sum();
        assert!(
            total_main_bytes <= 48,
            "主日志总占用应受总容量上限约束，实际={total_main_bytes}"
        );
        assert!(plugin_log.exists(), "主日志容量清理不得误删第三方插件日志");
    }
}
