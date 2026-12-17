//! 将内置语言包与图标复制到可执行文件目录，保证 GPUI 宿主启动时可直接加载。

use std::path::{Path, PathBuf};

fn main() {
    // QuickJS 在深调用链上需要比 Windows 默认 1MB 更大的主线程栈。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg=/STACK:16777216");
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let profile_dir = resolve_profile_dir(&out_dir);

    embed_windows_icon(&manifest.join("icons/icon.ico"), &out_dir);
    copy_json_locales(
        &manifest.join("../crates/hare-core/locales"),
        &profile_dir.join("locales"),
    );
    copy_directory(&manifest.join("icons"), &profile_dir.join("icons"));
}

/// 将 `.ico` 打包为标准 Win32 `.res`（`RT_GROUP_ICON` 资源 ID = 1）并链接进主程序二进制。
///
/// GPUI Windows 后端启动时通过 `LoadImageW(module, MAKEINTRESOURCEW(1), IMAGE_ICON, ...)`
/// 读取窗口类默认图标，同时 Windows 任务栏、资源管理器与 Alt+Tab 也依赖可执行文件图标资源。
/// 参数：ico_path - 源 `.ico` 文件路径；out_dir - Cargo `OUT_DIR`。
/// 返回：无；图标缺失或格式非法时中止构建。
fn embed_windows_icon(ico_path: &Path, out_dir: &Path) {
    println!("cargo:rerun-if-changed={}", ico_path.display());
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico = std::fs::read(ico_path)
        .unwrap_or_else(|error| panic!("读取应用图标 {} 失败: {error}", ico_path.display()));
    let res = build_icon_res(&ico)
        .unwrap_or_else(|error| panic!("解析应用图标 {} 失败: {error}", ico_path.display()));
    let res_path = out_dir.join("hare-app-icon.res");
    std::fs::write(&res_path, res)
        .unwrap_or_else(|error| panic!("写入图标资源 {} 失败: {error}", res_path.display()));
    println!("cargo:rustc-link-arg-bin=hare-gpui={}", res_path.display());
}

/// 解析 `.ico` 字节流并生成标准 Win32 `.res` 资源文件（`RT_ICON` + `RT_GROUP_ICON(1)`）。
/// 参数：ico - `.ico` 原始字节。
/// 返回：可由 MSVC `link.exe` / `lld-link` 直接链接的 `.res` 二进制内容。
fn build_icon_res(ico: &[u8]) -> Result<Vec<u8>, String> {
    if ico.len() < 6 {
        return Err("ICO 头部长度不足".to_string());
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let image_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || image_type != 1 || count == 0 {
        return Err("无效的 ICO 文件头".to_string());
    }
    let dir_end = 6 + count * 16;
    if ico.len() < dir_end {
        return Err("ICO 目录表越界".to_string());
    }

    let mut res = Vec::with_capacity(ico.len() + 256);
    // Win32 .res 固定 32 字节空头记录
    append_res_entry(&mut res, 0, 0, 0, &[]);

    let mut group_data = Vec::with_capacity(6 + count * 14);
    group_data.extend_from_slice(&ico[0..6]);

    for idx in 0..count {
        let entry = &ico[6 + idx * 16..6 + (idx + 1) * 16];
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset
            .checked_add(size)
            .ok_or_else(|| "ICO 图像偏移溢出".to_string())?;
        if end > ico.len() {
            return Err("ICO 图像数据越界".to_string());
        }
        let icon_id = u16::try_from(idx + 1).map_err(|_| "ICO 帧数超出 u16 上限".to_string())?;
        // RT_ICON = 3
        append_res_entry(&mut res, 3, icon_id, 0x1030, &ico[offset..end]);
        // GRPICONDIRENTRY: 保留前 12 字节，后 2 字节写入 RT_ICON 资源 ID
        group_data.extend_from_slice(&entry[0..12]);
        group_data.extend_from_slice(&icon_id.to_le_bytes());
    }

    // RT_GROUP_ICON = 14, 资源 ID = 1（GPUI Windows 后端与系统外壳默认读取 ID 1）
    append_res_entry(&mut res, 14, 1, 0x1030, &group_data);
    Ok(res)
}

/// 向 `.res` 缓冲区追加一条数值型 TYPE/NAME 的资源记录（4 字节对齐）。
/// 参数：out - 目标缓冲区；res_type/res_id - 数值资源类型与标识；flags - 内存标志；data - 载荷。
/// 返回：无。
fn append_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, flags: u16, data: &[u8]) {
    let data_size = u32::try_from(data.len()).expect("resource payload fits in u32");
    let header_size: u32 = 32;
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&0u16.to_le_bytes()); // LanguageId (neutral)
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// 从 Cargo `OUT_DIR` 解析实际的 profile 产物目录（如 `target/debug` 或 `target/release`）。
///
/// 兼容旧版 Cargo（`target/<profile>/build/<crate>-<hash>/out`）与 Cargo 1.100+
/// （`target/<profile>/build/<crate>/<hash>/out`）的目录层级差异。
fn resolve_profile_dir(out_dir: &Path) -> PathBuf {
    out_dir
        .ancestors()
        .find(|dir| dir.file_name().and_then(|name| name.to_str()) == Some("build"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| {
            out_dir
                .ancestors()
                .nth(3)
                .expect("target profile directory")
                .to_path_buf()
        })
}

/// 复制三种界面语言到目标目录。
///
/// 参数：source_dir - 语言包目录；destination - 目标 locales 目录。
/// 返回：无；源文件缺失或写入失败时让构建失败。
fn copy_json_locales(source_dir: &Path, destination: &Path) {
    for language in ["zh-Hans.json", "zh-Hant.json", "en.json"] {
        let source = source_dir.join(language);
        println!("cargo:rerun-if-changed={}", source.display());
        if let Err(error) = std::fs::create_dir_all(destination) {
            panic!("无法创建语言包目录 {}: {error}", destination.display());
        }
        let target = destination.join(language);
        if let Err(error) = std::fs::copy(&source, &target) {
            panic!(
                "复制语言包 {} -> {} 失败: {error}",
                source.display(),
                target.display()
            );
        }
    }
}

/// 递归复制图标目录。
///
/// 参数：source_dir - 源图标目录；destination - 目标 icons 目录。
/// 返回：无；源目录缺失或读写失败时让构建失败。
fn copy_directory(source_dir: &Path, destination: &Path) {
    println!("cargo:rerun-if-changed={}", source_dir.display());
    let entries = std::fs::read_dir(source_dir)
        .unwrap_or_else(|error| panic!("无法读取图标目录 {}: {error}", source_dir.display()));
    if let Err(error) = std::fs::create_dir_all(destination) {
        panic!("无法创建图标目录 {}: {error}", destination.display());
    }
    for entry in entries {
        let entry = entry.expect("读取图标目录失败");
        let source = entry.path();
        let target = destination.join(entry.file_name());
        if source.is_dir() {
            copy_directory(&source, &target);
        } else if let Err(error) = std::fs::copy(&source, &target) {
            panic!(
                "复制图标 {} -> {} 失败: {error}",
                source.display(),
                target.display()
            );
        }
    }
}
