use crate::core::config::event::{
    ConfigEvent, ConfigEventSender, PluginConfigOp, PluginRuntimeEvent, create_event_bus,
};
use crate::core::config::models::{
    ComponentInfo, ComponentPersistentState, ComponentSchema, PersistentConfig,
};
use crate::core::config::registry::ConfigurableRegistry;
use crate::core::config::smart_trigger_settings::{SMART_TRIGGER_CONFIG_ID, SmartTriggerSettings};
use crate::core::config::store::ConfigStore;
use crate::runtime;
use dashmap::DashMap;
use hare_plugin_api::config::{ComponentType, ConfigError, Configurable};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tracing::{error, info, warn};

/// 运行态防抖落盘合并窗口时长（5 秒）。
const RUNTIME_STATE_FLUSH_DEBOUNCE: Duration = Duration::from_secs(5);

/// 配置管理中枢的共享内部状态。
/// 封装同步调用路径与异步 `spawn_blocking` 路径共同访问的注册表、存储与持久化事务锁。
struct ConfigInner {
    /// 组件注册中心
    registry: ConfigurableRegistry,
    /// 配置持久化层（始终使用本地存储）
    store: ConfigStore,
    /// enabled 状态持久化
    enabled_map: RwLock<HashMap<String, bool>>,
    /// 最近一次从持久化存储加载的配置快照。
    /// 用于第三方插件延迟注册（在 load_from_storage 之后）时恢复其已保存配置，
    /// 以及在保存时保留未加载/崩溃第三方插件的配置与离线索引。
    /// None 表示尚未执行 load_from_storage（首次运行或启动初期）。
    loaded_config: RwLock<Option<PersistentConfig>>,
    /// 单组件写入异步互斥锁：串行化同一 component_id 的 apply_settings / update_settings_atomic / reset_to_default，
    /// 防止并发修改导致远端插件、内存快照与磁盘三方状态漂移。
    component_write_locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// 已通过 `PluginRuntimeEvent::PluginLoaded` 成功注册的第三方插件组件 ID 集合（按 `plugin_id` 索引），
    /// 确保 `PluginUnloaded` 回滚或卸载时仅注销属于该插件的组件，不误删冲突的既有组件。
    plugin_registered_components: DashMap<String, Vec<String>>,
    /// 持久化读-改-写原子事务锁：统一串行化同步路径（`save_to_storage`/`set_enabled`）
    /// 与异步 `spawn_blocking` 路径的快照读取、合并、原子写盘及 `loaded_config` 更新，
    /// 绝不跨 `.await` 持有；使用 `FairMutex` 避免跨磁盘 I/O 持锁时发生饥饿。
    persist_lock: parking_lot::FairMutex<()>,
    /// 运行态快照采集与落盘串行锁：横跨 `registry.get_all()` 采集与 `store.save_runtime_state()`，
    /// 防止并发刷新导致先采集的陈旧快照后落盘覆盖新快照。
    runtime_state_lock: parking_lot::Mutex<()>,
    /// 运行态待落盘脏标记：由 `schedule_runtime_state_flush` 置位，
    /// 在 `flush_runtime_state` 采集快照之前清零，确保落盘期间的新变更触发补刷。
    runtime_state_dirty: AtomicBool,
    /// 是否已有在途防抖落盘定时任务，确保突发写入只创建一个定时器。
    runtime_state_timer_active: AtomicBool,
    /// 组件注册表结构变更单调代数：每次 `register` / `unregister` 递增，
    /// 供 `AgentService` 设置说明书缓存做 O(1) 失效判定。
    registry_generation: AtomicU64,
}

impl ConfigInner {
    /// 查询组件是否启用（优先查 `enabled_map`，未记录则查组件 `default_enabled()`）。
    /// 参数：`component_id` - 组件 ID。
    /// 返回：当前启用状态。
    fn is_enabled(&self, component_id: &str) -> bool {
        self.enabled_map
            .read()
            .get(component_id)
            .copied()
            .unwrap_or_else(|| {
                self.registry
                    .get(component_id)
                    .map(|c| c.default_enabled())
                    .unwrap_or(true)
            })
    }

    /// 将当前已注册组件的最新 `(enabled, settings)` 覆盖合并进持久化配置底板。
    /// 参数：`config` - 待覆写的持久化配置对象。
    /// 返回：无。
    fn merge_registered_into(&self, config: &mut PersistentConfig) {
        for component in self.registry.get_all() {
            let component_id = component.component_id().to_string();
            let enabled = self.is_enabled(&component_id);
            let settings = component.get_settings();

            config
                .components
                .insert(component_id, ComponentPersistentState { enabled, settings });
        }
    }

    /// 在已持有 `persist_lock` 的前提下构建包含保留项与当前已注册组件的持久化快照。
    /// 返回：合并后的 `PersistentConfig`。
    fn build_persistent_config_locked(&self) -> PersistentConfig {
        let mut config = self.loaded_config.read().clone().unwrap_or_default();
        self.merge_registered_into(&mut config);
        config
    }

    /// 在已持有 `persist_lock` 的前提下执行构建快照、原子写盘并更新 `loaded_config`。
    /// 返回：成功 Ok(())，失败返回 `ConfigError`（失败时不覆盖 `loaded_config`）。
    fn save_to_storage_locked(&self) -> Result<(), ConfigError> {
        let config = self.build_persistent_config_locked();
        self.store.save(&config)?;
        *self.loaded_config.write() = Some(config);
        Ok(())
    }

    /// 在已持有 `persist_lock` 的前提下获取底板配置（优先取内存快照，未加载时从磁盘读取）。
    /// 返回：成功返回 `PersistentConfig`；读取或解析失败返回 `ConfigError`。
    fn load_base_config_locked(&self) -> Result<PersistentConfig, ConfigError> {
        if let Some(config) = self.loaded_config.read().clone() {
            return Ok(config);
        }
        self.store.load()
    }

    /// 在持久化事务锁内写入单个组件启用状态并原子落盘（失败时回滚内存映射），不广播事件。
    /// 参数：`component_id` - 组件 ID；`enabled` - 目标启用状态。
    /// 返回：成功返回组件类型，未注册或落盘失败返回 `ConfigError`。
    fn set_enabled_inner(
        &self,
        component_id: &str,
        enabled: bool,
    ) -> Result<ComponentType, ConfigError> {
        let _persist_guard = self.persist_lock.lock();
        let component = self
            .registry
            .get(component_id)
            .ok_or_else(|| ConfigError::NotFound(component_id.to_string()))?;

        let old_enabled = self.is_enabled(component_id);
        self.enabled_map
            .write()
            .insert(component_id.to_string(), enabled);

        // 先持久化，成功后才提交内存变更
        if let Err(e) = self.save_to_storage_locked() {
            // 持久化失败，回滚内存状态
            self.enabled_map
                .write()
                .insert(component_id.to_string(), old_enabled);
            return Err(e);
        }
        Ok(component.component_type())
    }

    /// 在持久化事务锁内写入组件启用状态；启用 `SearchEngine` 时原子禁用其余已启用引擎并统一落盘。
    /// 参数：`component_id` - 组件 ID；`enabled` - 目标启用状态。
    /// 返回：`(组件类型, 因单引擎互斥而被连带禁用的其他引擎 ID 列表)`；失败时完整回滚 `enabled_map`。
    fn set_enabled_with_exclusivity(
        &self,
        component_id: &str,
        enabled: bool,
    ) -> Result<(ComponentType, Vec<String>), ConfigError> {
        let _persist_guard = self.persist_lock.lock();
        let component = self
            .registry
            .get(component_id)
            .ok_or_else(|| ConfigError::NotFound(component_id.to_string()))?;

        let component_type = component.component_type();
        let old_enabled = self.is_enabled(component_id);

        let disabled_others: Vec<(String, bool)> =
            if enabled && component_type == ComponentType::SearchEngine {
                self.registry
                    .get_by_type(ComponentType::SearchEngine)
                    .into_iter()
                    .filter_map(|se| {
                        let other_id = se.component_id();
                        if other_id != component_id && self.is_enabled(other_id) {
                            Some((other_id.to_string(), true))
                        } else {
                            None
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };

        if !disabled_others.is_empty() {
            warn!(
                "SearchEngine 互斥：启用 {} 时自动禁用 {}",
                component_id,
                disabled_others
                    .iter()
                    .map(|(id, _)| id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        {
            let mut enabled_map = self.enabled_map.write();
            for (other_id, _) in &disabled_others {
                enabled_map.insert(other_id.clone(), false);
            }
            enabled_map.insert(component_id.to_string(), enabled);
        }

        if let Err(e) = self.save_to_storage_locked() {
            let mut enabled_map = self.enabled_map.write();
            enabled_map.insert(component_id.to_string(), old_enabled);
            for (other_id, prev) in disabled_others {
                enabled_map.insert(other_id, prev);
            }
            return Err(e);
        }

        let disabled_ids = disabled_others.into_iter().map(|(id, _)| id).collect();
        Ok((component_type, disabled_ids))
    }

    /// 持运行态互斥锁串行采集全部已注册组件运行态快照并原子落盘，保证快照单调不倒退。
    fn flush_runtime_state(&self) {
        let _runtime_guard = self.runtime_state_lock.lock();
        // 先清零脏标记再采集快照：若采集或写盘期间发生新写入，脏标记会被重新置位，
        // 防抖循环复查时会补刷一轮，避免丢失更新。
        self.runtime_state_dirty.store(false, Ordering::SeqCst);
        let mut states: HashMap<String, serde_json::Value> = HashMap::new();
        for component in self.registry.get_all() {
            if let Some(state) = component.runtime_state() {
                states.insert(component.component_id().to_string(), state);
            }
        }
        if states.is_empty() {
            return;
        }
        if let Err(e) = self.store.save_runtime_state(&states) {
            warn!("运行态保存失败: {}", e);
        }
    }

    /// 标记运行态脏位并启动至多一个防抖合并任务，到期后经 `spawn_blocking` 执行落盘。
    /// 参数：`delay` - 防抖合并窗口时长。
    /// 返回：无。
    fn schedule_runtime_state_flush_with_delay(self: &Arc<Self>, delay: Duration) {
        self.runtime_state_dirty.store(true, Ordering::SeqCst);
        if self
            .runtime_state_timer_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let inner = Arc::clone(self);
        drop(runtime::spawn(async move {
            loop {
                tokio::time::sleep(delay).await;
                // 若等待期间已被立即刷盘清零脏位，则跳过本次冗余写盘。
                if inner.runtime_state_dirty.load(Ordering::SeqCst) {
                    let inner_for_flush = Arc::clone(&inner);
                    if let Err(e) =
                        runtime::spawn_blocking(move || inner_for_flush.flush_runtime_state()).await
                    {
                        warn!("防抖运行态保存任务异常中止: {}", e);
                    }
                }
                if inner.runtime_state_dirty.load(Ordering::SeqCst) {
                    continue;
                }
                // 先释放 timer_active 再复查 dirty（SeqCst）：与调用方「先置 dirty 再抢 CAS」
                // 构成全序配对，确保并发写入不会在任务退出窗口丢失补刷。
                inner
                    .runtime_state_timer_active
                    .store(false, Ordering::SeqCst);
                if inner.runtime_state_dirty.load(Ordering::SeqCst)
                    && inner
                        .runtime_state_timer_active
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    continue;
                }
                break;
            }
        }));
    }
}

/// 配置管理中枢。
/// 负责所有可配置组件的注册、配置 CRUD、持久化和事件发布。
pub struct ConfigManager {
    /// 共享内部状态（供同步调用与 `spawn_blocking` 共享同一 `persist_lock`）
    inner: Arc<ConfigInner>,
    /// 配置变更事件发送端
    event_sender: ConfigEventSender,
}

impl ConfigManager {
    pub fn new(config_dir: PathBuf) -> Self {
        let (event_sender, _receiver) = create_event_bus(256);
        Self {
            inner: Arc::new(ConfigInner {
                registry: ConfigurableRegistry::new(),
                enabled_map: RwLock::new(HashMap::new()),
                store: ConfigStore::new(config_dir),
                loaded_config: RwLock::new(None),
                component_write_locks: DashMap::new(),
                plugin_registered_components: DashMap::new(),
                persist_lock: parking_lot::FairMutex::new(()),
                runtime_state_lock: parking_lot::Mutex::new(()),
                runtime_state_dirty: AtomicBool::new(false),
                runtime_state_timer_active: AtomicBool::new(false),
                registry_generation: AtomicU64::new(0),
            }),
            event_sender,
        }
    }

    /// 获取组件注册表的单调变更代数（每次注册或注销递增），供外部缓存判断失效。
    pub fn registry_generation(&self) -> u64 {
        self.inner.registry_generation.load(Ordering::Acquire)
    }

    /// 获取或创建指定组件的异步写入互斥锁（DashMap 读/写守卫在返回前立即释放，绝不跨 await）。
    /// 参数：`component_id` - 目标组件 ID。
    /// 返回：该组件专属的 `Arc<tokio::sync::Mutex<()>>`。
    fn component_write_lock(&self, component_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        if let Some(lock) = self.inner.component_write_locks.get(component_id) {
            return lock.clone();
        }
        self.inner
            .component_write_locks
            .entry(component_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// 获取事件发送端的引用，用于订阅配置变更事件
    pub fn event_sender(&self) -> &ConfigEventSender {
        &self.event_sender
    }

    // region: 组件注册

    /// 注册一个可配置组件（按 `component_id` 串行化判重、初始化与入表），并发布 Registered 事件。
    ///
    /// 参数：`component` - 待注册的可配置组件。
    /// 返回：成功返回 `Ok(())`；若同 `component_id` 已注册返回 `Err(ConfigError::AlreadyRegistered)`；
    ///       若 schema 无效或初始配置应用/校验失败则返回对应 `ConfigError`。
    ///
    /// 如果已通过 `load_from_storage()` 加载了持久化配置且该组件有已保存状态，
    /// 则优先恢复已保存配置（用于第三方插件在启动后延迟注册的场景）。
    /// 否则应用 schema 默认值。
    /// async：远端插件组件的 apply_settings/validate_settings 需经 RPC 下发。
    pub async fn register(&self, component: Arc<dyn Configurable>) -> Result<(), ConfigError> {
        let id = component.component_id().to_string();
        let component_type = component.component_type();

        // 按组件持异步互斥锁串行化注册流程，消除并发 register 间的 TOCTOU 竞态。
        let lock = self.component_write_lock(&id);
        let _guard = lock.lock().await;

        // 查重：同一 component_id 只允许注册一次。跨插件组件 id 碰撞时，
        // 直接 insert 会静默覆盖先注册者的配置（settings/enabled 键同 id），
        // 这里拒绝并报错；第三方插件加载路径在 handle_plugin_event 中整包预检，
        // 此处为兜底防线（内置注册、自声明重复 id 等所有路径统一生效）。
        if self.inner.registry.get(&id).is_some() {
            error!("拒绝注册重复组件 id: {id}（已存在同名组件，跳过本次注册）");
            return Err(ConfigError::AlreadyRegistered(id));
        }

        if let Err(error) = component.settings_contribution() {
            error!("拒绝注册（配置 schema 无效）: {} - {}", id, error);
            return Err(error);
        }

        // 检查是否有已加载的持久化配置适用于此组件
        // 用于 load_from_storage 之后注册的第三方插件恢复其已保存配置
        let saved_state = self
            .inner
            .loaded_config
            .read()
            .as_ref()
            .and_then(|config| config.components.get(&id).cloned());

        let initialized = if let Some(state) = &saved_state {
            // 存在已保存配置：验证通过后应用，失败则回退默认值
            if component.validate_settings(&state.settings).await.is_err() {
                warn!("组件 {} 的已保存配置校验失败，回退默认值", id);
                false
            } else if let Err(e) = component.apply_settings(state.settings.clone()).await {
                error!("组件 {} 的已保存配置应用失败: {}, 回退默认值", id, e);
                false
            } else {
                info!("注册（恢复已保存配置）: {} ({:?})", id, component_type);
                true
            }
        } else {
            // 无已保存配置，需应用 schema 默认值
            false
        };

        if !initialized {
            // 应用 defaults 作为回退或初始值
            let defaults = component.get_default_settings();
            if let Err(e) = component.apply_settings(defaults).await {
                error!("拒绝注册（应用 schema 默认值失败）: {} - {}", id, e);
                return Err(e);
            }
            if let Err(error) = component.validate_settings(&component.get_settings()).await {
                error!("拒绝注册（默认配置值无效）: {} - {}", id, error);
                return Err(error);
            }
            info!("注册可配置组件: {} ({:?})", id, component_type);
        } else {
            info!(
                "恢复已保存配置并注册可配置组件: {} ({:?})",
                id, component_type
            );
        }

        if self.inner.registry.try_register(component).is_err() {
            error!("拒绝注册重复组件 id: {id}（注册表原子判重命中，跳过本次注册）");
            return Err(ConfigError::AlreadyRegistered(id));
        }
        self.inner
            .registry_generation
            .fetch_add(1, Ordering::Release);
        self.event_sender
            .send(ConfigEvent::Registered {
                component_id: id,
                component_type,
            })
            .ok();
        Ok(())
    }

    /// 注销一个可配置组件
    pub fn unregister(&self, component_id: &str) {
        info!("注销可配置组件: {}", component_id);
        self.inner.registry.unregister(component_id);
        self.inner
            .registry_generation
            .fetch_add(1, Ordering::Release);
        self.event_sender
            .send(ConfigEvent::Unregistered {
                component_id: component_id.to_string(),
            })
            .ok();
    }

    // endregion

    // region: 配置读取

    /// 获取所有可配置组件的概览信息
    pub fn get_all_components(&self) -> Vec<ComponentInfo> {
        let mut components: Vec<ComponentInfo> = self
            .inner
            .registry
            .get_all()
            .iter()
            .map(|c| ComponentInfo {
                component_id: c.component_id().to_string(),
                component_name: c.component_name().to_string(),
                component_description: c.component_description().to_string(),
                component_type: c.component_type(),
                priority: c.priority(),
                enabled: self.is_enabled(c.component_id()),
                default_enabled: c.default_enabled(),
            })
            .collect();
        components.sort_by_key(|c| (c.priority, c.component_id.clone()));
        components
    }

    pub fn get_component_schema(&self, component_id: &str) -> Option<ComponentSchema> {
        self.inner.registry.get(component_id).and_then(|c| {
            let contribution = match c.settings_contribution() {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("组件 '{}' 的 schema 校验失败: {}", component_id, e);
                    return None;
                }
            };
            Some(ComponentSchema {
                component_id: c.component_id().to_string(),
                component_name: c.component_name().to_string(),
                component_description: c.component_description().to_string(),
                component_type: c.component_type(),
                contribution,
            })
        })
    }

    /// 获取指定组件的当前配置值
    pub fn get_settings(&self, component_id: &str) -> Option<serde_json::Value> {
        self.inner
            .registry
            .get(component_id)
            .map(|c| c.get_settings())
    }

    /// 按 component_id 查找已注册的 Configurable 组件
    pub fn find_configurable(&self, component_id: &str) -> Option<Arc<dyn Configurable>> {
        self.inner.registry.get(component_id)
    }

    /// 获取指定组件的配置动作列表。
    pub fn get_config_actions(
        &self,
        component_id: &str,
    ) -> Vec<hare_plugin_api::config::ConfigActionDef> {
        self.inner
            .registry
            .get(component_id)
            .map(|c| c.config_actions())
            .unwrap_or_default()
    }

    /// 执行指定组件的配置动作。
    pub async fn execute_config_action(
        &self,
        component_id: &str,
        action: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, ConfigError> {
        let component = self
            .inner
            .registry
            .get(component_id)
            .ok_or_else(|| ConfigError::NotFound(component_id.to_string()))?;
        component
            .execute_config_action(action, params)
            .await
            .map_err(ConfigError::ApplyFailed)
    }

    /// 按 ComponentType 查找所有组件
    pub fn get_by_type(&self, component_type: ComponentType) -> Vec<Arc<dyn Configurable>> {
        self.inner.registry.get_by_type(component_type)
    }

    /// 在已持有 `component_write_lock(component_id)` 的前提下执行：
    /// 剔除 transient 字段 → 校验 → 应用 → spawn_blocking 原子落盘（失败回滚内存态）→ 回调与事件广播。
    ///
    /// 参数：`component_id` - 组件 ID；`component` - 已注册组件句柄；`settings` - 待写入配置载荷。
    /// 返回：成功返回 `Ok(())`；校验、应用或落盘失败返回 `ConfigError`。
    async fn apply_settings_locked(
        &self,
        component_id: &str,
        component: &Arc<dyn Configurable>,
        settings: serde_json::Value,
    ) -> Result<(), ConfigError> {
        // 剔除 transient effect 字段，防止其被持久化。
        // transient 字段仅用于 UI 动作参数传递，不应写入 settings。
        let cleaned = match component.settings_contribution() {
            Ok(contribution) => contribution.strip_transient(settings),
            Err(e) => {
                warn!(
                    "获取组件 {} schema 失败，跳过 transient 过滤: {}",
                    component_id, e
                );
                settings
            }
        };

        component.validate_settings(&cleaned).await?;

        // 备份旧配置，以便持久化失败时回滚
        let old_settings = component.get_settings();

        component.apply_settings(cleaned).await?;

        // 先持久化（经 spawn_blocking 原子写盘），成功后才发布事件
        if let Err(e) = self.save_to_storage_async().await {
            // 持久化失败，回滚内存状态
            let _ = component.apply_settings(old_settings).await;
            return Err(e);
        }

        // 持久化成功后，触发回调和事件
        component.on_settings_changed();
        self.event_sender
            .send(ConfigEvent::SettingsChanged {
                component_id: component_id.to_string(),
                component_type: component.component_type(),
            })
            .ok();

        Ok(())
    }

    /// 校验指定组件的候选配置值（剥离 transient 字段后委托组件 `validate_settings`），不修改内存或磁盘。
    ///
    /// 参数：`component_id` - 目标组件 ID；`settings` - 待校验的完整组件配置 JSON。
    /// 返回：校验通过返回 `Ok(())`；组件未注册或校验失败返回 `ConfigError`。
    pub async fn validate_settings(
        &self,
        component_id: &str,
        settings: serde_json::Value,
    ) -> Result<(), ConfigError> {
        let component = self
            .inner
            .registry
            .get(component_id)
            .ok_or_else(|| ConfigError::NotFound(component_id.to_string()))?;

        let cleaned = match component.settings_contribution() {
            Ok(contribution) => contribution.strip_transient(settings),
            Err(e) => {
                warn!(
                    "获取组件 {} schema 失败，跳过 transient 过滤: {}",
                    component_id, e
                );
                settings
            }
        };

        component.validate_settings(&cleaned).await
    }

    /// 应用配置到指定组件。
    /// 流程：按组件加异步互斥锁 → 剔除 transient 字段 → 验证 → 应用 → spawn_blocking 原子持久化（成功后才发事件）
    ///
    /// 持久化失败时回滚内存状态，保证运行时状态与持久化状态一致。
    /// async：远端插件组件的 validate/apply 需经 RPC 下发。
    pub async fn apply_settings(
        &self,
        component_id: &str,
        settings: serde_json::Value,
    ) -> Result<(), ConfigError> {
        let lock = self.component_write_lock(component_id);
        let _component_guard = lock.lock().await;

        let component = self
            .inner
            .registry
            .get(component_id)
            .ok_or_else(|| ConfigError::NotFound(component_id.to_string()))?;

        self.apply_settings_locked(component_id, &component, settings)
            .await
    }

    /// 以组件写锁保护的原子读-改-写流程更新组件配置，消除并发修改导致的更新丢失。
    ///
    /// 单次持有 `component_write_lock(component_id)` 完成读取当前配置、调用 `mutator` 原地变更、
    /// 剥离 transient 字段、校验、应用、持久化及通知广播；若 `mutator` 返回 `false`，则跳过应用与写盘。
    ///
    /// 参数：`component_id` - 目标组件 ID；`mutator` - 接收当前配置可变引用并返回是否发生变更的闭包。
    /// 返回：`Ok(true)` 表示已变更并持久化；`Ok(false)` 表示无需变更；组件未注册或校验/应用/落盘失败返回 `ConfigError`。
    pub async fn update_settings_atomic<F>(
        &self,
        component_id: &str,
        mutator: F,
    ) -> Result<bool, ConfigError>
    where
        F: FnOnce(&mut serde_json::Value) -> bool,
    {
        let lock = self.component_write_lock(component_id);
        let _component_guard = lock.lock().await;

        let component = self
            .inner
            .registry
            .get(component_id)
            .ok_or_else(|| ConfigError::NotFound(component_id.to_string()))?;

        let mut next_settings = component.get_settings();
        if !mutator(&mut next_settings) {
            return Ok(false);
        }

        self.apply_settings_locked(component_id, &component, next_settings)
            .await?;
        Ok(true)
    }

    /// 将指定组件的配置重置为 schema 默认值并原子持久化。
    /// 参数：`component_id` - 组件 ID。
    /// 返回：成功 Ok(())，组件不存在或应用/落盘失败返回 `ConfigError`。
    pub async fn reset_to_default(&self, component_id: &str) -> Result<(), ConfigError> {
        let lock = self.component_write_lock(component_id);
        let _component_guard = lock.lock().await;

        let component = self
            .inner
            .registry
            .get(component_id)
            .ok_or_else(|| ConfigError::NotFound(component_id.to_string()))?;

        let default_settings = component.get_default_settings();
        self.apply_settings_locked(component_id, &component, default_settings)
            .await
    }

    /// 查询组件是否启用。
    /// 优先查 enabled_map（持久化的用户选择），未记录则查组件的 default_enabled() 默认值。
    pub fn is_enabled(&self, component_id: &str) -> bool {
        self.inner.is_enabled(component_id)
    }

    /// 广播组件启用状态变更事件（含因 `SearchEngine` 单引擎互斥连带禁用的其他引擎）。
    /// 参数：`component_id` - 目标组件 ID；`component_type` - 目标组件类型；
    ///       `enabled` - 目标启用状态；`disabled_others` - 连带禁用的其他引擎 ID 列表。
    fn emit_enabled_changed(
        &self,
        component_id: &str,
        component_type: ComponentType,
        enabled: bool,
        disabled_others: Vec<String>,
    ) {
        for other_id in disabled_others {
            self.event_sender
                .send(ConfigEvent::EnabledChanged {
                    component_id: other_id,
                    component_type: ComponentType::SearchEngine,
                    enabled: false,
                })
                .ok();
        }

        self.event_sender
            .send(ConfigEvent::EnabledChanged {
                component_id: component_id.to_string(),
                component_type,
                enabled,
            })
            .ok();
    }

    /// 异步在持久化事务锁内写入单个组件启用状态并经 `spawn_blocking` 原子落盘（不广播 `EnabledChanged`）。
    ///
    /// 仅限 `ConfigManager` 内部静默持久化使用（如冲突 `SearchEngine` 入表即禁用）。
    /// 参数：`component_id` - 组件 ID；`enabled` - 目标启用状态。
    /// 返回：成功返回组件类型，未注册、落盘失败或后台任务异常中止返回 `ConfigError`。
    async fn set_enabled_inner_async(
        &self,
        component_id: &str,
        enabled: bool,
    ) -> Result<ComponentType, ConfigError> {
        let inner = Arc::clone(&self.inner);
        let id = component_id.to_string();
        runtime::spawn_blocking(move || inner.set_enabled_inner(&id, enabled))
            .await
            .map_err(|e| ConfigError::ApplyFailed(format!("组件启用状态写盘任务异常中止: {e}")))?
    }

    /// 异步设置组件启用状态：经 `spawn_blocking` 在持久化事务锁内完成状态变更（含 `SearchEngine` 单引擎互斥）
    /// 与原子写盘（失败时回滚），写盘完成后广播 `ConfigEvent::EnabledChanged`。
    ///
    /// 参数：`component_id` - 组件 ID；`enabled` - 目标启用状态。
    /// 返回：成功返回 `Ok(())`；未注册、落盘失败或后台任务异常中止返回 `ConfigError`。
    pub async fn set_enabled_async(
        &self,
        component_id: &str,
        enabled: bool,
    ) -> Result<(), ConfigError> {
        let inner = Arc::clone(&self.inner);
        let id = component_id.to_string();
        let (component_type, disabled_others) =
            runtime::spawn_blocking(move || inner.set_enabled_with_exclusivity(&id, enabled))
                .await
                .map_err(|e| {
                    ConfigError::ApplyFailed(format!("组件启用状态写盘任务异常中止: {e}"))
                })??;

        self.emit_enabled_changed(component_id, component_type, enabled, disabled_others);
        Ok(())
    }

    /// 设置组件启用状态（同步版本，供同步调用方与单元测试使用）。
    /// 持持久化事务锁完成状态变更（含 `SearchEngine` 单引擎互斥）与原子写盘（失败时回滚），释放锁后再发布事件。
    pub fn set_enabled(&self, component_id: &str, enabled: bool) -> Result<(), ConfigError> {
        let (component_type, disabled_others) = self
            .inner
            .set_enabled_with_exclusivity(component_id, enabled)?;

        self.emit_enabled_changed(component_id, component_type, enabled, disabled_others);
        Ok(())
    }

    /// 从本地持久化文件加载配置，应用到所有已注册组件。
    ///
    /// 加载前先校验每个组件的已保存配置是否符合当前 schema，校验失败时回退到默认值。
    /// 配置文件损坏时自动备份并继续使用空配置。
    /// 加载完成后保存配置快照供后续延迟注册的组件（如第三方插件）恢复。
    /// async：远端插件组件的 validate/apply 需经 RPC 下发（不得同步 block_on）。
    pub async fn load_from_storage(&self) -> Result<(), ConfigError> {
        let inner = Arc::clone(&self.inner);
        let (config, runtime_states) = crate::runtime::spawn_blocking(move || {
            let _persist_guard = inner.persist_lock.lock();
            let config = match inner.store.load() {
                Ok(c) => c,
                Err(e) => {
                    warn!("加载持久化配置失败: {}，将使用默认配置", e);
                    // 备份损坏的配置文件，保留现场便于排查
                    if let Err(backup_err) = inner.store.backup_corrupted() {
                        warn!("备份损坏配置文件失败: {}", backup_err);
                    }
                    PersistentConfig::default()
                }
            };
            let runtime_states = inner.store.load_runtime_state();
            (config, runtime_states)
        })
        .await
        .map_err(|e| ConfigError::ApplyFailed(format!("读取配置任务异常中止: {e}")))?;

        {
            let mut enabled_map = self.inner.enabled_map.write();
            for (component_id, state) in &config.components {
                enabled_map.insert(component_id.clone(), state.enabled);
            }
        }

        for (component_id, state) in &config.components {
            if let Some(component) = self.inner.registry.get(component_id) {
                // 先校验已保存配置是否符合当前 schema；校验失败时回退 schema 默认值
                // （与 register() 的已保存配置分支一致，避免组件停在未应用的构造默认值上）
                if let Err(e) = component.validate_settings(&state.settings).await {
                    warn!(
                        "组件 {} 的已保存配置校验失败，回退默认值: {}",
                        component_id, e
                    );
                    let defaults = component.get_default_settings();
                    if let Err(apply_err) = component.apply_settings(defaults).await {
                        warn!("组件 {} 应用默认配置失败: {}", component_id, apply_err);
                    } else {
                        component.on_settings_changed();
                    }
                    continue;
                }

                if let Err(e) = component.apply_settings(state.settings.clone()).await {
                    warn!("加载组件配置失败: {}, 错误: {}", component_id, e);
                } else {
                    component.on_settings_changed();
                }
            }
        }

        // 初始化在持久化配置中不存在的新组件，应用其默认配置
        for component in self.inner.registry.get_all() {
            let component_id = component.component_id().to_string();
            if !config.components.contains_key(&component_id) {
                let defaults = component.get_default_settings();
                if defaults.is_null() || defaults.as_object().map(|o| o.is_empty()).unwrap_or(false)
                {
                    continue;
                }
                if let Err(e) = component.apply_settings(defaults).await {
                    warn!("应用默认配置失败: {}, 错误: {}", component_id, e);
                } else {
                    component.on_settings_changed();
                    info!("首次初始化组件默认配置: {}", component_id);
                }
            }
        }

        // 保存配置快照，供后续 register() 恢复延迟注册组件的配置
        {
            let _persist_guard = self.inner.persist_lock.lock();
            *self.inner.loaded_config.write() = Some(config.clone());
        }

        // 恢复各组件运行态（独立文件，与用户配置分离；搜索管道构建前必须就绪）
        let mut restored = 0usize;
        for (component_id, state) in runtime_states {
            if let Some(component) = self.inner.registry.get(&component_id) {
                component.restore_runtime_state(state);
                restored += 1;
            }
        }

        info!(
            "配置加载完成，已加载 {} 个持久化配置，共 {} 个已注册组件，已恢复 {} 个组件运行态",
            config.components.len(),
            self.inner.registry.len(),
            restored
        );
        Ok(())
    }

    /// 构建包含当前所有已注册组件最新状态、并完整保留未加载/崩溃第三方插件与组件配置的 `PersistentConfig`。
    ///
    /// 此方法仅读取状态、构建数据结构，不执行任何 I/O。
    /// 返回：合并后的 `PersistentConfig`，供本地持久化或远程同步使用。
    pub fn build_persistent_config(&self) -> PersistentConfig {
        let _persist_guard = self.inner.persist_lock.lock();
        self.inner.build_persistent_config_locked()
    }

    /// 将当前所有组件及保留配置同步保存到本地持久化文件。
    /// 返回：保存成功返回 Ok，失败返回 Err。
    /// 远程同步已提取到 bootstrap.rs 中，由 ConfigEvent 监听器负责触发。
    /// 保存成功后更新内存中的配置快照，供后续 register() 恢复延迟注册组件使用。
    pub fn save_to_storage(&self) -> Result<(), ConfigError> {
        let _persist_guard = self.inner.persist_lock.lock();
        self.inner.save_to_storage_locked()
    }

    /// 异步持久化当前配置：在 `spawn_blocking` 中持统一 `persist_lock` 完成快照构建、原子写盘与快照更新。
    /// 返回：成功 Ok(())，失败返回 `ConfigError`（失败时不覆盖内存快照）。
    async fn save_to_storage_async(&self) -> Result<(), ConfigError> {
        let inner = Arc::clone(&self.inner);
        crate::runtime::spawn_blocking(move || {
            let _persist_guard = inner.persist_lock.lock();
            inner.save_to_storage_locked()
        })
        .await
        .map_err(|e| ConfigError::ApplyFailed(format!("配置写盘任务异常中止: {e}")))?
    }

    /// 记录第三方插件已发现的组件 ID 列表到持久化离线索引（去重保序，仅在索引变化时原子落盘）。
    /// 参数：`plugin_id` - 插件 ID；`component_ids` - 该插件暴露的组件 ID 列表。
    /// 返回：无（若读取或写盘失败仅记录告警，避免阻断插件加载主流程）。
    pub async fn record_plugin_components(&self, plugin_id: &str, component_ids: Vec<String>) {
        let mut seen = HashSet::with_capacity(component_ids.len());
        let deduped: Vec<String> = component_ids
            .into_iter()
            .filter(|id| seen.insert(id.clone()))
            .collect();
        let plugin_id = plugin_id.to_string();
        let inner = Arc::clone(&self.inner);

        let join_res = crate::runtime::spawn_blocking(move || {
            let _persist_guard = inner.persist_lock.lock();
            let mut base = match inner.load_base_config_locked() {
                Ok(cfg) => cfg,
                Err(e) => {
                    warn!(
                        "记录插件组件索引前读取持久化配置失败（跳过写入）: {} - {}",
                        plugin_id, e
                    );
                    return;
                }
            };

            if let Some(existing) = base.plugins.get(&plugin_id)
                && existing.component_ids == deduped
            {
                let mut guard = inner.loaded_config.write();
                if guard.is_none() {
                    *guard = Some(base);
                }
                return;
            }

            base.plugins
                .entry(plugin_id.clone())
                .or_default()
                .component_ids = deduped;
            inner.merge_registered_into(&mut base);

            if let Err(e) = inner.store.save(&base) {
                warn!("持久化插件组件离线索引失败 ({}): {}", plugin_id, e);
                return;
            }
            *inner.loaded_config.write() = Some(base);
        })
        .await;

        if let Err(e) = join_res {
            warn!("记录插件组件索引任务异常中止: {}", e);
        }
    }

    /// 查询持久化配置中记录的第三方插件启用状态（未记录时默认返回 `true`）。
    /// 参数：`plugin_id` - 插件 ID。
    /// 返回：`true` 表示启用，`false` 表示已持久化禁用。
    pub fn is_plugin_persisted_enabled(&self, plugin_id: &str) -> bool {
        self.inner
            .loaded_config
            .read()
            .as_ref()
            .and_then(|c| c.plugins.get(plugin_id))
            .map(|p| p.enabled)
            .unwrap_or(true)
    }

    /// 设置并原子持久化第三方插件级启用状态（保留已有 `component_ids` 离线索引）。
    /// 参数：`plugin_id` - 插件 ID；`enabled` - 目标启用状态。
    /// 返回：成功 Ok(())，读取或原子写盘失败返回 `ConfigError`。
    pub async fn set_plugin_persisted_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
    ) -> Result<(), ConfigError> {
        let plugin_id = plugin_id.to_string();
        let inner = Arc::clone(&self.inner);
        crate::runtime::spawn_blocking(move || {
            let _persist_guard = inner.persist_lock.lock();
            let mut base = inner.load_base_config_locked()?;
            base.plugins.entry(plugin_id).or_default().enabled = enabled;
            inner.merge_registered_into(&mut base);
            inner.store.save(&base)?;
            *inner.loaded_config.write() = Some(base);
            Ok(())
        })
        .await
        .map_err(|e| ConfigError::ApplyFailed(format!("插件启用状态写盘任务异常中止: {e}")))?
    }

    /// 在显式卸载第三方插件时彻底清理其持久化插件条目、所属组件配置及运行时启用缓存。
    ///
    /// 即使插件当前处于停止或崩溃状态（组件未注册在 `registry` 中），
    /// 仍按离线索引 `plugins[plugin_id].component_ids` 完成全量清除并原子写盘。
    /// 参数：`plugin_id` - 待清理的第三方插件 ID。
    /// 返回：成功 Ok(())，读取或原子写盘失败返回 `ConfigError`。
    pub async fn purge_plugin_config(&self, plugin_id: &str) -> Result<(), ConfigError> {
        let plugin_id = plugin_id.to_string();
        let inner = Arc::clone(&self.inner);
        crate::runtime::spawn_blocking(move || {
            let _persist_guard = inner.persist_lock.lock();
            let mut base = inner.load_base_config_locked()?;

            let removed_plugin = base.plugins.remove(&plugin_id);
            inner.plugin_registered_components.remove(&plugin_id);
            let component_ids = removed_plugin
                .as_ref()
                .map(|p| p.component_ids.clone())
                .unwrap_or_default();
            let mut changed = removed_plugin.is_some();

            for component_id in &component_ids {
                inner.registry.unregister(component_id);
                inner.registry_generation.fetch_add(1, Ordering::Release);
                if inner.enabled_map.write().remove(component_id).is_some() {
                    changed = true;
                }
                inner.component_write_locks.remove(component_id);
                if base.components.remove(component_id).is_some() {
                    changed = true;
                }
            }

            if !changed {
                let mut guard = inner.loaded_config.write();
                if guard.is_none() {
                    *guard = Some(base);
                }
                return Ok(());
            }

            inner.merge_registered_into(&mut base);
            inner.store.save(&base)?;
            *inner.loaded_config.write() = Some(base);
            Ok(())
        })
        .await
        .map_err(|e| ConfigError::ApplyFailed(format!("卸载清理配置任务异常中止: {e}")))?
    }

    /// 将各组件运行态立即写入独立的运行态文件（与用户配置分离）。
    ///
    /// 调用方：插件卸载、退出前清理及需要同步落盘的测试；常规启动记录与反馈走
    /// [`Self::schedule_runtime_state_flush`] 的 5s 防抖合并路径。失败仅告警——
    /// 运行态是可再生的统计数据，写入失败不应影响主流程。
    pub fn flush_runtime_state(&self) {
        self.inner.flush_runtime_state();
    }

    /// 标记运行态已变更并调度一次 5 秒防抖合并的异步落盘。
    /// 若写盘期间又有新变更，会在下一轮窗口补刷；调用 [`Self::flush_runtime_state_async`]
    /// 会立即落盘并清零脏标记。
    pub fn schedule_runtime_state_flush(&self) {
        self.schedule_runtime_state_flush_with_delay(RUNTIME_STATE_FLUSH_DEBOUNCE);
    }

    /// 使用指定防抖延迟调度运行态异步落盘（供内部与单元测试使用）。
    /// 参数：`delay` - 防抖合并窗口时长。
    /// 返回：无。
    pub(crate) fn schedule_runtime_state_flush_with_delay(&self, delay: Duration) {
        self.inner.schedule_runtime_state_flush_with_delay(delay);
    }

    /// 异步将各组件运行态快照经 `spawn_blocking` 立即串行采集并原子落盘，
    /// 同时清零防抖脏标记，避免在异步线程阻塞磁盘 I/O 或退出后遗留未写变更。
    pub async fn flush_runtime_state_async(&self) {
        let inner = Arc::clone(&self.inner);
        if let Err(e) = runtime::spawn_blocking(move || inner.flush_runtime_state()).await {
            warn!("异步运行态保存任务异常中止: {}", e);
        }
    }

    /// 同步持久化第三方插件级启用状态，并在全部组件处于禁用态时按需恢复非冲突组件。
    ///
    /// 参数：`plugin_id` - 插件 ID；`enabled` - 目标启用状态；
    ///       `component_ids` - 当前已加载的组件 ID 列表；`restore_all_disabled` - 是否执行全禁用恢复。
    /// 返回：成功返回插件是否至少存在一个启用组件（`Ok(bool)`），落盘失败返回 `Err(String)`。
    async fn sync_plugin_persisted_enabled(
        &self,
        plugin_id: &str,
        enabled: bool,
        component_ids: &[String],
        restore_all_disabled: bool,
    ) -> Result<bool, String> {
        self.set_plugin_persisted_enabled(plugin_id, enabled)
            .await
            .map_err(|e| e.to_string())?;
        if !enabled {
            return Ok(false);
        }
        if !restore_all_disabled {
            return Ok(true);
        }
        if !component_ids.is_empty() && component_ids.iter().all(|id| !self.is_enabled(id)) {
            for id in component_ids {
                let is_conflicting_engine = self
                    .find_configurable(id)
                    .is_some_and(|c| c.component_type() == ComponentType::SearchEngine)
                    && self
                        .get_by_type(ComponentType::SearchEngine)
                        .into_iter()
                        .any(|se| se.component_id() != id && self.is_enabled(se.component_id()));
                if is_conflicting_engine {
                    continue;
                }
                if let Err(err) = self.set_enabled_async(id, true).await {
                    tracing::warn!(
                        plugin_id = %plugin_id,
                        component_id = %id,
                        error = %err,
                        "恢复插件全部禁用组件的启用状态失败"
                    );
                }
            }
        }
        Ok(!component_ids.is_empty() && component_ids.iter().any(|id| self.is_enabled(id)))
    }

    /// 卸载第三方插件时的配置清理事务：原子移除 `smart-trigger-config` 中的禁用残留并清理插件持久化配置。
    ///
    /// 参数：`plugin_id` - 待清理的第三方插件 ID。
    /// 返回：成功返回 `Ok(())`，清理持久化配置失败返回 `Err(String)`。
    async fn purge_on_uninstall(&self, plugin_id: &str) -> Result<(), String> {
        match self
            .update_settings_atomic(SMART_TRIGGER_CONFIG_ID, |value| {
                let Ok(mut settings) =
                    serde_json::from_value::<SmartTriggerSettings>(value.clone())
                else {
                    return false;
                };
                if settings.is_plugin_enabled(plugin_id) {
                    return false;
                }
                settings.set_plugin_enabled(plugin_id, true);
                match serde_json::to_value(&settings) {
                    Ok(serialized) => {
                        *value = serialized;
                        true
                    }
                    Err(_) => false,
                }
            })
            .await
        {
            Ok(_) | Err(ConfigError::NotFound(_)) => {}
            Err(e) => {
                warn!(
                    "卸载插件 {} 后清理 smart-trigger-config 失败: {}",
                    plugin_id, e
                );
            }
        }

        self.purge_plugin_config(plugin_id)
            .await
            .map_err(|e| e.to_string())
    }

    /// 处理 PluginManager 发来的 PluginRuntimeEvent。
    ///
    /// 纯业务逻辑：注册/解注册 Configurable（含 `SearchEngine` 单引擎冲突禁用）、
    /// 执行插件关联配置同步并回复事务回执、转发 ConfigEvent 通知 SessionRouter。
    /// 事件循环由 kernel 负责（与 SR 的 ConfigEvent 监听模式一致，且保持双循环分离以防死锁）。
    /// async：注册远端插件组件时 apply/validate/on_enabled_changed 需经 RPC 下发。
    pub async fn handle_plugin_event(&self, event: &PluginRuntimeEvent) {
        match event {
            PluginRuntimeEvent::PluginLoaded { bundle, ack } => {
                // 兜底防线：主冲突预检已下沉到 plugin-host 的 load/crash_loop
                // （组件清单到手后、登记前拒绝并关进程）。此处防的是未来新增的
                // 加载路径漏检，或插件间竞态（预检与注册之间插入其他插件）。
                // 任一组件与已注册组件撞 id 则拒绝整个插件，避免
                // 「部分组件注册成功、路由已建但配置缺失」的半提交状态。
                //
                // 注意：命中此处**不必然**表示预检有缺陷——预检是同步快照、
                // 注册是异步事件，两者之间并发加载同 id 插件会正常触发本分支；
                // 排查时应先排除「并发安装/重载同 id 插件」再怀疑预检漏检。
                for c in &bundle.configurables {
                    if let Some(existing) = self.inner.registry.get(c.component_id()) {
                        let msg = format!(
                            "拒绝注册插件 {}：组件 id '{}' 与已注册组件（{}）冲突",
                            bundle.plugin_id,
                            c.component_id(),
                            existing.component_name()
                        );
                        error!(
                            "{msg}（兜底命中：竞态窗口或预检漏检，见 handle_plugin_event 注释）"
                        );
                        if let Some(ack) = ack {
                            ack.reply(Err(msg));
                        }
                        return;
                    }
                }
                let mut registered_ids: Vec<String> =
                    Vec::with_capacity(bundle.configurables.len());
                for c in &bundle.configurables {
                    if let Err(e) = self.register(c.clone()).await {
                        let msg = format!(
                            "插件 {} 组件 {} 注册配置失败: {}",
                            bundle.plugin_id,
                            c.component_id(),
                            e
                        );
                        error!("{msg}");
                        for rollback_id in registered_ids {
                            self.unregister(&rollback_id);
                        }
                        if let Some(ack) = ack {
                            ack.reply(Err(msg));
                        }
                        return;
                    }
                    registered_ids.push(c.component_id().to_string());
                }
                // 单搜索引擎不变式：若已有其他启用引擎，则在转发 PluginRegistered 前静默禁用新引擎
                // 并通知组件，避免广播多余的 EnabledChanged 事件触发重复管线重建。
                for c in &bundle.configurables {
                    if c.component_type() == ComponentType::SearchEngine
                        && self.is_enabled(c.component_id())
                    {
                        let engine_id = c.component_id();
                        let has_other_enabled = self
                            .inner
                            .registry
                            .get_by_type(ComponentType::SearchEngine)
                            .into_iter()
                            .any(|se| {
                                se.component_id() != engine_id
                                    && self.inner.is_enabled(se.component_id())
                            });
                        if has_other_enabled {
                            warn!(
                                "第三方搜索引擎 {} 注册时已有启用的搜索引擎，自动禁用并持久化以维持单引擎不变式",
                                engine_id
                            );
                            if let Err(e) = self.set_enabled_inner_async(engine_id, false).await {
                                warn!("持久化冲突搜索引擎 {} 禁用状态失败: {}", engine_id, e);
                                self.inner
                                    .enabled_map
                                    .write()
                                    .insert(engine_id.to_string(), false);
                            }
                            c.on_enabled_changed(false).await;
                        }
                    }
                }
                self.inner
                    .plugin_registered_components
                    .insert(bundle.plugin_id.clone(), registered_ids.clone());
                if let Err(e) = self.event_sender.send(ConfigEvent::PluginRegistered {
                    bundle: bundle.clone(),
                    ack: ack.clone(),
                }) {
                    let msg = format!(
                        "插件 {} 转发 PluginRegistered 失败（无 ConfigEvent 订阅者）: {}",
                        bundle.plugin_id, e
                    );
                    error!("{msg}");
                    self.inner
                        .plugin_registered_components
                        .remove(&bundle.plugin_id);
                    for rollback_id in registered_ids {
                        self.unregister(&rollback_id);
                    }
                    if let Some(ack) = ack {
                        ack.reply(Err(msg));
                    }
                }
            }
            PluginRuntimeEvent::PluginUnloaded { bundle, ack } => {
                if let Some((_, registered_ids)) = self
                    .inner
                    .plugin_registered_components
                    .remove(&bundle.plugin_id)
                {
                    for id in &registered_ids {
                        self.unregister(id);
                    }
                    self.event_sender
                        .send(ConfigEvent::PluginUnregistered(bundle.clone()))
                        .ok();
                }
                if let Some(ack) = ack {
                    ack.reply(Ok(()));
                }
            }
            PluginRuntimeEvent::SyncPluginConfig { op, ack } => {
                let result = match op {
                    PluginConfigOp::RecordComponents {
                        plugin_id,
                        component_ids,
                    } => {
                        self.record_plugin_components(plugin_id, component_ids.clone())
                            .await;
                        Ok(true)
                    }
                    PluginConfigOp::SetPersistedEnabled {
                        plugin_id,
                        enabled,
                        component_ids,
                        restore_all_disabled,
                    } => {
                        self.sync_plugin_persisted_enabled(
                            plugin_id,
                            *enabled,
                            component_ids,
                            *restore_all_disabled,
                        )
                        .await
                    }
                    PluginConfigOp::PurgeOnUninstall { plugin_id } => {
                        self.purge_on_uninstall(plugin_id).await.map(|()| true)
                    }
                };
                ack.reply(result);
            }
        }
    }

    // endregion

    /// 启动测试用 `PluginRuntimeEvent` 消费循环，把事件路由到 `self.handle_plugin_event`。
    /// 返回：事件发送端与后台消费任务句柄（测试结束后 abort）。
    #[cfg(test)]
    pub(crate) fn spawn_test_plugin_event_bus(
        self: &Arc<Self>,
    ) -> (
        crate::core::config::event::PluginEventSender,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, mut rx) = crate::core::config::event::create_plugin_event_bus(32);
        let cm = Arc::clone(self);
        let handle = crate::runtime::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => cm.handle_plugin_event(&ev).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        (tx, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::event::PluginBundle;
    use hare_plugin_api::config::{ComponentCore, SettingDefinition};
    use hare_plugin_api::plugin::{PluginKind, PluginMetadata, PluginMode};
    use serde_json::json;

    /// 测试用最小 Configurable —— 仅承载身份元数据，空 schema 与空设置。
    ///
    /// 仅限本文件（manager.rs 测试模块）内使用，
    /// 用于验证注册查重与第三方插件整包拒绝逻辑。
    struct StubComponent {
        /// 组件 ID、名称、类型等元数据。
        core: ComponentCore,
    }
    impl Configurable for StubComponent {
        fn core(&self) -> &ComponentCore {
            &self.core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            vec![]
        }
        fn get_settings(&self) -> serde_json::Value {
            json!({})
        }
    }

    /// 注册查重契约：同一 component_id 第二次注册被拒绝，先注册者不被覆盖。
    #[tokio::test]
    async fn register_rejects_duplicate_component_id() {
        let cm = ConfigManager::new(std::env::temp_dir().join("hare-duplicate-register-test"));
        let first: Arc<dyn Configurable> = Arc::new(StubComponent {
            core: ComponentCore::new(
                "dup".into(),
                "先注册".into(),
                "第一个".into(),
                ComponentType::Plugin,
                0,
            ),
        });
        let second: Arc<dyn Configurable> = Arc::new(StubComponent {
            core: ComponentCore::new(
                "dup".into(),
                "后注册".into(),
                "第二个".into(),
                ComponentType::Plugin,
                0,
            ),
        });

        cm.register(first).await.expect("首次注册应成功");
        assert!(
            cm.register(second).await.is_err(),
            "重复 component_id 注册必须返回 Err"
        );

        let registered = cm.find_configurable("dup").expect("先注册组件应保留");
        assert_eq!(
            registered.component_name(),
            "先注册",
            "后注册者不得覆盖先注册者"
        );
    }

    /// 验证并发注册同 ID 组件被串行化并拒绝重复项，且类型索引与注册表直调均不产生重复条目。
    #[tokio::test]
    async fn register_rejects_duplicate_and_keeps_type_index_unique() {
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        let comp_type = ComponentType::Plugin;

        let mut c1 = StatefulTestComponent::new("dup-concurrent", "v1");
        c1.apply_delay = std::time::Duration::from_millis(20);
        let mut c2 = StatefulTestComponent::new("dup-concurrent", "v2");
        c2.apply_delay = std::time::Duration::from_millis(20);

        let (r1, r2) = tokio::join!(
            cm.register(Arc::new(c1) as Arc<dyn Configurable>),
            cm.register(Arc::new(c2) as Arc<dyn Configurable>),
        );

        let outcomes = [r1, r2];
        let ok_count = outcomes.iter().filter(|r| r.is_ok()).count();
        let already_registered_count = outcomes
            .iter()
            .filter(
                |r| matches!(r, Err(ConfigError::AlreadyRegistered(id)) if id == "dup-concurrent"),
            )
            .count();
        assert_eq!(ok_count, 1, "并发注册同 component_id 只能成功一次");
        assert_eq!(
            already_registered_count, 1,
            "并发重复注册必须返回 ConfigError::AlreadyRegistered"
        );
        assert_eq!(
            cm.get_by_type(comp_type).len(),
            1,
            "type_index 中不得出现重复 component_id"
        );

        // 直接验证 ConfigurableRegistry::try_register 的原子防重与 type_index 去重
        let registry = ConfigurableRegistry::new();
        let first: Arc<dyn Configurable> = Arc::new(StubComponent {
            core: ComponentCore::new(
                "direct-dup".into(),
                "首个组件".into(),
                String::new(),
                comp_type,
                0,
            ),
        });
        let second: Arc<dyn Configurable> = Arc::new(StubComponent {
            core: ComponentCore::new(
                "direct-dup".into(),
                "重复组件".into(),
                String::new(),
                comp_type,
                0,
            ),
        });
        assert!(registry.try_register(first).is_ok());
        let existing = registry
            .try_register(second)
            .expect_err("ConfigurableRegistry::try_register 重复注册同 ID 必须返回 Err");
        assert_eq!(existing.component_name(), "首个组件");
        assert_eq!(
            registry.get_by_type(comp_type).len(),
            1,
            "try_register 重复拒绝后 type_index 不得新增重复项"
        );
    }

    /// 验证 `ConfigManager::apply_settings` 通过 `SettingsContribution::strip_transient`
    /// 递归剔除嵌套数组对象中的 `transient: true` 字段，内存与磁盘均不落盘临时值。
    #[tokio::test]
    async fn apply_settings_strips_nested_transient_fields() {
        use crate::core::config::setting_builders::SchemaBuilder;
        use hare_plugin_api::config::EffectActionBinding;

        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());

        let mut comp = StatefulTestComponent::new("nested-transient-comp", "init");
        comp.schema = vec![
            SchemaBuilder::array("entries", "Entries", "Test entries")
                .object_items(vec![
                    SchemaBuilder::text("target", "Target", "Target")
                        .default("")
                        .build_field(),
                    SchemaBuilder::path("custom_icon_path", "Icon", "Icon path")
                        .file()
                        .default("")
                        .effect_action(EffectActionBinding {
                            action: "apply_override".into(),
                            component: None,
                            field_mapping: vec![(
                                "custom_icon_path".into(),
                                "custom_icon_path".into(),
                            )],
                            transient: true,
                        })
                        .build_field(),
                ])
                .default(json!([]))
                .build(),
        ];
        comp.default_settings = json!({ "entries": [] });
        *comp.settings.write() = json!({ "entries": [] });

        cm.register(Arc::new(comp) as Arc<dyn Configurable>)
            .await
            .unwrap();

        cm.apply_settings(
            "nested-transient-comp",
            json!({
                "entries": [
                    {
                        "target": "C:\\app.exe",
                        "custom_icon_path": "C:\\temp\\icon.png"
                    }
                ]
            }),
        )
        .await
        .unwrap();

        let expected = json!({
            "entries": [{ "target": "C:\\app.exe" }]
        });
        assert_eq!(
            cm.get_settings("nested-transient-comp").unwrap(),
            expected,
            "内存态 settings 不得保留数组对象内的 transient 字段"
        );
        let disk = ConfigStore::new(dir.path().to_path_buf()).load().unwrap();
        assert_eq!(
            disk.components["nested-transient-comp"].settings, expected,
            "持久化磁盘配置不得保留数组对象内的 transient 字段"
        );
    }

    /// 第三方插件整包拒绝契约：任一组件 id 与已注册组件冲突时，
    /// 整个插件不注册任何组件（含无冲突组件），避免「路由已建但配置缺失」的半提交状态。
    #[tokio::test]
    async fn handle_plugin_event_rejects_plugin_with_colliding_component() {
        let cm = ConfigManager::new(std::env::temp_dir().join("hare-plugin-collision-test"));
        cm.register(Arc::new(StubComponent {
            core: ComponentCore::new(
                "shared".into(),
                "内置组件".into(),
                "宿主占位".into(),
                ComponentType::Plugin,
                0,
            ),
        }))
        .await
        .unwrap();

        // 构造轻量第三方插件组件包：组件 shared（与宿主冲突）+ unique（无冲突）。
        let metadata = Arc::new(PluginMetadata {
            id: "com.example.collide".into(),
            name: "碰撞测试".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: vec![],
            trigger_description: None,
            supported_os: vec![],
            priority: 0,
            kind: PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: PluginMode::Panel,
            match_rules: Vec::new(),
        });
        let make_component = |component_id: &str, name: &str| -> Arc<dyn Configurable> {
            Arc::new(StubComponent {
                core: ComponentCore::new(
                    component_id.into(),
                    name.into(),
                    String::new(),
                    ComponentType::Plugin,
                    50,
                ),
            })
        };
        let bundle = PluginBundle {
            plugin_id: "com.example.collide".into(),
            metadata,
            configurables: vec![
                make_component("shared", "冲突组件"),
                make_component("unique", "独立组件"),
            ],
            data_sources: Vec::new(),
            action_executors: Vec::new(),
            search_engines: Vec::new(),
            score_boosters: Vec::new(),
            keyword_optimizers: Vec::new(),
            keyword_injectors: Vec::new(),
            plugins: Vec::new(),
            permissions: std::collections::HashSet::new(),
        };

        let (ack, ack_rx) = crate::core::config::event::PluginLoadAck::pair();
        cm.handle_plugin_event(&PluginRuntimeEvent::PluginLoaded {
            bundle,
            ack: Some(ack),
        })
        .await;
        let ack_err = ack_rx.await.expect("冲突拒绝应回复 ack");
        assert!(ack_err.is_err(), "冲突插件 ack 必须为 Err");

        assert!(
            cm.find_configurable("unique").is_none(),
            "冲突插件应整包拒绝，无冲突组件也不得注册"
        );
        let shared = cm.find_configurable("shared").expect("宿主组件应保留");
        assert_eq!(
            shared.component_name(),
            "内置组件",
            "插件组件不得覆盖宿主组件"
        );
    }

    /// 冲突拒绝或未通过 `PluginLoaded` 入表的插件收到回滚 `PluginUnloaded` 时，
    /// 必须正常回复 `ack`（防超死锁/超时告警），同时不得注销既有组件或发出 `ConfigEvent::PluginUnregistered`。
    #[tokio::test]
    async fn plugin_unloaded_after_collision_rejection_acks_without_emitting_unregistered() {
        use crate::core::config::event::PluginOpAck;

        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        cm.register(Arc::new(StubComponent {
            core: ComponentCore::new(
                "shared.ds".into(),
                "既有数据源".into(),
                "宿主或既有插件占位".into(),
                ComponentType::DataSource,
                0,
            ),
        }))
        .await
        .unwrap();

        let metadata = Arc::new(PluginMetadata {
            id: "com.example.collide.unload".into(),
            name: "碰撞回滚测试".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: vec![],
            trigger_description: None,
            supported_os: vec![],
            priority: 10,
            kind: PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: Vec::new(),
        });
        let colliding_comp: Arc<dyn Configurable> = Arc::new(StubComponent {
            core: ComponentCore::new(
                "shared.ds".into(),
                "冲突数据源".into(),
                String::new(),
                ComponentType::DataSource,
                50,
            ),
        });
        let bundle = PluginBundle {
            plugin_id: "com.example.collide.unload".into(),
            metadata,
            configurables: vec![colliding_comp],
            data_sources: Vec::new(),
            action_executors: Vec::new(),
            search_engines: Vec::new(),
            score_boosters: Vec::new(),
            keyword_optimizers: Vec::new(),
            keyword_injectors: Vec::new(),
            plugins: Vec::new(),
            permissions: std::collections::HashSet::new(),
        };

        let (load_ack, load_ack_rx) = crate::core::config::event::PluginLoadAck::pair();
        cm.handle_plugin_event(&PluginRuntimeEvent::PluginLoaded {
            bundle: bundle.clone(),
            ack: Some(load_ack),
        })
        .await;
        assert!(
            load_ack_rx.await.unwrap().is_err(),
            "组件 ID 冲突的 PluginLoaded 必须回执 Err"
        );

        let mut rx = cm.event_sender().subscribe();
        let (unload_ack, unload_ack_rx) = PluginOpAck::pair();
        cm.handle_plugin_event(&PluginRuntimeEvent::PluginUnloaded {
            bundle,
            ack: Some(unload_ack),
        })
        .await;

        assert!(
            unload_ack_rx.await.unwrap().is_ok(),
            "回滚 PluginUnloaded 必须回复 Ok(()) 回执"
        );
        assert!(
            cm.find_configurable("shared.ds").is_some(),
            "碰撞既有组件必须保持注册"
        );
        let mut emitted = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            emitted.push(ev);
        }
        assert!(
            !emitted
                .iter()
                .any(|ev| matches!(ev, ConfigEvent::PluginUnregistered(_))),
            "未曾成功入表注册的插件收到 PluginUnloaded 时不得广播 ConfigEvent::PluginUnregistered，实际事件: {:?}",
            emitted
        );
        assert!(
            !emitted
                .iter()
                .any(|ev| matches!(ev, ConfigEvent::Unregistered { .. })),
            "未曾成功入表注册的插件收到 PluginUnloaded 时不得广播 ConfigEvent::Unregistered"
        );
    }

    /// 验证 `handle_plugin_event` 在无冲突时完整注册组件并转发 `PluginRegistered`，
    /// 卸载时注销组件并转发 `PluginUnregistered`。
    #[tokio::test]
    async fn handle_plugin_event_registers_and_unloads_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        let mut rx = cm.event_sender().subscribe();

        let metadata = Arc::new(PluginMetadata {
            id: "com.example.bundle".into(),
            name: "Bundle Test".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: vec![],
            trigger_description: None,
            supported_os: vec![],
            priority: 100,
            kind: PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: Vec::new(),
        });
        let comp: Arc<dyn Configurable> = Arc::new(StubComponent {
            core: ComponentCore::new(
                "bundle.comp".into(),
                "Bundle Comp".into(),
                String::new(),
                ComponentType::DataSource,
                10,
            ),
        });
        let bundle = PluginBundle {
            plugin_id: "com.example.bundle".into(),
            metadata,
            configurables: vec![comp],
            data_sources: Vec::new(),
            action_executors: Vec::new(),
            search_engines: Vec::new(),
            score_boosters: Vec::new(),
            keyword_optimizers: Vec::new(),
            keyword_injectors: Vec::new(),
            plugins: Vec::new(),
            permissions: std::collections::HashSet::new(),
        };

        let (ack, _ack_rx) = crate::core::config::event::PluginLoadAck::pair();
        cm.handle_plugin_event(&PluginRuntimeEvent::PluginLoaded {
            bundle: bundle.clone(),
            ack: Some(ack),
        })
        .await;
        assert!(cm.find_configurable("bundle.comp").is_some());

        let ev1 = rx.recv().await.unwrap();
        assert!(
            matches!(ev1, ConfigEvent::Registered { ref component_id, .. } if component_id == "bundle.comp")
        );
        let ev2 = rx.recv().await.unwrap();
        assert!(
            matches!(ev2, ConfigEvent::PluginRegistered { ref bundle, ack: Some(_) } if bundle.plugin_id == "com.example.bundle")
        );

        cm.handle_plugin_event(&PluginRuntimeEvent::PluginUnloaded { bundle, ack: None })
            .await;
        assert!(cm.find_configurable("bundle.comp").is_none());

        let ev3 = rx.recv().await.unwrap();
        assert!(
            matches!(ev3, ConfigEvent::Unregistered { ref component_id } if component_id == "bundle.comp")
        );
        let ev4 = rx.recv().await.unwrap();
        assert!(
            matches!(ev4, ConfigEvent::PluginUnregistered(ref b) if b.plugin_id == "com.example.bundle")
        );
    }

    struct StatefulTestComponent {
        core: ComponentCore,
        schema: Vec<SettingDefinition>,
        settings: RwLock<serde_json::Value>,
        default_settings: serde_json::Value,
        active_count: std::sync::atomic::AtomicUsize,
        max_active: std::sync::atomic::AtomicUsize,
        apply_delay: std::time::Duration,
        barrier: std::sync::OnceLock<Arc<tokio::sync::Barrier>>,
    }

    impl StatefulTestComponent {
        fn new(id: &str, default_val: &str) -> Self {
            use crate::core::config::setting_builders::SchemaBuilder;
            Self {
                core: ComponentCore::new(
                    id.into(),
                    id.into(),
                    "测试组件".into(),
                    ComponentType::Plugin,
                    0,
                ),
                schema: vec![
                    SchemaBuilder::text("v", "Value", "Test value")
                        .default(default_val)
                        .build(),
                ],
                settings: RwLock::new(json!({ "v": default_val })),
                default_settings: json!({ "v": default_val }),
                active_count: std::sync::atomic::AtomicUsize::new(0),
                max_active: std::sync::atomic::AtomicUsize::new(0),
                apply_delay: std::time::Duration::ZERO,
                barrier: std::sync::OnceLock::new(),
            }
        }
    }

    #[async_trait::async_trait]
    impl Configurable for StatefulTestComponent {
        fn core(&self) -> &ComponentCore {
            &self.core
        }
        fn setting_schema(&self) -> Vec<SettingDefinition> {
            self.schema.clone()
        }
        fn get_settings(&self) -> serde_json::Value {
            self.settings.read().clone()
        }
        fn get_default_settings(&self) -> serde_json::Value {
            self.default_settings.clone()
        }
        async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
            use std::sync::atomic::Ordering;
            let active = self.active_count.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            if let Some(barrier) = self.barrier.get().cloned() {
                barrier.wait().await;
            }
            if !self.apply_delay.is_zero() {
                tokio::time::sleep(self.apply_delay).await;
            }
            *self.settings.write() = settings;
            self.active_count.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn save_to_storage_preserves_unloaded_third_party_plugin_config() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("hare_config.json");
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&json!({
                "version": "3",
                "components": {
                    "builtin-a": {
                        "enabled": true,
                        "settings": { "v": "saved" }
                    },
                    "ext-comp": {
                        "enabled": false,
                        "settings": { "api_key": "secret-123" }
                    }
                },
                "plugins": {
                    "com.ext.crashed": {
                        "enabled": true,
                        "componentIds": ["ext-comp"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let cm = ConfigManager::new(dir.path().to_path_buf());
        cm.register(Arc::new(StatefulTestComponent::new("builtin-a", "init")))
            .await
            .unwrap();
        cm.load_from_storage().await.unwrap();
        cm.save_to_storage().unwrap();
        cm.apply_settings("builtin-a", json!({ "v": "updated" }))
            .await
            .unwrap();

        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(raw["components"]["builtin-a"]["settings"]["v"], "updated");
        assert_eq!(
            raw["components"]["ext-comp"]["enabled"],
            json!(false),
            "未加载第三方组件的 enabled 应完好保留"
        );
        assert_eq!(
            raw["components"]["ext-comp"]["settings"]["api_key"],
            json!("secret-123"),
            "未加载第三方组件的 settings 应完好保留"
        );
        assert_eq!(
            raw["plugins"]["com.ext.crashed"]["componentIds"],
            json!(["ext-comp"]),
            "未加载第三方插件的离线索引应完好保留"
        );
    }

    #[tokio::test]
    async fn concurrent_apply_settings_serializes_per_component_writes() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));

        let mut comp_a = StatefulTestComponent::new("comp-a", "init");
        comp_a.apply_delay = std::time::Duration::from_millis(25);
        let comp_a = Arc::new(comp_a);
        cm.register(comp_a.clone() as Arc<dyn Configurable>)
            .await
            .unwrap();

        let mut tasks = Vec::new();
        for i in 0..5 {
            let cm = cm.clone();
            tasks.push(crate::runtime::spawn(async move {
                cm.apply_settings("comp-a", json!({ "v": format!("val-{i}") }))
                    .await
            }));
        }
        {
            let cm = cm.clone();
            tasks.push(crate::runtime::spawn(async move {
                cm.reset_to_default("comp-a").await
            }));
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures_util::future::join_all(tasks),
        )
        .await
        .expect("同一组件的并发写入应在有界时间内完成")
        .into_iter()
        .for_each(|res| res.unwrap().unwrap());

        assert_eq!(
            comp_a.max_active.load(Ordering::SeqCst),
            1,
            "同一组件的并发 apply_settings/reset_to_default 必须严格串行化"
        );

        let disk = ConfigStore::new(dir.path().to_path_buf()).load().unwrap();
        assert_eq!(
            disk.components["comp-a"].settings,
            comp_a.get_settings(),
            "最终磁盘配置与组件内存状态必须一致"
        );

        // 不同组件之间不得互相阻塞（在 register 完成后再装配 Barrier(2) 避免阻断初始化写入）
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let p1 = Arc::new(StatefulTestComponent::new("comp-p1", "d1"));
        let p2 = Arc::new(StatefulTestComponent::new("comp-p2", "d2"));
        cm.register(p1.clone() as Arc<dyn Configurable>)
            .await
            .unwrap();
        cm.register(p2.clone() as Arc<dyn Configurable>)
            .await
            .unwrap();
        p1.barrier.set(barrier.clone()).ok().unwrap();
        p2.barrier.set(barrier).ok().unwrap();

        let (r1, r2) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            futures_util::future::join(
                cm.apply_settings("comp-p1", json!({ "v": "x1" })),
                cm.apply_settings("comp-p2", json!({ "v": "x2" })),
            ),
        )
        .await
        .expect("不同组件的 apply_settings 不应互相阻塞");
        r1.unwrap();
        r2.unwrap();
    }

    #[tokio::test]
    async fn purge_plugin_config_removes_stopped_plugin_and_components() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("hare_config.json");
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&json!({
                "version": "3",
                "components": {
                    "builtin-a": {
                        "enabled": true,
                        "settings": { "v": "keep" }
                    },
                    "ext-comp": {
                        "enabled": false,
                        "settings": { "token": "xyz" }
                    }
                },
                "plugins": {
                    "com.ext.crashed": {
                        "enabled": true,
                        "componentIds": ["ext-comp"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let cm = ConfigManager::new(dir.path().to_path_buf());
        cm.register(Arc::new(StatefulTestComponent::new("builtin-a", "init")))
            .await
            .unwrap();
        cm.load_from_storage().await.unwrap();
        assert!(!cm.is_enabled("ext-comp"));

        cm.purge_plugin_config("com.ext.crashed").await.unwrap();
        // 幂等性验证
        cm.purge_plugin_config("com.ext.crashed").await.unwrap();

        let reloaded = ConfigStore::new(dir.path().to_path_buf()).load().unwrap();
        assert!(
            !reloaded.plugins.contains_key("com.ext.crashed"),
            "卸载后 plugins 索引条目必须移除"
        );
        assert!(
            !reloaded.components.contains_key("ext-comp"),
            "卸载后停机插件的组件配置必须彻底移除"
        );
        assert_eq!(reloaded.components["builtin-a"].settings["v"], "keep");

        let cm2 = ConfigManager::new(dir.path().to_path_buf());
        cm2.load_from_storage().await.unwrap();
        assert!(
            cm2.is_enabled("ext-comp"),
            "已清理组件的 enabled_map 缓存也应移除"
        );
    }

    #[tokio::test]
    async fn record_plugin_components_and_persisted_enabled_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        cm.load_from_storage().await.unwrap();

        assert!(
            cm.is_plugin_persisted_enabled("com.ext.a"),
            "未记录过的插件持久化启用态应默认 true"
        );

        cm.record_plugin_components("com.ext.a", vec!["c1".into(), "c2".into(), "c1".into()])
            .await;
        assert!(cm.is_plugin_persisted_enabled("com.ext.a"));

        cm.set_plugin_persisted_enabled("com.ext.a", false)
            .await
            .unwrap();
        assert!(!cm.is_plugin_persisted_enabled("com.ext.a"));

        // 二次发现组件不得覆盖已保存的 enabled=false
        cm.record_plugin_components("com.ext.a", vec!["c1".into(), "c2".into(), "c3".into()])
            .await;
        assert!(!cm.is_plugin_persisted_enabled("com.ext.a"));

        let cm2 = ConfigManager::new(dir.path().to_path_buf());
        cm2.load_from_storage().await.unwrap();
        assert!(!cm2.is_plugin_persisted_enabled("com.ext.a"));

        let disk = ConfigStore::new(dir.path().to_path_buf()).load().unwrap();
        let plugin_state = &disk.plugins["com.ext.a"];
        assert!(!plugin_state.enabled);
        assert_eq!(plugin_state.component_ids, vec!["c1", "c2", "c3"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_sync_set_enabled_and_async_plugin_persistence_never_clobber_or_resurrect() {
        const ROUNDS: usize = 30;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("hare_config.json");

        let mut components = serde_json::Map::new();
        components.insert(
            "builtin-a".to_string(),
            json!({ "enabled": true, "settings": { "v": "keep" } }),
        );
        let mut plugins = serde_json::Map::new();
        for r in 0..ROUNDS {
            let purge_comp = format!("ext-purge-{r}");
            let keep_comp = format!("ext-keep-{r}");
            components.insert(
                purge_comp.clone(),
                json!({ "enabled": false, "settings": { "secret": r } }),
            );
            components.insert(
                keep_comp.clone(),
                json!({ "enabled": true, "settings": { "token": r } }),
            );
            plugins.insert(
                format!("com.ext.purge-{r}"),
                json!({ "enabled": true, "componentIds": [purge_comp] }),
            );
            plugins.insert(
                format!("com.ext.keep-{r}"),
                json!({ "enabled": true, "componentIds": [keep_comp] }),
            );
        }
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&json!({
                "version": "3",
                "components": components,
                "plugins": plugins,
            }))
            .unwrap(),
        )
        .unwrap();

        let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
        cm.register(Arc::new(StatefulTestComponent::new("builtin-a", "init")))
            .await
            .unwrap();
        cm.load_from_storage().await.unwrap();

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let cm_sync1 = cm.clone();
        let stop1 = stop.clone();
        let h_set_enabled = crate::runtime::spawn_blocking(move || {
            let mut flag = false;
            while !stop1.load(std::sync::atomic::Ordering::Relaxed) {
                cm_sync1.set_enabled("builtin-a", flag).unwrap();
                flag = !flag;
            }
        });

        let cm_sync2 = cm.clone();
        let stop2 = stop.clone();
        let h_save = crate::runtime::spawn_blocking(move || {
            while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
                cm_sync2.save_to_storage().unwrap();
            }
        });

        let cm_async = cm.clone();
        let h_async = crate::runtime::spawn(async move {
            for r in 0..ROUNDS {
                let purge_id = format!("com.ext.purge-{r}");
                let keep_id = format!("com.ext.keep-{r}");
                let (p_res, k_res) = futures_util::future::join(
                    cm_async.purge_plugin_config(&purge_id),
                    cm_async.set_plugin_persisted_enabled(&keep_id, false),
                )
                .await;
                p_res.unwrap();
                k_res.unwrap();
            }
        });

        tokio::time::timeout(std::time::Duration::from_secs(10), h_async)
            .await
            .expect("异步清理与启用态写入应在有界时间内完成")
            .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        h_set_enabled.await.unwrap();
        h_save.await.unwrap();

        // 最后再执行一次同步/异步交叉收尾，确保两者状态均严格一致
        cm.set_enabled("builtin-a", false).unwrap();

        let disk = ConfigStore::new(dir.path().to_path_buf()).load().unwrap();
        assert!(
            !disk.components["builtin-a"].enabled,
            "最终同步 set_enabled(false) 状态必须落盘"
        );
        for r in 0..ROUNDS {
            assert!(
                !disk.plugins.contains_key(&format!("com.ext.purge-{r}")),
                "round {r}: 已清理插件条目不得被并发 save_to_storage/set_enabled 复活"
            );
            assert!(
                !disk.components.contains_key(&format!("ext-purge-{r}")),
                "round {r}: 已清理组件配置不得被并发 save_to_storage/set_enabled 复活"
            );
            assert!(
                !disk.plugins[&format!("com.ext.keep-{r}")].enabled,
                "round {r}: set_plugin_persisted_enabled(false) 不得被并发 sync 写盘抹除"
            );
            assert_eq!(
                disk.components[&format!("ext-keep-{r}")].settings["token"],
                json!(r),
                "round {r}: 其他第三方组件配置应保持完整"
            );
        }
    }

    /// 并发 `update_settings_atomic` 写同一组件时必须严格串行化读-改-写，不丢失并发写入。
    #[tokio::test]
    async fn update_settings_atomic_serializes_concurrent_rmw_without_lost_update() {
        use crate::core::config::setting_builders::SchemaBuilder;
        use crate::core::config::{SMART_TRIGGER_CONFIG_ID, SmartTriggerSettings};

        let dir = tempfile::tempdir().unwrap();
        let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));

        let mut st_comp = StatefulTestComponent::new(SMART_TRIGGER_CONFIG_ID, "");
        st_comp.schema = vec![
            SchemaBuilder::array("disabled_plugins", "Disabled", "Disabled plugins")
                .primitive_item(hare_plugin_api::config::PrimitiveType::Text)
                .default(json!([]))
                .build(),
        ];
        st_comp.default_settings = json!({ "disabled_plugins": [] });
        *st_comp.settings.write() = json!({ "disabled_plugins": [] });
        st_comp.apply_delay = std::time::Duration::from_millis(25);

        cm.register(Arc::new(st_comp) as Arc<dyn Configurable>)
            .await
            .unwrap();
        cm.load_from_storage().await.unwrap();

        let (r1, r2) = tokio::join!(
            cm.update_settings_atomic(SMART_TRIGGER_CONFIG_ID, |val| {
                let mut settings: SmartTriggerSettings =
                    serde_json::from_value(val.clone()).unwrap_or_default();
                settings.set_plugin_enabled("plugin.a", false);
                *val = serde_json::to_value(&settings).unwrap();
                true
            }),
            cm.update_settings_atomic(SMART_TRIGGER_CONFIG_ID, |val| {
                let mut settings: SmartTriggerSettings =
                    serde_json::from_value(val.clone()).unwrap_or_default();
                settings.set_plugin_enabled("plugin.b", false);
                *val = serde_json::to_value(&settings).unwrap();
                true
            }),
        );

        assert!(r1.expect("plugin.a 原子写入应成功"));
        assert!(r2.expect("plugin.b 原子写入应成功"));

        let mem: SmartTriggerSettings =
            serde_json::from_value(cm.get_settings(SMART_TRIGGER_CONFIG_ID).unwrap()).unwrap();
        assert!(
            !mem.is_plugin_enabled("plugin.a") && !mem.is_plugin_enabled("plugin.b"),
            "内存态必须同时保留两次并发写入: {:?}",
            mem.disabled_plugins
        );

        let disk = ConfigStore::new(dir.path().to_path_buf()).load().unwrap();
        let persisted: SmartTriggerSettings =
            serde_json::from_value(disk.components[SMART_TRIGGER_CONFIG_ID].settings.clone())
                .unwrap();
        assert!(
            !persisted.is_plugin_enabled("plugin.a") && !persisted.is_plugin_enabled("plugin.b"),
            "持久化文件必须同时保留两次并发写入，不得丢失更新: {:?}",
            persisted.disabled_plugins
        );
    }

    /// 已有启用引擎 E1 时，CM 处理含 E2 的 `PluginLoaded` 应在转发 `PluginRegistered` 前
    /// 自动禁用冲突引擎 E2、持久化 `enabled = false` 并调用 `on_enabled_changed(false)`，
    /// 且不向 `ConfigEvent` 广播多余的 `EnabledChanged("E2", false)`。
    #[tokio::test]
    async fn third_party_search_engine_conflict_disabled_by_cm_without_redundant_event() {
        use hare_plugin_api::{CandidateIndex, ScoredCandidate, SearchEngine};

        struct RecordingEngineStub {
            core: ComponentCore,
            enabled_events: Arc<parking_lot::Mutex<Vec<bool>>>,
        }

        impl RecordingEngineStub {
            fn new(id: &str, priority: u32) -> (Self, Arc<parking_lot::Mutex<Vec<bool>>>) {
                let events = Arc::new(parking_lot::Mutex::new(Vec::new()));
                let stub = Self {
                    core: ComponentCore::new(
                        id.into(),
                        id.into(),
                        String::new(),
                        ComponentType::SearchEngine,
                        priority,
                    ),
                    enabled_events: events.clone(),
                };
                (stub, events)
            }
        }

        #[async_trait::async_trait]
        impl Configurable for RecordingEngineStub {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
            async fn on_enabled_changed(&self, enabled: bool) {
                self.enabled_events.lock().push(enabled);
            }
        }

        #[async_trait::async_trait]
        impl SearchEngine for RecordingEngineStub {
            async fn calculate_scores(
                &self,
                _index: &CandidateIndex,
                _query: &str,
            ) -> Vec<ScoredCandidate> {
                Vec::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        cm.load_from_storage().await.unwrap();

        let (e1, _e1_events) = RecordingEngineStub::new("E1", 10);
        cm.register(Arc::new(e1) as Arc<dyn Configurable>)
            .await
            .unwrap();
        assert!(cm.is_enabled("E1"));

        let mut rx = cm.event_sender().subscribe();

        let (e2, e2_events) = RecordingEngineStub::new("E2", 0);
        let e2_arc = Arc::new(e2);
        let metadata = Arc::new(PluginMetadata {
            id: "com.example.engine2".into(),
            name: "Engine 2".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: String::new(),
            trigger_keywords: Vec::new(),
            trigger_description: None,
            supported_os: vec!["windows".into()],
            priority: 0,
            kind: PluginKind::ThirdParty,
            hotkey: None,
            icon: None,
            mode: PluginMode::Inline,
            match_rules: Vec::new(),
        });
        let bundle = PluginBundle {
            plugin_id: "com.example.engine2".into(),
            metadata,
            configurables: vec![e2_arc.clone() as Arc<dyn Configurable>],
            data_sources: Vec::new(),
            action_executors: Vec::new(),
            search_engines: vec![e2_arc as Arc<dyn SearchEngine>],
            score_boosters: Vec::new(),
            keyword_optimizers: Vec::new(),
            keyword_injectors: Vec::new(),
            plugins: Vec::new(),
            permissions: std::collections::HashSet::new(),
        };

        let (ack, _ack_rx) = crate::core::config::event::PluginLoadAck::pair();
        cm.handle_plugin_event(&PluginRuntimeEvent::PluginLoaded {
            bundle,
            ack: Some(ack),
        })
        .await;

        assert!(!cm.is_enabled("E2"), "冲突引擎 E2 注册后必须为禁用态");
        assert!(cm.is_enabled("E1"), "既有引擎 E1 必须保持启用态");
        assert_eq!(
            e2_events.lock().as_slice(),
            &[false],
            "E2 必须收到一次 on_enabled_changed(false)"
        );

        let disk = ConfigStore::new(dir.path().to_path_buf()).load().unwrap();
        assert_eq!(
            disk.components.get("E2").map(|c| c.enabled),
            Some(false),
            "冲突引擎 E2 的 enabled = false 必须已持久化落盘"
        );

        let mut emitted = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            emitted.push(ev);
        }
        assert!(
            emitted.iter().any(
                |ev| matches!(ev, ConfigEvent::PluginRegistered { bundle, .. } if bundle.plugin_id == "com.example.engine2")
            ),
            "必须转发 PluginRegistered 事件"
        );
        assert!(
            !emitted.iter().any(
                |ev| matches!(ev, ConfigEvent::EnabledChanged { component_id, .. } if component_id == "E2")
            ),
            "禁止向 ConfigEvent 广播多余的 EnabledChanged(\"E2\", false)"
        );
    }

    /// 显式启用新 `SearchEngine` 时，CM 必须原子禁用其余已启用引擎并广播 `EnabledChanged(false)`。
    #[tokio::test]
    async fn set_enabled_search_engine_enforces_single_engine_exclusivity() {
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        cm.load_from_storage().await.unwrap();

        let mk_engine = |id: &str| -> Arc<dyn Configurable> {
            Arc::new(StubComponent {
                core: ComponentCore::new(
                    id.into(),
                    id.into(),
                    String::new(),
                    ComponentType::SearchEngine,
                    0,
                ),
            })
        };
        cm.register(mk_engine("engine-a")).await.unwrap();
        cm.register(mk_engine("engine-b")).await.unwrap();

        let mut rx = cm.event_sender().subscribe();
        cm.set_enabled("engine-b", true).unwrap();

        assert!(!cm.is_enabled("engine-a"), "旧引擎 engine-a 必须被禁用");
        assert!(cm.is_enabled("engine-b"), "目标引擎 engine-b 必须启用");

        let disk = ConfigStore::new(dir.path().to_path_buf()).load().unwrap();
        assert!(!disk.components["engine-a"].enabled);
        assert!(disk.components["engine-b"].enabled);

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(events.iter().any(|ev| matches!(
            ev,
            ConfigEvent::EnabledChanged { component_id, component_type: ComponentType::SearchEngine, enabled: false }
            if component_id == "engine-a"
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            ConfigEvent::EnabledChanged { component_id, component_type: ComponentType::SearchEngine, enabled: true }
            if component_id == "engine-b"
        )));
    }

    /// 回归测试 [H-12]：`set_enabled_async` 经 `spawn_blocking` 持久化并广播互斥与目标事件，
    /// `flush_runtime_state_async` 经 `spawn_blocking` 串行落盘运行态。
    #[tokio::test]
    async fn set_enabled_async_and_flush_runtime_state_async_persist_and_emit() {
        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        cm.load_from_storage().await.unwrap();

        let mk_engine = |id: &str| -> Arc<dyn Configurable> {
            Arc::new(StubComponent {
                core: ComponentCore::new(
                    id.into(),
                    id.into(),
                    String::new(),
                    ComponentType::SearchEngine,
                    0,
                ),
            })
        };
        let gen0 = cm.registry_generation();
        cm.register(mk_engine("async-engine-a")).await.unwrap();
        cm.register(mk_engine("async-engine-b")).await.unwrap();
        assert_eq!(cm.registry_generation(), gen0 + 2);

        let mut rx = cm.event_sender().subscribe();
        cm.set_enabled_async("async-engine-b", true).await.unwrap();

        assert!(!cm.is_enabled("async-engine-a"));
        assert!(cm.is_enabled("async-engine-b"));
        let disk = ConfigStore::new(dir.path().to_path_buf()).load().unwrap();
        assert!(!disk.components["async-engine-a"].enabled);
        assert!(disk.components["async-engine-b"].enabled);

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        assert!(events.iter().any(|ev| matches!(
            ev,
            ConfigEvent::EnabledChanged { component_id, enabled: false, .. }
            if component_id == "async-engine-a"
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            ConfigEvent::EnabledChanged { component_id, enabled: true, .. }
            if component_id == "async-engine-b"
        )));

        cm.flush_runtime_state_async().await;
    }

    /// 验证 5s 防抖调度（测试注入短窗口）合并突发写入，且立即刷盘会清零脏标记避免冗余落盘。
    #[tokio::test]
    async fn schedule_runtime_state_flush_coalesces_burst_and_immediate_flush_clears_dirty() {
        struct CountingRuntimeComponent {
            core: ComponentCore,
            counter: Arc<AtomicU64>,
            calls: Arc<AtomicU64>,
        }
        impl Configurable for CountingRuntimeComponent {
            fn core(&self) -> &ComponentCore {
                &self.core
            }
            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }
            fn get_settings(&self) -> serde_json::Value {
                json!({})
            }
            fn runtime_state(&self) -> Option<serde_json::Value> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Some(json!({ "counter": self.counter.load(Ordering::SeqCst) }))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cm = ConfigManager::new(dir.path().to_path_buf());
        let counter = Arc::new(AtomicU64::new(0));
        let calls = Arc::new(AtomicU64::new(0));
        let comp = Arc::new(CountingRuntimeComponent {
            core: ComponentCore::new(
                "counting-runtime".into(),
                "counting-runtime".into(),
                String::new(),
                ComponentType::Core,
                0,
            ),
            counter: Arc::clone(&counter),
            calls: Arc::clone(&calls),
        });
        cm.register(comp as Arc<dyn Configurable>).await.unwrap();

        // 突发 10 次更新应只触发 1 次防抖落盘，并写入最终值 10。
        for i in 1..=10 {
            counter.store(i, Ordering::SeqCst);
            cm.schedule_runtime_state_flush_with_delay(std::time::Duration::from_millis(120));
        }
        assert!(cm.inner.runtime_state_dirty.load(Ordering::SeqCst));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "防抖窗口未到期前不应写盘");

        // 等待防抖任务完整走完 spawn_blocking 写盘并释放 timer_active，避免在 sync_all/rename 完成前读盘竞态。
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while cm.inner.runtime_state_timer_active.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "等待防抖运行态落盘超时"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "突发写入应合并为 1 次落盘");
        assert!(!cm.inner.runtime_state_dirty.load(Ordering::SeqCst));
        let disk = ConfigStore::new(dir.path().to_path_buf()).load_runtime_state();
        assert_eq!(
            disk.get("counting-runtime")
                .and_then(|v| v.get("counter"))
                .and_then(|v| v.as_u64()),
            Some(10)
        );

        // 等待期间调用 flush_runtime_state_async 应立即落盘并清零脏标记，定时器到期不再补刷。
        counter.store(42, Ordering::SeqCst);
        cm.schedule_runtime_state_flush_with_delay(std::time::Duration::from_millis(120));
        assert!(cm.inner.runtime_state_dirty.load(Ordering::SeqCst));

        cm.flush_runtime_state_async().await;
        assert!(!cm.inner.runtime_state_dirty.load(Ordering::SeqCst));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let disk = ConfigStore::new(dir.path().to_path_buf()).load_runtime_state();
        assert_eq!(
            disk.get("counting-runtime")
                .and_then(|v| v.get("counter"))
                .and_then(|v| v.as_u64()),
            Some(42)
        );

        let expire_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while cm.inner.runtime_state_timer_active.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < expire_deadline,
                "等待已过期防抖任务退出超时"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "立即刷盘清零脏标记后，已过期的防抖任务不得重复落盘"
        );
    }
}
