use async_trait::async_trait;
use dashmap::DashMap;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::hotkey::{
    CallbackRegistration, Hotkey, HotkeyCallback, HotkeyEvent, HotkeyEventFilter, HotkeyManager,
};
use once_cell::sync::Lazy;
use parking_lot::{Mutex, RwLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// 双击 Ctrl 判定窗口：两次 Ctrl 按下需落在此间隔内。
const DOUBLE_CTRL_WINDOW: Duration = Duration::from_millis(400);
/// XQueryKeymap 轮询间隔。
const KEYMAP_POLL: Duration = Duration::from_millis(15);

static HOTKEY_ID_MAP: Lazy<Mutex<Vec<(u32, Hotkey)>>> = Lazy::new(|| Mutex::new(Vec::new()));
static EVENT_CALLBACK: Lazy<RwLock<Option<HotkeyCallback>>> = Lazy::new(|| RwLock::new(None));
static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Linux 全局快捷键管理器（global-hotkey / X11）。
/// 双击 Ctrl：在 X11 会话下用 XQueryKeymap 轮询 Control 修饰键状态；纯 Wayland 降级。
pub struct LinuxHotkeyManager {
    manager: Mutex<Option<GlobalHotKeyManager>>,
    double_ctrl_enabled: AtomicBool,
    is_listening: AtomicBool,
    registered: Mutex<Vec<Hotkey>>,
    callbacks: Arc<DashMap<String, CallbackRegistration>>,
    double_ctrl_stop: Mutex<Option<Arc<AtomicBool>>>,
    double_ctrl_join: Mutex<Option<JoinHandle<()>>>,
}

fn parse_key_code(key: &str) -> Option<Code> {
    let mut chars = key.chars();
    let normalized = match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => format!("Key{}", c.to_ascii_uppercase()),
        (Some(c), None) if c.is_ascii_digit() => format!("Digit{c}"),
        _ => key.to_string(),
    };
    normalized.parse::<Code>().ok()
}

fn validate_global_hotkey(hotkey: &Hotkey) -> Result<(), HostApiError> {
    if !(hotkey.ctrl || hotkey.alt || hotkey.shift || hotkey.meta) {
        return Err(HostApiError::ExecutionFailed {
            service: "hotkey".to_string(),
            reason: "全局快捷键必须包含至少一个修饰键（Ctrl/Alt/Shift/Super）".to_string(),
        });
    }
    convert_hotkey(hotkey).map(|_| ())
}

fn convert_hotkey(hotkey: &Hotkey) -> Result<HotKey, HostApiError> {
    let Some(code) = parse_key_code(&hotkey.key) else {
        return Err(HostApiError::ExecutionFailed {
            service: "hotkey".to_string(),
            reason: format!("无效的按键: {}", hotkey.key),
        });
    };
    let mut mods = Modifiers::empty();
    if hotkey.ctrl {
        mods |= Modifiers::CONTROL;
    }
    if hotkey.alt {
        mods |= Modifiers::ALT;
    }
    if hotkey.shift {
        mods |= Modifiers::SHIFT;
    }
    if hotkey.meta {
        mods |= Modifiers::META;
    }
    let modifiers = (!mods.is_empty()).then_some(mods);
    Ok(HotKey::new(modifiers, code))
}

fn refresh_id_map(registered: &[Hotkey]) {
    let mut map = HOTKEY_ID_MAP.lock();
    map.clear();
    for hk in registered {
        if let Ok(g) = convert_hotkey(hk) {
            map.push((g.id(), hk.clone()));
        }
    }
}

fn ensure_handler() {
    if HANDLER_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        if event.state != HotKeyState::Pressed {
            return;
        }
        let hotkey = HOTKEY_ID_MAP
            .lock()
            .iter()
            .find(|(id, _)| *id == event.id)
            .map(|(_, hk)| hk.clone());
        if let Some(hotkey) = hotkey {
            if let Some(cb) = EVENT_CALLBACK.read().as_ref() {
                cb(HotkeyEvent::GlobalHotkey(hotkey));
            }
        }
    }));
}

/// 从 X11 修饰键映射取出 Control 对应的 keycode 列表。
fn control_keycodes(conn: &RustConnection) -> Result<Vec<u8>, String> {
    let reply = conn
        .get_modifier_mapping()
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    let per = reply.keycodes_per_modifier() as usize;
    // X11 ControlMapIndex == 2
    const CONTROL_MAP_INDEX: usize = 2;
    let start = CONTROL_MAP_INDEX * per;
    let end = start + per;
    if end > reply.keycodes.len() {
        return Err("修饰键映射长度异常".into());
    }
    Ok(reply.keycodes[start..end]
        .iter()
        .copied()
        .filter(|&kc| kc != 0)
        .collect())
}

fn keycode_down(keymap: &[u8], keycode: u8) -> bool {
    let byte = (keycode / 8) as usize;
    let bit = keycode % 8;
    keymap
        .get(byte)
        .map(|b| b & (1 << bit) != 0)
        .unwrap_or(false)
}

fn any_control_down(keymap: &[u8], control_codes: &[u8]) -> bool {
    control_codes.iter().any(|&kc| keycode_down(keymap, kc))
}

impl Default for LinuxHotkeyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxHotkeyManager {
    pub fn new() -> Self {
        ensure_handler();
        let manager = match GlobalHotKeyManager::new() {
            Ok(m) => Some(m),
            Err(e) => {
                warn!(
                    "初始化 GlobalHotKeyManager 失败（global-hotkey 仅支持 X11；纯 Wayland 无 DISPLAY 时全局热键不可用）: {e}"
                );
                None
            }
        };
        Self {
            manager: Mutex::new(manager),
            double_ctrl_enabled: AtomicBool::new(false),
            is_listening: AtomicBool::new(false),
            registered: Mutex::new(Vec::new()),
            callbacks: Arc::new(DashMap::new()),
            double_ctrl_stop: Mutex::new(None),
            double_ctrl_join: Mutex::new(None),
        }
    }

    fn start_double_ctrl_listener(&self) {
        if !self.double_ctrl_enabled.load(Ordering::Relaxed)
            || !self.is_listening.load(Ordering::Relaxed)
        {
            return;
        }
        {
            let join = self.double_ctrl_join.lock();
            if join.is_some() {
                return;
            }
        }

        // 纯 Wayland 且无 X11 DISPLAY 时无法轮询键位
        if std::env::var_os("DISPLAY").is_none() {
            warn!(
                "双击 Ctrl：当前无 X11 DISPLAY。纯 Wayland 禁止普通客户端全局听键；XDG GlobalShortcuts / libei 亦不覆盖双击修饰键，设置已保存但不产生事件"
            );
            return;
        }

        let stop = Arc::new(AtomicBool::new(false));
        *self.double_ctrl_stop.lock() = Some(stop.clone());
        let handle = thread::Builder::new()
            .name("hare-double-ctrl".into())
            .spawn(move || {
                let (conn, _) = match RustConnection::connect(None) {
                    Ok(c) => c,
                    Err(e) => {
                        warn!("双击 Ctrl：连接 X11 失败: {e}");
                        return;
                    }
                };
                let control_codes = match control_keycodes(&conn) {
                    Ok(codes) if !codes.is_empty() => codes,
                    Ok(_) => {
                        warn!("双击 Ctrl：未找到 Control 键码");
                        return;
                    }
                    Err(e) => {
                        warn!("双击 Ctrl：读取修饰键映射失败: {e}");
                        return;
                    }
                };

                let mut last_down = false;
                let mut press_count = 0u8;
                let mut last_press = Instant::now();
                let mut last_was_release = false;

                info!("双击 Ctrl 监听已启动（X11 XQueryKeymap）");
                while !stop.load(Ordering::Relaxed) {
                    let keymap = match conn.query_keymap() {
                        Ok(cookie) => match cookie.reply() {
                            Ok(reply) => reply.keys,
                            Err(e) => {
                                warn!("双击 Ctrl：QueryKeymap reply 失败: {e}");
                                break;
                            }
                        },
                        Err(e) => {
                            warn!("双击 Ctrl：QueryKeymap 失败: {e}");
                            break;
                        }
                    };

                    let down = any_control_down(&keymap, &control_codes);
                    if down && !last_down {
                        let now = Instant::now();
                        if now.duration_since(last_press) < DOUBLE_CTRL_WINDOW {
                            if press_count == 1 && last_was_release {
                                press_count = 2;
                            } else {
                                press_count = 1;
                            }
                        } else {
                            press_count = 1;
                        }
                        last_press = now;
                        last_was_release = false;
                        if press_count == 2 {
                            press_count = 0;
                            if let Some(callback) = EVENT_CALLBACK.read().as_ref() {
                                callback(HotkeyEvent::DoubleCtrl);
                            }
                        }
                    } else if !down && last_down {
                        last_was_release = true;
                    }
                    last_down = down;
                    thread::sleep(KEYMAP_POLL);
                }
            })
            .ok();

        match handle {
            Some(h) => *self.double_ctrl_join.lock() = Some(h),
            None => {
                warn!("双击 Ctrl：无法启动监听线程");
                *self.double_ctrl_stop.lock() = None;
            }
        }
    }

    fn stop_double_ctrl_listener(&self) {
        if let Some(stop) = self.double_ctrl_stop.lock().take() {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(join) = self.double_ctrl_join.lock().take() {
            let _ = join.join();
            info!("双击 Ctrl 监听已停止");
        }
    }
}

impl Drop for LinuxHotkeyManager {
    fn drop(&mut self) {
        self.stop_double_ctrl_listener();
    }
}

#[async_trait]
impl HotkeyManager for LinuxHotkeyManager {
    async fn validate_hotkey(&self, hotkey: &Hotkey) -> Result<(), HostApiError> {
        validate_global_hotkey(hotkey)
    }

    async fn register_hotkey(&self, hotkey: &Hotkey) -> Result<(), HostApiError> {
        let global = convert_hotkey(hotkey)?;
        let mut guard = self.manager.lock();
        let Some(manager) = guard.as_mut() else {
            return Err(HostApiError::ExecutionFailed {
                service: "hotkey".into(),
                reason: "全局热键管理器未初始化（检查 DISPLAY）".into(),
            });
        };
        manager.register(global).map_err(|e| {
            let reason = e.to_string();
            let reason = if reason.to_ascii_lowercase().contains("already registered")
                || reason.contains("already")
            {
                format!(
                    "快捷键已被其他程序占用，请换一组：{}（原始错误：{reason}）",
                    format_hotkey_label(hotkey)
                )
            } else {
                reason
            };
            HostApiError::ExecutionFailed {
                service: "hotkey".into(),
                reason,
            }
        })?;
        {
            let mut registered = self.registered.lock();
            registered.push(hotkey.clone());
            refresh_id_map(&registered);
        }
        Ok(())
    }

    async fn unregister_hotkey(&self, hotkey: &Hotkey) -> Result<(), HostApiError> {
        let global = convert_hotkey(hotkey)?;
        if let Some(manager) = self.manager.lock().as_mut() {
            let _ = manager.unregister(global);
        }
        let mut registered = self.registered.lock();
        registered.retain(|h| h != hotkey);
        refresh_id_map(&registered);
        Ok(())
    }

    async fn unregister_all(&self) -> Result<(), HostApiError> {
        let hotkeys: Vec<HotKey> = self
            .registered
            .lock()
            .iter()
            .filter_map(|h| convert_hotkey(h).ok())
            .collect();
        if let Some(manager) = self.manager.lock().as_mut() {
            let _ = manager.unregister_all(&hotkeys);
        }
        self.registered.lock().clear();
        refresh_id_map(&[]);
        Ok(())
    }

    async fn replace_all_hotkeys(&self, hotkeys: &[Hotkey]) -> Result<(), HostApiError> {
        let previous = self.registered.lock().clone();
        self.unregister_all().await?;
        for hotkey in hotkeys {
            if let Err(e) = self.register_hotkey(hotkey).await {
                let _ = self.unregister_all().await;
                for old in &previous {
                    let _ = self.register_hotkey(old).await;
                }
                return Err(e);
            }
        }
        Ok(())
    }

    async fn set_double_ctrl_enabled(&self, enabled: bool) -> Result<(), HostApiError> {
        self.double_ctrl_enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            self.start_double_ctrl_listener();
        } else {
            self.stop_double_ctrl_listener();
        }
        Ok(())
    }

    async fn start_listening(&self) -> Result<(), HostApiError> {
        self.is_listening.store(true, Ordering::Relaxed);
        let callbacks = self.callbacks.clone();
        let dispatcher: HotkeyCallback = Arc::new(move |event| {
            for entry in callbacks.iter() {
                let reg = entry.value();
                let matched = match (&reg.filter, &event) {
                    (HotkeyEventFilter::All, _) => true,
                    (HotkeyEventFilter::DoubleCtrl, HotkeyEvent::DoubleCtrl) => true,
                    (HotkeyEventFilter::GlobalHotkey(filter_hk), HotkeyEvent::GlobalHotkey(hk)) => {
                        *filter_hk == *hk
                    }
                    _ => false,
                };
                if matched {
                    (reg.callback)(event.clone());
                }
            }
        });
        *EVENT_CALLBACK.write() = Some(dispatcher);
        refresh_id_map(&self.registered.lock());
        self.start_double_ctrl_listener();
        info!("Linux 按键监听已启动");
        Ok(())
    }

    async fn stop_listening(&self) -> Result<(), HostApiError> {
        self.is_listening.store(false, Ordering::Relaxed);
        *EVENT_CALLBACK.write() = None;
        self.stop_double_ctrl_listener();
        Ok(())
    }

    fn is_listening(&self) -> bool {
        self.is_listening.load(Ordering::Relaxed)
    }

    fn register_callback(&self, id: &str, filter: HotkeyEventFilter, callback: HotkeyCallback) {
        self.callbacks.insert(
            id.to_string(),
            CallbackRegistration {
                id: id.to_string(),
                filter,
                callback,
            },
        );
    }

    fn unregister_callback(&self, id: &str) {
        self.callbacks.remove(id);
    }
}

fn format_hotkey_label(hotkey: &Hotkey) -> String {
    let mut parts = Vec::new();
    if hotkey.ctrl {
        parts.push("Ctrl");
    }
    if hotkey.alt {
        parts.push("Alt");
    }
    if hotkey.shift {
        parts.push("Shift");
    }
    if hotkey.meta {
        parts.push("Super");
    }
    parts.push(hotkey.key.as_str());
    parts.join("+")
}
