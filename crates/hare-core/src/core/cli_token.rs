//! CLI server bearer token generation and persistence.

use base64::Engine;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliToken {
    pub host: String,
    pub port: u16,
    pub token: String,
    #[serde(rename = "startedAt")]
    pub started_at: String,
}

/// Generate a 32-byte random token, base64-urlsafe encoded.
pub fn generate_token_string() -> String {
    let bytes: [u8; 32] = rand::random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 将 CLI token 原子写入数据目录下的 `cli-token.json`。
///
/// 先写同目录带 UUID 唯一后缀的临时文件并刷盘，再 `rename` 替换，避免读取方读到半截 JSON；
/// 写入或替换失败时 best-effort 清理临时文件并返回 `io::Error`。
pub fn persist_cli_token(token: &CliToken, data_dir: &Path) -> Result<(), std::io::Error> {
    let token_path = data_dir.join("cli-token.json");
    let json = serde_json::to_string_pretty(token)?;
    let tmp_path = data_dir.join(format!(
        "cli-token.json.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let write_result = (|| -> std::io::Result<()> {
        {
            let mut file = std::fs::File::create(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp_path, &token_path)
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_result
}

/// 删除数据目录下的 `cli-token.json`；文件不存在（`NotFound`）时视为 `Ok(())`。
///
/// 参数：`data_dir` - 应用数据目录。
/// 返回：删除成功或文件不存在返回 `Ok(())`；其他 I/O 错误原样返回。
pub fn remove_cli_token_file(data_dir: &Path) -> std::io::Result<()> {
    let token_path = data_dir.join("cli-token.json");
    match std::fs::remove_file(token_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 落盘后不残留 `.tmp` 文件；删除时清理文件且对缺失文件幂等返回 `Ok(())`。
    #[test]
    fn persist_and_remove_cli_token_cleans_temp_files_and_ignores_missing() {
        let dir = tempfile::tempdir().unwrap();
        let token = CliToken {
            host: "127.0.0.1".to_string(),
            port: 51429,
            token: "secret".to_string(),
            started_at: "2026-10-29T00:00:00Z".to_string(),
        };

        persist_cli_token(&token, dir.path()).unwrap();
        assert!(dir.path().join("cli-token.json").exists());
        let has_tmp = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!has_tmp, "persist_cli_token 后不应残留 .tmp 文件");

        remove_cli_token_file(dir.path()).unwrap();
        assert!(!dir.path().join("cli-token.json").exists());
        // 再次删除不存在的文件仍返回 Ok(())
        remove_cli_token_file(dir.path()).unwrap();
    }
}
