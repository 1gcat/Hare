use crate::services::storage::storage_error::StorageError;
use crate::services::storage::storage_service::StorageService;
use async_trait::async_trait;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::debug;

/// 原子上传临时文件单调序列号，确保同目录并发写入时临时文件名互不冲突。
static TEMP_UPLOAD_SEQ: AtomicU64 = AtomicU64::new(0);

/// 本地文件系统存储服务。
/// 将文件存储到本地目录，使用 tokio::fs 实现（跨平台）。
pub struct LocalStorageService {
    /// 存储目标目录
    target_dir: PathBuf,
}

impl LocalStorageService {
    /// 创建 LocalStorageService。
    /// 参数：target_dir - 存储目标目录路径。
    pub fn new(target_dir: impl Into<PathBuf>) -> Self {
        Self {
            target_dir: target_dir.into(),
        }
    }
}

#[async_trait]
impl StorageService for LocalStorageService {
    /// 将数据原子上传到本地文件系统：先写入目标同目录唯一临时文件再重命名替换，失败时清理临时文件。
    async fn upload(&self, file_name: &str, data: &[u8]) -> Result<(), StorageError> {
        let target_path = self.target_dir.join(file_name);
        let parent = target_path.parent().unwrap_or(self.target_dir.as_path());

        // 确保父目录存在
        tokio::fs::create_dir_all(parent).await?;

        let seq = TEMP_UPLOAD_SEQ.fetch_add(1, Ordering::Relaxed);
        let stem = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("upload");
        let temp_path = parent.join(format!(".{stem}.tmp.{}.{seq}", std::process::id()));

        if let Err(e) = tokio::fs::write(&temp_path, data).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(StorageError::UploadFailed {
                file: file_name.to_string(),
                reason: format!("写入临时文件失败: {}", e),
            });
        }

        if let Err(e) = tokio::fs::rename(&temp_path, &target_path).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(StorageError::UploadFailed {
                file: file_name.to_string(),
                reason: format!("原子替换目标文件失败: {}", e),
            });
        }

        debug!("本地上传完成: {}", file_name);
        Ok(())
    }

    /// 从本地文件系统下载数据。
    /// 文件不存在时直接匹配 `ErrorKind::NotFound` 返回 `Ok(None)`，避免同步 `exists()` 阻塞与 TOCTOU。
    async fn download(&self, file_name: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let target_path = self.target_dir.join(file_name);

        match tokio::fs::read(&target_path).await {
            Ok(data) => {
                debug!("本地下载完成: {}, {} bytes", file_name, data.len());
                Ok(Some(data))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                debug!("本地文件不存在: {}", file_name);
                Ok(None)
            }
            Err(e) => Err(StorageError::DownloadFailed {
                file: file_name.to_string(),
                reason: format!("读取文件失败: {}", e),
            }),
        }
    }

    /// 获取本地存储的目标目录路径。
    fn target_dir_path(&self) -> String {
        self.target_dir.to_str().unwrap_or(".").to_string()
    }

    /// 从本地文件系统删除文件（文件不存在时匹配 `ErrorKind::NotFound` 幂等返回 `Ok(())`）。
    async fn delete(&self, file_name: &str) -> Result<(), StorageError> {
        let target_path = self.target_dir.join(file_name);
        match tokio::fs::remove_file(&target_path).await {
            Ok(()) => {
                debug!("本地删除完成: {}", file_name);
                Ok(())
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                debug!("本地文件不存在，跳过删除: {}", file_name);
                Ok(())
            }
            Err(e) => Err(StorageError::DeleteFailed {
                file: file_name.to_string(),
                reason: format!("删除文件失败: {}", e),
            }),
        }
    }

    /// 列出本地目录中指定前缀下的所有文件（目录不存在时匹配 `ErrorKind::NotFound` 返回空列表）。
    async fn list(&self, prefix: &str) -> Result<Vec<String>, StorageError> {
        let target_dir = self.target_dir.join(prefix);
        let mut entries = match tokio::fs::read_dir(&target_dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                return Err(StorageError::ListFailed {
                    prefix: prefix.to_string(),
                    reason: format!("读取目录失败: {}", e),
                });
            }
        };
        let mut files = Vec::new();
        while let Some(entry) =
            entries
                .next_entry()
                .await
                .map_err(|e| StorageError::ListFailed {
                    prefix: prefix.to_string(),
                    reason: format!("遍历目录失败: {}", e),
                })?
        {
            if entry
                .file_type()
                .await
                .map(|t| t.is_file())
                .unwrap_or(false)
                && let Some(name) = entry.file_name().to_str()
            {
                files.push(name.to_string());
            }
        }
        debug!("本地列表完成: {} ({})", prefix, files.len());
        Ok(files)
    }

    /// 验证本地存储配置是否有效。
    /// 尝试写入并读取测试文件来验证。
    async fn validate(&self) -> bool {
        let test_file = "__hare_storage_test__.txt";
        let test_data = b"Hare storage validation test";

        if self.upload(test_file, test_data).await.is_err() {
            return false;
        }

        if self.download(test_file).await.is_err() {
            return false;
        }

        // 清理测试文件
        let test_path = self.target_dir.join(test_file);
        let _ = tokio::fs::remove_file(&test_path).await;

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 创建指向临时目录的 LocalStorageService（测试目录自动清理）。
    fn temp_service() -> (LocalStorageService, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let service = LocalStorageService::new(dir.path());
        (service, dir)
    }

    #[tokio::test]
    async fn upload_creates_file_with_content() {
        let (service, dir) = temp_service();
        service
            .upload("config.json", br#"{"a":1}"#)
            .await
            .expect("上传失败");
        let path = dir.path().join("config.json");
        assert!(path.exists(), "上传后文件应存在于目标目录");
        assert_eq!(std::fs::read_to_string(path).unwrap(), r#"{"a":1}"#);
    }

    #[tokio::test]
    async fn upload_creates_nested_parent_dirs() {
        let (service, dir) = temp_service();
        service
            .upload("sub/dir/config.json", b"data")
            .await
            .expect("上传失败");
        assert!(dir.path().join("sub/dir/config.json").exists());
    }

    #[tokio::test]
    async fn download_returns_content_when_exists() {
        let (service, dir) = temp_service();
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let data = service.download("a.txt").await.expect("下载失败");
        assert_eq!(data, Some(b"hello".to_vec()));
    }

    #[tokio::test]
    async fn download_returns_none_when_missing() {
        let (service, _dir) = temp_service();
        let data = service.download("missing.txt").await.expect("下载失败");
        assert_eq!(data, None, "不存在的文件应返回 None 而非错误");
    }

    #[tokio::test]
    async fn delete_removes_file_and_is_idempotent() {
        let (service, dir) = temp_service();
        std::fs::write(dir.path().join("d.txt"), "x").unwrap();
        service.delete("d.txt").await.expect("删除失败");
        assert!(!dir.path().join("d.txt").exists());
        // 再次删除不存在文件应幂等成功
        service.delete("d.txt").await.expect("重复删除应幂等");
    }

    #[tokio::test]
    async fn list_filters_by_prefix_and_files_only() {
        let (service, dir) = temp_service();
        std::fs::create_dir_all(dir.path().join("a")).unwrap();
        std::fs::write(dir.path().join("a/1.txt"), "").unwrap();
        std::fs::write(dir.path().join("a/2.txt"), "").unwrap();
        std::fs::write(dir.path().join("a/sub"), "").unwrap();
        let files = service.list("a").await.expect("列表失败");
        assert_eq!(files.len(), 3);
        assert!(files.contains(&"1.txt".to_string()));
        assert!(files.contains(&"2.txt".to_string()));
        // 不存在的前缀返回空列表
        let empty = service.list("nonexistent").await.expect("列表失败");
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn validate_roundtrip_and_cleanup() {
        let (service, dir) = temp_service();
        assert!(service.validate().await, "本地上传下载往返应成功");
        assert!(
            !dir.path().join("__hare_storage_test__.txt").exists(),
            "validate 应清理测试文件"
        );
    }

    #[tokio::test]
    async fn target_dir_path_matches() {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let service = LocalStorageService::new(dir.path());
        assert_eq!(
            service.target_dir_path(),
            dir.path().to_str().unwrap(),
            "target_dir_path 应返回存储目标目录"
        );
    }

    /// 验证原子覆盖写入后内容完全更新且目录中无残留临时文件。
    #[tokio::test]
    async fn upload_atomically_replaces_existing_file_without_leaving_temp_files() {
        let (service, dir) = temp_service();
        service.upload("state.json", b"v1").await.unwrap();
        service.upload("state.json", b"v2-longer").await.unwrap();

        let content = service.download("state.json").await.unwrap();
        assert_eq!(content.as_deref(), Some(b"v2-longer".as_slice()));

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.json".to_string()]);
    }
}
