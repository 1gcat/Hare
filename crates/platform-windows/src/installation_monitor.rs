use crate::utils::pwstr_to_owned_and_free;
use async_trait::async_trait;
use dashmap::DashMap;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::installation_monitor::{
    InstallationCallback, InstallationEvent, InstallationEventKind, InstallationMonitor,
};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonStartMenu, FOLDERID_StartMenu, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};

/// 默认去抖时长（毫秒），与配置组件 `monitor_debounce_secs` 的默认值 5.0 对应。
const DEFAULT_DEBOUNCE_MS: u64 = 5000;

/// 回调注册信息（内部使用）。
struct CallbackRegistration {
    /// 回调函数
    pub callback: InstallationCallback,
}

/// Windows 平台安装监控器实现。
/// 使用 `notify` crate 监控指定目录的文件系统变化，
/// 通过 DashMap 管理多个回调，事件发生时依次调用。
///
/// 仅在 platform-windows crate 内使用，由 HostApi 装配时注入；
/// 事件在平台层做滑动窗口去抖（静默满去抖时长才分发合并事件），
/// 调用方（配置组件/宿主）通过 HostApi 的 update_* 方法下发参数。
pub struct WindowsInstallationMonitor {
    /// 文件系统监控器（由异步互斥锁保护，以串行化 `start_watching`/`stop_watching` 生命周期操作）
    watcher: tokio::sync::Mutex<Option<RecommendedWatcher>>,
    /// 是否正在监控
    is_watching: AtomicBool,
    /// 回调注册表
    callbacks: Arc<DashMap<String, CallbackRegistration>>,
    /// 当前监控路径列表（空列表表示使用平台默认开始菜单路径）
    watch_paths: Mutex<Vec<String>>,
    /// 事件去抖时长（毫秒）：事件静默满该时长后才分发回调。
    /// 使用 Arc<AtomicU64> 供事件线程无锁读取，仅在 update_debounce_secs 时写入。
    debounce_ms: Arc<AtomicU64>,
}

impl WindowsInstallationMonitor {
    /// 创建 WindowsInstallationMonitor 实例。
    pub fn new() -> Self {
        Self {
            watcher: tokio::sync::Mutex::new(None),
            is_watching: AtomicBool::new(false),
            callbacks: Arc::new(DashMap::new()),
            watch_paths: Mutex::new(Vec::new()),
            debounce_ms: Arc::new(AtomicU64::new(DEFAULT_DEBOUNCE_MS)),
        }
    }

    /// 将 notify::Event 转换为 InstallationEvent。
    fn convert_event(event: notify::Event) -> InstallationEvent {
        let kind = match event.kind {
            EventKind::Create(_) => InstallationEventKind::Created,
            EventKind::Modify(_) => InstallationEventKind::Modified,
            EventKind::Remove(_) => InstallationEventKind::Removed,
            _ => InstallationEventKind::Other,
        };
        InstallationEvent {
            changed_paths: event
                .paths
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
            kind,
        }
    }
}

/// 先快照回调列表并释放 `DashMap` 分片读锁，再逐个分发安装变更事件，防止回调内重入增删回调造成死锁。
/// 参数：`callbacks` - 回调注册表；`event` - 待分发的合并事件。
/// 返回：无。
fn dispatch_installation_event(
    callbacks: &DashMap<String, CallbackRegistration>,
    event: InstallationEvent,
) {
    let snapshot: Vec<InstallationCallback> = callbacks
        .iter()
        .map(|entry| Arc::clone(&entry.value().callback))
        .collect();
    for callback in snapshot {
        callback(event.clone());
    }
}

/// 平台默认监控路径：公共开始菜单 + 当前用户开始菜单（Windows 开始菜单）。
///
/// 优先使用 SHGetKnownFolderPath 解析（与 WindowsPathResolver 同一实现），
/// 全部失败时回退到环境变量拼接（老版做法），保证默认配置下监控可用。
fn default_watch_paths() -> Vec<String> {
    let mut paths = Vec::new();
    unsafe {
        for folder_id in [&FOLDERID_CommonStartMenu, &FOLDERID_StartMenu] {
            if let Ok(pwstr) = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None)
                && let Ok(s) = pwstr_to_owned_and_free(pwstr)
                && !s.is_empty()
            {
                paths.push(s);
            }
        }
    }
    if paths.is_empty() {
        // 兜底：环境变量拼接
        if let Ok(program_data) = std::env::var("ProgramData") {
            paths.push(format!(r"{}\Microsoft\Windows\Start Menu", program_data));
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            paths.push(format!(r"{}\Microsoft\Windows\Start Menu", appdata));
        }
    }
    paths
}

impl Default for WindowsInstallationMonitor {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl InstallationMonitor for WindowsInstallationMonitor {
    async fn start_watching(&self) -> Result<(), HostApiError> {
        let mut watcher_guard = self.watcher.lock().await;
        if watcher_guard.is_some() {
            info!("Installation monitor is already watching");
            return Ok(());
        }

        // 先复制配置的监控路径并在 await 前立即释放同步锁
        let configured_paths = self.watch_paths.lock().clone();
        let (notify_tx, notify_rx) = std::sync::mpsc::channel();

        let watcher = tokio::task::spawn_blocking(move || {
            let mut watcher = RecommendedWatcher::new(notify_tx, notify::Config::default())
                .map_err(|e| HostApiError::ExecutionFailed {
                    service: "installation_monitor".to_string(),
                    reason: format!("创建文件监控器失败: {:?}", e),
                })?;

            // 优先使用用户配置的路径，为空则回退到平台默认路径（开始菜单）
            let paths = if configured_paths.is_empty() {
                info!("未配置监控路径，使用平台默认路径（开始菜单）");
                default_watch_paths()
            } else {
                configured_paths
            };

            for path in &paths {
                let path_buf = PathBuf::from(path);
                if path_buf.exists() {
                    if let Err(e) = watcher.watch(&path_buf, RecursiveMode::Recursive) {
                        warn!("Failed to watch path {:?}: {:?}", path, e);
                    } else {
                        info!("Started watching path: {}", path);
                    }
                } else {
                    warn!("Watch path does not exist, skipping: {}", path);
                }
            }

            Ok::<RecommendedWatcher, HostApiError>(watcher)
        })
        .await
        .map_err(|e| HostApiError::ExecutionFailed {
            service: "installation_monitor".to_string(),
            reason: format!("启动文件监控器任务异常终止: {e}"),
        })??;

        // 启动事件处理线程：滑动窗口去抖。
        // 事件到达后进入去抖窗口，窗口内新事件重置计时并合并（保留最新事件）；
        // 静默满 debounce_ms 后仅分发一次合并事件，避免安装/卸载批处理触发多次刷新。
        let callbacks = Arc::clone(&self.callbacks);
        let debounce_ms = Arc::clone(&self.debounce_ms);
        thread::Builder::new()
            .name("hare-installation-monitor".to_string())
            .spawn(move || {
                let mut pending: Option<InstallationEvent> = None;
                let mut last_event_at: Option<Instant> = None;
                loop {
                    let debounce = Duration::from_millis(debounce_ms.load(Ordering::Acquire));
                    if pending.is_some() {
                        // 去抖窗口内：等待剩余静默时间或新事件（新事件重置计时）
                        let wait = match last_event_at {
                            Some(t) => debounce.saturating_sub(t.elapsed()),
                            None => debounce,
                        };
                        match notify_rx.recv_timeout(wait) {
                            Ok(Ok(event)) => {
                                pending = Some(WindowsInstallationMonitor::convert_event(event));
                                last_event_at = Some(Instant::now());
                            }
                            Ok(Err(e)) => {
                                error!("Watch error: {:?}", e);
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                // 静默满去抖时长：先快照回调释放 DashMap 锁，再分发合并事件
                                if let Some(event) = pending.take() {
                                    dispatch_installation_event(&callbacks, event);
                                    last_event_at = None;
                                }
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                // Channel 已关闭，退出线程
                                info!("Installation monitor channel closed, stopping...");
                                break;
                            }
                        }
                    } else {
                        match notify_rx.recv() {
                            Ok(Ok(event)) => {
                                // 收到首个事件：进入去抖窗口
                                pending = Some(WindowsInstallationMonitor::convert_event(event));
                                last_event_at = Some(Instant::now());
                            }
                            Ok(Err(e)) => {
                                error!("Watch error: {:?}", e);
                            }
                            Err(_) => {
                                // Channel 已关闭，退出线程
                                info!("Installation monitor channel closed, stopping...");
                                break;
                            }
                        }
                    }
                }
            })
            .map_err(|e| HostApiError::ExecutionFailed {
                service: "installation_monitor".to_string(),
                reason: format!("创建安装监控事件线程失败: {e}"),
            })?;

        *watcher_guard = Some(watcher);
        self.is_watching.store(true, Ordering::Release);
        Ok(())
    }

    async fn stop_watching(&self) -> Result<(), HostApiError> {
        let mut watcher_guard = self.watcher.lock().await;
        let Some(watcher) = watcher_guard.take() else {
            self.is_watching.store(false, Ordering::Release);
            return Ok(());
        };

        info!("Stopping installation monitor...");
        self.is_watching.store(false, Ordering::Release);
        // 丢弃 watcher 会关闭 channel 促使事件线程退出；在 blocking 线程释放避免阻塞异步 worker
        let _ = tokio::task::spawn_blocking(move || drop(watcher)).await;

        Ok(())
    }

    fn is_watching(&self) -> bool {
        self.is_watching.load(Ordering::Acquire)
    }

    fn register_callback(&self, id: &str, callback: InstallationCallback) {
        self.callbacks
            .insert(id.to_string(), CallbackRegistration { callback });
    }

    fn unregister_callback(&self, id: &str) {
        self.callbacks.remove(id);
    }

    fn update_watch_paths(&self, paths: Vec<String>) {
        *self.watch_paths.lock() = paths;
    }

    fn update_debounce_secs(&self, secs: f64) {
        // <=0 视为立即分发（不进入去抖窗口）；正常范围由配置组件校验（1-60 秒）
        let ms = if secs > 0.0 {
            (secs * 1000.0) as u64
        } else {
            0
        };
        self.debounce_ms.store(ms, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 在安装事件回调中重入注销自身不应触发 DashMap 分片锁死锁。
    #[test]
    fn dispatch_installation_event_allows_reentrant_unregister() {
        let callbacks = Arc::new(DashMap::<String, CallbackRegistration>::new());
        let fired = Arc::new(AtomicBool::new(false));
        let callbacks_clone = Arc::clone(&callbacks);
        let fired_clone = Arc::clone(&fired);

        callbacks.insert(
            "self".to_string(),
            CallbackRegistration {
                callback: Arc::new(move |_| {
                    callbacks_clone.remove("self");
                    fired_clone.store(true, Ordering::SeqCst);
                }),
            },
        );

        dispatch_installation_event(
            &callbacks,
            InstallationEvent {
                changed_paths: vec!["C:\\dummy".to_string()],
                kind: InstallationEventKind::Created,
            },
        );
        assert!(fired.load(Ordering::SeqCst));
        assert!(callbacks.is_empty());
    }

    /// 启停监控器应串行执行并保持 `is_watching` 状态与底层 watcher 一致。
    #[tokio::test]
    async fn start_and_stop_watching_keeps_state_consistent() {
        let dir = tempfile::tempdir().expect("创建临时监控目录失败");
        let monitor = WindowsInstallationMonitor::new();
        monitor.update_watch_paths(vec![dir.path().to_string_lossy().into_owned()]);

        assert!(!monitor.is_watching());
        monitor.start_watching().await.expect("首次启动监控应成功");
        assert!(monitor.is_watching());

        // 幂等重复启动
        monitor
            .start_watching()
            .await
            .expect("重复启动监控应幂等成功");
        assert!(monitor.is_watching());

        monitor.stop_watching().await.expect("停止监控应成功");
        assert!(!monitor.is_watching());

        // 幂等重复停止
        monitor
            .stop_watching()
            .await
            .expect("重复停止监控应幂等成功");
        assert!(!monitor.is_watching());
    }
}
