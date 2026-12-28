//! 系统托盘：独立消息循环 + 原生菜单事件。
//!
//! 仅在 GPUI 外壳内使用。宿主把菜单文案与可见性变化投递到托盘线程，
//! 菜单点击经 `app_command` 回到内核，避免托盘直接持有业务对象。

use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
#[cfg(target_os = "linux")]
use std::time::Duration;

use hare_core::core::app_command::{self, AppCommand};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};
#[cfg(windows)]
use windows::Win32::Foundation::{LPARAM, WPARAM};
#[cfg(windows)]
use windows::Win32::System::Threading::GetCurrentThreadId;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    TranslateMessage, WM_APP, WM_QUIT,
};

/// 托盘菜单当前语言的文案快照。
///
/// 由宿主按 `I18nManager` 生成，整体投递给托盘线程替换菜单文本；
/// 不参与持久化，语言变化时重新生成。
#[derive(Debug, Clone)]
pub struct TrayLabels {
    /// 打开设置菜单项。
    pub show_settings: String,
    /// 检查更新 / 发现新版本菜单项。
    pub check_update: String,
    /// 刷新数据库菜单项。
    pub refresh: String,
    /// 重新注册快捷键菜单项。
    pub reregister: String,
    /// 游戏模式勾选项。
    pub game_mode: String,
    /// 退出菜单项。
    pub exit: String,
}

/// 投递给托盘线程的操作。
///
/// 仅在本模块内构造；宿主通过 `Tray` 的三个 setter 发送。
enum TrayCommand {
    /// 替换菜单文案。
    Labels(TrayLabels),
    /// 显示或隐藏托盘图标。
    Visible(bool),
    /// 更新游戏模式勾选状态。
    Game(bool),
    /// 结束托盘线程并移除图标。
    Exit,
}

/// 托盘菜单句柄。
///
/// 由托盘线程持有，用于后续更新菜单文案与勾选状态；
/// 线程退出时随菜单一起释放。
struct TrayItems {
    /// 打开设置菜单项。
    show_settings: MenuItem,
    /// 检查更新 / 发现新版本菜单项。
    check_update: MenuItem,
    /// 刷新数据库菜单项。
    refresh: MenuItem,
    /// 重新注册快捷键菜单项。
    reregister: MenuItem,
    /// 游戏模式勾选项。
    game_mode: CheckMenuItem,
    /// 退出菜单项。
    exit: MenuItem,
}

/// 系统托盘入口。
///
/// 持有托盘线程的命令通道与线程句柄；由 `GpuiHost` 持有并在应用退出或释放时优雅关闭托盘线程。
pub struct Tray {
    /// 托盘线程命令通道。
    commands: Sender<TrayCommand>,
    /// 托盘后台消息循环线程句柄；调用 `shutdown` 汇合后置为 `None`。
    handle: Option<JoinHandle<()>>,
    /// Windows 托盘线程 ID，用于通过 `PostThreadMessageW` 立即唤醒阻塞中的 `GetMessageW`。
    #[cfg(windows)]
    thread_id: u32,
}

impl Tray {
    /// 创建托盘线程并显示初始图标。
    /// 参数：icon_path - 托盘图标文件；labels - 初始菜单文案；
    ///       visible - 是否显示图标；game - 游戏模式初始勾选状态。
    /// 返回：创建线程成功时为 Tray；线程启动失败为 Err。
    pub fn new(
        icon_path: String,
        labels: TrayLabels,
        visible: bool,
        game: bool,
    ) -> std::io::Result<Self> {
        let (commands, receiver) = mpsc::channel();
        #[cfg(windows)]
        let (tid_tx, tid_rx) = mpsc::sync_channel::<u32>(1);
        let handle = thread::Builder::new()
            .name("hare-tray".to_string())
            .spawn(move || {
                #[cfg(windows)]
                run(icon_path, labels, visible, game, receiver, tid_tx);
                #[cfg(not(windows))]
                run(icon_path, labels, visible, game, receiver);
            })?;
        #[cfg(windows)]
        let thread_id = tid_rx.recv().unwrap_or(0);
        Ok(Self {
            commands,
            handle: Some(handle),
            #[cfg(windows)]
            thread_id,
        })
    }

    /// 替换菜单文案。
    /// 参数：labels - 新语言对应的完整文案。
    /// 返回：无；托盘线程已退出时忽略。
    pub fn set_labels(&self, labels: TrayLabels) {
        self.send_command(TrayCommand::Labels(labels));
    }

    /// 显示或隐藏图标。
    /// 参数：visible - 目标可见性。
    /// 返回：无；托盘线程已退出时忽略。
    pub fn set_visible(&self, visible: bool) {
        self.send_command(TrayCommand::Visible(visible));
    }

    /// 更新游戏模式勾选状态。
    /// 参数：checked - 是否勾选。
    /// 返回：无；托盘线程已退出时忽略。
    pub fn set_game(&self, checked: bool) {
        self.send_command(TrayCommand::Game(checked));
    }

    /// 优雅关闭托盘线程并等待其释放原生托盘图标后退出（可幂等重复调用）。
    /// 返回：无。
    pub fn shutdown(&mut self) {
        self.send_command(TrayCommand::Exit);
        if let Some(handle) = self.handle.take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }

    /// 向托盘线程投递命令并在 Windows 下立即唤醒阻塞的消息循环。
    /// 参数：command - 待执行的托盘命令。
    /// 返回：无；托盘线程已退出时忽略。
    fn send_command(&self, command: TrayCommand) {
        if self.commands.send(command).is_ok() {
            self.wake_thread();
        }
    }

    /// 唤醒阻塞在原生消息循环中的托盘线程（仅 Windows 需要显式投递 `WM_APP`）。
    /// 返回：无。
    fn wake_thread(&self) {
        #[cfg(windows)]
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_APP, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 将单条托盘命令应用到当前图标与菜单。
/// 参数：command - 待处理命令；tray - 当前托盘图标与菜单句柄。
/// 返回：收到 `TrayCommand::Exit` 时返回 `true` 并释放托盘；否则返回 `false`。
fn apply_command(command: TrayCommand, tray: &mut Option<(TrayIcon, TrayItems)>) -> bool {
    match command {
        TrayCommand::Exit => {
            drop(tray.take());
            true
        }
        TrayCommand::Labels(next) => {
            if let Some((_, items)) = tray.as_mut() {
                items.show_settings.set_text(&next.show_settings);
                items.check_update.set_text(&next.check_update);
                items.refresh.set_text(&next.refresh);
                items.reregister.set_text(&next.reregister);
                items.game_mode.set_text(&next.game_mode);
                items.exit.set_text(&next.exit);
            }
            false
        }
        TrayCommand::Visible(visible) => {
            if let Some((icon, _)) = tray.as_ref()
                && let Err(error) = icon.set_visible(visible)
            {
                tracing::warn!("切换托盘图标失败: {error}");
            }
            false
        }
        TrayCommand::Game(checked) => {
            if let Some((_, items)) = tray.as_ref() {
                items.game_mode.set_checked(checked);
            }
            false
        }
    }
}

/// 排空宿主投递的全部待处理托盘命令并显式处理通道断开。
/// 参数：commands - 托盘命令接收端；tray - 当前托盘图标与菜单句柄。
/// 返回：收到退出命令或通道断开时释放托盘并返回 `true`；否则返回 `false`。
fn drain_commands(
    commands: &Receiver<TrayCommand>,
    tray: &mut Option<(TrayIcon, TrayItems)>,
) -> bool {
    loop {
        match commands.try_recv() {
            Ok(command) => {
                if apply_command(command, tray) {
                    return true;
                }
            }
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                drop(tray.take());
                return true;
            }
        }
    }
}

/// 托盘线程主体：创建菜单/图标并运行平台事件循环。
///
/// 参数：icon_path - 图标路径；labels - 初始文案；visible/game - 初始状态；
///       commands - 宿主操作通道；Windows 下额外传入 `tid_tx` 以回传线程 ID。
/// 返回：无；图标创建失败时仍保留事件循环，避免通道发送端报错。
fn run(
    icon_path: String,
    labels: TrayLabels,
    visible: bool,
    game: bool,
    commands: Receiver<TrayCommand>,
    #[cfg(windows)] tid_tx: mpsc::SyncSender<u32>,
) {
    #[cfg(windows)]
    {
        // 先强制创建本线程 Win32 消息队列，再回传线程 ID，确保宿主立刻 PostThreadMessageW 不会失败。
        let mut init_msg = MSG::default();
        unsafe {
            let _ = PeekMessageW(&mut init_msg, None, 0, 0, PM_NOREMOVE);
            let _ = tid_tx.send(GetCurrentThreadId());
        }
    }

    #[cfg(target_os = "linux")]
    {
        // tray-icon/muda 在 Linux 依赖 GTK；须在创建菜单前初始化。
        if let Err(error) = gtk::init() {
            tracing::warn!("初始化 GTK 失败，系统托盘不可用: {error}");
            // 仍继续泵命令，避免宿主通道阻塞；但不创建图标。
            loop {
                match commands.recv() {
                    Ok(TrayCommand::Exit) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        }
    }
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(|event: MenuEvent| {
        let command = match event.id().0.as_str() {
            "show_settings" => AppCommand::ShowSettings,
            "check_update" => AppCommand::CheckForUpdates,
            "refresh" => AppCommand::RefreshCandidates,
            "reregister" => AppCommand::ReregisterHotkeys,
            "toggle_game_mode" => AppCommand::ToggleGameMode,
            "exit" => AppCommand::ExitProgram,
            _ => return,
        };
        app_command::send(command);
    })));
    TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
        if matches!(event, TrayIconEvent::DoubleClick { .. }) {
            app_command::send(AppCommand::ToggleSearchBar);
        }
    }));

    let mut tray = build(&icon_path, &labels, visible, game);
    if tray.is_none() {
        tracing::warn!("创建系统托盘失败，图标保持隐藏");
    }

    if drain_commands(&commands, &mut tray) {
        #[cfg(target_os = "linux")]
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
        return;
    }

    #[cfg(windows)]
    {
        let mut message = MSG::default();
        while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
            if message.message == WM_QUIT {
                break;
            }
            if message.message == WM_APP {
                if drain_commands(&commands, &mut tray) {
                    return;
                }
                continue;
            }
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if drain_commands(&commands, &mut tray) {
                return;
            }
        }
        drop(tray.take());
    }

    #[cfg(target_os = "linux")]
    {
        loop {
            if drain_commands(&commands, &mut tray) {
                while gtk::events_pending() {
                    gtk::main_iteration_do(false);
                }
                return;
            }
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        loop {
            match commands.recv() {
                Ok(command) => {
                    if apply_command(command, &mut tray) {
                        return;
                    }
                }
                Err(_) => {
                    drop(tray.take());
                    return;
                }
            }
        }
    }
}

/// 创建托盘图标与菜单。
///
/// 参数：icon_path - 图标文件；labels - 菜单文案；visible/game - 初始状态。
/// 返回：图标与菜单句柄；任一创建步骤失败时为 None。
fn load_tray_icon(icon_path: &str) -> Option<Icon> {
    #[cfg(windows)]
    {
        return Icon::from_path(icon_path, None)
            .map_err(|error| tracing::warn!("加载托盘图标失败: {error}"))
            .ok();
    }
    #[cfg(target_os = "linux")]
    {
        // Linux tray-icon 需要 RGBA；优先读 png，失败再尝试任意 image crate 能解的格式。
        let path = std::path::Path::new(icon_path);
        let img = image::open(path)
            .map_err(|error| tracing::warn!("加载托盘图标失败: {error}"))
            .ok()?
            .into_rgba8();
        let (w, h) = (img.width(), img.height());
        return Icon::from_rgba(img.into_raw(), w, h)
            .map_err(|error| tracing::warn!("创建托盘图标失败: {error}"))
            .ok();
    }
    #[allow(unreachable_code)]
    None
}

fn build(
    icon_path: &str,
    labels: &TrayLabels,
    visible: bool,
    game: bool,
) -> Option<(TrayIcon, TrayItems)> {
    let show_settings = MenuItem::with_id("show_settings", &labels.show_settings, true, None);
    let check_update = MenuItem::with_id("check_update", &labels.check_update, true, None);
    let refresh = MenuItem::with_id("refresh", &labels.refresh, true, None);
    let reregister = MenuItem::with_id("reregister", &labels.reregister, true, None);
    let game_mode = CheckMenuItem::with_id("toggle_game_mode", &labels.game_mode, true, game, None);
    let exit = MenuItem::with_id("exit", &labels.exit, true, None);

    let menu = Menu::new();
    let built = menu
        .append(&show_settings)
        .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
        .and_then(|_| menu.append(&check_update))
        .and_then(|_| menu.append(&refresh))
        .and_then(|_| menu.append(&reregister))
        .and_then(|_| menu.append(&game_mode))
        .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
        .and_then(|_| menu.append(&exit));
    if let Err(error) = built {
        tracing::warn!("构建托盘菜单失败: {error}");
        return None;
    }

    let icon = load_tray_icon(icon_path)?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon)
        .with_tooltip("Hare")
        .with_menu_on_left_click(false)
        .build()
        .map_err(|error| tracing::warn!("创建托盘图标失败: {error}"))
        .ok()?;
    if let Err(error) = tray.set_visible(visible) {
        tracing::warn!("设置托盘初始可见性失败: {error}");
    }
    tracing::info!("系统托盘已创建");

    Some((
        tray,
        TrayItems {
            show_settings,
            check_update,
            refresh,
            reregister,
            game_mode,
            exit,
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::{Tray, TrayCommand, TrayLabels, drain_commands};

    /// 构造测试用托盘菜单文案快照。
    fn sample_labels() -> TrayLabels {
        TrayLabels {
            show_settings: "Settings".to_string(),
            check_update: "Check update".to_string(),
            refresh: "Refresh".to_string(),
            reregister: "Reregister".to_string(),
            game_mode: "Game mode".to_string(),
            exit: "Exit".to_string(),
        }
    }

    #[test]
    fn drain_commands_exits_on_exit_and_channel_disconnect() {
        let (tx, rx) = mpsc::channel();
        let mut tray = None;

        assert!(!drain_commands(&rx, &mut tray));
        tx.send(TrayCommand::Visible(true)).unwrap();
        tx.send(TrayCommand::Game(true)).unwrap();
        tx.send(TrayCommand::Labels(sample_labels())).unwrap();
        assert!(!drain_commands(&rx, &mut tray));

        tx.send(TrayCommand::Exit).unwrap();
        assert!(drain_commands(&rx, &mut tray));

        let (tx2, rx2) = mpsc::channel::<TrayCommand>();
        drop(tx2);
        assert!(
            drain_commands(&rx2, &mut tray),
            "通道断开后 drain_commands 必须返回 true 以退出循环"
        );
    }

    #[test]
    fn tray_shutdown_wakes_and_joins_thread_promptly() {
        let mut tray =
            Tray::new(String::new(), sample_labels(), false, false).expect("spawn tray thread");
        tray.set_visible(false);
        tray.set_game(true);
        tray.set_labels(sample_labels());

        let started = Instant::now();
        tray.shutdown();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown 应立即唤醒并汇合托盘线程"
        );
        // 幂等重复调用不得阻塞或 panic。
        tray.shutdown();
    }
}
