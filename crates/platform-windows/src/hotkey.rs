use async_trait::async_trait;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::hotkey::{
    CallbackRegistration, Hotkey, HotkeyCallback, HotkeyEvent, HotkeyEventFilter, HotkeyManager,
};
use parking_lot::{Mutex, RwLock};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LCONTROL, VK_RCONTROL};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_APP, WM_QUIT,
};

use crate::raw_keyboard::{RawKeyEvent, RawKeyboardListener};

/// 双击 Ctrl 判定窗口：两次 Ctrl 按下需落在此间隔内。
const DOUBLE_CTRL_WINDOW: Duration = Duration::from_millis(400);
/// 判定为「Ctrl」的虚拟键码。
/// 原始输入（RAWKEYBOARD.VKey）上报的是通用 VK_CONTROL（0x11，由扫描码映射而来），
/// 左右区分码只在消息层出现，故两者都接受。
const DOUBLE_CTRL_KEYS: [u16; 3] = [0x11, VK_LCONTROL.0, VK_RCONTROL.0];

/// Windows 平台按键管理器实现。
/// 全局快捷键由 `global-hotkey` 注册，实际注册/注销在专用消息线程执行；
/// 双击 Ctrl 用原始输入（RIDEV_INPUTSINK）监听，只在功能启用且监听开启时读取全局按键，
/// 不安装任何输入钩子。
///
/// 仅由 `platform_services` 构造并经 `HotkeyManager` 端口使用。
pub struct WindowsHotkeyManager {
    /// 快捷键专用线程 id，用于投递唤醒消息
    thread_id: u32,
    /// 注册/注销命令通道，由专用线程消费
    commands: Sender<HotkeyCommand>,
    /// 事件回调，通过 Arc<RwLock> 支持动态更新
    event_callback: Arc<RwLock<Option<HotkeyCallback>>>,
    /// 双击 Ctrl 监听是否启用
    double_ctrl_enabled: Arc<AtomicBool>,
    /// 是否正在监听
    is_listening: Arc<AtomicBool>,
    /// 双击 Ctrl 的原始输入监听器；未启用时为 None，进程内不读取任何全局输入
    double_ctrl_listener: Arc<Mutex<Option<RawKeyboardListener>>>,
    /// 已注册的全局快捷键（注册状态由本管理器独占维护，用于失败回滚与事件反查）
    registered: Arc<Mutex<Vec<Hotkey>>>,
    /// 上层回调注册表
    callbacks: Arc<RwLock<HashMap<String, CallbackRegistration>>>,
}

/// 全局快捷键专用线程的命令 —— 注册/注销必须在持有管理器的线程执行。
///
/// 仅限本文件内使用：由 `WindowsHotkeyManager` 投递，专用线程消费。
enum HotkeyCommand {
    /// 注册一个全局快捷键。
    Register {
        /// 待注册的快捷键。
        hotkey: HotKey,
        /// 注册结果回传通道。
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// 注销一个全局快捷键。
    Unregister {
        /// 待注销的快捷键。
        hotkey: HotKey,
        /// 注销结果回传通道。
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// 注销一组全局快捷键（清空或替换时使用）。
    UnregisterAll {
        /// 待注销的快捷键集合。
        hotkeys: Vec<HotKey>,
        /// 注销结果回传通道。
        reply: oneshot::Sender<Result<(), String>>,
    },
}

/// 将 Hotkey 的主键名映射为 keyboard_types::Code 的按键码。
/// 单字符按键按录制端约定归一：字母 → `Key{x}`，数字 → `Digit{x}`；其余按 Code 名称解析。
/// 参数：key - 主键名（如 "A"/"1"/"Space"/"F5"/"ArrowUp"）。
/// 返回：可识别的按键码，未知键名返回 None。
fn parse_key_code(key: &str) -> Option<Code> {
    let mut chars = key.chars();
    let normalized = match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => format!("Key{}", c.to_ascii_uppercase()),
        (Some(c), None) if c.is_ascii_digit() => format!("Digit{c}"),
        _ => key.to_string(),
    };
    normalized.parse::<Code>().ok()
}

/// 校验快捷键能否作为全局快捷键注册：必须至少包含一个修饰键，且主键可识别。
/// 无修饰键的按键会注册为系统级热键，劫持该键在全系统的输入，因此拒绝。
/// 参数：hotkey - 待校验的按键组合。
/// 返回：可用返回 Ok(())，否则返回 ExecutionFailed。
fn validate_global_hotkey(hotkey: &Hotkey) -> Result<(), HostApiError> {
    if !(hotkey.ctrl || hotkey.alt || hotkey.shift || hotkey.meta) {
        return Err(HostApiError::ExecutionFailed {
            service: "hotkey".to_string(),
            reason: "全局快捷键必须包含至少一个修饰键（Ctrl/Alt/Shift/Win）".to_string(),
        });
    }
    convert_hotkey(hotkey).map(|_| ())
}

/// 将 Hotkey 转换为 global-hotkey 的 HotKey。
/// 参数：hotkey - 主键名 + 修饰键组合。
/// 返回：成功返回 HotKey；键名不受支持时返回 ExecutionFailed。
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

impl WindowsHotkeyManager {
    /// 创建新的 WindowsHotkeyManager 实例。
    /// 在该线程之外启动专用消息线程创建 `GlobalHotKeyManager`，注册/注销命令经通道投递。
    /// 返回：管理器实例。Windows API 初始化失败时 panic（系统级不可恢复错误）。
    pub fn new() -> Self {
        let event_callback: Arc<RwLock<Option<HotkeyCallback>>> = Arc::new(RwLock::new(None));
        let registered: Arc<Mutex<Vec<Hotkey>>> = Arc::new(Mutex::new(Vec::new()));

        let event_callback_for_events = event_callback.clone();
        let registered_for_events = registered.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if event.state != HotKeyState::Pressed {
                return;
            }
            let Some(callback) = event_callback_for_events.read().as_ref().cloned() else {
                return;
            };
            let hotkey = registered_for_events
                .lock()
                .iter()
                .find(|hotkey| {
                    convert_hotkey(hotkey).map(|global| global.id()).ok() == Some(event.id)
                })
                .cloned();
            if let Some(hotkey) = hotkey {
                debug!("全局快捷键按下: {:?}", hotkey);
                callback(HotkeyEvent::GlobalHotkey(hotkey));
            }
        }));

        let (commands, command_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("global-hotkey".to_string())
            .spawn(move || run_hotkey_thread(command_rx, ready_tx))
            .expect("启动全局快捷键线程失败");

        let thread_id = ready_rx
            .recv()
            .expect("全局快捷键线程未返回初始化结果")
            .expect("初始化全局快捷键管理器失败");

        Self {
            thread_id,
            commands,
            event_callback,
            double_ctrl_enabled: Arc::new(AtomicBool::new(false)),
            is_listening: Arc::new(AtomicBool::new(false)),
            double_ctrl_listener: Arc::new(Mutex::new(None)),
            registered,
            callbacks: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// 向快捷键线程投递命令并异步等待执行结果（不阻塞 Tokio worker）。
    /// 参数：command - 待执行命令（含结果回传通道）；reply - 与命令配对的异步接收端。
    /// 返回：线程执行成功返回 Ok；通道断开、线程唤醒失败或命令执行失败返回 ExecutionFailed。
    async fn send_command(
        &self,
        command: HotkeyCommand,
        reply: oneshot::Receiver<Result<(), String>>,
    ) -> Result<(), HostApiError> {
        self.commands
            .send(command)
            .map_err(|_| HostApiError::ExecutionFailed {
                service: "hotkey".to_string(),
                reason: "快捷键线程已退出".to_string(),
            })?;
        unsafe { PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0)) }.map_err(
            |e| HostApiError::ExecutionFailed {
                service: "hotkey".to_string(),
                reason: format!("唤醒快捷键线程失败: {e}"),
            },
        )?;
        reply
            .await
            .map_err(|_| HostApiError::ExecutionFailed {
                service: "hotkey".to_string(),
                reason: "快捷键线程未返回结果".to_string(),
            })?
            .map_err(|reason| HostApiError::ExecutionFailed {
                service: "hotkey".to_string(),
                reason,
            })
    }

    /// 在 blocking 线程池中同步双击 Ctrl 原始输入监听器的运行状态，避免阻塞 Tokio worker 并消除并发启停竞态。
    ///
    /// 在持有 `double_ctrl_listener` 互斥锁期间以 `Ordering::Acquire` 重新核对 `double_ctrl_enabled` 与 `is_listening`，
    /// 保证最终监听器状态与最新原子标志严格一致，且旧监听器的注销先于新监听器的注册完成。
    /// 参数：无。
    /// 返回：无。启动失败只记录告警，不影响全局快捷键。
    async fn reconcile_double_ctrl_listener(&self) {
        let double_ctrl_enabled = Arc::clone(&self.double_ctrl_enabled);
        let is_listening = Arc::clone(&self.is_listening);
        let double_ctrl_listener = Arc::clone(&self.double_ctrl_listener);
        let event_callback = Arc::clone(&self.event_callback);

        if let Err(e) = tokio::task::spawn_blocking(move || {
            sync_double_ctrl_listener_blocking(
                &double_ctrl_enabled,
                &is_listening,
                &double_ctrl_listener,
                &event_callback,
            );
        })
        .await
        {
            warn!("同步双击 Ctrl 监听器状态任务异常终止: {e}");
        }
    }
}

/// 在阻塞线程中根据最新原子状态启动或停止双击 Ctrl 原始输入监听器。
/// 参数：`double_ctrl_enabled` / `is_listening` - 启用与监听状态标志；
///       `double_ctrl_listener` - 受互斥锁保护的监听器槽位；`event_callback` - 事件分发回调引用。
/// 返回：无。
fn sync_double_ctrl_listener_blocking(
    double_ctrl_enabled: &AtomicBool,
    is_listening: &AtomicBool,
    double_ctrl_listener: &Mutex<Option<RawKeyboardListener>>,
    event_callback: &Arc<RwLock<Option<HotkeyCallback>>>,
) {
    let mut slot = double_ctrl_listener.lock();
    let should_run =
        double_ctrl_enabled.load(Ordering::Acquire) && is_listening.load(Ordering::Acquire);

    if should_run {
        if slot.is_some() {
            return;
        }

        let callback_ref = Arc::clone(event_callback);
        let last_ctrl_press = Cell::new(Instant::now());
        let press_count = Cell::new(0u8);
        let last_key_was_release = Cell::new(false);

        let started = RawKeyboardListener::start(move |event: RawKeyEvent| {
            if !DOUBLE_CTRL_KEYS.contains(&event.vk) {
                // 其他按键按下时复位双击计数（与低级钩子实现一致）
                if event.is_down {
                    press_count.set(0);
                    last_key_was_release.set(false);
                }
                return;
            }
            if !event.is_down {
                last_key_was_release.set(true);
                return;
            }

            let now = Instant::now();
            if now.duration_since(last_ctrl_press.get()) < DOUBLE_CTRL_WINDOW {
                if press_count.get() == 1 && last_key_was_release.get() {
                    press_count.set(2);
                } else {
                    press_count.set(1);
                }
            } else {
                press_count.set(1);
            }
            last_ctrl_press.set(now);
            last_key_was_release.set(false);

            if press_count.get() == 2 {
                press_count.set(0);
                // 先克隆回调 Arc 并释放 RwLock 读锁，防止回调内重入 stop/start_listening 造成死锁
                let callback = callback_ref.read().as_ref().cloned();
                if let Some(callback) = callback {
                    callback(HotkeyEvent::DoubleCtrl);
                }
            }
        });

        match started {
            Ok(listener) => {
                info!("双击 Ctrl 监听已启动（原始输入，无输入钩子）");
                *slot = Some(listener);
            }
            Err(e) => warn!("双击 Ctrl 监听启动失败: {e}"),
        }
    } else if let Some(listener) = slot.take() {
        listener.stop();
        info!("双击 Ctrl 监听已停止");
    }
}

/// 先快照匹配过滤器的回调并释放 `RwLock` 读锁，再依次执行回调，避免回调内重入增删回调死锁。
/// 参数：`callbacks` - 上层回调注册表；`event` - 待分发的快捷键事件。
/// 返回：无。
fn dispatch_registered_callbacks(
    callbacks: &RwLock<HashMap<String, CallbackRegistration>>,
    event: HotkeyEvent,
) {
    let matched: Vec<(String, HotkeyCallback)> = callbacks
        .read()
        .values()
        .filter(|registration| matches_filter(&registration.filter, &event))
        .map(|registration| (registration.id.clone(), Arc::clone(&registration.callback)))
        .collect();
    debug!("按键事件分发: {:?}, 匹配回调数: {}", event, matched.len());
    if matched.is_empty() {
        debug!("  无匹配回调");
        return;
    }
    for (id, callback) in matched {
        debug!("  匹配回调: {}", id);
        callback(event.clone());
    }
}

impl Default for WindowsHotkeyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WindowsHotkeyManager {
    /// 停止双击 Ctrl 监听器并请求快捷键线程退出。管理器在专用线程栈上释放，避免隐藏窗口跨线程销毁。
    fn drop(&mut self) {
        self.double_ctrl_enabled.store(false, Ordering::Release);
        self.is_listening.store(false, Ordering::Release);
        if let Some(listener) = self.double_ctrl_listener.lock().take() {
            listener.stop();
        }
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
}

/// 全局快捷键专用线程主循环。
/// 在拥有消息队列的线程创建 `GlobalHotKeyManager`，用 Win32 消息循环驱动 `WM_HOTKEY` 分发；
/// 注册/注销命令由 `WM_APP` 唤醒后执行。
/// 参数：command_rx - 命令接收端；ready - 初始化结果（线程 id 或错误）回传端。
/// 返回：无。收到 `WM_QUIT` 时退出并释放管理器。
fn run_hotkey_thread(
    command_rx: mpsc::Receiver<HotkeyCommand>,
    ready: Sender<Result<u32, String>>,
) {
    let manager = match GlobalHotKeyManager::new() {
        Ok(manager) => manager,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };
    let thread_id = unsafe { GetCurrentThreadId() };
    if ready.send(Ok(thread_id)).is_err() {
        return;
    }

    let mut msg = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        if msg.message == WM_APP {
            while let Ok(command) = command_rx.try_recv() {
                match command {
                    HotkeyCommand::Register { hotkey, reply } => {
                        let _ = reply.send(manager.register(hotkey).map_err(|e| e.to_string()));
                    }
                    HotkeyCommand::Unregister { hotkey, reply } => {
                        let _ = reply.send(manager.unregister(hotkey).map_err(|e| e.to_string()));
                    }
                    HotkeyCommand::UnregisterAll { hotkeys, reply } => {
                        let _ =
                            reply.send(manager.unregister_all(&hotkeys).map_err(|e| e.to_string()));
                    }
                }
            }
            continue;
        }
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe { DispatchMessageW(&msg) };
    }
}

#[async_trait]
impl HotkeyManager for WindowsHotkeyManager {
    /// 校验快捷键：键名可转换且至少包含一个修饰键。
    /// 无修饰键的按键会注册为系统级热键，劫持该键在全系统的输入，因此拒绝。
    async fn validate_hotkey(&self, hotkey: &Hotkey) -> Result<(), HostApiError> {
        validate_global_hotkey(hotkey)
    }

    async fn register_hotkey(&self, hotkey: &Hotkey) -> Result<(), HostApiError> {
        let global_hotkey = convert_hotkey(hotkey)?;
        let (reply, reply_rx) = oneshot::channel();
        self.send_command(
            HotkeyCommand::Register {
                hotkey: global_hotkey,
                reply,
            },
            reply_rx,
        )
        .await?;
        self.registered.lock().push(hotkey.clone());
        Ok(())
    }

    async fn unregister_hotkey(&self, hotkey: &Hotkey) -> Result<(), HostApiError> {
        let global_hotkey = convert_hotkey(hotkey)?;
        let (reply, reply_rx) = oneshot::channel();
        self.send_command(
            HotkeyCommand::Unregister {
                hotkey: global_hotkey,
                reply,
            },
            reply_rx,
        )
        .await?;
        self.registered
            .lock()
            .retain(|registered| registered != hotkey);
        Ok(())
    }

    async fn unregister_all(&self) -> Result<(), HostApiError> {
        let hotkeys = {
            let registered = self.registered.lock();
            registered
                .iter()
                .map(convert_hotkey)
                .collect::<Result<Vec<_>, _>>()?
        };
        let (reply, reply_rx) = oneshot::channel();
        self.send_command(HotkeyCommand::UnregisterAll { hotkeys, reply }, reply_rx)
            .await?;
        self.registered.lock().clear();
        Ok(())
    }

    /// 替换全部注册；任一注册失败时恢复替换前的注册集合，避免旧快捷键失效。
    async fn replace_all_hotkeys(&self, hotkeys: &[Hotkey]) -> Result<(), HostApiError> {
        let previous = self.registered.lock().clone();
        self.unregister_all().await?;

        for hotkey in hotkeys {
            if let Err(e) = self.register_hotkey(hotkey).await {
                let _ = self.unregister_all().await;
                for old in &previous {
                    if let Err(restore_err) = self.register_hotkey(old).await {
                        warn!("恢复旧快捷键失败: {restore_err}");
                    }
                }
                return Err(e);
            }
        }
        Ok(())
    }

    async fn set_double_ctrl_enabled(&self, enabled: bool) -> Result<(), HostApiError> {
        self.double_ctrl_enabled.store(enabled, Ordering::Release);
        self.reconcile_double_ctrl_listener().await;
        Ok(())
    }

    async fn start_listening(&self) -> Result<(), HostApiError> {
        let was_listening = self.is_listening.swap(true, Ordering::AcqRel);
        let callbacks = Arc::clone(&self.callbacks);
        info!("启动按键监听，已注册 {} 个回调", callbacks.read().len());
        let dispatcher: HotkeyCallback = Arc::new(move |event| {
            dispatch_registered_callbacks(&callbacks, event);
        });
        *self.event_callback.write() = Some(dispatcher);
        // 分发器就绪后再启动双击 Ctrl 监听，避免启动瞬间的事件无人接收
        self.reconcile_double_ctrl_listener().await;
        if was_listening {
            info!("更新按键分发器");
        } else {
            info!("首次启动按键监听");
        }
        Ok(())
    }

    async fn stop_listening(&self) -> Result<(), HostApiError> {
        *self.event_callback.write() = None;
        self.is_listening.store(false, Ordering::Release);
        self.reconcile_double_ctrl_listener().await;
        Ok(())
    }

    fn is_listening(&self) -> bool {
        self.is_listening.load(Ordering::Acquire)
    }

    fn register_callback(&self, id: &str, filter: HotkeyEventFilter, callback: HotkeyCallback) {
        self.callbacks.write().insert(
            id.to_string(),
            CallbackRegistration {
                id: id.to_string(),
                filter,
                callback,
            },
        );
    }

    fn unregister_callback(&self, id: &str) {
        self.callbacks.write().remove(id);
    }
}

fn matches_filter(filter: &HotkeyEventFilter, event: &HotkeyEvent) -> bool {
    match (filter, event) {
        (HotkeyEventFilter::All, _) => true,
        (
            HotkeyEventFilter::GlobalHotkey(filter_hotkey),
            HotkeyEvent::GlobalHotkey(event_hotkey),
        ) => filter_hotkey == event_hotkey,
        (HotkeyEventFilter::DoubleCtrl, HotkeyEvent::DoubleCtrl) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 录制端可产出的键名都能映射为按键码。
    #[test]
    fn parse_key_code_covers_recorded_keys() {
        assert_eq!(parse_key_code("A"), Some(Code::KeyA));
        assert_eq!(parse_key_code("z"), Some(Code::KeyZ));
        assert_eq!(parse_key_code("7"), Some(Code::Digit7));
        for named in [
            "Space",
            "Tab",
            "CapsLock",
            "Enter",
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "Insert",
            "Delete",
            "F5",
            "F12",
        ] {
            assert!(parse_key_code(named).is_some(), "键名 {named} 应可转换");
        }
        assert_eq!(parse_key_code("Foo"), None);
    }

    /// 组合键与单键都能转换为 Shortcut（是否允许注册由 validate_hotkey 决定）。
    #[test]
    fn convert_hotkey_builds_shortcut() {
        let shortcut = convert_hotkey(&Hotkey::new("Space").with_alt()).unwrap();
        assert_eq!(shortcut.key, Code::Space);
        assert_eq!(shortcut.mods, Modifiers::ALT);

        let single = convert_hotkey(&Hotkey::new("K")).unwrap();
        assert_eq!(single.key, Code::KeyK);
        assert_eq!(single.mods, Modifiers::empty());
    }

    /// 全局快捷键必须有修饰键，且键名必须可识别。
    #[test]
    fn validate_global_hotkey_rejects_bare_key_and_unknown_key() {
        assert!(validate_global_hotkey(&Hotkey::new("Space").with_alt()).is_ok());
        assert!(validate_global_hotkey(&Hotkey::new("K")).is_err());
        assert!(validate_global_hotkey(&Hotkey::new("Enter")).is_err());
        assert!(validate_global_hotkey(&Hotkey::new("Foo").with_ctrl()).is_err());
        assert!(validate_global_hotkey(&Hotkey::new("K").with_ctrl()).is_ok());
        assert!(validate_global_hotkey(&Hotkey::new("F5").with_alt()).is_ok());
    }

    /// 按键事件分发时在回调内重入注销自身不应触发锁死锁。
    #[test]
    fn dispatch_registered_callbacks_allows_reentrant_unregister() {
        let callbacks = Arc::new(RwLock::new(HashMap::<String, CallbackRegistration>::new()));
        let fired = Arc::new(AtomicBool::new(false));
        let callbacks_clone = Arc::clone(&callbacks);
        let fired_clone = Arc::clone(&fired);

        callbacks.write().insert(
            "double-ctrl".to_string(),
            CallbackRegistration {
                id: "double-ctrl".to_string(),
                filter: HotkeyEventFilter::DoubleCtrl,
                callback: Arc::new(move |_| {
                    callbacks_clone.write().remove("double-ctrl");
                    fired_clone.store(true, Ordering::SeqCst);
                }),
            },
        );

        dispatch_registered_callbacks(&callbacks, HotkeyEvent::DoubleCtrl);
        assert!(fired.load(Ordering::SeqCst));
        assert!(callbacks.read().is_empty());
    }
}
