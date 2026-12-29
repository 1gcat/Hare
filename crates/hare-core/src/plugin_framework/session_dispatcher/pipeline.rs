//! 候选与搜索管道子模块：候选采集缓存、结果排除、管道重建及配置与插件注册事件响应。

use hare_plugin_api::config::ComponentType;
use hare_plugin_api::services::icon_request::IconRequest;
use hare_plugin_api::{
    CachedCandidateData, CandidateId, ExecutionTarget, PluginContext, PluginMode, SearchCandidate,
};
use hare_plugin_protocol::PluginPermission;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use super::super::candidate_filter::filter_candidates;
use super::{SessionDispatcher, SessionDispatcherError};
use crate::core::config::bias_settings::{BiasSettings, bias_settings_to_rules};
use crate::core::config::event::{PluginBundle, PluginLoadAck};
use crate::core::config::exclusion_settings::{
    EXCLUSION_CONFIG_ID, ExclusionKind, ExclusionRuleEntry, ExclusionSettings,
    exclusion_settings_to_rules,
};
use crate::core::config::{
    ConfigEvent, GENERAL_CONFIG_ID, HOTKEY_CONFIG_ID, SMART_TRIGGER_CONFIG_ID,
    SmartTriggerSettings, WINDOW_BEHAVIOR_CONFIG_ID,
};

/// 右键「不再显示」可用的隐藏方式取值 —— 宿主从候选项推导，供前端选择面板展示。
///
/// 仅在 `SessionDispatcher::candidate_exclude_options` 与命令层之间流转：
/// 三项取值的解释权在宿主（前端不自行推导路径/目录，避免两处算出不同目标）。
#[derive(Debug, Clone)]
pub struct CandidateExcludeOptions {
    /// 精确匹配目标：候选执行目标原文（文件候选即完整路径）。
    pub exact: String,
    /// 目录前缀目标：路径类候选取其所在目录；非路径候选为 None（无文件夹语义）。
    pub folder: Option<String>,
    /// 关键字包含的默认取值：候选显示名。
    pub keyword: String,
}

/// 推导「按目录隐藏」的规则值：路径类候选取其所在目录，非路径类候选没有文件夹语义。
///
/// 仅限本文件内使用。所在目录为盘符根（如 `C:\`）时返回 None ——
/// 屏蔽整个盘符超出「隐藏这条结果所在文件夹」的意图，前端据此关闭该选项。
fn folder_exclude_target(target: &ExecutionTarget) -> Option<String> {
    match target {
        ExecutionTarget::File(_) | ExecutionTarget::Path(_) => {
            let dir = Path::new(target.payload()).parent()?;
            // 盘符根 / UNC 根没有上级目录
            dir.parent()?;
            Some(dir.to_string_lossy().into_owned())
        }
        _ => None,
    }
}

/// 第三方插件事务化 `plugin/init` 就绪屏障超时上限（10 秒）。
///
/// 使用范围：仅 `SessionDispatcher::handle_config_event` 的 `ConfigEvent::PluginRegistered` 分支；
/// 超时或返回错误即中止注册、回滚配置并回复失败回执，绝不开放路由。
const PLUGIN_INIT_TIMEOUT: Duration = Duration::from_secs(10);

impl SessionDispatcher {
    // ==================== 候选缓存 ====================

    /// 获取缓存的候选项数量。
    pub fn get_cached_candidates_count(&self) -> usize {
        self.cached_candidates.read().get_candidates().len()
    }

    /// 获取所有缓存的候选项克隆。
    pub fn get_cached_candidates(&self) -> Vec<hare_plugin_api::SearchCandidate> {
        self.cached_candidates.read().get_candidates().to_vec()
    }

    /// 根据 ID 获取单个缓存的候选项。
    pub fn get_cached_candidate_by_id(
        &self,
        id: CandidateId,
    ) -> Option<hare_plugin_api::SearchCandidate> {
        self.cached_candidates.read().get_candidate(id).cloned()
    }

    /// 当前候选缓存世代（查询响应下发，前端确认回传校验用）。
    pub fn get_candidates_generation(&self) -> u64 {
        self.cached_candidates.read().generation()
    }

    /// 获取候选项的快照（计数 + 数据），单次锁获取保证一致性。
    pub fn get_candidates_snapshot(&self) -> (usize, Vec<hare_plugin_api::SearchCandidate>) {
        let guard = self.cached_candidates.read();
        let candidates = guard.get_candidates();
        (candidates.len(), candidates.to_vec())
    }

    /// 提取当前候选项中最常用/最近访问的前 `limit` 个图标缓存键（`"<blake3>.webp"`）。
    ///
    /// 参数：`limit` - 最大返回键数（按图标键去重后截断）。
    /// 返回：按空查询评分（含历史频次与时间衰减增强器）排序的图标缓存键列表；评分不足时以缓存顺序补齐。
    pub async fn top_candidate_icon_keys(&self, limit: usize) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let cached = self.cached_candidates.read().clone();
        let pipeline = self.search_pipeline.read().clone();
        let ordered_ids: Vec<CandidateId> = match pipeline {
            Some(pipeline) => {
                let index = cached.shared_index();
                pipeline
                    .search_all(&index, "")
                    .await
                    .into_iter()
                    .map(|scored| scored.candidate_id)
                    .collect()
            }
            None => Vec::new(),
        };
        let mut keys = Vec::with_capacity(limit.min(cached.get_candidates().len()));
        let mut seen = HashSet::with_capacity(limit);
        let mut push_icon = |icon: &IconRequest| -> bool {
            if icon.is_empty() || keys.len() >= limit {
                return keys.len() >= limit;
            }
            let key = icon.get_hash_string() + ".webp";
            if seen.insert(key.clone()) {
                keys.push(key);
            }
            keys.len() >= limit
        };
        let mut full = false;
        for id in ordered_ids {
            if let Some(candidate) = cached.get_candidate(id)
                && push_icon(&candidate.icon)
            {
                full = true;
                break;
            }
        }
        if !full {
            for candidate in cached.get_candidates() {
                if push_icon(&candidate.icon) {
                    break;
                }
            }
        }
        keys
    }

    /// 生成沉浸式插件候选项：启用的 Panel 形态插件 → 完整候选。
    /// keywords = 插件 trigger_keywords + 名称（Panel 形态下触发词语义为候选搜索
    /// 关键字）；图标为插件元数据 data URL（IconRequest::Data 直通图标链路）。
    pub(crate) fn build_plugin_candidates(&self) -> Vec<SearchCandidate> {
        let mut plugin_candidates = Vec::new();
        for meta in self.plugin_registry.get_all_metadata() {
            if meta.mode != PluginMode::Panel || !self.is_plugin_enabled(&meta.id) {
                continue;
            }
            let mut keywords = meta.trigger_keywords.clone();
            if !keywords.iter().any(|k| k.eq_ignore_ascii_case(&meta.name)) {
                keywords.push(meta.name.clone());
            }
            plugin_candidates.push(SearchCandidate {
                id: 0,
                name: meta.name.clone(),
                icon: IconRequest::Data(meta.icon.clone().unwrap_or_default()),
                target: ExecutionTarget::Plugin(meta.id.clone()),
                keywords,
                bias: 0.0,
                trigger_keywords: Vec::new(),
            });
        }
        plugin_candidates
    }

    /// 首次候选项采集是否已完成（启动预热结束）。
    /// 供启动阶段的后台任务与定时刷新判断是否已有权威缓存。
    pub fn candidates_ready(&self) -> bool {
        self.refresh_gate.is_ready()
    }

    /// 等待首次候选项采集完成。
    /// 只读消费方（CLI 查询）使用：采集已移出启动串行链，预热期间查询不应返回空索引。
    /// 参数：timeout - 最长等待时长。返回：是否在超时前就绪（超时由调用方按当前缓存继续）。
    pub async fn wait_candidates_ready(&self, timeout: Duration) -> bool {
        self.refresh_gate.wait_ready(timeout).await
    }

    /// 刷新候选项缓存。
    /// 所有触发源（启动预热/定时/监控/手动/配置联动）共用本入口：
    /// 并发请求由刷新闸门合并为一轮，采集期间到达的请求在其结束后补一轮。
    pub async fn refresh_candidates(&self) {
        self.refresh_gate
            .run(|| async { self.collect_into_cache().await })
            .await;
    }

    /// 异步触发一次候选项刷新（经 `CoalescingRefresh` 合并并发请求，不阻塞调用方事件循环）。
    pub fn schedule_candidates_refresh(self: &Arc<Self>) {
        let dispatcher = Arc::clone(self);
        crate::runtime::spawn(async move {
            dispatcher.refresh_candidates().await;
        });
    }

    /// 采集一次候选项并写入缓存：候选管道 → 并入插件候选 → 结果排除 → 世代递增 → 预同步远端索引。
    /// 仅在 `refresh_candidates` 经刷新闸门放行后执行。
    async fn collect_into_cache(&self) {
        // 短作用域克隆 Arc 快照后立即释放读锁，绝不跨 .await 持有 parking_lot 锁。
        let pipeline = { Arc::clone(&self.candidate_pipeline.read()) };
        let candidates = pipeline.collect().await;
        let candidates = self.merge_plugin_candidates(candidates);
        // 结果排除：采集末端的统一过滤，覆盖全部数据源与插件候选
        let mut candidates = self.apply_exclusion(candidates);
        // 全量重建后递增缓存世代：旧确认载荷（携带旧世代）在 route_confirm
        // 被拒绝，防止刷新后 id 漂移导致确认到错误候选。
        candidates.bump_generation();
        let arc_candidates = Arc::new(candidates);
        // 在锁外惰性构建不可变轻量化索引，并同步更新 `{selection}` 静态消费者标志，随后原子更新缓存。
        let index = arc_candidates.shared_index();
        self.update_static_selection_flag(&arc_candidates);
        *self.cached_candidates.write() = arc_candidates;
        *self.last_refresh.lock() = Some(Instant::now());

        // 为已启用的远端引擎与增强器预同步 CandidateIndex（内置组件为空操作）。
        let search_pipeline = { self.search_pipeline.read().clone() };
        if let Some(search_pipeline) = search_pipeline {
            search_pipeline.sync_candidates(&index).await;
        }
    }

    /// 将插件候选并入数据源候选缓存（启动采集与运行时刷新共用单一入口）：
    /// 不经关键字管道，仅按 target 去重。
    pub(crate) fn merge_plugin_candidates(
        &self,
        mut candidates: CachedCandidateData,
    ) -> CachedCandidateData {
        for candidate in self.build_plugin_candidates() {
            candidates.add_plugin_candidate(candidate);
        }
        candidates
    }

    /// 应用结果排除过滤：读取 `exclusion-config` 配置编译规则集并整表过滤候选。
    /// 配置缺失、反序列化失败或组件被禁用时不做任何过滤（原样返回）。
    /// 启动采集（kernel）与运行时刷新共用本入口，保证两处过滤口径一致。
    /// 参数：candidates - 已合并数据源与插件候选的缓存。
    /// 返回：过滤后的缓存。
    pub(crate) fn apply_exclusion(&self, candidates: CachedCandidateData) -> CachedCandidateData {
        let Some(reader) = self.config_reader() else {
            return candidates;
        };
        if !reader.is_enabled(EXCLUSION_CONFIG_ID) {
            return candidates;
        }
        let rules = reader
            .get_settings(EXCLUSION_CONFIG_ID)
            .and_then(|v| match serde_json::from_value::<ExclusionSettings>(v) {
                Ok(settings) => Some(settings),
                Err(e) => {
                    tracing::warn!(error = %e, "反序列化 exclusion-config 失败，本次不过滤");
                    None
                }
            })
            .map(|settings| exclusion_settings_to_rules(&settings))
            .unwrap_or_default();
        filter_candidates(candidates, &rules)
    }

    /// 隐藏候选项可用的方式取值（右键「不再显示」选择面板的数据来源）。
    /// 参数：candidate_id - 候选项 ID；candidate_generation - 调用方持有的候选缓存世代。
    /// 返回：精确/目录/关键字三项取值；目录项对非路径候选为 None。
    pub fn candidate_exclude_options(
        &self,
        candidate_id: CandidateId,
        candidate_generation: u64,
    ) -> Result<CandidateExcludeOptions, SessionDispatcherError> {
        let (target, name) = self.excludable_candidate(candidate_id, candidate_generation)?;
        Ok(CandidateExcludeOptions {
            exact: target.payload().to_string(),
            folder: folder_exclude_target(&target),
            keyword: name,
        })
    }

    /// 校验待排除候选项的世代与可排除性，并推导规则条目（纯读操作，不写配置）。
    ///
    /// 参数：`candidate_id` - 候选项 ID；`candidate_generation` - 调用方持有的候选缓存世代；
    ///       `kind` - 隐藏方式；`keyword` - 关键字包含子串（仅 `ExclusionKind::Contains` 使用）。
    /// 返回：成功返回可直接写入 `ExclusionSettings` 的 [`ExclusionRuleEntry`]；
    ///       世代过期、候选缺失、插件候选或参数无效返回 `SessionDispatcherError`。
    pub fn build_exclusion_rule_for_candidate(
        &self,
        candidate_id: CandidateId,
        candidate_generation: u64,
        kind: ExclusionKind,
        keyword: &str,
    ) -> Result<ExclusionRuleEntry, SessionDispatcherError> {
        let (target, _name) = self.excludable_candidate(candidate_id, candidate_generation)?;
        // 规则取值一律由宿主从候选项推导（前端只传方式与关键字），避免两处算出不同目标。
        let rule_value = match kind {
            ExclusionKind::Exact => target.payload().to_string(),
            ExclusionKind::PathPrefix => folder_exclude_target(&target).ok_or_else(|| {
                SessionDispatcherError::InvalidPayload(
                    "该候选项没有所在文件夹，无法按目录隐藏".to_string(),
                )
            })?,
            ExclusionKind::Contains => {
                let trimmed = keyword.trim();
                if trimmed.is_empty() {
                    return Err(SessionDispatcherError::InvalidPayload(
                        "关键字不能为空".to_string(),
                    ));
                }
                trimmed.to_string()
            }
        };
        Ok(ExclusionRuleEntry {
            kind,
            target: rule_value,
            note: String::new(),
        })
    }

    /// 取出可用于结果排除的候选项（世代校验 + 插件候选拒绝），返回执行目标与显示名。
    /// 参数：candidate_id - 候选项 ID；candidate_generation - 调用方持有的候选缓存世代。
    /// 返回：执行目标与显示名的克隆（已脱离候选缓存锁）。
    fn excludable_candidate(
        &self,
        candidate_id: CandidateId,
        candidate_generation: u64,
    ) -> Result<(ExecutionTarget, String), SessionDispatcherError> {
        // 世代校验：缓存刷新后 id 重排，旧载荷可能指向别的候选项（与 execute_candidate 同口径）。
        let cached = self.cached_candidates.read();
        if candidate_generation != 0 && cached.generation() != candidate_generation {
            return Err(SessionDispatcherError::InvalidState(format!(
                "候选缓存已刷新（世代 {} != {}），请重试",
                cached.generation(),
                candidate_generation
            )));
        }
        let candidate = cached
            .get_candidate(candidate_id)
            .ok_or(SessionDispatcherError::CandidateNotFound(candidate_id))?;
        // 插件候选项的可见性权威是插件启用开关，不参与结果排除。
        if matches!(candidate.target, ExecutionTarget::Plugin(_)) {
            return Err(SessionDispatcherError::InvalidPayload(
                "插件候选项不支持隐藏，请在插件管理中停用该插件".to_string(),
            ));
        }
        Ok((candidate.target.clone(), candidate.name.clone()))
    }

    /// 距最近一次刷新已过去的时长。
    /// 从未刷新过时返回 Duration::MAX（定时任务视为立即到期）。
    pub fn last_refresh_elapsed(&self) -> Duration {
        match *self.last_refresh.lock() {
            Some(t) => t.elapsed(),
            None => Duration::MAX,
        }
    }

    // ==================== 管道与配置事件 ====================

    /// 从配置只读端口同步重建候选管道并原子替换快照，随后经 `CoalescingRefresh` 异步刷新候选项（不阻塞事件循环）。
    fn rebuild_candidate_pipeline_async(self: &Arc<Self>) {
        let Some(reader) = self.config_reader() else {
            return;
        };
        let mut new_pipeline = self.components.build_candidate_pipeline(&*reader);
        // 从 BiasConfig 注入固定偏移量规则
        let rules = reader
            .get_settings("bias-config")
            .and_then(|v| serde_json::from_value::<BiasSettings>(v).ok())
            .map(|settings| bias_settings_to_rules(&settings))
            .unwrap_or_default();
        new_pipeline.set_bias_rules(rules);
        *self.candidate_pipeline.write() = Arc::new(new_pipeline);
        self.schedule_candidates_refresh();
    }

    /// 根据当前注册的搜索引擎和分数增强器重建搜索管道。
    pub fn rebuild_search_pipeline(&self) {
        let Some(reader) = self.config_reader() else {
            return;
        };
        let top_k = *self.last_top_k.read();
        // build_search_pipeline 恒返回 Some：无引擎时返回透传管道（候选零分，仅增强器排序）。
        match self.components.build_search_pipeline(&*reader, top_k) {
            Some(pipeline) => {
                info!("搜索管道已重建 (top_k: {})", pipeline.top_k());
                *self.search_pipeline.write() = Some(pipeline);
            }
            None => {
                // 防御分支：正常情况下不可达（build 恒 Some）。
                warn!("搜索管道重建返回 None，保留原管道");
            }
        }
    }

    /// 在开放路由与重建管道前执行第三方插件的 `plugin/init` 就绪屏障。
    ///
    /// 参数：`bundle` - 插件组件包；`timeout` - 单个 `Plugin` 组件 `init` 超时上限。
    /// 返回：所有 `Plugin` 组件 `init` 均成功时返回 `Ok(())`；任一失败或超时返回描述信息 `Err(String)`。
    async fn run_plugin_init_barrier(
        &self,
        bundle: &PluginBundle,
        timeout: Duration,
    ) -> Result<(), String> {
        let mut init_ctx = PluginContext::new("init");
        init_ctx.locale = self.current_locale();
        init_ctx.with_plugin_id(bundle.plugin_id.clone());
        for plugin in &bundle.plugins {
            match tokio::time::timeout(timeout, plugin.init(&init_ctx, None)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return Err(format!(
                        "远端插件 {} 组件 {} init 失败: {}",
                        bundle.plugin_id,
                        plugin.component_id(),
                        e
                    ));
                }
                Err(_) => {
                    return Err(format!(
                        "远端插件 {} 组件 {} init 超时 ({:?})",
                        bundle.plugin_id,
                        plugin.component_id(),
                        timeout
                    ));
                }
            }
        }
        Ok(())
    }

    /// 以指定 `init` 超时处理 `PluginRegistered` 事务屏障（生产使用 `PLUGIN_INIT_TIMEOUT`，测试可注入短超时）。
    ///
    /// 失败时仅回复 `ack.reply(Err)`，由 `PluginManager` 经独立 `PluginRuntimeEvent` 通道发送
    /// `PluginUnloaded` 统一回滚 `ConfigManager` 与路由，严禁在本循环直接写 `ConfigManager`。
    /// 参数：`bundle` - 已完成 `ConfigManager` 注册的插件组件包；`ack` - 可选事务回执；`init_timeout` - `init` 超时时长。
    /// 返回：无。
    pub(super) async fn handle_plugin_registered_with_timeout(
        self: &Arc<Self>,
        bundle: &PluginBundle,
        ack: Option<&PluginLoadAck>,
        init_timeout: Duration,
    ) {
        if let Err(reason) = self.run_plugin_init_barrier(bundle, init_timeout).await {
            error!("{reason}");
            if let Some(ack) = ack {
                ack.reply(Err(reason));
            }
            return;
        }

        info!("第三方插件运行时组件已注册: {}", bundle.plugin_id);
        for ds in &bundle.data_sources {
            self.components.register_data_source(ds.clone());
        }
        for ex in &bundle.action_executors {
            let comp_id = ex.component_id();
            let enabled = self
                .config_reader()
                .map(|reader| reader.is_enabled(comp_id))
                .unwrap_or(true);
            self.register_executor(ex.clone());
            if !enabled {
                self.set_executor_enabled(comp_id, false);
            }
        }
        for engine in &bundle.search_engines {
            self.components.register_search_engine(engine.clone());
        }
        for booster in &bundle.score_boosters {
            self.components.register_score_booster(booster.clone());
        }
        for optimizer in &bundle.keyword_optimizers {
            self.components
                .register_keyword_optimizer(optimizer.clone());
        }
        for injector in &bundle.keyword_injectors {
            self.components.register_keyword_injector(injector.clone());
        }
        for plugin in &bundle.plugins {
            let comp_id = plugin.component_id();
            // 按组件持久化启用状态决定是否建立触发词路由（禁用插件重启后不路由）
            let enabled = self
                .config_reader()
                .map(|reader| reader.is_enabled(comp_id))
                .unwrap_or(true);
            self.plugin_component_to_id
                .insert(comp_id.to_string(), bundle.plugin_id.clone());
            self.register_plugin(plugin.clone(), bundle.metadata.clone(), enabled);
        }
        let has_clipboard = bundle.permissions.contains(&PluginPermission::Clipboard);
        let comp_ids: Vec<String> = bundle
            .configurables
            .iter()
            .map(|comp| comp.component_id().to_string())
            .collect();
        self.record_third_party_clipboard_permission(&bundle.plugin_id, comp_ids, has_clipboard);
        // 同步替换候选管道快照并经 CoalescingRefresh 异步刷新（不阻塞事件循环）
        self.rebuild_candidate_pipeline_async();
        // 重建搜索管道以包含新引擎/增强器
        self.rebuild_search_pipeline();
        if let Some(ack) = ack {
            ack.reply(Ok(()));
        }
    }

    /// 处理配置变更事件（候选管道刷新经 `CoalescingRefresh` 异步触发，不阻塞事件消费循环）。
    pub async fn handle_config_event(self: &Arc<Self>, event: &ConfigEvent) {
        match event {
            ConfigEvent::SettingsChanged {
                component_type,
                component_id,
            } => {
                debug!("配置变更事件: {} ({:?})", component_id, component_type);
                match component_type {
                    ComponentType::DataSource
                    | ComponentType::KeywordOptimizer
                    | ComponentType::KeywordInjector => {
                        info!("数据源/关键词优化器配置变更，异步调度候选项刷新");
                        self.schedule_candidates_refresh();
                    }
                    ComponentType::SearchEngine | ComponentType::ScoreBooster => {
                        info!("搜索引擎/分数增强器配置变更，重建搜索管道");
                        self.rebuild_search_pipeline();
                    }
                    ComponentType::Core => {
                        if component_id == SMART_TRIGGER_CONFIG_ID {
                            if let Some(settings) = self
                                .config_reader()
                                .and_then(|reader| reader.get_settings(SMART_TRIGGER_CONFIG_ID))
                            {
                                match serde_json::from_value::<SmartTriggerSettings>(settings) {
                                    Ok(parsed) => {
                                        self.apply_smart_trigger_disabled(&parsed.disabled_plugins);
                                    }
                                    Err(err) => {
                                        warn!("解析 smart-trigger-config 设置失败: {}", err);
                                    }
                                }
                            }
                        } else if component_id == WINDOW_BEHAVIOR_CONFIG_ID {
                            self.refresh_cached_window_behavior();
                        } else if component_id == HOTKEY_CONFIG_ID {
                            self.refresh_cached_action_hotkeys();
                        } else if component_id == GENERAL_CONFIG_ID {
                            self.refresh_cached_debug_mode();
                        } else {
                            debug!("Core 组件({})配置变更，无需响应", component_id);
                        }
                    }
                    ComponentType::BiasRule => {
                        info!("偏置规则配置变更，重建候选管道并异步调度刷新");
                        self.rebuild_candidate_pipeline_async();
                    }
                    ComponentType::ExclusionRule => {
                        info!("结果排除规则配置变更，异步调度候选项刷新");
                        self.schedule_candidates_refresh();
                    }
                    _ => {
                        debug!("{:?} 配置变更，无需响应", component_type);
                    }
                }
            }
            ConfigEvent::EnabledChanged {
                component_type,
                component_id,
                enabled,
            } => {
                debug!(
                    "启用状态变更事件: {} ({:?}), enabled={}",
                    component_id, component_type, enabled
                );
                let mut plugin_hook_handled = false;
                match component_type {
                    ComponentType::DataSource
                    | ComponentType::KeywordOptimizer
                    | ComponentType::KeywordInjector
                    | ComponentType::BiasRule => {
                        info!("组件或偏置规则启用状态变更，重建候选管道并异步调度刷新");
                        self.rebuild_candidate_pipeline_async();
                    }
                    ComponentType::SearchEngine => {
                        info!("搜索引擎启用状态变更，重建搜索管道");
                        self.rebuild_search_pipeline();
                    }
                    ComponentType::ScoreBooster => {
                        info!("分数增强器启用状态变更，重建搜索管道");
                        self.rebuild_search_pipeline();
                    }
                    ComponentType::ExclusionRule => {
                        // 组件禁用时过滤整体停用，故启用状态变更需异步重建候选缓存
                        info!("结果排除组件启用状态变更，异步调度候选项刷新");
                        self.schedule_candidates_refresh();
                    }
                    ComponentType::Plugin => {
                        let target_plugin_id = self
                            .plugin_component_to_id
                            .get(component_id)
                            .map(|v| v.value().clone())
                            .unwrap_or_else(|| component_id.clone());
                        info!(
                            "插件启用状态变更，更新触发词索引: {} (plugin={}) enabled={}",
                            component_id, target_plugin_id, enabled
                        );
                        plugin_hook_handled = self.plugin_registry.get(&target_plugin_id).is_some();
                        self.set_plugin_enabled(&target_plugin_id, *enabled);
                        self.schedule_candidates_refresh();
                    }
                    ComponentType::ActionExecutor => {
                        info!(
                            "动作执行器启用状态变更: {} enabled={}",
                            component_id, enabled
                        );
                        self.set_executor_enabled(component_id, *enabled);
                    }
                    ComponentType::Core => {
                        debug!("Core 启用状态变更，无需调度响应");
                    }
                }
                if !plugin_hook_handled
                    && let Some(comp) = self
                        .config_reader()
                        .and_then(|reader| reader.find_configurable(component_id))
                {
                    comp.on_enabled_changed(*enabled).await;
                }
                self.recompute_has_selection_consumer();
            }
            ConfigEvent::Registered { component_id, .. } => {
                if component_id == WINDOW_BEHAVIOR_CONFIG_ID {
                    self.refresh_cached_window_behavior();
                } else if component_id == HOTKEY_CONFIG_ID {
                    self.refresh_cached_action_hotkeys();
                } else if component_id == GENERAL_CONFIG_ID {
                    self.refresh_cached_debug_mode();
                }
            }
            ConfigEvent::Unregistered { .. } => {}
            ConfigEvent::PluginRegistered { bundle, ack } => {
                self.handle_plugin_registered_with_timeout(
                    bundle,
                    ack.as_ref(),
                    PLUGIN_INIT_TIMEOUT,
                )
                .await;
            }
            ConfigEvent::PluginUnregistered(bundle) => {
                info!("第三方插件运行时组件已解注册: {}", bundle.plugin_id);
                self.unregister_plugin(&bundle.plugin_id);
                for comp in &bundle.configurables {
                    self.plugin_component_to_id.remove(comp.component_id());
                }
                self.record_third_party_clipboard_permission(&bundle.plugin_id, Vec::new(), false);
                for ds in &bundle.data_sources {
                    self.components.unregister_data_source(ds.component_id());
                }
                for ex in &bundle.action_executors {
                    self.unregister_executor(ex.component_id());
                }
                for engine in &bundle.search_engines {
                    self.components
                        .unregister_search_engine(engine.component_id());
                }
                for booster in &bundle.score_boosters {
                    self.components
                        .unregister_score_booster(booster.component_id());
                }
                for optimizer in &bundle.keyword_optimizers {
                    self.components
                        .unregister_keyword_optimizer(optimizer.component_id());
                }
                for injector in &bundle.keyword_injectors {
                    self.components
                        .unregister_keyword_injector(injector.component_id());
                }
                // 同步替换候选管道快照并经 CoalescingRefresh 异步刷新
                self.rebuild_candidate_pipeline_async();
                // 重建搜索管道以移除已解注册的引擎/增强器
                self.rebuild_search_pipeline();
            }
        }
    }
}

/// 将一条候选排除规则幂等合入 `ExclusionSettings`（纯函数，不访问任何配置管理器或 IO）。
///
/// 参数：`settings` - 当前排除配置；`entry` - 待追加的排除规则条目。
/// 返回：若存在新规则被追加则返回 `Some(ExclusionSettings)`；若同 `kind` 与 `target` 规则已存在返回 `None`。
pub fn build_exclusion_settings_with_candidate(
    settings: &ExclusionSettings,
    entry: ExclusionRuleEntry,
) -> Option<ExclusionSettings> {
    if settings
        .rules
        .iter()
        .any(|rule| rule.kind == entry.kind && rule.target == entry.target)
    {
        return None;
    }
    let mut next = settings.clone();
    next.rules.push(entry);
    Some(next)
}
