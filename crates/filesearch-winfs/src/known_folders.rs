//! Windows Known Folders 解析与受保护服务数据目录 ACL 加固模块。
//!
//! 严禁读取可被普通用户篡改的 `%ProgramFiles%` / `%ProgramData%` 环境变量，
//! 所有路径均直接经 `SHGetKnownFolderPath` 从系统注册存储解析。

use core::ffi::c_void;
use core::mem::zeroed;
use core::ptr;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACL, CreateWellKnownSid, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, WinBuiltinAdministratorsSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandle, OPEN_EXISTING, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows_sys::core::{GUID, PWSTR};

use crate::elevation::is_elevated;
use crate::error::{WinError, WinfsError, last_error};
use crate::util::{OwnedHandle, OwnedSecurityDescriptor, path_to_wide_nul};

/// 受保护数据目录 SDDL：禁用父目录继承，仅授予 `SYSTEM` 与 `Administrators` 完全控制（含对象与容器继承）。
const PRIVILEGED_DIR_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Win32 目录属性位（`FILE_ATTRIBUTE_DIRECTORY`）。
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// Win32 重解析点属性位（`FILE_ATTRIBUTE_REPARSE_POINT`），用于拒绝遍历或加固符号链接与目录联接。
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
/// Win32 SID 最大字节数（`SECURITY_MAX_SID_SIZE`），为 4 字节（`DWORD`）整数倍。
const MAX_SID_SIZE: usize = 68;
const _: () = assert!(MAX_SID_SIZE.is_multiple_of(4));

/// Hare 文件搜索子目录相对路径片段。
const SUBDIR_COMPANY: &str = "Hare";
const SUBDIR_COMPONENT: &str = "FileSearch";
const DAEMON_EXE_NAME: &str = "hare-fs-daemon.exe";

/// 经 `SHGetKnownFolderPath` 解析指定 Known Folder 路径，不依赖进程环境变量。
///
/// 参数：`folder_id` 为系统 `FOLDERID_*` GUID；`context` 为错误上下文标签。
/// 返回：系统注册的绝对路径；失败时返回 [`WinError`]。
pub(crate) fn known_folder_path(
    folder_id: &GUID,
    context: &'static str,
) -> Result<PathBuf, WinError> {
    let mut path: PWSTR = ptr::null_mut();
    // SAFETY: `folder_id` 为静态已知 GUID，`path` 为有效输出指针；空令牌表示按系统默认视图查询。
    let hr = unsafe {
        SHGetKnownFolderPath(
            folder_id,
            KF_FLAG_DEFAULT as u32,
            ptr::null_mut(),
            &mut path,
        )
    };
    let result = if hr < 0 || path.is_null() {
        Err(WinError {
            code: hr as u32,
            context,
        })
    } else {
        let mut len = 0usize;
        // SAFETY: `SHGetKnownFolderPath` 成功返回时 `path` 指向以 NUL 结尾的 UTF-16 串。
        while unsafe { *path.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: 前 `len` 个 UTF-16 单元已在上方扫描确认在 NUL 之前。
        let wide = unsafe { core::slice::from_raw_parts(path, len) };
        Ok(PathBuf::from(OsString::from_wide(wide)))
    };
    // SAFETY: `SHGetKnownFolderPath` 使用 `CoTaskMemAlloc` 分配（含失败路径可传 null），须用 `CoTaskMemFree` 释放。
    unsafe { CoTaskMemFree(path.cast()) };
    result
}

/// 解析受保护的守护进程安装根目录：`<KnownProgramFiles>\Hare\FileSearch`。
///
/// 失败时返回 [`WinfsError::Win32`]。
pub fn program_files_root() -> Result<PathBuf, WinfsError> {
    let base = known_folder_path(&FOLDERID_ProgramFiles, "SHGetKnownFolderPath(ProgramFiles)")?;
    Ok(base.join(SUBDIR_COMPANY).join(SUBDIR_COMPONENT))
}

/// 解析守护进程二进制目标路径：`<KnownProgramFiles>\Hare\FileSearch\hare-fs-daemon.exe`。
///
/// 失败时返回 [`WinfsError::Win32`]。
pub fn program_files_daemon_path() -> Result<PathBuf, WinfsError> {
    Ok(program_files_root()?.join(DAEMON_EXE_NAME))
}

/// 解析守护进程受保护数据根目录：`<KnownProgramData>\Hare\FileSearch`。
///
/// 失败时返回 [`WinfsError::Win32`]。
pub fn program_data_root() -> Result<PathBuf, WinfsError> {
    let base = known_folder_path(&FOLDERID_ProgramData, "SHGetKnownFolderPath(ProgramData)")?;
    Ok(base.join(SUBDIR_COMPANY).join(SUBDIR_COMPONENT))
}

/// 校验元数据必须为真实目录且非重解析点（禁止符号链接与 NTFS 目录联接）。
fn ensure_real_dir(path: &Path, meta: &std::fs::Metadata) -> Result<(), WinfsError> {
    if !meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(WinfsError::InvalidInput(format!(
            "refusing to traverse or harden non-directory or reparse point: {}",
            path.display()
        )));
    }
    Ok(())
}

/// 逐级检查并创建目标目录树，严禁跨越或创建于任何重解析点/符号链接之下。
fn ensure_directory_tree_no_reparse(dir: &Path) -> Result<(), WinfsError> {
    let mut cur = PathBuf::new();
    for comp in dir.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(WinfsError::InvalidInput(format!(
                    "refusing parent traversal in privileged directory path: {}",
                    dir.display()
                )));
            }
            Component::Normal(part) => {
                cur.push(part);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => ensure_real_dir(&cur, &meta)?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        match std::fs::create_dir(&cur) {
                            Ok(()) => {}
                            Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => {}
                            Err(ce) => return Err(ce.into()),
                        }
                        let meta = std::fs::symlink_metadata(&cur)?;
                        ensure_real_dir(&cur, &meta)?;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    Ok(())
}

/// 构造 4 字节（`DWORD`）对齐的 `BUILTIN\Administrators` 已知 SID 缓冲区。
///
/// 返回：初始化完成的 SID 缓冲区；`CreateWellKnownSid` 失败时返回 [`WinfsError::Win32`]。
fn builtin_admins_sid() -> Result<[u32; MAX_SID_SIZE / 4], WinfsError> {
    let mut admin_sid = [0u32; MAX_SID_SIZE / 4];
    let mut sid_len = MAX_SID_SIZE as u32;
    // SAFETY: `admin_sid` 按 `u32` 4 字节对齐且总容量为 `MAX_SID_SIZE`，内置管理员 SID 无需域 SID。
    let ok = unsafe {
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            ptr::null_mut(),
            admin_sid.as_mut_ptr().cast(),
            &mut sid_len,
        )
    };
    if ok == 0 {
        return Err(last_error("CreateWellKnownSid").into());
    }
    Ok(admin_sid)
}

/// 以不跟随重解析点的方式打开已存在文件或目录对象句柄（`FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`）。
///
/// 参数：`wide` 为以 NUL 结尾的 UTF-16 路径；`desired_access` 为请求的 Win32 访问掩码；`context` 为失败上下文标签。
/// 返回：成功返回 [`OwnedHandle`]；失败时立即捕获 `GetLastError()` 并返回 [`WinError`]。
fn open_object_no_reparse(
    wide: &[u16],
    desired_access: u32,
    context: &'static str,
) -> Result<OwnedHandle, WinError> {
    // SAFETY: `wide` 以 NUL 结尾；`FILE_FLAG_OPEN_REPARSE_POINT` 确保打开路径对象自身而非其重定向目标。
    let raw_handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if raw_handle == INVALID_HANDLE_VALUE || raw_handle.is_null() {
        return Err(last_error(context));
    }
    Ok(OwnedHandle(raw_handle))
}

/// 通过 `CreateFileW(FILE_FLAG_OPEN_REPARSE_POINT)` 打开目录句柄并在句柄上原子校验与施加受保护 ACL。
///
/// 当 `set_owner_admins` 为 `true`（提权态）且首次以 `WRITE_OWNER` 打开遭 `ERROR_ACCESS_DENIED` 拒绝时，
/// 启用 `SeTakeOwnershipPrivilege` 先以最小 `WRITE_OWNER` 句柄将所有权收归 `BUILTIN\Administrators`，
/// 再重新打开完整句柄校验目录属性并写入受保护 DACL（抵御普通用户预创建受限目录的拒绝服务攻击）。
///
/// 参数：`target` 为已创建的目录；`dacl` 为受保护 ACL；`set_owner_admins` 为 `true` 时同时将 Owner 设为 `BUILTIN\Administrators`。
fn harden_directory_handle(
    target: &Path,
    dacl: *mut ACL,
    set_owner_admins: bool,
) -> Result<(), WinfsError> {
    let wide = path_to_wide_nul(target);
    let mut admin_sid = if set_owner_admins {
        Some(builtin_admins_sid()?)
    } else {
        None
    };

    let desired_access = READ_CONTROL | WRITE_DAC | if set_owner_admins { WRITE_OWNER } else { 0 };
    let handle = match open_object_no_reparse(
        &wide,
        desired_access,
        "CreateFileW (harden_directory_handle)",
    ) {
        Ok(h) => h,
        Err(err) if err.code == ERROR_ACCESS_DENIED && set_owner_admins => {
            crate::elevation::enable_take_ownership_privilege()?;
            let owner_handle =
                open_object_no_reparse(&wide, WRITE_OWNER, "CreateFileW (take_ownership)")?;
            let owner_ptr = admin_sid
                .as_mut()
                .expect("admin_sid initialized when set_owner_admins is true")
                .as_mut_ptr()
                .cast();
            // SAFETY: `owner_handle.0` 以 `FILE_FLAG_OPEN_REPARSE_POINT | WRITE_OWNER` 打开，
            // 仅修改路径对象自身的 Owner 为 `BUILTIN\Administrators`，不跟随符号链接或联接。
            let rc = unsafe {
                SetSecurityInfo(
                    owner_handle.0,
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION,
                    owner_ptr,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            drop(owner_handle);
            if rc != 0 {
                return Err(WinfsError::win32(rc, "SetSecurityInfo (take_ownership)"));
            }
            open_object_no_reparse(
                &wide,
                desired_access,
                "CreateFileW (harden_directory_handle retry)",
            )?
        }
        Err(err) => return Err(err.into()),
    };

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    // SAFETY: `handle.0` 为存活句柄，`info` 为栈上可写结构体。
    if unsafe { GetFileInformationByHandle(handle.0, &mut info) } == 0 {
        return Err(last_error("GetFileInformationByHandle").into());
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    {
        return Err(WinfsError::InvalidInput(format!(
            "opened target handle is not a real directory: {}",
            target.display()
        )));
    }

    let (sec_info, owner_ptr) = if let Some(sid) = admin_sid.as_mut() {
        (
            DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION
                | OWNER_SECURITY_INFORMATION,
            sid.as_mut_ptr().cast(),
        )
    } else {
        (
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
        )
    };

    // 通过句柄调用 `SetSecurityInfo` 消除路径名竞争窗；`PROTECTED_DACL_SECURITY_INFORMATION` 阻断父目录继承。
    // SAFETY: `handle.0` 为已打开并校验过的真实目录句柄，`dacl` 在外层 `OwnedSecurityDescriptor` 存活期间有效。
    let rc = unsafe {
        SetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            sec_info,
            owner_ptr,
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(WinfsError::win32(rc, "SetSecurityInfo"));
    }
    Ok(())
}

/// 校验文件或目录对象自身的 Owner SID 是否属于特权账户（`LocalSystem` 或 `BuiltinAdministrators`）。
///
/// 通过 `CreateFileW(READ_CONTROL, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)`
/// 打开对象句柄并拒绝任意重解析点（符号链接/NTFS 目录联接），供 `filesearch-daemon` 在读取或信任
/// `service.json`、数据目录及磁盘快照文件前执行 Fail-Closed 属主核验。
///
/// 参数：`path` 为待核验的文件或目录绝对路径。
/// 返回：属主为 `LocalSystem` 或 `BuiltinAdministrators` 返回 `Ok(true)`，其他属主或无属主返回 `Ok(false)`；
/// 路径为空或指向重解析点返回 [`WinfsError::InvalidInput`]；Win32 打开或查询失败返回 [`WinfsError::Win32`]。
pub fn verify_path_owner_is_privileged(path: &Path) -> Result<bool, WinfsError> {
    if path.as_os_str().is_empty() {
        return Err(WinfsError::InvalidInput(
            "path for owner verification must not be empty".to_string(),
        ));
    }

    let wide = path_to_wide_nul(path);
    let handle = open_object_no_reparse(
        &wide,
        READ_CONTROL,
        "CreateFileW (verify_path_owner_is_privileged)",
    )?;

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    // SAFETY: `handle.0` 为有效存活句柄，`info` 为栈上可写结构体。
    if unsafe { GetFileInformationByHandle(handle.0, &mut info) } == 0 {
        return Err(last_error("GetFileInformationByHandle (owner check)").into());
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(WinfsError::InvalidInput(format!(
            "refusing to trust reparse point during owner check: {}",
            path.display()
        )));
    }

    let mut owner: *mut c_void = ptr::null_mut();
    let mut sd: *mut c_void = ptr::null_mut();
    // SAFETY: `handle.0` 为已打开的文件/目录句柄，输出 `sd` 在下方精确经 `LocalFree` 释放一次。
    let rc = unsafe {
        GetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sd,
        )
    };
    if rc != 0 {
        return Err(WinfsError::win32(rc, "GetSecurityInfo (owner check)"));
    }

    let verdict = if owner.is_null() {
        Ok(false)
    } else {
        // SAFETY: `GetSecurityInfo` 成功且 `owner` 非空时，其指向 `sd` 内对齐的有效 SID。
        unsafe { crate::pipe_trust::is_sid_privileged(owner) }
    };

    if !sd.is_null() {
        // SAFETY: `sd` 由 `GetSecurityInfo` 分配，必须用 `LocalFree` 释放。
        unsafe {
            LocalFree(sd);
        }
    }

    verdict
}

/// 收集位于系统 `ProgramData` 根目录之下且在 `dir` 之前的所有新建/已有子目录父级（如 `C:\ProgramData\Hare`）。
///
/// 绝不包含 `ProgramData` 根目录自身。
fn program_data_sub_ancestors(dir: &Path) -> Vec<PathBuf> {
    let Ok(program_data_base) =
        known_folder_path(&FOLDERID_ProgramData, "SHGetKnownFolderPath(ProgramData)")
    else {
        return Vec::new();
    };
    let Ok(rel) = dir.strip_prefix(&program_data_base) else {
        return Vec::new();
    };
    let mut ancestors = Vec::new();
    let mut cur = program_data_base;
    let parts: Vec<_> = rel.components().collect();
    if parts.len() > 1 {
        for comp in &parts[..parts.len() - 1] {
            cur.push(comp.as_os_str());
            ancestors.push(cur.clone());
        }
    }
    ancestors
}

/// 确保 `dir` 目录存在，并对其施加仅允许 `SYSTEM` 与 `Administrators` 完全控制的受保护 DACL。
///
/// - 逐级检查路径前缀，拒绝任何重解析点/符号链接/目录联接；
/// - 使用句柄级 `SetSecurityInfo` 消除路径名 TOCTOU；
/// - 当当前进程处于提权态时，同时将 `dir`（以及位于 `ProgramData` 下的父子目录如 `Hare`）Owner 收归 `BUILTIN\Administrators`。
///
/// DACL SDDL：`D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`。
/// 参数：`dir` 为待创建/加固的数据目录路径。
/// 失败时返回 [`WinfsError`]。
pub fn ensure_privileged_data_dir(dir: &Path) -> Result<(), WinfsError> {
    if dir.as_os_str().is_empty() {
        return Err(WinfsError::InvalidInput(
            "privileged data directory path must not be empty".to_string(),
        ));
    }

    ensure_directory_tree_no_reparse(dir)?;

    let sd = OwnedSecurityDescriptor::from_sddl(PRIVILEGED_DIR_SDDL)?;
    let mut dacl_present = 0;
    let mut p_dacl: *mut ACL = ptr::null_mut();
    let mut dacl_defaulted = 0;
    // SAFETY: `sd.ptr` 为刚转换得到的有效自相对安全描述符；各输出指针均为栈上有效变量。
    let ok = unsafe {
        GetSecurityDescriptorDacl(sd.ptr, &mut dacl_present, &mut p_dacl, &mut dacl_defaulted)
    };
    if ok == 0 {
        return Err(last_error("GetSecurityDescriptorDacl").into());
    }
    if dacl_present == 0 || p_dacl.is_null() {
        return Err(WinfsError::InvalidInput(
            "privileged directory SDDL produced no DACL".to_string(),
        ));
    }

    let elevated = is_elevated();
    if elevated {
        for ancestor in program_data_sub_ancestors(dir) {
            harden_directory_handle(&ancestor, p_dacl, true)?;
        }
    }
    harden_directory_handle(dir, p_dacl, elevated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, SetFileSecurityW};

    use crate::test_support::{Scratch, junction, read_dacl_sddl};

    const ENV_CHILD: &str = "HARE_FS_TEST_KNOWN_FOLDERS_CHILD";

    #[test]
    fn known_folders_ignore_forged_env_vars() {
        if std::env::var_os(ENV_CHILD).is_some() {
            let daemon = program_files_daemon_path().expect("daemon path");
            let data = program_data_root().expect("data root");
            assert!(
                daemon.ends_with(
                    Path::new("Hare")
                        .join("FileSearch")
                        .join("hare-fs-daemon.exe")
                ),
                "unexpected daemon path: {}",
                daemon.display()
            );
            assert!(
                data.ends_with(Path::new("Hare").join("FileSearch")),
                "unexpected data root: {}",
                data.display()
            );
            assert!(daemon.is_absolute() && data.is_absolute());
            let fake_root = std::env::temp_dir();
            assert!(!daemon.starts_with(&fake_root));
            assert!(!data.starts_with(&fake_root));
            return;
        }

        let daemon = program_files_daemon_path().expect("daemon path");
        let data = program_data_root().expect("data root");
        assert!(
            daemon.ends_with(
                Path::new("Hare")
                    .join("FileSearch")
                    .join("hare-fs-daemon.exe")
            ),
            "unexpected daemon path: {}",
            daemon.display()
        );
        assert!(
            data.ends_with(Path::new("Hare").join("FileSearch")),
            "unexpected data root: {}",
            data.display()
        );
        assert!(daemon.is_absolute() && data.is_absolute());

        let fake = std::env::temp_dir();
        let output = Command::new(std::env::current_exe().expect("current test exe"))
            .args([
                "--exact",
                "known_folders::tests::known_folders_ignore_forged_env_vars",
                "--test-threads=1",
            ])
            .env(ENV_CHILD, "1")
            .env("ProgramFiles", &fake)
            .env("ProgramW6432", &fake)
            .env("ProgramData", &fake)
            .env("ALLUSERSPROFILE", &fake)
            .output()
            .expect("spawn child test");
        assert!(
            output.status.success(),
            "forged env child check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn ensure_privileged_data_dir_sets_protected_system_and_admins_dacl() {
        let scratch = Scratch::new("privdir");
        let dir = scratch.0.join("sub");

        ensure_privileged_data_dir(&dir).expect("ensure_privileged_data_dir must succeed");
        assert!(dir.is_dir());

        let sddl = read_dacl_sddl(&dir);

        // 在断言前先把目录 DACL 恢复为可删除，防止测试失败或非提权运行时残留不可删临时目录。
        let wide_dir = path_to_wide_nul(&dir);
        if let Ok(reset_sd) = OwnedSecurityDescriptor::from_sddl("D:(A;OICI;FA;;;WD)") {
            // SAFETY: 当前用户作为目录创建者或管理员拥有 `WRITE_DAC`，可恢复自身删除权限。
            unsafe {
                SetFileSecurityW(wide_dir.as_ptr(), DACL_SECURITY_INFORMATION, reset_sd.ptr);
            }
        }

        assert!(
            sddl == "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
                || sddl == "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            "unexpected DACL SDDL: {sddl}"
        );
    }

    #[test]
    fn ensure_privileged_data_dir_rejects_reparse_point() {
        let scratch = Scratch::new("privdir-junction");
        let target = scratch.0.join("target");
        std::fs::create_dir(&target).expect("create target");
        let link = scratch.0.join("link");
        junction(&link, &target);

        let err = ensure_privileged_data_dir(&link)
            .expect_err("reparse point must be rejected before SetSecurityInfo");
        assert!(matches!(err, WinfsError::InvalidInput(_)));
    }

    #[test]
    fn ensure_privileged_data_dir_rejects_ancestor_junction_without_creating_child() {
        let scratch = Scratch::new("privdir-ancestor-junction");
        let target = scratch.0.join("target");
        std::fs::create_dir(&target).expect("create target");
        let ancestor_link = scratch.0.join("Hare");
        junction(&ancestor_link, &target);

        let child_inside_junction = ancestor_link.join("FileSearch");
        let err = ensure_privileged_data_dir(&child_inside_junction)
            .expect_err("ancestor junction must be rejected before creating or hardening child");
        assert!(matches!(err, WinfsError::InvalidInput(_)));
        assert!(
            !target.join("FileSearch").exists(),
            "child directory must never be created inside junction target"
        );
    }

    #[test]
    fn program_data_sub_ancestors_excludes_program_data_root_and_leaf() {
        let base = known_folder_path(&FOLDERID_ProgramData, "test").expect("ProgramData");
        let root = program_data_root().expect("program_data_root");
        let ancestors = program_data_sub_ancestors(&root);
        assert_eq!(ancestors, vec![base.join(SUBDIR_COMPANY)]);
        assert!(!ancestors.contains(&base));
        assert!(!ancestors.contains(&root));
        assert!(program_data_sub_ancestors(&base).is_empty());
    }

    #[test]
    fn verify_path_owner_is_privileged_handles_files_dirs_junctions_and_missing() {
        use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;

        let scratch = Scratch::new("owner-check");
        let file = scratch.0.join("meta.json");
        std::fs::write(&file, b"{}").expect("write file");

        // 空路径返回 InvalidInput
        assert!(matches!(
            verify_path_owner_is_privileged(Path::new("")),
            Err(WinfsError::InvalidInput(_))
        ));

        // 缺失路径返回 ERROR_FILE_NOT_FOUND
        let missing = scratch.0.join("does-not-exist.json");
        let err = verify_path_owner_is_privileged(&missing).expect_err("missing path must fail");
        assert_eq!(err.win32_code(), Some(ERROR_FILE_NOT_FOUND));

        // 重解析点（目录联接）必须被拒绝
        let target = scratch.0.join("target");
        std::fs::create_dir(&target).expect("create target");
        let link = scratch.0.join("junction");
        junction(&link, &target);
        assert!(matches!(
            verify_path_owner_is_privileged(&link),
            Err(WinfsError::InvalidInput(_))
        ));

        // 普通文件与真实目录依据当前进程是否提权返回确定结果
        let file_priv = verify_path_owner_is_privileged(&file).expect("check file owner");
        let dir_priv = verify_path_owner_is_privileged(&target).expect("check dir owner");
        if is_elevated() {
            assert!(file_priv);
            assert!(dir_priv);
        } else {
            assert!(!file_priv);
            assert!(!dir_priv);
        }
    }
}
