use async_trait::async_trait;
use dashmap::DashMap;
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::installation_monitor::types::{
    InstallationEvent, InstallationEventKind,
};
use hare_plugin_api::services::installation_monitor::{InstallationCallback, InstallationMonitor};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{info, warn};

/// 防抖时长下限（毫秒）。
const MIN_DEBOUNCE_MS: u64 = 100;
/// 防抖时长上限（毫秒），拦截异常大值防止聚合循环长期挂起。
const MAX_DEBOUNCE_MS: u64 = 60_000;
/// 默认防抖时长（毫秒）。
const DEFAULT_DEBOUNCE_MS: u64 = 1_000;

/// 后台文件监控线程与停止信号句柄。
///
/// 仅限本文件 (`installation_monitor.rs`) 内使用，由 `LinuxInstallationMonitor::worker`
/// 在单一互斥锁下持有，确保停止与 `Drop` 时可干净回收线程与 `inotify` 资源。
struct MonitorWorker {
    /// 向后台线程发送停止信号的通道发送端。
    stop_tx: mpsc::Sender<()>,
    /// 后台监控线程句柄。
    handle: JoinHandle<()>,
}

/// 监控线程退出时的 RAII 守卫，确保正常结束、初始化失败或 panic 时复位 `watching` 状态。
///
/// 仅限本文件 (`installation_monitor.rs`) 内使用；通过代际号避免旧线程退出覆盖新启动线程的状态。
struct WatchingGuard {
    /// 与 `LinuxInstallationMonitor` 共享的运行态标志。
    watching: Arc<AtomicBool>,
    /// 与 `LinuxInstallationMonitor` 共享的启动代际计数器。
    generation: Arc<AtomicU64>,
    /// 当前线程所属的启动代际号。
    my_generation: u64,
}

impl Drop for WatchingGuard {
    fn drop(&mut self) {
        if self.generation.load(Ordering::SeqCst) == self.my_generation {
            self.watching.store(false, Ordering::SeqCst);
        }
    }
}

/// 将秒级防抖配置安全换算为毫秒并钳制到有效区间，防御 `NaN`、无穷大与负值。
/// 参数：`secs` - 调用方传入的防抖秒数。
/// 返回：落在 `[MIN_DEBOUNCE_MS, MAX_DEBOUNCE_MS]` 内的毫秒值；非有限值回退默认时长。
fn secs_to_debounce_ms(secs: f64) -> u64 {
    if !secs.is_finite() {
        return DEFAULT_DEBOUNCE_MS;
    }
    if secs <= 0.0 {
        return MIN_DEBOUNCE_MS;
    }
    let ms = (secs * 1_000.0).round();
    if ms >= MAX_DEBOUNCE_MS as f64 {
        MAX_DEBOUNCE_MS
    } else {
        (ms as u64).clamp(MIN_DEBOUNCE_MS, MAX_DEBOUNCE_MS)
    }
}

/// 快照复制当前已注册回调并在释放 `DashMap` 读锁后逐一派发事件。
/// 参数：`callbacks` - 共享回调映射表；`event` - 待派发的安装监控事件。
/// 返回：无。
fn dispatch_installation_event(
    callbacks: &DashMap<String, InstallationCallback>,
    event: InstallationEvent,
) {
    let snapshot: Vec<InstallationCallback> = callbacks
        .iter()
        .map(|entry| Arc::clone(entry.value()))
        .collect();
    for cb in snapshot {
        cb(event.clone());
    }
}

/// 监控 XDG applications 目录变化。
///
/// 由 `linux_platform_services()` 装配并经 `PlatformServices` 暴露，
/// 用于感知 `.desktop` 文件增删改并通知上层刷新应用索引。
pub struct LinuxInstallationMonitor {
    /// 后台监控线程是否处于运行态，由 `WatchingGuard` 在线程退出时自动复位。
    watching: Arc<AtomicBool>,
    /// 启动/停止代际计数器，防止旧监控线程退出时覆盖新会话的 `watching` 标志。
    generation: Arc<AtomicU64>,
    /// 已注册的安装变化回调表，键为回调 ID。
    callbacks: Arc<DashMap<String, InstallationCallback>>,
    /// 待监控的目录列表，互斥保护以支持运行时更新。
    watch_paths: Mutex<Vec<String>>,
    /// 实时防抖时长（单位：毫秒），由后台线程每次聚合事件时动态读取。
    debounce_ms: Arc<AtomicU64>,
    /// 当前活跃的后台监控线程句柄，单锁保护避免启停竞态与资源泄漏。
    worker: Mutex<Option<MonitorWorker>>,
}

impl LinuxInstallationMonitor {
    /// 构造 Linux 安装监控器，默认监视用户与系统 XDG `applications` 目录。
    /// 参数：无。
    /// 返回：`LinuxInstallationMonitor`。
    pub fn new() -> Self {
        let mut defaults = Vec::new();
        if let Some(data) = dirs::data_dir() {
            defaults.push(data.join("applications").to_string_lossy().into_owned());
        }
        defaults.push("/usr/share/applications".into());
        defaults.push("/usr/local/share/applications".into());
        Self {
            watching: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            callbacks: Arc::new(DashMap::new()),
            watch_paths: Mutex::new(defaults),
            debounce_ms: Arc::new(AtomicU64::new(DEFAULT_DEBOUNCE_MS)),
            worker: Mutex::new(None),
        }
    }
}

impl Default for LinuxInstallationMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for LinuxInstallationMonitor {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.watching.store(false, Ordering::SeqCst);
        if let Some(worker) = self.worker.get_mut().take() {
            let _ = worker.stop_tx.send(());
            drop(worker.stop_tx);
            if worker.handle.thread().id() != std::thread::current().id() {
                let _ = worker.handle.join();
            }
        }
    }
}

#[async_trait]
impl InstallationMonitor for LinuxInstallationMonitor {
    async fn start_watching(&self) -> Result<(), HostApiError> {
        let mut worker_slot = self.worker.lock();
        if worker_slot.as_ref().is_some_and(|w| w.handle.is_finished())
            && let Some(finished) = worker_slot.take()
        {
            let _ = finished.handle.join();
        }
        if worker_slot.is_some() && self.watching.load(Ordering::SeqCst) {
            return Ok(());
        }

        let my_generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.watching.store(true, Ordering::SeqCst);

        let (stop_tx, stop_rx) = mpsc::channel();
        let paths = self.watch_paths.lock().clone();
        let callbacks = Arc::clone(&self.callbacks);
        let debounce_ms = Arc::clone(&self.debounce_ms);
        let watching = Arc::clone(&self.watching);
        let generation = Arc::clone(&self.generation);

        let handle = match std::thread::Builder::new()
            .name("hare-install-monitor".into())
            .spawn(move || {
                let _guard = WatchingGuard {
                    watching,
                    generation,
                    my_generation,
                };
                let (tx, rx) = mpsc::channel();
                let mut watcher = match RecommendedWatcher::new(
                    move |res| {
                        let _ = tx.send(res);
                    },
                    notify::Config::default(),
                ) {
                    Ok(w) => w,
                    Err(e) => {
                        warn!("创建文件监控失败: {e}");
                        return;
                    }
                };
                for p in &paths {
                    let pb = PathBuf::from(p);
                    if pb.exists()
                        && let Err(e) = watcher.watch(&pb, RecursiveMode::Recursive)
                    {
                        warn!("监控 {p} 失败: {e}");
                    }
                }
                info!("Linux 安装监控已启动");
                loop {
                    match stop_rx.try_recv() {
                        Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
                        Err(mpsc::TryRecvError::Empty) => {}
                    }
                    match rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(Ok(event)) => {
                            use notify::EventKind;
                            let mut changed_paths: Vec<String> = event
                                .paths
                                .iter()
                                .map(|p| p.to_string_lossy().into_owned())
                                .collect();
                            let kind = match event.kind {
                                EventKind::Create(_) => InstallationEventKind::Created,
                                EventKind::Remove(_) => InstallationEventKind::Removed,
                                EventKind::Modify(_) => InstallationEventKind::Modified,
                                _ => {
                                    // Access/Other：忽略，避免空路径刷屏
                                    continue;
                                }
                            };
                            let debounce =
                                Duration::from_millis(debounce_ms.load(Ordering::Relaxed));
                            let deadline = std::time::Instant::now() + debounce;
                            let mut stopped = false;
                            while std::time::Instant::now() < deadline {
                                match stop_rx.try_recv() {
                                    Ok(()) | Err(mpsc::TryRecvError::Disconnected) => {
                                        stopped = true;
                                        break;
                                    }
                                    Err(mpsc::TryRecvError::Empty) => {}
                                }
                                let remaining =
                                    deadline.saturating_duration_since(std::time::Instant::now());
                                let wait = remaining.min(Duration::from_millis(50));
                                if wait.is_zero() {
                                    break;
                                }
                                if let Ok(Ok(more)) = rx.recv_timeout(wait) {
                                    for p in more.paths {
                                        changed_paths.push(p.to_string_lossy().into_owned());
                                    }
                                }
                            }
                            if stopped {
                                break;
                            }
                            changed_paths.sort();
                            changed_paths.dedup();
                            if changed_paths.is_empty() {
                                continue;
                            }
                            dispatch_installation_event(
                                &callbacks,
                                InstallationEvent {
                                    changed_paths,
                                    kind,
                                },
                            );
                        }
                        Ok(Err(e)) => warn!("监控事件错误: {e}"),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }) {
            Ok(h) => h,
            Err(e) => {
                self.watching.store(false, Ordering::SeqCst);
                return Err(HostApiError::ExecutionFailed {
                    service: "installation_monitor".into(),
                    reason: e.to_string(),
                });
            }
        };

        *worker_slot = Some(MonitorWorker { stop_tx, handle });
        Ok(())
    }

    async fn stop_watching(&self) -> Result<(), HostApiError> {
        let worker = {
            let mut worker_slot = self.worker.lock();
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.watching.store(false, Ordering::SeqCst);
            worker_slot.take()
        };
        if let Some(worker) = worker {
            let _ = worker.stop_tx.send(());
            drop(worker.stop_tx);
            if worker.handle.thread().id() != std::thread::current().id() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = worker.handle.join();
                })
                .await;
            }
        }
        Ok(())
    }

    fn is_watching(&self) -> bool {
        self.watching.load(Ordering::Acquire)
    }

    fn register_callback(&self, id: &str, callback: InstallationCallback) {
        self.callbacks.insert(id.to_string(), callback);
    }

    fn unregister_callback(&self, id: &str) {
        self.callbacks.remove(id);
    }

    fn update_watch_paths(&self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        *self.watch_paths.lock() = paths;
    }

    fn update_debounce_secs(&self, secs: f64) {
        self.debounce_ms
            .store(secs_to_debounce_ms(secs), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 契约：`callbacks` 必须经 `Arc<DashMap>` 共享，后台线程克隆后新增的回调须立即可见。
    #[test]
    fn callback_registered_after_start_is_visible_to_shared_map() {
        let monitor = LinuxInstallationMonitor::new();
        let shared_view: Arc<DashMap<String, InstallationCallback>> =
            Arc::clone(&monitor.callbacks);
        assert!(shared_view.is_empty());

        let cb: InstallationCallback = Arc::new(|_event| {});
        monitor.register_callback("late-plugin", cb);

        assert!(
            shared_view.contains_key("late-plugin"),
            "register_callback after cloning callbacks must be visible to the shared map"
        );

        monitor.unregister_callback("late-plugin");
        assert!(!shared_view.contains_key("late-plugin"));
    }

    #[test]
    fn secs_to_debounce_ms_clamps_invalid_and_extreme_values() {
        assert_eq!(secs_to_debounce_ms(f64::NAN), DEFAULT_DEBOUNCE_MS);
        assert_eq!(secs_to_debounce_ms(f64::INFINITY), DEFAULT_DEBOUNCE_MS);
        assert_eq!(secs_to_debounce_ms(f64::NEG_INFINITY), DEFAULT_DEBOUNCE_MS);
        assert_eq!(secs_to_debounce_ms(-2.0), MIN_DEBOUNCE_MS);
        assert_eq!(secs_to_debounce_ms(0.0), MIN_DEBOUNCE_MS);
        assert_eq!(secs_to_debounce_ms(0.05), MIN_DEBOUNCE_MS);
        assert_eq!(secs_to_debounce_ms(1.5), 1_500);
        assert_eq!(secs_to_debounce_ms(999_999.0), MAX_DEBOUNCE_MS);
    }

    #[test]
    fn update_debounce_secs_updates_shared_atomic_live() {
        let monitor = LinuxInstallationMonitor::new();
        let shared_debounce = Arc::clone(&monitor.debounce_ms);
        assert_eq!(shared_debounce.load(Ordering::Relaxed), DEFAULT_DEBOUNCE_MS);

        monitor.update_debounce_secs(2.5);
        assert_eq!(shared_debounce.load(Ordering::Relaxed), 2_500);
    }

    #[test]
    fn dispatch_installation_event_allows_reentrant_unregister() {
        let callbacks: Arc<DashMap<String, InstallationCallback>> = Arc::new(DashMap::new());
        let map_ref = Arc::clone(&callbacks);
        let invoked = Arc::new(AtomicBool::new(false));
        let invoked_clone = Arc::clone(&invoked);

        callbacks.insert(
            "self-removing".to_string(),
            Arc::new(move |_event| {
                map_ref.remove("self-removing");
                invoked_clone.store(true, Ordering::SeqCst);
            }),
        );

        dispatch_installation_event(
            &callbacks,
            InstallationEvent {
                changed_paths: vec!["/usr/share/applications/demo.desktop".into()],
                kind: InstallationEventKind::Created,
            },
        );

        assert!(invoked.load(Ordering::SeqCst));
        assert!(callbacks.is_empty());
    }
}
