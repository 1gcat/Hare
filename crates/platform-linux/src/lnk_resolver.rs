use hare_plugin_api::services::shell::lnk_resolver::LnkResolver;

/// Linux 无 .lnk；若传入 .desktop，尝试解析 Exec=。
pub struct LinuxLnkResolver;

impl Default for LinuxLnkResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxLnkResolver {
    pub fn new() -> Self {
        Self
    }
}

impl LnkResolver for LinuxLnkResolver {
    fn resolve_lnk_target(&self, lnk_path: &str) -> Option<String> {
        let path = std::path::Path::new(lnk_path);
        if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
            return None;
        }
        let content = std::fs::read_to_string(path).ok()?;
        for line in content.lines() {
            let line = line.trim();
            if let Some(exec) = line.strip_prefix("Exec=") {
                // 去掉字段码 %u %f 等
                let cleaned = exec
                    .split_whitespace()
                    .filter(|t| !t.starts_with('%'))
                    .collect::<Vec<_>>()
                    .join(" ");
                return Some(cleaned);
            }
        }
        None
    }
}
