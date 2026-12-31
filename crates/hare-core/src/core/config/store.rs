use crate::core::config::models::PersistentConfig;
use hare_plugin_api::config::ConfigError;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use tracing::{debug, warn};

/// 配置持久化层。
/// 负责将配置序列化为 JSON 并读写文件。
pub struct ConfigStore {
    /// 配置文件所在目录
    config_dir: PathBuf,
    /// 进程内写盘互斥锁：串行化同目录并发原子写盘，防止临时文件重命名在 Windows 下冲突；
    /// 使用 `FairMutex` 避免跨磁盘 `sync_all` 持锁时饿死等待线程。
    write_lock: parking_lot::FairMutex<()>,
}

impl ConfigStore {
    /// 创建 ConfigStore，指定配置目录
    pub fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            write_lock: parking_lot::FairMutex::new(()),
        }
    }

    /// 获取配置文件路径
    fn config_file_path(&self) -> PathBuf {
        self.config_dir.join("hare_config.json")
    }

    /// 获取运行态文件路径（组件运行数据，与用户配置分离存放）
    fn runtime_state_file_path(&self) -> PathBuf {
        self.config_dir.join("runtime_state.json")
    }

    /// 从文件加载持久化配置。
    /// 文件不存在时返回默认空配置。
    pub fn load(&self) -> Result<PersistentConfig, ConfigError> {
        let path = self.config_file_path();
        if !path.exists() {
            debug!("配置文件不存在，返回默认配置: {:?}", path);
            return Ok(PersistentConfig::default());
        }

        let content = std::fs::read_to_string(&path)?;
        if content.trim().is_empty() {
            debug!("配置文件为空，返回默认配置: {:?}", path);
            return Ok(PersistentConfig::default());
        }

        match serde_json::from_str(&content) {
            Ok(config) => {
                debug!("成功加载配置文件: {:?}", path);
                Ok(config)
            }
            Err(e) => {
                warn!("配置文件解析失败: {:?}, 错误: {}", path, e);
                Err(ConfigError::SerializationError(e))
            }
        }
    }

    /// 将配置保存到文件。
    ///
    /// 使用原子写入策略：先写入临时文件，再 rename 替换目标文件。
    /// 避免写入过程中崩溃导致文件截断或损坏。
    pub fn save(&self, config: &PersistentConfig) -> Result<(), ConfigError> {
        let path: PathBuf = self.config_file_path();
        let content = serde_json::to_string_pretty(config)?;
        self.write_atomic(&path, &content)?;
        debug!("配置已保存到: {:?}", path);
        Ok(())
    }

    /// 从文件加载各组件运行态快照（component_id → 快照）。
    ///
    /// 文件不存在、为空或解析失败时返回空表并告警：运行态是可再生的统计数据，
    /// 不阻断启动（与配置文件损坏时的处理策略不同）。
    pub fn load_runtime_state(&self) -> HashMap<String, serde_json::Value> {
        let path = self.runtime_state_file_path();
        if !path.exists() {
            debug!("运行态文件不存在，返回空表: {:?}", path);
            return HashMap::new();
        }
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) => {
                warn!("运行态文件读取失败，返回空表: {:?}, 错误: {}", path, e);
                return HashMap::new();
            }
        };
        if content.trim().is_empty() {
            debug!("运行态文件为空，返回空表: {:?}", path);
            return HashMap::new();
        }
        match serde_json::from_str(&content) {
            Ok(states) => {
                debug!("成功加载运行态文件: {:?}", path);
                states
            }
            Err(e) => {
                warn!(
                    "运行态文件解析失败，忽略并返回空表: {:?}, 错误: {}",
                    path, e
                );
                HashMap::new()
            }
        }
    }

    /// 将各组件运行态快照以紧凑 JSON 写入运行态文件（原子写入）。
    pub fn save_runtime_state(
        &self,
        states: &HashMap<String, serde_json::Value>,
    ) -> Result<(), ConfigError> {
        let path = self.runtime_state_file_path();
        let content = serde_json::to_string(states)?;
        self.write_atomic(&path, &content)?;
        debug!("运行态已保存到: {:?}", path);
        Ok(())
    }

    /// 原子写入文件：持写盘锁生成唯一临时文件 `{file_name}.{uuid}.tmp`，
    /// 写完 `sync_all` 再 `rename` 替换目标；任意步骤失败时清理临时文件。
    /// Unix 平台将新建父目录权限收紧为 `0o700`、临时文件以 `create_new` + `0o600` 创建，
    /// 避免配置文件中可能含有的密钥对同机其他用户可读。
    /// 参数：`path` - 目标文件路径；`content` - 待写入的文本内容。
    /// 返回：成功 Ok(())，失败返回 `ConfigError::PersistenceError`。
    fn write_atomic(&self, path: &Path, content: &str) -> Result<(), ConfigError> {
        let _write_guard = self.write_lock.lock();

        // 确保目录存在；Unix 平台新建目录使用 0o700 权限收紧访问边界
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            #[cfg(not(unix))]
            {
                std::fs::create_dir_all(parent)?;
            }
        }

        let file_name = path.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("目标路径缺少文件名: {:?}", path),
            )
        })?;
        let tmp_path = path.with_file_name(format!(
            "{}.{}.tmp",
            file_name.to_string_lossy(),
            uuid::Uuid::new_v4()
        ));

        let write_result = (|| -> std::io::Result<()> {
            // 先写临时文件：在写入句柄上 sync_all 才会把数据真正刷入磁盘
            // （只读句柄上的 sync_all 在 Windows 上不生效）。
            #[cfg(unix)]
            let mut file = {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp_path)?
            };
            #[cfg(not(unix))]
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            drop(file);
            // 在 Windows 上，rename 在同一卷内是原子操作，但可能受杀软/索引器短暂占用，需有限次退避重试
            rename_file_with_retry(&tmp_path, path)?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        Ok(())
    }

    /// 备份损坏的配置文件。
    /// 将当前配置文件重命名为 .json.bak 后缀，保留现场便于排查。
    pub fn backup_corrupted(&self) -> Result<(), ConfigError> {
        let path = self.config_file_path();
        if !path.exists() {
            return Ok(());
        }

        let backup_path = path.with_extension("json.bak");
        // 如果已存在备份，先移除旧备份
        if backup_path.exists() {
            std::fs::remove_file(&backup_path).ok();
        }
        rename_file_with_retry(&path, &backup_path)?;
        warn!("已备份损坏配置文件: {:?} → {:?}", path, backup_path);
        Ok(())
    }
}

/// 原子替换目标文件；Windows 下遇到瞬态共享冲突/拒绝访问（如 Defender 扫描刚写入的临时文件）时有限次退避重试。
/// 参数：`from` - 源路径；`to` - 目标路径。
/// 返回：成功返回 `Ok(())`，超过重试上限或遇非瞬态错误返回底层 `io::Error`。
fn rename_file_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        const RETRY_DELAYS_MS: [u64; 5] = [10, 20, 40, 80, 160];
        let mut attempt = 0usize;
        loop {
            match std::fs::rename(from, to) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let transient = err.kind() == std::io::ErrorKind::PermissionDenied
                        || matches!(err.raw_os_error(), Some(5 | 32));
                    if transient && attempt < RETRY_DELAYS_MS.len() {
                        std::thread::sleep(std::time::Duration::from_millis(
                            RETRY_DELAYS_MS[attempt],
                        ));
                        attempt += 1;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::models::ComponentPersistentState;
    use serde_json::json;

    fn temp_store() -> (ConfigStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        (ConfigStore::new(dir.path().to_path_buf()), dir)
    }

    #[test]
    fn load_missing_file_returns_default() {
        let (store, _dir) = temp_store();
        let config = store.load().expect("加载缺失文件应返回默认配置");
        assert_eq!(config.version, "3");
        assert!(config.components.is_empty());
    }

    #[test]
    fn load_empty_file_returns_default() {
        let (store, dir) = temp_store();
        std::fs::write(dir.path().join("hare_config.json"), "").unwrap();
        let config = store.load().expect("空文件应返回默认配置");
        assert!(config.components.is_empty());
    }

    #[test]
    fn save_writes_atomic_file_without_tmp_leftover() {
        let (store, dir) = temp_store();
        let config = PersistentConfig {
            version: "3".to_string(),
            components: Default::default(),
            plugins: Default::default(),
        };
        store.save(&config).expect("保存失败");
        let path = dir.path().join("hare_config.json");
        assert!(path.exists(), "保存后配置文件应存在于配置目录");
        assert!(
            !dir.path().join("hare_config.tmp").exists(),
            "原子写入不应残留 .tmp 文件"
        );
        let content = std::fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&content).expect("配置文件应为合法 JSON");
        assert_eq!(parsed["version"], "3");
    }

    #[test]
    fn save_then_load_roundtrip_preserves_settings() {
        let (store, _dir) = temp_store();
        let mut config = PersistentConfig::default();
        config.components.insert(
            "appearance-config".to_string(),
            ComponentPersistentState {
                enabled: true,
                settings: json!({ "theme": "dark", "log_level": "warn" }),
            },
        );
        store.save(&config).expect("保存失败");
        let loaded = store.load().expect("加载失败");
        let loaded_state = loaded
            .components
            .get("appearance-config")
            .expect("组件应存在");
        assert!(loaded_state.enabled);
        assert_eq!(loaded_state.settings["theme"], "dark");
        assert_eq!(loaded_state.settings["log_level"], "warn");
    }

    #[test]
    fn load_corrupted_file_returns_serialization_error() {
        let (store, dir) = temp_store();
        std::fs::write(dir.path().join("hare_config.json"), "{not json").unwrap();
        let err = store.load().expect_err("损坏文件应报错");
        assert!(matches!(err, ConfigError::SerializationError(_)));
    }

    #[test]
    fn backup_corrupted_renames_to_bak() {
        let (store, dir) = temp_store();
        let path = dir.path().join("hare_config.json");
        std::fs::write(&path, "corrupted").unwrap();
        store.backup_corrupted().expect("备份失败");
        assert!(!path.exists(), "损坏文件应被移走");
        assert!(
            dir.path().join("hare_config.json.bak").exists(),
            "应生成 .json.bak 备份"
        );
    }

    #[test]
    fn backup_corrupted_noop_when_missing() {
        let (store, _dir) = temp_store();
        store.backup_corrupted().expect("缺失文件备份应幂等");
    }

    #[test]
    fn runtime_state_roundtrip_preserves_component_values() {
        let (store, dir) = temp_store();
        let mut states = HashMap::new();
        states.insert(
            "history-booster".to_string(),
            json!({ "history_launch_time": { "C:/qq.exe": 3 } }),
        );
        store.save_runtime_state(&states).expect("保存运行态失败");

        let path = dir.path().join("runtime_state.json");
        assert!(path.exists(), "运行态应写入独立文件");
        assert!(
            !dir.path().join("hare_config.json").exists(),
            "运行态不得混入用户配置文件"
        );
        assert!(
            !dir.path().join("runtime_state.tmp").exists(),
            "原子写入不应残留 .tmp 文件"
        );

        let loaded = store.load_runtime_state();
        assert_eq!(
            loaded["history-booster"]["history_launch_time"]["C:/qq.exe"],
            3
        );
    }

    #[test]
    fn load_runtime_state_tolerates_missing_and_corrupted_file() {
        let (store, dir) = temp_store();
        assert!(store.load_runtime_state().is_empty(), "缺失文件应返回空表");

        std::fs::write(dir.path().join("runtime_state.json"), "{not json").unwrap();
        assert!(store.load_runtime_state().is_empty(), "损坏文件应返回空表");
    }

    #[test]
    fn save_runtime_state_writes_compact_json_readable_by_load() {
        let (store, dir) = temp_store();
        let mut states = HashMap::new();
        states.insert(
            "history-booster".to_string(),
            json!({
                "history_launch_time": { "C:/app.exe": 5, "C:/tool.exe": 2 },
                "launch_time": [{ "date": "2026-12-29", "counts": { "C:/app.exe": 1 } }],
            }),
        );
        store.save_runtime_state(&states).expect("保存运行态失败");

        let raw = std::fs::read_to_string(dir.path().join("runtime_state.json"))
            .expect("读取运行态文件失败");
        assert!(
            !raw.contains('\n') && !raw.contains('\r'),
            "运行态文件应使用紧凑 JSON（无换行缩进），实际: {raw}"
        );

        let loaded = store.load_runtime_state();
        assert_eq!(loaded, states);
    }

    #[test]
    fn concurrent_write_atomic_never_fails_or_corrupts_json() {
        let (store, dir) = temp_store();
        let errors: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());

        std::thread::scope(|s| {
            for thread_idx in 0..8 {
                let store = &store;
                let errors = &errors;
                s.spawn(move || {
                    for iter in 0..20 {
                        let mut cfg = PersistentConfig::default();
                        cfg.components.insert(
                            format!("comp-{thread_idx}"),
                            ComponentPersistentState {
                                enabled: iter % 2 == 0,
                                settings: json!({ "thread": thread_idx, "iter": iter }),
                            },
                        );
                        if let Err(e) = store.save(&cfg) {
                            errors
                                .lock()
                                .push(format!("thread={thread_idx} iter={iter}: {e}"));
                        }
                    }
                });
            }
        });

        let errs = errors.lock();
        assert!(errs.is_empty(), "并发原子写盘不应失败: {:?}", *errs);

        let leftover_tmp: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmp.is_empty(),
            "并发写盘结束后不应残留 .tmp 文件: {:?}",
            leftover_tmp
        );

        let loaded = store.load().expect("并发写入后的配置文件应可合法解析");
        assert_eq!(loaded.version, "3");
        assert_eq!(loaded.components.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_sets_restrictive_unix_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let nested_dir = dir.path().join("private-config");
        let store = ConfigStore::new(nested_dir.clone());
        store
            .save(&PersistentConfig::default())
            .expect("保存配置失败");

        let dir_mode = std::fs::metadata(&nested_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "新建配置目录权限应为 0o700");

        let file_mode = std::fs::metadata(nested_dir.join("hare_config.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "配置文件权限应为 0o600");
    }
}
