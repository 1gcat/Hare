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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use tracing::{info, warn};

/// 监控 XDG applications 目录变化。
pub struct LinuxInstallationMonitor {
    watching: AtomicBool,
    callbacks: Arc<DashMap<String, InstallationCallback>>,
    watch_paths: Mutex<Vec<String>>,
    debounce_secs: Mutex<f64>,
    stop_tx: Mutex<Option<mpsc::Sender<()>>>,
}

impl LinuxInstallationMonitor {
    pub fn new() -> Self {
        let mut defaults = Vec::new();
        if let Some(data) = dirs::data_dir() {
            defaults.push(data.join("applications").to_string_lossy().into_owned());
        }
        defaults.push("/usr/share/applications".into());
        defaults.push("/usr/local/share/applications".into());
        Self {
            watching: AtomicBool::new(false),
            callbacks: Arc::new(DashMap::new()),
            watch_paths: Mutex::new(defaults),
            debounce_secs: Mutex::new(1.0),
            stop_tx: Mutex::new(None),
        }
    }
}

impl Default for LinuxInstallationMonitor {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl InstallationMonitor for LinuxInstallationMonitor {
    async fn start_watching(&self) -> Result<(), HostApiError> {
        if self.watching.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let (stop_tx, stop_rx) = mpsc::channel();
        *self.stop_tx.lock() = Some(stop_tx);

        let paths = self.watch_paths.lock().clone();
        let callbacks = Arc::clone(&self.callbacks);
        let debounce = (*self.debounce_secs.lock()).max(0.1);

        std::thread::Builder::new()
            .name("hare-install-monitor".into())
            .spawn(move || {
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
                    if pb.exists() {
                        if let Err(e) = watcher.watch(&pb, RecursiveMode::Recursive) {
                            warn!("监控 {p} 失败: {e}");
                        }
                    }
                }
                info!("Linux 安装监控已启动");
                loop {
                    if stop_rx.try_recv().is_ok() {
                        break;
                    }
                    match rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(Ok(event)) => {
                            use notify::EventKind;
                            let mut paths: Vec<String> = event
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
                            let deadline =
                                std::time::Instant::now() + Duration::from_secs_f64(debounce);
                            while std::time::Instant::now() < deadline {
                                if let Ok(Ok(more)) = rx.recv_timeout(Duration::from_millis(50)) {
                                    for p in more.paths {
                                        paths.push(p.to_string_lossy().into_owned());
                                    }
                                }
                            }
                            paths.sort();
                            paths.dedup();
                            if paths.is_empty() {
                                continue;
                            }
                            for entry in callbacks.iter() {
                                (entry.value())(InstallationEvent {
                                    changed_paths: paths.clone(),
                                    kind,
                                });
                            }
                        }
                        Ok(Err(e)) => warn!("监控事件错误: {e}"),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|e| HostApiError::ExecutionFailed {
                service: "installation_monitor".into(),
                reason: e.to_string(),
            })?;
        Ok(())
    }

    async fn stop_watching(&self) -> Result<(), HostApiError> {
        self.watching.store(false, Ordering::SeqCst);
        if let Some(tx) = self.stop_tx.lock().take() {
            let _ = tx.send(());
        }
        Ok(())
    }

    fn is_watching(&self) -> bool {
        self.watching.load(Ordering::Relaxed)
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
        *self.debounce_secs.lock() = secs;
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
}
