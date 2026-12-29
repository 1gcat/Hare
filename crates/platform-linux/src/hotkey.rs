use async_trait::async_trait;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use hare_plugin_api::host::HostApiError;
use hare_plugin_api::services::hotkey::{
    CallbackRegistration, Hotkey, HotkeyCallback, HotkeyEvent, HotkeyEventFilter, HotkeyManager,
};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use x11rb::connection::Connection as _;
use x11rb::protocol::Event;
use x11rb::protocol::xinput;
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// 双击 Ctrl 判定窗口：两次 Ctrl 按下需落在此间隔内。
const DOUBLE_CTRL_WINDOW: Duration = Duration::from_millis(400);
/// XInput2 不可用时回退至 XQueryKeymap 的轮询间隔。
const KEYMAP_POLL: Duration = Duration::from_millis(15);

static HOTKEY_ID_MAP: Mutex<Vec<(u32, Hotkey)>> = Mutex::new(Vec::new());
static EVENT_CALLBACK: RwLock<Option<HotkeyCallback>> = RwLock::new(None);
static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// 基于 `pipe2(O_CLOEXEC | O_NONBLOCK)` 的自管道唤醒器，用于在停止监听时立即打断 `libc::poll`。
///
/// 仅限本文件 (`hotkey.rs`) 内使用；读写端均由 `OwnedFd` 持有，析构时自动关闭且不泄漏 fd。
struct WakePipe {
    /// 供 `libc::poll` 监控的读端文件描述符。
    read_fd: OwnedFd,
    /// 供 `wake` 写入唤醒字节的写端文件描述符。
    write_fd: OwnedFd,
}

impl WakePipe {
    /// 创建带 `O_CLOEXEC | O_NONBLOCK` 标志的自管道。
    /// 返回：成功时返回 `WakePipe`；系统调用失败时返回错误信息。
    fn new() -> Result<Self, String> {
        let mut fds: [libc::c_int; 2] = [0, 0];
        // SAFETY: `fds` 是长度为 2 的有效可写栈数组，符合 `pipe2` 契约。
        let ret = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
        if ret != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // SAFETY: `pipe2` 返回 0 时 `fds[0]` 与 `fds[1]` 为新创建且唯一拥有的有效 fd。
        unsafe {
            Ok(Self {
                read_fd: OwnedFd::from_raw_fd(fds[0]),
                write_fd: OwnedFd::from_raw_fd(fds[1]),
            })
        }
    }

    /// 返回供 `libc::poll` 监控的读端原始文件描述符。
    /// 返回：读端 `RawFd`。
    fn read_raw_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    /// 向写端投递 1 字节以立即唤醒阻塞在 `libc::poll` 的监听线程（管道已满时忽略）。
    /// 返回：无。
    fn wake(&self) {
        let byte: u8 = 1;
        // SAFETY: `write_fd` 为有效打开的 fd，`byte` 指向 1 字节有效内存。
        let _ = unsafe {
            libc::write(
                self.write_fd.as_raw_fd(),
                std::ptr::from_ref(&byte).cast::<libc::c_void>(),
                1,
            )
        };
    }

    /// 排空读端积攒的唤醒字节，防止水平触发的 `poll` 反复立即返回。
    /// 返回：无。
    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `read_fd` 为有效非阻塞 fd，`buf` 指向长度为 64 的有效可写缓冲区。
            let n = unsafe {
                libc::read(
                    self.read_fd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }
}

/// 双击 Ctrl 后台监听线程句柄。
///
/// 仅限本文件 (`hotkey.rs`) 内使用，由 `LinuxHotkeyManager::double_ctrl_thread`
/// 在单一互斥锁下持有，确保启停操作原子化并避免线程泄漏。
struct DoubleCtrlThread {
    /// 通知后台监听线程退出的停止标志（`Release`/`Acquire` 同步）。
    stop: Arc<AtomicBool>,
    /// XInput2 `libc::poll` 模式的自管道唤醒器；创建失败时为 `None`（回退轮询）。
    wake_pipe: Option<Arc<WakePipe>>,
    /// 后台监听线程句柄，停止或重启时用于安全回收线程。
    handle: JoinHandle<()>,
}

/// 双击 Ctrl 键位状态机。
///
/// 仅限本文件 (`hotkey.rs`) 内使用，负责从按键状态位图（XInput2 维护或 `XQueryKeymap` 回退采样）中识别纯粹的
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

/// 面向 XInput2 `XI_RawKeyPress`/`XI_RawKeyRelease` 事件的双击 Ctrl 追踪器。
///
/// 仅限本文件 (`hotkey.rs`) 内使用；维护 256 位键位按压快照以过滤自动连发并复用
/// `DoubleCtrlDetector` 的判定规则，确保 `Control_L`/`Control_R` 双击与组合键抑制语义一致。
struct DoubleCtrlRawKeyTracker {
    /// 当前处于按下状态的 X11 keycode 256 位位图。
    down_keys: [u8; 32],
    /// 复用的双击 Ctrl 判定状态机。
    detector: DoubleCtrlDetector,
}

impl DoubleCtrlRawKeyTracker {
    /// 创建初始空闲状态的原始键事件追踪器。
    /// 返回：`DoubleCtrlRawKeyTracker`。
    fn new() -> Self {
        Self {
            down_keys: [0u8; 32],
            detector: DoubleCtrlDetector::new(),
        }
    }

    /// 检查内部按压位图中是否存在任意非 Control 键仍处于按下状态。
    /// 参数：`control_codes` - Control 键码列表。
    /// 返回：存在任一非 Control 键位时返回 `true`，否则返回 `false`。
    fn has_non_control_down(&self, control_codes: &[u8]) -> bool {
        any_non_control_down(&self.down_keys, control_codes)
    }

    /// 用 `XQueryKeymap` 返回的实时键位快照校正内部按压状态，清除丢失释放事件导致的粘滞键位。
    /// 参数：`keys` - 32 字节 X11 实时键位图；`control_codes` - Control 键码列表；
    ///       `pending_press_keycode` - 即将交给 `on_raw_key` 处理的按下键码（若该位已出现在
    ///       `keys` 中则先清除，防止紧随其后的按下事件被误判为重复按键而丢弃）。
    /// 返回：无。
    fn sync_keymap(
        &mut self,
        keys: [u8; 32],
        control_codes: &[u8],
        pending_press_keycode: Option<u8>,
    ) {
        self.down_keys = keys;
        if let Some(kc) = pending_press_keycode {
            self.down_keys[(kc / 8) as usize] &= !(1u8 << (kc % 8));
        }
        self.detector.last_down = any_control_down(&self.down_keys, control_codes);
    }

    /// 消费一条原始按键按下或释放事件并推进双击 Ctrl 判定。
    /// 参数：`keycode` - X11 键码；`pressed` - `true` 为按下，`false` 为释放；
    ///       `is_repeat` - 是否为自动重复按下事件；`control_codes` - Control 键码列表；
    ///       `now` - 事件时间戳。
    /// 返回：命中完整双击 Ctrl 时返回 `true`，否则返回 `false`。
    fn on_raw_key(
        &mut self,
        keycode: u8,
        pressed: bool,
        is_repeat: bool,
        control_codes: &[u8],
        now: Instant,
    ) -> bool {
        if pressed && is_repeat {
            return false;
        }
        let byte = (keycode / 8) as usize;
        let bit = 1u8 << (keycode % 8);
        if pressed {
            if self.down_keys[byte] & bit != 0 {
                return false;
            }
            self.down_keys[byte] |= bit;
        } else {
            self.down_keys[byte] &= !bit;
        }
        self.detector.update(&self.down_keys, control_codes, now)
    }
}

/// Linux 全局快捷键管理器（global-hotkey / X11）。
///
/// 由 `linux_platform_services()` 装配并经 `PlatformServices` 暴露。
/// 双击 Ctrl 在 X11 会话下优先订阅 XInput2 `XI_RawKeyPress`/`XI_RawKeyRelease`（`libc::poll` 零空闲轮询），
/// XInput2 不可用时自动回退至 `XQueryKeymap` 轮询；纯 Wayland 降级。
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
    callbacks: Arc<RwLock<HashMap<String, CallbackRegistration>>>,
    /// 双击 Ctrl 后台监听线程句柄（优先 XInput2 事件驱动，不可用时回退轮询），单一互斥锁保护避免启停 TOCTOU 竞态。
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

/// 匹配并快照复制目标热键回调，释放 `RwLock` 读锁后再逐一调用，避免回调内增删回调死锁。
/// 参数：`callbacks` - 已注册回调映射表；`event` - 待分发的热键事件。
/// 返回：无。
fn dispatch_hotkey_event(
    callbacks: &RwLock<HashMap<String, CallbackRegistration>>,
    event: HotkeyEvent,
) {
    let matched_callbacks: Vec<HotkeyCallback> = callbacks
        .read()
        .values()
        .filter(|reg| match (&reg.filter, &event) {
            (HotkeyEventFilter::All, _) => true,
            (HotkeyEventFilter::DoubleCtrl, HotkeyEvent::DoubleCtrl) => true,
            (HotkeyEventFilter::GlobalHotkey(filter_hk), HotkeyEvent::GlobalHotkey(hk)) => {
                *filter_hk == *hk
            }
            _ => false,
        })
        .map(|reg| Arc::clone(&reg.callback))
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

/// 探测 XInput2（请求 2.2 以在 XI >= 2.1 上允许抓键期间接收原始事件，最低接受 2.0）
/// 并在根窗口订阅 `XI_RawKeyPress`/`XI_RawKeyRelease` 事件。
/// 参数：`conn` - 已建立的 X11 连接；`screen` - 目标屏幕索引。
/// 返回：订阅成功返回 `Ok(())`；扩展缺失、版本过低或服务器拒绝时返回错误原因。
fn subscribe_xinput2_raw_keys(conn: &RustConnection, screen: usize) -> Result<(), String> {
    let version = xinput::xi_query_version(conn, 2, 2)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    if version.major_version < 2 {
        return Err(format!(
            "XInput 版本过低（{}.{} < 2.0）",
            version.major_version, version.minor_version
        ));
    }
    let root = conn
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| format!("无效的 X11 屏幕索引: {screen}"))?
        .root;
    let masks = [xinput::EventMask {
        deviceid: xinput::Device::ALL_MASTER.into(),
        mask: vec![xinput::XIEventMask::RAW_KEY_PRESS | xinput::XIEventMask::RAW_KEY_RELEASE],
    }];
    xinput::xi_select_events(conn, root, &masks)
        .map_err(|e| e.to_string())?
        .check()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 通过 `libc::poll` 多路复用 X11 连接 fd 与自管道唤醒 fd，实现双击 Ctrl 零空闲轮询监听。
/// 参数：`conn` - 已订阅 XInput2 原始键盘事件的连接；`control_codes` - Control 键码列表；
///       `stop_flag` - 停止标志；`wake_pipe` - 停止信号唤醒管道。
/// 返回：无；收到停止信号或 X11 连接异常时退出。
fn run_xinput2_loop(
    conn: &RustConnection,
    control_codes: &[u8],
    stop_flag: &AtomicBool,
    wake_pipe: &WakePipe,
) {
    let mut tracker = DoubleCtrlRawKeyTracker::new();
    while !stop_flag.load(Ordering::Acquire) {
        // 先排空连接内部已缓冲的事件，防止事件滞留缓冲导致 poll 永久阻塞。
        loop {
            match conn.poll_for_event() {
                Ok(Some(Event::XinputRawKeyPress(ev))) => {
                    let is_repeat =
                        u32::from(ev.flags) & u32::from(xinput::KeyEventFlags::KEY_REPEAT) != 0;
                    if let Ok(keycode) = u8::try_from(ev.detail)
                        && keycode != 0
                    {
                        // 非重复 Control 按下时若内部仍记录有非 Control 键按下，则做一次实时键位校正，
                        // 自愈因抓键、VT 切换或热插拔丢失 XI_RawKeyRelease 造成的粘滞键位（空闲保持 0 Hz）。
                        if !is_repeat
                            && control_codes.contains(&keycode)
                            && tracker.has_non_control_down(control_codes)
                        {
                            match conn.query_keymap() {
                                Ok(cookie) => match cookie.reply() {
                                    Ok(reply) => {
                                        tracker.sync_keymap(
                                            reply.keys,
                                            control_codes,
                                            Some(keycode),
                                        );
                                    }
                                    Err(e) => {
                                        warn!("双击 Ctrl：QueryKeymap reply 校正键位失败: {e}");
                                    }
                                },
                                Err(e) => warn!("双击 Ctrl：QueryKeymap 校正键位失败: {e}"),
                            }
                        }
                        if tracker.on_raw_key(
                            keycode,
                            true,
                            is_repeat,
                            control_codes,
                            Instant::now(),
                        ) {
                            invoke_event_callback(HotkeyEvent::DoubleCtrl);
                        }
                    }
                }
                Ok(Some(Event::XinputRawKeyRelease(ev))) => {
                    if let Ok(keycode) = u8::try_from(ev.detail)
                        && keycode != 0
                    {
                        tracker.on_raw_key(keycode, false, false, control_codes, Instant::now());
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    warn!("双击 Ctrl：读取 XInput2 事件失败: {e}");
                    return;
                }
            }
        }

        if stop_flag.load(Ordering::Acquire) {
            break;
        }

        let mut fds = [
            libc::pollfd {
                fd: conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_pipe.read_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: `fds` 指向栈上长度为 2 的有效 `pollfd` 数组，超时 `-1` 表示无限阻塞直至事件或中断。
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            warn!("双击 Ctrl：poll X11 事件失败: {err}");
            break;
        }
        if fds[1].revents != 0 {
            wake_pipe.drain();
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            warn!("双击 Ctrl：X11 连接异常断开，停止监听");
            break;
        }
    }
}

/// XInput2 不可用时回退使用的 `XQueryKeymap` 轮询监听循环。
/// 参数：`conn` - X11 连接；`control_codes` - Control 键码列表；`stop_flag` - 停止标志。
/// 返回：无。
fn run_keymap_poll_loop(conn: &RustConnection, control_codes: &[u8], stop_flag: &AtomicBool) {
    let mut detector = DoubleCtrlDetector::new();
    info!("双击 Ctrl 监听已启动（X11 XQueryKeymap 回退）");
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

        if detector.update(&keymap, control_codes, Instant::now()) {
            invoke_event_callback(HotkeyEvent::DoubleCtrl);
        }
        thread::sleep(KEYMAP_POLL);
    }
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
            callbacks: Arc::new(RwLock::new(HashMap::new())),
            double_ctrl_thread: Mutex::new(None),
        }
    }

    /// 在单一互斥锁保护下按需启动双击 Ctrl 监听线程（优先 XInput2，不可用时回退 `XQueryKeymap`）。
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

        // 纯 Wayland 且无 X11 DISPLAY 时无法监听全局键位
        if std::env::var_os("DISPLAY").is_none() {
            warn!(
                "双击 Ctrl：当前无 X11 DISPLAY。纯 Wayland 禁止普通客户端全局听键；XDG GlobalShortcuts / libei 亦不覆盖双击修饰键，设置已保存但不产生事件"
            );
            return;
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let wake_pipe = match WakePipe::new() {
            Ok(pipe) => Some(Arc::new(pipe)),
            Err(e) => {
                warn!("双击 Ctrl：创建唤醒管道失败，将回退至 XQueryKeymap 轮询: {e}");
                None
            }
        };
        let wake_for_thread = wake_pipe.clone();
        match thread::Builder::new()
            .name("hare-double-ctrl".into())
            .spawn(move || {
                let (conn, screen) = match RustConnection::connect(None) {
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

                if let Some(wake_pipe) = wake_for_thread {
                    match subscribe_xinput2_raw_keys(&conn, screen) {
                        Ok(()) => {
                            info!(
                                "双击 Ctrl 监听已启动（XInput2 XI_RawKeyPress/XI_RawKeyRelease）"
                            );
                            run_xinput2_loop(&conn, &control_codes, &stop_flag, &wake_pipe);
                            return;
                        }
                        Err(e) => {
                            warn!("双击 Ctrl：XInput2 不可用，回退至 XQueryKeymap 轮询: {e}");
                        }
                    }
                }

                run_keymap_poll_loop(&conn, &control_codes, &stop_flag);
            }) {
            Ok(handle) => {
                *slot = Some(DoubleCtrlThread {
                    stop,
                    wake_pipe,
                    handle,
                });
            }
            Err(e) => {
                warn!("双击 Ctrl：无法启动监听线程: {e}");
            }
        }
    }

    /// 原子取出并停止双击 Ctrl 监听线程；先置位停止标志并唤醒自管道，再于锁外等待退出以防重入死锁。
    /// 参数：无。
    /// 返回：无。
    fn stop_double_ctrl_listener(&self) {
        if let Some(double_ctrl) = self.double_ctrl_thread.lock().take() {
            double_ctrl.stop.store(true, Ordering::Release);
            if let Some(wake_pipe) = double_ctrl.wake_pipe.as_ref() {
                wake_pipe.wake();
            }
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
        let callbacks: Arc<RwLock<HashMap<String, CallbackRegistration>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let map_ref = Arc::clone(&callbacks);
        let fired = Arc::new(AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);

        callbacks.write().insert(
            "self-remove".to_string(),
            CallbackRegistration {
                id: "self-remove".to_string(),
                filter: HotkeyEventFilter::DoubleCtrl,
                callback: Arc::new(move |_event| {
                    map_ref.write().remove("self-remove");
                    fired_clone.store(true, Ordering::SeqCst);
                }),
            },
        );

        dispatch_hotkey_event(&callbacks, HotkeyEvent::DoubleCtrl);

        assert!(fired.load(Ordering::SeqCst));
        assert!(callbacks.read().is_empty());
    }

    #[test]
    fn double_ctrl_raw_key_tracker_detects_double_tap_and_ignores_other_keys() {
        let ctrl_codes = [37u8, 105u8];
        let key_c = 54u8;
        let key_a = 38u8;
        let mut tracker = DoubleCtrlRawKeyTracker::new();
        let t0 = Instant::now();

        // 1. Control_L + Control_R 组合在阈值内完成两次独立按放应触发双击，并忽略自动连发。
        assert!(!tracker.on_raw_key(37, true, false, &ctrl_codes, t0));
        assert!(!tracker.on_raw_key(37, true, true, &ctrl_codes, t0 + Duration::from_millis(20)));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t0 + Duration::from_millis(40)
        ));
        assert!(tracker.on_raw_key(
            105,
            true,
            false,
            &ctrl_codes,
            t0 + Duration::from_millis(120)
        ));
        assert!(!tracker.on_raw_key(
            105,
            false,
            false,
            &ctrl_codes,
            t0 + Duration::from_millis(160)
        ));

        // 2. 两次 Ctrl 之间夹杂普通键应取消双击判定。
        let t1 = t0 + Duration::from_secs(1);
        assert!(!tracker.on_raw_key(37, true, false, &ctrl_codes, t1));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t1 + Duration::from_millis(30)
        ));
        assert!(!tracker.on_raw_key(
            key_a,
            true,
            false,
            &ctrl_codes,
            t1 + Duration::from_millis(60)
        ));
        assert!(!tracker.on_raw_key(
            key_a,
            false,
            false,
            &ctrl_codes,
            t1 + Duration::from_millis(80)
        ));
        assert!(!tracker.on_raw_key(
            37,
            true,
            false,
            &ctrl_codes,
            t1 + Duration::from_millis(140)
        ));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t1 + Duration::from_millis(170)
        ));

        // 3. Ctrl+C 组合键会立即复位，后续阈值内的 Ctrl 按下不应误触发。
        let t2 = t1 + Duration::from_secs(1);
        assert!(!tracker.on_raw_key(105, true, false, &ctrl_codes, t2));
        assert!(!tracker.on_raw_key(
            key_c,
            true,
            false,
            &ctrl_codes,
            t2 + Duration::from_millis(20)
        ));
        assert!(!tracker.on_raw_key(
            key_c,
            false,
            false,
            &ctrl_codes,
            t2 + Duration::from_millis(40)
        ));
        assert!(!tracker.on_raw_key(
            105,
            false,
            false,
            &ctrl_codes,
            t2 + Duration::from_millis(60)
        ));
        assert!(!tracker.on_raw_key(
            105,
            true,
            false,
            &ctrl_codes,
            t2 + Duration::from_millis(120)
        ));
        assert!(!tracker.on_raw_key(
            105,
            false,
            false,
            &ctrl_codes,
            t2 + Duration::from_millis(150)
        ));

        // 4. 超过判定窗口的两次独立 Ctrl 按放不应触发。
        let t3 = t2 + Duration::from_secs(1);
        assert!(!tracker.on_raw_key(37, true, false, &ctrl_codes, t3));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t3 + Duration::from_millis(40)
        ));
        assert!(!tracker.on_raw_key(
            37,
            true,
            false,
            &ctrl_codes,
            t3 + DOUBLE_CTRL_WINDOW + Duration::from_millis(10)
        ));
    }

    #[test]
    fn double_ctrl_raw_key_tracker_recovers_from_dropped_release_via_sync_keymap() {
        let ctrl_codes = [37u8, 105u8];
        let key_a = 38u8;
        let mut tracker = DoubleCtrlRawKeyTracker::new();
        let t0 = Instant::now();

        // 1. 模拟 Ctrl+A 后丢失 A 的 XI_RawKeyRelease：非 Control 键位粘滞导致双击被抑制。
        assert!(!tracker.on_raw_key(37, true, false, &ctrl_codes, t0));
        assert!(!tracker.on_raw_key(
            key_a,
            true,
            false,
            &ctrl_codes,
            t0 + Duration::from_millis(20)
        ));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t0 + Duration::from_millis(50)
        ));
        assert!(tracker.has_non_control_down(&ctrl_codes));

        let t1 = t0 + Duration::from_secs(1);
        assert!(!tracker.on_raw_key(37, true, false, &ctrl_codes, t1));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t1 + Duration::from_millis(30)
        ));
        assert!(!tracker.on_raw_key(
            37,
            true,
            false,
            &ctrl_codes,
            t1 + Duration::from_millis(100)
        ));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t1 + Duration::from_millis(130)
        ));

        // 2. 实时键位图中 A 已释放、且即将处理的 Control_L (37) 已置位：
        //    sync_keymap 须清除粘滞的 A 且保留本次 Control_L 按下不被误判为重复按键。
        let t2 = t1 + Duration::from_secs(1);
        tracker.sync_keymap(keymap_with(&[37]), &ctrl_codes, Some(37));
        assert!(!tracker.has_non_control_down(&ctrl_codes));
        assert!(!tracker.on_raw_key(37, true, false, &ctrl_codes, t2));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t2 + Duration::from_millis(40)
        ));
        assert!(tracker.on_raw_key(
            37,
            true,
            false,
            &ctrl_codes,
            t2 + Duration::from_millis(120)
        ));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t2 + Duration::from_millis(160)
        ));

        // 3. 模拟 VT 切换同时丢失 Control_L (37) 与 A (38) 的释放事件，
        //    随后新 Control_L (37) 按下触发校正后仍须恢复双击判定。
        let t3 = t2 + Duration::from_secs(1);
        assert!(!tracker.on_raw_key(37, true, false, &ctrl_codes, t3));
        assert!(!tracker.on_raw_key(
            key_a,
            true,
            false,
            &ctrl_codes,
            t3 + Duration::from_millis(20)
        ));
        assert!(tracker.has_non_control_down(&ctrl_codes));

        let t4 = t3 + Duration::from_secs(1);
        tracker.sync_keymap(keymap_with(&[37]), &ctrl_codes, Some(37));
        assert!(!tracker.has_non_control_down(&ctrl_codes));
        assert!(!tracker.on_raw_key(37, true, false, &ctrl_codes, t4));
        assert!(!tracker.on_raw_key(
            37,
            false,
            false,
            &ctrl_codes,
            t4 + Duration::from_millis(40)
        ));
        assert!(tracker.on_raw_key(
            37,
            true,
            false,
            &ctrl_codes,
            t4 + Duration::from_millis(120)
        ));
    }
}
