use dashmap::DashMap;
use hare_plugin_api::config::{ComponentType, Configurable};
use std::sync::Arc;

/// 所有 Configurable 组件的注册中心。
/// 提供按 component_id 和 ComponentType 的查找能力。
pub struct ConfigurableRegistry {
    /// 组件注册表：component_id → Arc<dyn Configurable>
    components: DashMap<String, Arc<dyn Configurable>>,
    /// 类型索引：ComponentType → [component_id]
    type_index: DashMap<ComponentType, Vec<String>>,
}

impl ConfigurableRegistry {
    /// 创建空的注册中心
    pub fn new() -> Self {
        Self {
            components: DashMap::new(),
            type_index: DashMap::new(),
        }
    }

    /// 原子查重并注册一个可配置组件，同时维护去重后的类型索引。
    ///
    /// 参数：`component` - 待注册的可配置组件。
    /// 返回：首次注册成功返回 `Ok(())`；若同 `component_id` 已存在则保留既有组件并返回 `Err(existing)`。
    pub fn try_register(
        &self,
        component: Arc<dyn Configurable>,
    ) -> Result<(), Arc<dyn Configurable>> {
        let id = component.component_id().to_string();
        let component_type = component.component_type();

        // 先在 components 分片锁内完成原子判重与插入，随后立即释放锁，
        // 避免与 get_by_type（先锁 type_index 再读 components）形成反向锁序死锁。
        {
            use dashmap::mapref::entry::Entry;
            match self.components.entry(id.clone()) {
                Entry::Occupied(existing) => return Err(existing.get().clone()),
                Entry::Vacant(slot) => {
                    slot.insert(component);
                }
            }
        }

        let mut ids = self.type_index.entry(component_type).or_default();
        if !ids.contains(&id) {
            ids.push(id);
        }
        Ok(())
    }

    /// 注销一个可配置组件。
    /// 同时从类型索引中移除。
    pub fn unregister(&self, component_id: &str) {
        if let Some((_, component)) = self.components.remove(component_id) {
            let component_type = component.component_type();
            if let Some(mut ids) = self.type_index.get_mut(&component_type) {
                ids.retain(|id| id != component_id);
            }
        }
    }

    /// 按 component_id 查找组件
    pub fn get(&self, component_id: &str) -> Option<Arc<dyn Configurable>> {
        self.components.get(component_id).map(|r| r.value().clone())
    }

    /// 按 ComponentType 查找所有组件
    pub fn get_by_type(&self, component_type: ComponentType) -> Vec<Arc<dyn Configurable>> {
        self.type_index
            .get(&component_type)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| self.components.get(id).map(|r| r.value().clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 获取所有已注册组件
    pub fn get_all(&self) -> Vec<Arc<dyn Configurable>> {
        self.components.iter().map(|r| r.value().clone()).collect()
    }

    /// 获取已注册组件数量
    pub fn len(&self) -> usize {
        self.components.len()
    }

    /// 检查是否没有注册任何组件
    pub fn is_empty(&self) -> bool {
        self.components.is_empty()
    }
}

impl Default for ConfigurableRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::config::{ComponentCore, SettingDefinition};

    /// 注册表单元测试专用桩组件（仅限本文件内使用）。
    struct RegistryStub {
        /// 组件身份核心元数据。
        core: ComponentCore,
    }

    impl Configurable for RegistryStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            Vec::new()
        }
    }

    /// 验证 `try_register` 原子防重、直接保证 `type_index` 无重复项，且注销后可重新注册。
    #[test]
    fn try_register_rejects_duplicate_and_prevents_type_index_duplication() {
        let registry = ConfigurableRegistry::new();
        let first: Arc<dyn Configurable> = Arc::new(RegistryStub {
            core: ComponentCore::new(
                "comp-a".into(),
                "First".into(),
                String::new(),
                ComponentType::Plugin,
                0,
            ),
        });
        let duplicate: Arc<dyn Configurable> = Arc::new(RegistryStub {
            core: ComponentCore::new(
                "comp-a".into(),
                "Duplicate".into(),
                String::new(),
                ComponentType::Plugin,
                0,
            ),
        });

        assert!(registry.try_register(first).is_ok());
        let existing = registry
            .try_register(duplicate.clone())
            .expect_err("同 ID 重复注册必须返回 Err(existing)");
        assert_eq!(existing.component_name(), "First");

        let indexed = registry
            .type_index
            .get(&ComponentType::Plugin)
            .expect("Plugin 类型索引应已创建");
        assert_eq!(indexed.as_slice(), ["comp-a"]);
        drop(indexed);

        registry.unregister("comp-a");
        assert!(registry.try_register(duplicate).is_ok());
        assert_eq!(
            registry
                .type_index
                .get(&ComponentType::Plugin)
                .expect("注销重注册后应保留 Plugin 类型索引")
                .as_slice(),
            ["comp-a"]
        );
    }
}
