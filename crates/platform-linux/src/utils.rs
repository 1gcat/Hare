//! Linux 平台工具函数。

use std::path::{Path, PathBuf};

/// 当前进程可执行文件所在目录。
pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}
