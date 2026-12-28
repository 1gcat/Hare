use async_trait::async_trait;
use dashmap::DashMap;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::hotkey::{
    CallbackRegistration, Hotkey, HotkeyCallback, HotkeyEvent, HotkeyEventFilter, HotkeyManager,
};
use parking_lot::{Mutex, RwLock};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// 双击 Ctrl 判定窗口：两次 Ctrl 按下需落在此间隔内。
const DOUBLE_CTRL_WINDOW: Duration = Duration::from_millis(400);
/// XQueryKeymap 轮询间隔。
const KEYMAP_POLL: Duration = Duration::from_millis(15);

static HOTKEY_ID_MAP: Mutex<Vec<(u32, Hotkey)>> = Mutex::new(Vec::new());
static EVENT_CALLBACK: RwLock<Option<HotkeyCallback>> = RwLock::new(None);
static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// 双击 Ctrl 后台监听线程句柄。
///
/// 仅限本文件 (`hotkey.rs`) 内使用，由 `LinuxHotkeyManager::double_ctrl_thread`
/// 在单一互斥锁下持有，确保启停操作原子化并避免线程泄漏。
struct DoubleCtrlThread {
    /// 通知后台轮询线程退出的停止标志（`Release`/`Acquire` 同步）。
    stop: Arc<AtomicBool>,
    /// 后台轮询线程句柄，停止或重启时用于安全回收线程。
    handle: JoinHandle<()>,
}

/// 双击 Ctrl 键位状态机。
///
/// 仅限本文件 (`hotkey.rs`) 内使用，负责从 `XQueryKeymap` 轮询快照中识别纯粹的
/// 双击 Control 动作，并在检测到任意非 Control 键按下时立即复位，防止 `Ctrl+C` -> `Ctrl+V` 误触。
struct DoubleCtrlDetector {
    /// 上一次采样时 Control 修饰键是否处于按下状态。
    last_down: bool,
    /// 当前窗口内已累计的有效 Control 按下次数（取值 `0..=2`）。
    press_count: u8,
    /// 上一次有效 Control 按下的时间戳；`None` 表示尚未记录。
    last_press: Option<Instant>,
    /// 第一次有效 Control 按下后是否已经经历过完整释放。
    last_was_release: bool,
}

impl DoubleCtrlDetector {
    /// 创建初始空闲状态的双击 Ctrl 检测器。
    /// 参数：无。
    /// 返回：`DoubleCtrlDetector`。
    fn new() -> Self {
        Self {
            last_down: false,
            press_count: 0,
            last_press: None,
            last_was_release: false,
        }
    }

    /// 消费一帧 X11 键位图并推进双击 Ctrl 判定状态机。
    /// 参数：`keymap` - 32 字节 X11 键位图；`control_codes` - Control 键码列表；`now` - 当前采样时刻。
    /// 返回：本次采样命中完整双击 Ctrl 时返回 `true`，否则返回 `false`。
    fn update(&mut self, keymap: &[u8], control_codes: &[u8], now: Instant) -> bool {
        let down = any_control_down(keymap, control_codes);
        if any_non_control_down(keymap, control_codes) {
            self.press_count = 0;
            self.last_was_release = false;
            self.last_down = down;
            return false;
        }

        let mut triggered = false;
        if down && !self.last_down {
            self.press_count = if self
                .last_press
                .is_some_and(|prev| now.duration_since(prev) < DOUBLE_CTRL_WINDOW)
                && self.press_count == 1
                && self.last_was_release
            {
                2
            } else {
                1
            };
            self.last_press = Some(now);
            self.last_was_release = false;
            if self.press_count == 2 {
                self.press_count = 0;
                triggered = true;
            }
        } else if !down && self.last_down && self.press_count == 1 {
            self.last_was_release = true;
        }

        self.last_down = down;
        triggered
    }
}

/// Linux 全局快捷键管理器（global-hotkey / X11）。
///
/// 由 `linux_platform_services()` 装配并经 `PlatformServices` 暴露。
/// 双击 Ctrl 在 X11 会话下用 `XQueryKeymap` 轮询 Control 修饰键状态；纯 Wayland 降级。
pub struct LinuxHotkeyManager {
    /// `global-hotkey` 底层管理器（纯 Wayland 无 DISPLAY 时为 `None`）。
    manager: Mutex<Option<GlobalHotKeyManager>>,
    /// 是否启用双击 Ctrl 监听（`Release`/`Acquire` 同步）。
    double_ctrl_enabled: AtomicBool,
    /// 当前是否处于全局热键监听态（`Release`/`Acquire` 同步）。
    is_listening: AtomicBool,
    /// 已向系统注册的全局快捷键列表，互斥保护。
    registered: Mutex<Vec<Hotkey>>,
    /// 已注册的事件回调表，键为回调 ID。
    callbacks: Arc<DashMap<String, CallbackRegistration>>,
    /// 双击 Ctrl 后台轮询线程句柄，单一互斥锁保护避免启停 TOCTOU 竞态。
    double_ctrl_thread: Mutex<Option<DoubleCtrlThread>>,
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

/// 克隆全局热键分发回调并在释放 `RwLock` 读锁后触发事件，避免回调内重入 `stop_listening` 死锁。
/// 参数：`event` - 待分发的热键事件。
/// 返回：无。
fn invoke_event_callback(event: HotkeyEvent) {
    let callback = EVENT_CALLBACK.read().clone();
    if let Some(cb) = callback {
        cb(event);
    }
}

/// 匹配并快照复制目标热键回调，释放 `DashMap` 迭代锁后再逐一调用，避免回调内增删回调死锁。
/// 参数：`callbacks` - 已注册回调映射表；`event` - 待分发的热键事件。
/// 返回：无。
fn dispatch_hotkey_event(callbacks: &DashMap<String, CallbackRegistration>, event: HotkeyEvent) {
    let matched_callbacks: Vec<HotkeyCallback> = callbacks
        .iter()
        .filter_map(|entry| {
            let reg = entry.value();
            let matched = match (&reg.filter, &event) {
                (HotkeyEventFilter::All, _) => true,
                (HotkeyEventFilter::DoubleCtrl, HotkeyEvent::DoubleCtrl) => true,
                (HotkeyEventFilter::GlobalHotkey(filter_hk), HotkeyEvent::GlobalHotkey(hk)) => {
                    *filter_hk == *hk
                }
                _ => false,
            };
            matched.then(|| Arc::clone(&reg.callback))
        })
        .collect();
    for cb in matched_callbacks {
        cb(event.clone());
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
            invoke_event_callback(HotkeyEvent::GlobalHotkey(hotkey));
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

/// 检查 X11 32 字节键位图中是否存在任意非 Control 键处于按下状态。
/// 参数：`keymap` - `XQueryKeymap` 返回的键位图切片；`control_codes` - Control 键码列表。
/// 返回：有任一非 Control 键位被置位时返回 `true`，否则返回 `false`。
fn any_non_control_down(keymap: &[u8], control_codes: &[u8]) -> bool {
    for (byte_idx, &byte) in keymap.iter().enumerate() {
        if byte == 0 {
            continue;
        }
        let mut mask = byte;
        for &kc in control_codes {
            if (kc / 8) as usize == byte_idx {
                mask &= !(1u8 << (kc % 8));
            }
        }
        if mask != 0 {
            return true;
        }
    }
    false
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
            double_ctrl_thread: Mutex::new(None),
        }
    }

    /// 在单一互斥锁保护下按需启动双击 Ctrl X11 轮询线程，避免并发启动导致的线程泄漏。
    /// 参数：无。
    /// 返回：无。
    fn start_double_ctrl_listener(&self) {
        let mut slot = self.double_ctrl_thread.lock();
        if slot
            .as_ref()
            .is_some_and(|existing| existing.handle.is_finished())
            && let Some(finished) = slot.take()
        {
            let _ = finished.handle.join();
        }
        if slot.is_some() {
            return;
        }
        if !self.double_ctrl_enabled.load(Ordering::Acquire)
            || !self.is_listening.load(Ordering::Acquire)
        {
            return;
        }

        // 纯 Wayland 且无 X11 DISPLAY 时无法轮询键位
        if std::env::var_os("DISPLAY").is_none() {
            warn!(
                "双击 Ctrl：当前无 X11 DISPLAY。纯 Wayland 禁止普通客户端全局听键；XDG GlobalShortcuts / libei 亦不覆盖双击修饰键，设置已保存但不产生事件"
            );
            return;
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        match thread::Builder::new()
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

                let mut detector = DoubleCtrlDetector::new();

                info!("双击 Ctrl 监听已启动（X11 XQueryKeymap）");
                while !stop_flag.load(Ordering::Acquire) {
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

                    if detector.update(&keymap, &control_codes, Instant::now()) {
                        invoke_event_callback(HotkeyEvent::DoubleCtrl);
                    }
                    thread::sleep(KEYMAP_POLL);
                }
            }) {
            Ok(handle) => {
                *slot = Some(DoubleCtrlThread { stop, handle });
            }
            Err(e) => {
                warn!("双击 Ctrl：无法启动监听线程: {e}");
            }
        }
    }

    /// 原子取出并停止双击 Ctrl 轮询线程；在锁外等待线程退出，防止与回调重入死锁。
    /// 参数：无。
    /// 返回：无。
    fn stop_double_ctrl_listener(&self) {
        if let Some(double_ctrl) = self.double_ctrl_thread.lock().take() {
            double_ctrl.stop.store(true, Ordering::Release);
            if double_ctrl.handle.thread().id() != thread::current().id() {
                let _ = double_ctrl.handle.join();
            }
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
        self.double_ctrl_enabled.store(enabled, Ordering::Release);
        if enabled {
            self.start_double_ctrl_listener();
        } else {
            self.stop_double_ctrl_listener();
        }
        Ok(())
    }

    async fn start_listening(&self) -> Result<(), HostApiError> {
        self.is_listening.store(true, Ordering::Release);
        let callbacks = self.callbacks.clone();
        let dispatcher: HotkeyCallback = Arc::new(move |event| {
            dispatch_hotkey_event(&callbacks, event);
        });
        *EVENT_CALLBACK.write() = Some(dispatcher);
        refresh_id_map(&self.registered.lock());
        self.start_double_ctrl_listener();
        info!("Linux 按键监听已启动");
        Ok(())
    }

    async fn stop_listening(&self) -> Result<(), HostApiError> {
        self.is_listening.store(false, Ordering::Release);
        *EVENT_CALLBACK.write() = None;
        self.stop_double_ctrl_listener();
        Ok(())
    }

    fn is_listening(&self) -> bool {
        self.is_listening.load(Ordering::Acquire)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn keymap_with(codes: &[u8]) -> [u8; 32] {
        let mut map = [0u8; 32];
        for &kc in codes {
            map[(kc / 8) as usize] |= 1u8 << (kc % 8);
        }
        map
    }

    #[test]
    fn any_non_control_down_detects_other_keys_and_ignores_control_keys() {
        let ctrl_codes = [37u8, 105u8];
        assert!(!any_non_control_down(&keymap_with(&[]), &ctrl_codes));
        assert!(!any_non_control_down(&keymap_with(&[37]), &ctrl_codes));
        assert!(!any_non_control_down(&keymap_with(&[37, 105]), &ctrl_codes));
        assert!(any_non_control_down(&keymap_with(&[37, 54]), &ctrl_codes));
        assert!(any_non_control_down(&keymap_with(&[54]), &ctrl_codes));
    }

    #[test]
    fn double_ctrl_detector_triggers_on_clean_double_tap() {
        let ctrl_codes = [37u8, 105u8];
        let mut detector = DoubleCtrlDetector::new();
        let t0 = Instant::now();

        assert!(!detector.update(&keymap_with(&[37]), &ctrl_codes, t0));
        assert!(!detector.update(
            &keymap_with(&[]),
            &ctrl_codes,
            t0 + Duration::from_millis(40)
        ));
        assert!(detector.update(
            &keymap_with(&[37]),
            &ctrl_codes,
            t0 + Duration::from_millis(120)
        ));
        // 第三次连击不应复用上次状态立即再次触发
        assert!(!detector.update(
            &keymap_with(&[]),
            &ctrl_codes,
            t0 + Duration::from_millis(150)
        ));
        assert!(!detector.update(
            &keymap_with(&[37]),
            &ctrl_codes,
            t0 + Duration::from_millis(200)
        ));
    }

    #[test]
    fn double_ctrl_detector_rejects_ctrl_c_followed_by_ctrl_v() {
        let ctrl_codes = [37u8, 105u8];
        let key_c = 54u8;
        let key_v = 55u8;
        let mut detector = DoubleCtrlDetector::new();
        let t0 = Instant::now();

        // Ctrl+C
        assert!(!detector.update(&keymap_with(&[37]), &ctrl_codes, t0));
        assert!(!detector.update(
            &keymap_with(&[37, key_c]),
            &ctrl_codes,
            t0 + Duration::from_millis(20)
        ));
        assert!(!detector.update(
            &keymap_with(&[37]),
            &ctrl_codes,
            t0 + Duration::from_millis(50)
        ));
        assert!(!detector.update(
            &keymap_with(&[]),
            &ctrl_codes,
            t0 + Duration::from_millis(80)
        ));

        // Ctrl+V（在 400ms 内）绝不能误触发双击 Ctrl
        assert!(!detector.update(
            &keymap_with(&[37]),
            &ctrl_codes,
            t0 + Duration::from_millis(150)
        ));
        assert!(!detector.update(
            &keymap_with(&[37, key_v]),
            &ctrl_codes,
            t0 + Duration::from_millis(170)
        ));
    }

    #[test]
    fn double_ctrl_detector_rejects_interleaved_non_control_key() {
        let ctrl_codes = [37u8];
        let key_a = 38u8;
        let mut detector = DoubleCtrlDetector::new();
        let t0 = Instant::now();

        assert!(!detector.update(&keymap_with(&[37]), &ctrl_codes, t0));
        assert!(!detector.update(
            &keymap_with(&[]),
            &ctrl_codes,
            t0 + Duration::from_millis(30)
        ));
        assert!(!detector.update(
            &keymap_with(&[key_a]),
            &ctrl_codes,
            t0 + Duration::from_millis(60)
        ));
        assert!(!detector.update(
            &keymap_with(&[]),
            &ctrl_codes,
            t0 + Duration::from_millis(90)
        ));
        assert!(!detector.update(
            &keymap_with(&[37]),
            &ctrl_codes,
            t0 + Duration::from_millis(140)
        ));
    }

    #[test]
    fn double_ctrl_detector_rejects_slow_taps_beyond_window() {
        let ctrl_codes = [37u8];
        let mut detector = DoubleCtrlDetector::new();
        let t0 = Instant::now();

        assert!(!detector.update(&keymap_with(&[37]), &ctrl_codes, t0));
        assert!(!detector.update(
            &keymap_with(&[]),
            &ctrl_codes,
            t0 + Duration::from_millis(50)
        ));
        assert!(!detector.update(
            &keymap_with(&[37]),
            &ctrl_codes,
            t0 + DOUBLE_CTRL_WINDOW + Duration::from_millis(10)
        ));
    }

    #[test]
    fn dispatch_hotkey_event_allows_reentrant_unregister() {
        let callbacks: Arc<DashMap<String, CallbackRegistration>> = Arc::new(DashMap::new());
        let map_ref = Arc::clone(&callbacks);
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);

        callbacks.insert(
            "self-remove".to_string(),
            CallbackRegistration {
                id: "self-remove".to_string(),
                filter: HotkeyEventFilter::DoubleCtrl,
                callback: Arc::new(move |_event| {
                    map_ref.remove("self-remove");
                    fired_clone.store(true, Ordering::SeqCst);
                }),
            },
        );

        dispatch_hotkey_event(&callbacks, HotkeyEvent::DoubleCtrl);

        assert!(fired.load(Ordering::SeqCst));
        assert!(callbacks.is_empty());
    }
}
