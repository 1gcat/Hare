// Derived from `mustafaahci/goz` (MIT License). See `LICENSE-MIT` in this crate root.

//! `filesearch-winfs`: Hare 文件搜索引擎的薄 `unsafe` Win32 系统调用封装层。
//!
//! 契约边界：本 crate 仅处理原生 Win32 句柄、安全描述符与原始字节缓冲区，
//! 绝不解析任何 USN/MFT/FILE_LAYOUT 记录载荷（记录解析完全归属 `filesearch-core`），
//! 且严格保持零工作区内部依赖、零 `serde` 依赖。

/// 命名管道路径 —— 独立命名，避免与 Everything 或原版 goz 冲突。
pub const PIPE_NAME: &str = r"\\.\pipe\hare-fs-v1";

/// Windows 服务名称（SCM 注册名）。
pub const SERVICE_NAME: &str = "HareFileSearch";

/// Windows 服务显示名称。
pub const SERVICE_DISPLAY_NAME: &str = "Hare File Search Indexing Service";

mod error;
pub mod service_control;

#[cfg(windows)]
mod ioctl;
#[cfg(windows)]
mod util;

#[cfg(windows)]
pub mod admin;
#[cfg(windows)]
pub mod cancel_io;
#[cfg(windows)]
pub mod clock;
#[cfg(windows)]
pub mod device_notify;
#[cfg(windows)]
pub mod elevation;
#[cfg(windows)]
pub mod file_layout;
#[cfg(windows)]
pub mod file_stat;
#[cfg(windows)]
pub mod install;
#[cfg(windows)]
pub mod journal;
#[cfg(windows)]
pub mod known_folders;
#[cfg(windows)]
pub mod links;
#[cfg(windows)]
pub mod pages;
#[cfg(windows)]
pub mod pipe_sd;
#[cfg(windows)]
pub mod pipe_trust;
#[cfg(windows)]
pub mod service;
#[cfg(windows)]
pub mod time_zone;
#[cfg(windows)]
pub mod volume;
#[cfg(windows)]
pub mod working_set;

#[cfg(all(windows, test))]
mod test_support;

pub use error::{WinError, WinfsError};
pub use service_control::{ServiceOp, ServiceOwner, format_args};

#[cfg(windows)]
pub use admin::write_admin_only;
#[cfg(windows)]
pub use cancel_io::{ThreadIoHandle, cancel_synchronous_io, current_thread_io_handle};
#[cfg(windows)]
pub use clock::awake_time;
#[cfg(windows)]
pub use device_notify::{DeviceEvent, DeviceNotification};
#[cfg(windows)]
pub use elevation::{enable_volume_privileges, is_elevated};
#[cfg(windows)]
pub use file_layout::{query_file_layout, query_file_layout_raw};
#[cfg(windows)]
pub use file_stat::{FileStat, stat_file};
#[cfg(windows)]
pub use install::remove_at_reboot;
#[cfg(windows)]
pub use journal::{
    ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE,
    JournalInfo, JournalQuery, create_usn_journal, enum_usn_data, mft_record_count,
    query_usn_journal, read_usn_journal,
};
#[cfg(windows)]
pub use known_folders::{
    ensure_privileged_data_dir, program_data_root, program_files_daemon_path, program_files_root,
    verify_path_owner_is_privileged,
};
#[cfg(windows)]
pub use links::link_paths;
#[cfg(windows)]
pub use pages::{PAGE_BYTES, PAGES_ALIGN, decommit_tail, map_pages, unmap_pages};
#[cfg(windows)]
pub use pipe_sd::{
    PIPE_SDDL, PipeSecurity, create_hardened_pipe_sd, open_hardened_pipe_client_raw,
};
#[cfg(windows)]
pub use pipe_trust::verify_server_owner_is_privileged;
#[cfg(windows)]
pub use service::{ServiceState, service_state};
#[cfg(windows)]
pub use service_control::run_daemon_elevated;
#[cfg(windows)]
pub use time_zone::{TimeZone, first_day_of_week, short_date_order};
#[cfg(windows)]
pub use volume::{VolumeHandle, VolumeInfo, enumerate_volumes, open_volume, volume_total_bytes};
#[cfg(windows)]
pub use working_set::{pin_working_set, trim_working_set};
