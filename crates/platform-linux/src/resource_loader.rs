use hare_plugin_api::services::shell::resource_loader::ResourceLoader;
use std::collections::HashMap;
use std::path::Path;

/// Linux 资源加载器：desktop.ini 不适用，返回空表。
pub struct LinuxResourceLoader;

impl Default for LinuxResourceLoader {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxResourceLoader {
    pub fn new() -> Self {
        Self
    }
}

impl ResourceLoader for LinuxResourceLoader {
    fn parse_localized_names_from_dir(&self, _dir_path: &Path) -> HashMap<String, String> {
        HashMap::new()
    }
}
