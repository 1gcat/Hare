//! 特权索引守护进程定位与受控 UAC 安装/卸载运维封装模块。
//!
//! 仅由 `file-search` 设置页配置动作与状态诊断调用；严格限定同目录 `hare-fs-daemon.exe`
//! 与 `filesearch_winfs::ServiceOp` 闭合白名单枚举，严禁通过环境变量、PATH 或任意字符串拼接命令行。

use crate::core::i18n::I18nManager;
use serde_json::{json, Value};
#[cfg(windows)]
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// 守护进程可执行文件名（主程序同级目录发布）。
#[cfg(windows)]
const DAEMON_EXE_NAME: &str = "hare-fs-daemon.exe";

/// 配置动作返回给设置页的结构化诊断负载（对齐 `SettingsView::parse_action_feedback`）。
///
/// 仅在 `file-search` 及其后端/服务运维动作之间流转，不持久化到配置存储。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionFeedbackPayload {
    /// 动作执行是否成功。
    pub success: bool,
    /// 一句话摘要说明文本。
    pub message: String,
    /// 逐条附加诊断信息（如卷数量、已索引条目数、二进制路径等）。
    pub details: Vec<String>,
}

impl ActionFeedbackPayload {
    /// 构造成功反馈载荷。
    pub fn ok(message: impl Into<String>, details: Vec<String>) -> Self {
        Self {
            success: true,
            message: message.into(),
            details,
        }
    }

    /// 构造失败反馈载荷。
    pub fn err(message: impl Into<String>, details: Vec<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            details,
        }
    }

    /// 序列化为设置页约定 JSON 对象 `{ "success", "message", "details" }`。
    pub fn into_json(self) -> Value {
        json!({
            "success": self.success,
            "message": self.message,
            "details": self.details,
        })
    }
}

/// 从给定宿主进程路径推导同级目录下的 `hare-fs-daemon.exe` 绝对路径。
///
/// 仅校验父目录同级文件，绝不回落 `PATH` 或用户可控环境变量。
#[cfg(windows)]
pub(crate) fn sibling_daemon_exe(current_exe: &Path) -> Option<PathBuf> {
    let parent = current_exe.parent()?;
    let candidate = parent.join(DAEMON_EXE_NAME);
    (candidate.is_absolute() && candidate.is_file()).then_some(candidate)
}

/// 定位当前部署模式对应的服务归属标识（portable 与 installer 区分，决定服务升级/卸载权限边界）。
#[cfg(windows)]
pub(crate) fn current_service_owner() -> filesearch_winfs::ServiceOwner {
    if cfg!(feature = "portable") {
        filesearch_winfs::ServiceOwner::Portable
    } else {
        filesearch_winfs::ServiceOwner::Installer
    }
}

/// 定位待执行的 `hare-fs-daemon.exe`（安装必须严格取主程序同级目录；卸载在同级缺失时仅回退已知受保护 ProgramFiles 目录）。
#[cfg(windows)]
fn locate_daemon_for_op(
    allow_installed_fallback: bool,
    lang: &str,
    i18n: &I18nManager,
) -> Result<PathBuf, ActionFeedbackPayload> {
    let current_exe = std::env::current_exe().map_err(|e| {
        ActionFeedbackPayload::err(
            i18n.t(lang, "file-search.service.resolveExeFailed"),
            vec![e.to_string()],
        )
    })?;

    if let Some(sibling) = sibling_daemon_exe(&current_exe) {
        return Ok(sibling);
    }

    if allow_installed_fallback {
        if let Ok(installed) = filesearch_winfs::known_folders::program_files_daemon_path() {
            if installed.is_absolute() && installed.is_file() {
                return Ok(installed);
            }
        }
    }

    let expected = current_exe
        .parent()
        .map(|p| p.join(DAEMON_EXE_NAME))
        .unwrap_or_else(|| PathBuf::from(DAEMON_EXE_NAME));
    Err(ActionFeedbackPayload::err(
        i18n.t(lang, "file-search.service.daemonNotFound"),
        vec![format!("Expected path: {}", expected.display())],
    ))
}

/// 查询当前 NTFS 服务状态摘要（无需管理员权限）。
#[cfg(windows)]
pub async fn query_scm_status(
    lang: &str,
    i18n: &I18nManager,
) -> Result<filesearch_winfs::ServiceState, String> {
    let result = crate::runtime::spawn_blocking(|| {
        filesearch_winfs::service_state(filesearch_winfs::SERVICE_NAME)
    })
    .await;

    match result {
        Ok(Ok(state)) => Ok(state),
        Ok(Err(e)) => Err(e.to_string()),
        Err(e) => {
            let err_str = e.to_string();
            Err(i18n.t_args(
                lang,
                "file-search.service.scmTaskPanicked",
                &[("error", err_str.as_str())],
            ))
        }
    }
}

/// 将 Windows SCM 服务状态映射为面向用户的可读文案。
#[cfg(windows)]
pub(crate) fn format_service_state(
    state: filesearch_winfs::ServiceState,
    lang: &str,
    i18n: &I18nManager,
) -> String {
    use filesearch_winfs::ServiceState;
    let key = match state {
        ServiceState::NotInstalled => "file-search.service.state.notInstalled",
        ServiceState::Disabled => "file-search.service.state.disabled",
        ServiceState::Stopped => "file-search.service.state.stopped",
        ServiceState::Starting => "file-search.service.state.starting",
        ServiceState::Running => "file-search.service.state.running",
        ServiceState::Stopping => "file-search.service.state.stopping",
        ServiceState::Paused => "file-search.service.state.paused",
    };
    i18n.t(lang, key)
}

/// 阻塞线程池内执行的结果类型：区分路径定位失败（`Err(feedback)`）与提权命令执行结果（`Ok(...)`）。
#[cfg(windows)]
type BlockingDaemonOutcome =
    Result<(String, Result<u32, filesearch_winfs::WinfsError>), ActionFeedbackPayload>;

/// 在 `spawn_blocking` 阻塞池上统一定位 `hare-fs-daemon.exe` 并执行受控白名单提权运维操作。
#[cfg(windows)]
async fn run_elevated_op(
    op: filesearch_winfs::ServiceOp,
    allow_installed_fallback: bool,
    lang: &str,
    i18n: &Arc<I18nManager>,
) -> Result<(String, Result<u32, filesearch_winfs::WinfsError>), ActionFeedbackPayload> {
    let lang_owned = lang.to_string();
    let i18n_for_task = Arc::clone(i18n);
    let join_res: Result<BlockingDaemonOutcome, tokio::task::JoinError> =
        crate::runtime::spawn_blocking(move || {
            let daemon_exe =
                match locate_daemon_for_op(allow_installed_fallback, &lang_owned, &i18n_for_task) {
                    Ok(path) => path,
                    Err(feedback) => return Err(feedback),
                };
            let exe_display = daemon_exe.display().to_string();
            let exec_res = filesearch_winfs::run_daemon_elevated(&daemon_exe, op);
            Ok((exe_display, exec_res))
        })
        .await;

    match join_res {
        Ok(outcome) => outcome,
        Err(e) => {
            let err_str = e.to_string();
            Err(ActionFeedbackPayload::err(
                i18n.t_args(
                    lang,
                    "file-search.service.elevatedTaskFailed",
                    &[("error", err_str.as_str())],
                ),
                Vec::new(),
            ))
        }
    }
}

/// 通过 UAC 提权执行白名单 NTFS 索引服务安装或升级。
///
/// 定位同级 `hare-fs-daemon.exe` 与等待提权子进程均在 `crate::runtime::spawn_blocking` 中执行，避免阻塞异步工作线程。
#[cfg(windows)]
pub async fn install_service(lang: &str, i18n: &Arc<I18nManager>) -> ActionFeedbackPayload {
    let owner = current_service_owner();
    let op = filesearch_winfs::ServiceOp::Install {
        owner,
        force: false,
    };

    let (exe_display, exec_res) = match run_elevated_op(op, false, lang, i18n).await {
        Ok(ok) => ok,
        Err(feedback) => return feedback,
    };

    match exec_res {
        Ok(0) => ActionFeedbackPayload::ok(
            i18n.t(lang, "file-search.service.installSuccess"),
            vec![
                format!("Service: {}", filesearch_winfs::SERVICE_NAME),
                format!("Owner: {}", owner),
                format!("Binary: {exe_display}"),
            ],
        ),
        Ok(code) => {
            let code_str = code.to_string();
            ActionFeedbackPayload::err(
                i18n.t_args(
                    lang,
                    "file-search.service.installNonZero",
                    &[("code", code_str.as_str())],
                ),
                vec![format!("Binary: {exe_display}")],
            )
        }
        Err(filesearch_winfs::WinfsError::ElevationCancelled) => ActionFeedbackPayload::err(
            i18n.t(lang, "file-search.service.installCancelled"),
            Vec::new(),
        ),
        Err(e) => {
            let err_str = e.to_string();
            ActionFeedbackPayload::err(
                i18n.t_args(
                    lang,
                    "file-search.service.installFailed",
                    &[("error", err_str.as_str())],
                ),
                vec![format!("Binary: {exe_display}")],
            )
        }
    }
}

/// 非 Windows 平台的安装占位返回（永不调用平台特权接口）。
#[cfg(not(windows))]
pub async fn install_service(lang: &str, i18n: &Arc<I18nManager>) -> ActionFeedbackPayload {
    ActionFeedbackPayload::err(i18n.t(lang, "file-search.service.windowsOnly"), Vec::new())
}

/// 通过 UAC 提权执行白名单 NTFS 索引服务停止与卸载。
///
/// 设置页用户显式点击卸载时使用 `only_if_owner: None`，并将路径定位与阻塞等待卸载至 `spawn_blocking`。
#[cfg(windows)]
pub async fn uninstall_service(lang: &str, i18n: &Arc<I18nManager>) -> ActionFeedbackPayload {
    let op = filesearch_winfs::ServiceOp::Uninstall {
        only_if_owner: None,
    };

    let (exe_display, exec_res) = match run_elevated_op(op, true, lang, i18n).await {
        Ok(ok) => ok,
        Err(feedback) => return feedback,
    };

    match exec_res {
        Ok(0) => ActionFeedbackPayload::ok(
            i18n.t(lang, "file-search.service.uninstallSuccess"),
            vec![
                format!("Service: {}", filesearch_winfs::SERVICE_NAME),
                format!("Binary: {exe_display}"),
            ],
        ),
        Ok(code) => {
            let code_str = code.to_string();
            ActionFeedbackPayload::err(
                i18n.t_args(
                    lang,
                    "file-search.service.uninstallNonZero",
                    &[("code", code_str.as_str())],
                ),
                vec![format!("Binary: {exe_display}")],
            )
        }
        Err(filesearch_winfs::WinfsError::ElevationCancelled) => ActionFeedbackPayload::err(
            i18n.t(lang, "file-search.service.uninstallCancelled"),
            Vec::new(),
        ),
        Err(e) => {
            let err_str = e.to_string();
            ActionFeedbackPayload::err(
                i18n.t_args(
                    lang,
                    "file-search.service.uninstallFailed",
                    &[("error", err_str.as_str())],
                ),
                vec![format!("Binary: {exe_display}")],
            )
        }
    }
}

/// 非 Windows 平台的卸载占位返回。
#[cfg(not(windows))]
pub async fn uninstall_service(lang: &str, i18n: &Arc<I18nManager>) -> ActionFeedbackPayload {
    ActionFeedbackPayload::err(i18n.t(lang, "file-search.service.windowsOnly"), Vec::new())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn sibling_daemon_exe_requires_existing_regular_file_next_to_exe() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let fake_exe = temp.path().join("hare.exe");
        std::fs::write(&fake_exe, b"exe").expect("write dummy main exe");

        assert!(sibling_daemon_exe(&fake_exe).is_none());

        let daemon_path = temp.path().join(DAEMON_EXE_NAME);
        std::fs::write(&daemon_path, b"daemon").expect("write dummy daemon exe");
        assert_eq!(sibling_daemon_exe(&fake_exe), Some(daemon_path));
    }
}
