use dashmap::DashMap;
use hare_plugin_api::services::focus_monitor::{FocusCallback, FocusMonitor};

/// Linux 焦点监控：GPUI 激活观察者已承担主路径；本实现仅保存回调表。
pub struct LinuxFocusMonitor {
    callbacks: DashMap<String, FocusCallback>,
}

impl LinuxFocusMonitor {
    pub fn new(_main_window_handle: isize) -> Self {
        Self {
            callbacks: DashMap::new(),
        }
    }
}

impl FocusMonitor for LinuxFocusMonitor {
    fn register_callback(&self, id: &str, callback: FocusCallback) {
        self.callbacks.insert(id.to_string(), callback);
    }

    fn unregister_callback(&self, id: &str) {
        self.callbacks.remove(id);
    }
}
