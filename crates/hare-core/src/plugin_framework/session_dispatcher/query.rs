//! 会话查询路由与求值子模块：UI / CLI / 面板查询入口、智能触发匹配与候选列表映射。

use hare_plugin_api::services::icon_request::IconRequest;
use hare_plugin_api::services::parameter::template_parser::{Placeholder, TemplateParser};
use hare_plugin_api::{
    CachedCandidateData, ExecutionTarget, ListItem, MatchTier, PanelInteraction, Plugin,
    PluginContext, PluginKind, PluginMetadata, PluginMode, PluginTriggerRef, Query, QueryChannel,
    QueryResponse, QueryRevisionGate, ResultAction, ScoredCandidate, TargetType,
    TriggerActionBehavior, keyword_trigger_match,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

use super::super::inspector::RoutedQueryRecord;
use super::super::intent_arbiter::{
    ArbitratedEntry, SearchConfidence, arbitrate_results_with_signals,
};
use super::super::search_pipeline::SearchPipeline;
use super::super::trigger_matcher::{
    ResolvedTriggerCandidate, TRIGGER_REFINE_DEADLINE, TriggerMatchInput,
    resolve_trigger_candidates,
};
use super::{
    CachedDynamicTriggerEntry, DynamicTriggerSnapshot, DynamicTriggerTable, SearchSubState,
    SessionDispatcher, SessionDispatcherError,
};
use crate::core::session_state::{HostView, InputMatch, PluginIdentity, PluginView, SessionOwner};
use crate::utils::collapse_repeated_spaces;

/// 路由查询结果 —— 响应 + 会话代际 + 会话归属 + 权威策略投影。
///
/// `generation` 随响应下发（双通道代际同步），供前端更新 `currentGeneration` 并在后续确认时回传校验；
/// `panel_type`、`interaction`、`input_match`、`initial_panel_data`、`refresh_on_hotkey_change`
/// 由后端一次性计算并投影，视图层禁止再做 `plugin_registry()` 内省或按插件 ID 硬编码推导。
#[derive(Debug)]
pub struct RoutedQuery {
    /// 展示响应。
    pub response: QueryResponse,
    /// 路由完成后的会话代际。
    pub generation: u64,
    /// 本次查询求值时读取的静态候选缓存全局单调版本号（仅默认静态搜索分支为 `Some`，供视图层安全反查内置命令目标，消除刷新竞态）。
    pub candidate_version: Option<u64>,
    /// 实际处理本次查询的会话归属（None = 宿主默认搜索）。
    pub plugin_id: Option<String>,
    /// 规范化面板类型（仅 `CustomPanel` 响应为 `Some`，第三方统一为 `third-party:<id>`）。
    pub panel_type: Option<String>,
    /// 归属插件的交互契约（列表/空响应/面板响应共用；宿主默认搜索或过期响应为 `None`）。
    pub interaction: Option<PanelInteraction>,
    /// 命中的输入匹配模型（供视图维护防抖与锁入状态；默认搜索或面板直调为 `None`）。
    pub input_match: Option<InputMatch>,
    /// 两阶段锁入时的 0ms 初始占位面板载荷；常规查询响应自身已携带载荷故为 `None`。
    pub initial_panel_data: Option<Value>,
    /// 归属插件是否声明在动作快捷键变更时立即重查刷新列表（来自 `BuiltinPanelPolicy`）。
    pub refresh_on_hotkey_change: bool,
    /// 默认搜索意图置信度（`"strong"` / `"weak"` / `"miss"`）；非默认搜索分支为 `None`（供 Inspector 记录）。
    pub search_confidence: Option<&'static str>,
    /// 本次查询命中的动态触发规则列表（格式 `<plugin_id>:<rule_id>`，供 Inspector 记录）。
    pub matched_triggers: Vec<String>,
}

/// 查询求值结果（无会话副作用）——由 `evaluate_query` 产出，供三个查询入口消费。
#[derive(Debug)]
struct EvaluatedQuery {
    /// 展示响应（`current == false` 时恒为空响应）。
    response: QueryResponse,
    /// 实际处理本次查询的会话归属（None = 宿主默认搜索）。
    owner: Option<String>,
    /// 本次求值是否为「最新且有效」的结果。false 的两个来源语义一致（均不写会话投影）：
    /// ① 已被同通道更新的查询取代（过期丢弃）；② 求值前置条件未就绪（搜索管道未初始化）。
    current: bool,
    /// 命中的插件路由来源（None = 默认搜索或面板直调）：
    /// 决定会话事件下发给前端的输入匹配模型。
    match_model: Option<InputMatch>,
    /// 默认搜索意图置信度调试标识；非默认搜索分支为 `None`。
    search_confidence: Option<&'static str>,
    /// 本次查询命中的动态触发规则列表（`<plugin_id>:<rule_id>`）。
    matched_triggers: Vec<String>,
    /// 默认搜索分支求值时读取的静态候选缓存全局单调版本号；非默认搜索或过期响应为 `None`。
    candidate_version: Option<u64>,
    /// 待写入 UI 路由表的动态第一候选项快照；仅默认搜索返回列表时为 `Some`。
    dynamic_triggers: Option<DynamicTriggerSnapshot>,
}

/// 路由裁决结果：接管的插件与其派生查询词。
///
/// 使用范围：仅 `SessionDispatcher` 路由内部——`locate_plugin` 产出、`evaluate_query` 消费；
/// 不参与序列化，不进入插件协议。
pub(super) struct LocatedPlugin {
    /// 命中的插件 id（注册表键）。
    pub(super) plugin_id: String,
    /// 传给插件的查询词：框架默认关键词判定为剥离触发词后的原文；插件自定义匹配为原始输入。
    pub(super) search_term: String,
    /// 命中来源（下发前端作为输入匹配模型）；面板直调等无路由裁决的场景为 None。
    pub(super) match_model: Option<InputMatch>,
}

/// 路由阶段单个自定义匹配插件的独立超时上限（100 毫秒）。
///
/// 使用范围：仅 `SessionDispatcher::locate_plugin`。每个自定义路由插件独立受此超时与
/// `TriggerCircuitBreaker` 保护，慢插件超时不会丢弃其他快插件命中，也不会阻塞输入。
const CUSTOM_MATCH_TIMEOUT: Duration = Duration::from_millis(100);

/// CLI 查询等待首次候选项采集完成的上限。
///
/// 使用范围：仅 `SessionDispatcher::route_query_cli`。候选项采集已移出启动串行链，
/// CLI 是只读消费方，预热期间等待索引而非返回空结果集；超时后按当前缓存继续。
const CLI_CANDIDATES_WAIT: Duration = Duration::from_secs(60);

/// 参与 `locate_plugin` 触发词路由筛选的单个插件候选。
struct TriggerRouteCandidate {
    /// 是否非内置插件（`false` = 内置优先于 `true` = 第三方）。
    is_third_party: bool,
    /// 插件声明优先级（数值越小越靠前）。
    priority: u32,
    /// 插件元数据引用。
    metadata: Arc<PluginMetadata>,
    /// 插件组件实例。
    plugin: Arc<dyn Plugin>,
}

/// 触发词路由命中候选，仅限 `SessionDispatcher::locate_plugin` 内部排序裁决使用。
struct RouteHit {
    /// 是否非内置插件（`false` = 内置优先于 `true` = 第三方）。
    is_third_party: bool,
    /// 插件声明优先级（数值越小越靠前）。
    priority: u32,
    /// 插件唯一 ID（同级按字典序稳定裁决）。
    plugin_id: String,
    /// 传给插件的查询词（关键词模型为剥离触发词后的正文，自定义模型为原始输入）。
    search_term: String,
    /// 命中的输入匹配模型（下发前端用于同步输入展示模式）。
    match_model: InputMatch,
}

impl SessionDispatcher {
    // ==================== 调试入口 ====================

    /// 调试用：对缓存候选项运行搜索并返回评分结果（已排序 top_k）。
    /// 参数：query - 原始查询文本（内部转为小写并折叠连续空格后匹配）。
    /// 返回：评分排序后的候选项列表；搜索管道未初始化时为空。
    pub async fn debug_search(&self, query: &str) -> Vec<ScoredCandidate> {
        // 快照后释放锁再执行（远端组件经 RPC 可能耗时，不跨 await 持锁）
        let cached = self.cached_candidates.read().clone();
        let Some(pipeline) = self.search_pipeline.read().clone() else {
            return Vec::new();
        };
        let index = cached.shared_index();
        let normalized = collapse_repeated_spaces(&query.to_lowercase());
        pipeline.search(&index, &normalized).await
    }

    /// 调试用：对缓存候选项运行全量搜索（不截断 top_k），供分数分解观察。
    /// 参数：query - 原始查询文本（内部转为小写并折叠连续空格后匹配）。
    /// 返回：完整评分排序后的候选项列表；搜索管道未初始化时为空。
    pub async fn debug_search_all(&self, query: &str) -> Vec<ScoredCandidate> {
        let cached = self.cached_candidates.read().clone();
        let Some(pipeline) = self.search_pipeline.read().clone() else {
            return Vec::new();
        };
        let index = cached.shared_index();
        let normalized = collapse_repeated_spaces(&query.to_lowercase());
        pipeline.search_all(&index, &normalized).await
    }

    /// 调试用：对给定名称生成关键字列表（采集管道 DataSource 能力）。
    pub async fn debug_generate_keywords(&self, name: &str) -> Vec<String> {
        let pipeline = { Arc::clone(&self.candidate_pipeline.read()) };
        pipeline.generate_keywords_for_name(name).await
    }

    /// 调试用：运行索引采集并返回（耗时ms, 候选总数）。
    pub async fn debug_index_with_timing(&self) -> (u64, usize) {
        let start = std::time::Instant::now();
        self.refresh_candidates().await;
        let ms = start.elapsed().as_millis() as u64;
        (ms, self.get_cached_candidates_count())
    }

    // ==================== 会话路由 ====================

    /// 日志脱敏辅助：返回（字符长度, 截断预览），避免 INFO 日志暴露完整用户输入。
    fn log_query_preview(raw: &str) -> (usize, String) {
        const PREVIEW_LEN: usize = 24;
        let len = raw.chars().count();
        let preview: String = raw.chars().take(PREVIEW_LEN).collect();
        if len > PREVIEW_LEN {
            (len, format!("{preview}…"))
        } else {
            (len, preview)
        }
    }

    /// 分配下一个查询版本号并构造门控 —— 仅会写会话的入口调用（UI 查询、热键唤醒）。
    /// 参数：无。返回：绑定当前版本号与共享计数器的门控（注入 PluginContext 供插件判断）。
    pub(super) fn next_gate(&self) -> QueryRevisionGate {
        let revision = self.query_revision.fetch_add(1, Ordering::AcqRel) + 1;
        QueryRevisionGate::new(revision, self.query_revision.clone())
    }

    /// 查询过期门控：查询执行期间若有更新的同域请求（UI 查询/热键唤醒）进入后端，
    /// 本查询已过期。判定单调不可逆（过期后不会再变回最新），丢弃本次结果返回空响应
    /// 优于返回过期数据（旧 SessionRouter 语义，仅记录日志，由调用方丢弃结果）。
    /// `gate` 为 None 表示只读入口（无版本域，结果永不作废）。
    pub(super) fn is_query_stale(&self, gate: Option<&QueryRevisionGate>) -> bool {
        let Some(gate) = gate else {
            return false;
        };
        if gate.is_current() {
            return false;
        }
        debug!(
            query_revision = gate.revision(),
            latest_query_revision = self.query_revision.load(Ordering::Acquire),
            site = "route",
            "查询过期，丢弃查询结果"
        );
        true
    }

    /// 查询路由裁决：返回接管的插件与派生查询词；无插件命中返回 `None`（走默认搜索）。
    ///
    /// 裁决规则（确定性，与注册表迭代顺序无关）：
    /// - 前置：**输入含空格才可能命中**（框架关键词规则与检测器的提交规则都要求空格），
    ///   无空格的输入直接跳过路由——省掉无谓的跨进程判定；
    /// - 参与资格：行内形态（Panel 形态仅经热键/候选项唤醒，不参与路由）且处于启用状态；
    /// - **零 IPC 短路**：声明了非空 `trigger_keywords` 的插件直接在进程内跑 `keyword_trigger_match`
    ///   （绝不调用 `plugin.match_query`）；声明了 `match_rules` 的插件在默认搜索分支通过
    ///   `resolve_trigger_candidates` 参与第一候选项匹配；仅 `trigger_keywords.is_empty() &&
    ///   match_rules.is_empty()` 的旧式自定义检测器才会并发调用 `plugin.match_query`
    ///   （受 `ROUTE_DEADLINE` 保护）；
    /// - 命中者按 `Builtin` 优先、同类别 `priority` 小者优先、同优先级按 `plugin_id` 字典序选唯一赢家。
    pub(super) async fn locate_plugin(&self, raw_query: &str) -> Option<LocatedPlugin> {
        if !raw_query.contains(' ') {
            return None;
        }

        let candidates: Vec<TriggerRouteCandidate> = self
            .plugin_registry
            .get_all_with_metadata()
            .into_iter()
            .filter(|(_, metadata)| {
                metadata.mode == PluginMode::Inline
                    && self.enabled_plugins.contains(metadata.id.as_str())
            })
            .map(|(plugin, metadata)| TriggerRouteCandidate {
                is_third_party: metadata.kind != PluginKind::Builtin,
                priority: metadata.priority,
                metadata,
                plugin,
            })
            .collect();

        if candidates.is_empty() {
            return None;
        }

        let mut hits: Vec<RouteHit> = Vec::new();
        let mut custom_candidates: Vec<TriggerRouteCandidate> = Vec::new();

        for candidate in candidates {
            if !candidate.metadata.trigger_keywords.is_empty() {
                if let Some(rest) =
                    keyword_trigger_match(&candidate.metadata.trigger_keywords, raw_query)
                {
                    hits.push(RouteHit {
                        is_third_party: candidate.is_third_party,
                        priority: candidate.priority,
                        plugin_id: candidate.metadata.id.clone(),
                        search_term: rest.to_string(),
                        match_model: InputMatch::Keywords {
                            trigger_keywords: candidate.metadata.trigger_keywords.clone(),
                        },
                    });
                }
            } else if candidate.metadata.match_rules.is_empty() {
                if self.trigger_circuit_breaker.is_open(&candidate.metadata.id) {
                    debug!(
                        plugin_id = candidate.metadata.id.as_str(),
                        "自定义路由插件处于熔断冷却期，跳过 match_query"
                    );
                } else {
                    custom_candidates.push(candidate);
                }
            }
        }

        if !custom_candidates.is_empty() {
            let pending = custom_candidates.into_iter().map(|candidate| {
                Box::pin(async move {
                    let outcome = tokio::time::timeout(
                        CUSTOM_MATCH_TIMEOUT,
                        candidate
                            .plugin
                            .match_query(raw_query, &candidate.metadata.trigger_keywords),
                    )
                    .await;
                    (
                        candidate.is_third_party,
                        candidate.priority,
                        candidate.metadata,
                        outcome,
                    )
                })
            });
            let results = futures_util::future::join_all(pending).await;
            for (is_third_party, priority, metadata, outcome) in results {
                match outcome {
                    Ok(matched) => {
                        self.trigger_circuit_breaker.record_success(&metadata.id);
                        if matched {
                            hits.push(RouteHit {
                                is_third_party,
                                priority,
                                plugin_id: metadata.id.clone(),
                                search_term: raw_query.to_string(),
                                match_model: InputMatch::Custom,
                            });
                        }
                    }
                    Err(_) => {
                        self.trigger_circuit_breaker.record_timeout(&metadata.id);
                        warn!(
                            plugin_id = metadata.id.as_str(),
                            raw_query_len = raw_query.chars().count(),
                            timeout_ms = CUSTOM_MATCH_TIMEOUT.as_millis() as u64,
                            "插件自定义查询匹配超时，按不命中处理"
                        );
                    }
                }
            }
        }

        hits.sort_by(|a, b| {
            a.is_third_party
                .cmp(&b.is_third_party)
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| a.plugin_id.cmp(&b.plugin_id))
        });
        let RouteHit {
            priority,
            plugin_id,
            search_term,
            match_model,
            ..
        } = hits.into_iter().next()?;
        debug!(
            plugin_id = plugin_id.as_str(),
            priority,
            ?match_model,
            "查询路由命中插件"
        );
        Some(LocatedPlugin {
            plugin_id,
            search_term,
            match_model: Some(match_model),
        })
    }

    /// 检查当前活动会话是否处于行内胶囊 `InputMatch::Locked` 锁入态且目标插件仍可用。
    pub(super) fn is_locked_session(&self) -> bool {
        let session = self.active_session.read();
        matches!(
            &session.owner,
            SessionOwner::Plugin(PluginIdentity {
                plugin_id,
                view: PluginView::Panel,
                input_match: Some(InputMatch::Locked { .. }),
            }) if self.is_plugin_enabled(plugin_id)
                && self.plugin_registry.get(plugin_id).is_some()
        )
    }

    /// 若当前处于有效的行内胶囊 `InputMatch::Locked` 会话，构造直接透传原文的 `LocatedPlugin`。
    fn locked_plugin_target(&self, raw_query: &str) -> Option<LocatedPlugin> {
        let session = self.active_session.read();
        match &session.owner {
            SessionOwner::Plugin(PluginIdentity {
                plugin_id,
                view: PluginView::Panel,
                input_match: Some(InputMatch::Locked { plugin_name }),
            }) if self.is_plugin_enabled(plugin_id)
                && self.plugin_registry.get(plugin_id).is_some() =>
            {
                Some(LocatedPlugin {
                    plugin_id: plugin_id.clone(),
                    search_term: raw_query.to_string(),
                    match_model: Some(InputMatch::Locked {
                        plugin_name: plugin_name.clone(),
                    }),
                })
            }
            _ => None,
        }
    }

    /// 收集具备声明式第一候选项规则的已启用且开启智能触发的插件输入列表。
    fn collect_trigger_inputs(&self) -> Vec<TriggerMatchInput> {
        self.plugin_registry
            .get_all_for_trigger()
            .into_iter()
            .filter(|(_, metadata, compiled_rules)| {
                !compiled_rules.is_empty()
                    && self.is_plugin_enabled(&metadata.id)
                    && self.is_smart_trigger_enabled(&metadata.id)
            })
            .map(|(plugin, metadata, compiled_rules)| TriggerMatchInput {
                plugin,
                metadata,
                compiled_rules,
            })
            .collect()
    }

    /// 将普通搜索候选映射为前端展示 `ListItem`（仅 Phase-2 Top-K 投影阶段计算标题高亮）。
    fn build_static_list_item(
        &self,
        candidate: ScoredCandidate,
        cached: &CachedCandidateData,
        pipeline: &SearchPipeline,
        highlight_query: &str,
    ) -> Option<ListItem> {
        let Some(search_candidate) = cached.get_candidate(candidate.candidate_id) else {
            warn!(
                "List mapping: candidate {} not found in cache, skipping",
                candidate.candidate_id
            );
            return None;
        };
        // 动作列表统一来自 ExecutorRegistry：插件候选由宿主内置
        // PluginWakeExecutor 提供默认「打开」动作。
        let actions = self
            .executor_registry
            .read()
            .get_actions(search_candidate.target.target_type());
        // 副标题：插件候选展示插件描述；内置命令展示本地化可读说明；其余展示执行载荷。
        let subtitle = match &search_candidate.target {
            ExecutionTarget::Plugin(plugin_id) => self
                .plugin_registry
                .get_metadata(plugin_id)
                .map(|m| m.description.clone())
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| format!("plugin id: {}", plugin_id)),
            ExecutionTarget::BuiltinCommand(payload) => {
                self.resolve_builtin_command_subtitle(payload)
            }
            _ => search_candidate.target.payload().to_string(),
        };
        let template_str = search_candidate.target.payload();
        let (user_arg_count, has_system_params) = if !template_str.contains('{') {
            (0, false)
        } else {
            let placeholders = TemplateParser::parse(template_str);
            (
                placeholders
                    .iter()
                    .filter(|p| matches!(p, Placeholder::UserArg))
                    .count(),
                placeholders
                    .iter()
                    .any(|p| matches!(p, Placeholder::System(_))),
            )
        };
        let title_highlights = if highlight_query.trim().is_empty() {
            Vec::new()
        } else {
            pipeline.highlight_title(&search_candidate.name, highlight_query)
        };
        Some(ListItem {
            id: search_candidate.id,
            title: search_candidate.name.clone(),
            subtitle,
            icon: search_candidate.icon.clone(),
            score: candidate.score,
            actions,
            target_type: search_candidate.target.target_type().as_str().to_string(),
            user_arg_count,
            has_system_params,
            trigger_keywords: search_candidate.trigger_keywords.clone(),
            source_badge: None,
            plugin_trigger: None,
            title_highlights,
            subtitle_highlights: Vec::new(),
        })
    }

    /// 按当前语言解析 `ExecutionTarget::BuiltinCommand` 的可读副标题。
    ///
    /// 参数：`payload` - 内置命令原始载荷。
    /// 返回：本地化后的可读功能说明；未注入翻译服务或未知命令时回退原始载荷。
    fn resolve_builtin_command_subtitle(&self, payload: &str) -> String {
        use crate::core::app_command::{
            BuiltinCommandTarget, OPEN_PLUGIN_SETTINGS_DISABLED_SUBTITLE_KEY,
            OPEN_PLUGIN_SETTINGS_UNAVAILABLE_SUBTITLE_KEY,
        };
        use hare_plugin_api::PluginRuntimeState;

        let Some(target) = BuiltinCommandTarget::parse(payload) else {
            return payload.to_string();
        };
        let Some(mgr) = self.i18n.read().clone() else {
            return payload.to_string();
        };
        let lang = mgr.current_language();
        let translate = |key: &str| -> String { mgr.t(&lang, key) };
        match target {
            BuiltinCommandTarget::OpenPluginSettings(plugin_id) => {
                let pm = self.plugin_manager.read().upgrade();
                let reader = self.config_reader();
                let plugin_info = pm
                    .as_ref()
                    .zip(reader.as_ref())
                    .and_then(|(pm, cfg)| pm.get_plugin_info(&plugin_id, cfg.as_ref(), self));
                let raw_name = plugin_info
                    .as_ref()
                    .map(|p| p.name.clone())
                    .or_else(|| {
                        self.plugin_registry
                            .get_metadata(&plugin_id)
                            .map(|m| m.name.clone())
                    })
                    .unwrap_or_else(|| plugin_id.clone());
                let display_name = translate(&raw_name);
                let direct = match (pm.as_ref(), reader.as_ref(), plugin_info.as_ref()) {
                    (Some(pm), Some(cfg), Some(info)) => {
                        pm.can_open_settings_directly(info, cfg.as_ref())
                    }
                    _ => self.is_plugin_enabled(&plugin_id),
                };
                let key = if direct {
                    "builtinCommands.openPluginSettings.subtitle"
                } else if plugin_info.as_ref().is_some_and(|info| {
                    !matches!(
                        info.state,
                        PluginRuntimeState::Running | PluginRuntimeState::Disabled
                    )
                }) {
                    OPEN_PLUGIN_SETTINGS_UNAVAILABLE_SUBTITLE_KEY
                } else {
                    OPEN_PLUGIN_SETTINGS_DISABLED_SUBTITLE_KEY
                };
                translate(key).replace("{name}", &display_name)
            }
            other => translate(other.subtitle_key()),
        }
    }

    /// 将动态第一候选项映射为 `ListItem`（填充 `source_badge`、`plugin_trigger` 与动作标志位）。
    fn dynamic_trigger_to_list_item(cand: &ResolvedTriggerCandidate) -> ListItem {
        let actions = cand
            .actions
            .iter()
            .map(|action| ResultAction {
                id: action.id.clone(),
                label: action.label.clone(),
                icon: action
                    .icon
                    .clone()
                    .unwrap_or_else(|| IconRequest::Path(String::new())),
                is_default: action.is_default,
                shortcut_key: action.shortcut_key.clone(),
                enters_session: matches!(
                    action.behavior,
                    TriggerActionBehavior::EnterSession { .. }
                ),
                keep_window_open: matches!(
                    action.behavior,
                    TriggerActionBehavior::Direct { hide_window: false }
                ),
            })
            .collect();
        ListItem {
            id: 0,
            title: cand.title.clone(),
            subtitle: cand.subtitle.clone(),
            icon: cand.icon.clone(),
            score: 0.0,
            actions,
            target_type: TargetType::Plugin.as_str().to_string(),
            user_arg_count: 0,
            has_system_params: false,
            trigger_keywords: Vec::new(),
            source_badge: Some(cand.plugin_name.clone()),
            plugin_trigger: Some(PluginTriggerRef {
                plugin_id: cand.plugin_id.clone(),
                rule_id: cand.rule_id.clone(),
            }),
            title_highlights: Vec::new(),
            subtitle_highlights: Vec::new(),
        }
    }

    /// 在持有 `active_dynamic_triggers` 写锁期间复核 `gate.is_current()` 后提交动态触发解析表，
    /// 使用会话投影提交时返回的权威 `generation`，防止旧查询迟到覆盖更新查询的动态触发项（仅 `route_query_ui` 调用）。
    fn commit_active_dynamic_triggers_gated(
        &self,
        generation: u64,
        snapshot: Option<DynamicTriggerSnapshot>,
        gate: &QueryRevisionGate,
    ) {
        let mut table = self.active_dynamic_triggers.write();
        if !gate.is_current() {
            return;
        }
        *table = match snapshot {
            Some(snap) => DynamicTriggerTable {
                generation,
                raw_query: snap.raw_query,
                top_dynamic_plugin_id: snap.top_dynamic_plugin_id,
                entries: snap.entries,
            },
            None => DynamicTriggerTable::default(),
        };
    }

    /// 查询求值：锁入会话（UI 通道）→ 显式插件直调（面板通道）→ 触发词路由 → 默认搜索 + 第一候选项并行求值。
    ///
    /// `explicit_plugin_id` 为 Some 时跳过触发词路由，直接查询指定插件；为 None 时
    /// 按「锁入会话 → 短指令路由 → 默认搜索与第一候选项」顺序路由。显式直调仅 `route_query_panel` 使用。
    /// `gate` 为查询版本门控：Some = 会写会话的入口（过期则丢弃结果），
    /// None = 只读入口（无版本域，结果不作废）。
    /// 返回 `Err(PluginError)` 表示插件匹配成功但处理失败（不落入默认搜索）。
    /// 本函数不产生会话副作用：投影写入由 `apply_session_projection`（仅 UI 入口调用）
    /// 承担，CLI/面板入口在结构上不具备改写会话的能力。
    #[tracing::instrument(level = "debug", skip(self, query), fields(trace_id = %trace_id, query_revision, owner))]
    async fn evaluate_query(
        &self,
        trace_id: &str,
        query: &Query,
        channel: QueryChannel,
        explicit_plugin_id: Option<&str>,
        gate: Option<&QueryRevisionGate>,
    ) -> Result<EvaluatedQuery, SessionDispatcherError> {
        if let Some(gate) = gate {
            tracing::Span::current().record("query_revision", gate.revision());
        }
        if tracing::enabled!(tracing::Level::DEBUG) {
            let (query_len, query_preview) = Self::log_query_preview(&query.raw_query);
            debug!(
                query_revision = gate.map(|g| g.revision()).unwrap_or(0),
                raw_query_len = query_len,
                raw_query_preview = %query_preview,
                confirm = query.confirm,
                "查询开始"
            );
        }

        let mut ctx = PluginContext::new(trace_id);
        // query_id = 查询追踪标识。
        ctx.with_query(trace_id.to_string());
        if let Some(gate) = gate {
            ctx.set_query_revision_gate(gate.clone());
        }
        ctx.query_channel = channel;
        ctx.locale = self.current_locale();

        // 目标插件定位：锁入会话（仅 UI 通道且非面板直调）→ 显式直调 → 零 IPC 短指令裁决 → 默认搜索。
        let located: Option<LocatedPlugin> = match explicit_plugin_id {
            Some(pid) => Some(LocatedPlugin {
                plugin_id: pid.to_string(),
                search_term: query.raw_query.to_lowercase(),
                // 面板直调查询不参与路由裁决，无输入匹配模型（只读路径不写会话投影）。
                match_model: None,
            }),
            None => {
                if channel == QueryChannel::Ui {
                    if let Some(locked) = self.locked_plugin_target(&query.raw_query) {
                        Some(locked)
                    } else {
                        self.locate_plugin(&query.raw_query).await
                    }
                } else {
                    self.locate_plugin(&query.raw_query).await
                }
            }
        };

        if let Some(LocatedPlugin {
            plugin_id,
            search_term,
            match_model,
        }) = located
        {
            let plugin = self.plugin_registry.get(&plugin_id).ok_or_else(|| {
                SessionDispatcherError::InvalidState(format!(
                    "{}: 插件不存在: {}",
                    if explicit_plugin_id.is_some() {
                        "面板查询"
                    } else {
                        "查询路由指向"
                    },
                    plugin_id
                ))
            })?;

            // 构造插件查询：面板直调 confirm 固定 false，触发词路由/锁入会话透传调用方 confirm。
            let plugin_query = Query {
                id: query.id.clone(),
                raw_query: query.raw_query.clone(),
                search_term,
                confirm: if explicit_plugin_id.is_some() {
                    false
                } else {
                    query.confirm
                },
                is_paste: query.is_paste,
            };
            let mut plugin_ctx = ctx.clone();
            plugin_ctx.with_plugin_id(plugin_id.clone());
            tracing::Span::current().record("owner", plugin_id.as_str());

            match plugin.query(&plugin_ctx, &plugin_query).await {
                Ok(mut response) => {
                    // 提交门控：查询执行期间若有更新的同域请求进入后端，本查询已过期
                    // （判定单调，过期后不会再变回最新），直接丢弃本次结果返回空响应。
                    if self.is_query_stale(gate) {
                        return Ok(EvaluatedQuery {
                            response: QueryResponse::Empty,
                            owner: Some(plugin_id),
                            current: false,
                            match_model,
                            search_confidence: None,
                            matched_triggers: Vec::new(),
                            candidate_version: None,
                            dynamic_triggers: None,
                        });
                    }
                    self.apply_action_hotkey_overrides(Some(&plugin_id), &mut response);
                    debug!(
                        query_revision = gate.map(|g| g.revision()).unwrap_or(0),
                        target = %plugin_id,
                        "路由命中插件"
                    );
                    Ok(EvaluatedQuery {
                        response,
                        owner: Some(plugin_id),
                        current: true,
                        match_model,
                        search_confidence: None,
                        matched_triggers: Vec::new(),
                        candidate_version: None,
                        dynamic_triggers: None,
                    })
                }
                Err(e) => {
                    // 插件匹配成功但处理失败：不静默切换默认搜索，沿 IPC 错误通道上报。
                    error!(
                        query_revision = gate.map(|g| g.revision()).unwrap_or(0),
                        target = %plugin_id,
                        error = %e,
                        "插件查询执行失败"
                    );
                    Err(SessionDispatcherError::PluginError(e.to_string()))
                }
            }
        } else {
            // 默认搜索：搜索管道 + 第一候选项并行求值 → 行内参数检测 → 意图裁决与 ListItem 映射。
            // 快照后释放锁再执行（远端引擎/增强器经 RPC 可能耗时，不跨 await 持锁）
            let cached = self.cached_candidates.read().clone();
            let Some(pipeline) = self.search_pipeline.read().clone() else {
                warn!("SearchPipeline 未初始化，返回空结果");
                // 求值未就绪不构成有效交互：不产生会话投影（与既有行为一致）。
                return Ok(EvaluatedQuery {
                    response: QueryResponse::Empty,
                    owner: None,
                    current: false,
                    match_model: None,
                    search_confidence: None,
                    matched_triggers: Vec::new(),
                    candidate_version: None,
                    dynamic_triggers: None,
                });
            };
            let index = cached.shared_index();
            let normalized = collapse_repeated_spaces(&query.search_term);
            let (fast_output, dynamic_triggers) = if query.raw_query.trim().is_empty() {
                (
                    pipeline.search_fast(&index, &normalized, gate).await,
                    Vec::new(),
                )
            } else {
                let trigger_entries = self.collect_trigger_inputs();
                tokio::join!(
                    pipeline.search_fast(&index, &normalized, gate),
                    resolve_trigger_candidates(
                        trigger_entries,
                        &ctx,
                        &query.raw_query,
                        query.is_paste,
                        TRIGGER_REFINE_DEADLINE,
                        &self.trigger_circuit_breaker,
                    )
                )
            };

            // 提交门控（含 search_fast 内部协作取消返回 None）：搜索计算期间若有更新的同域请求进入后端，
            // 本查询已过期，丢弃结果——过期返回空结果优于返回过期数据（并发/排队
            // 场景），同时避免过期结果被入口写入投影。
            let Some(fast_output) = fast_output else {
                return Ok(EvaluatedQuery {
                    response: QueryResponse::Empty,
                    owner: None,
                    current: false,
                    match_model: None,
                    search_confidence: None,
                    matched_triggers: Vec::new(),
                    candidate_version: None,
                    dynamic_triggers: None,
                });
            };
            if self.is_query_stale(gate) {
                return Ok(EvaluatedQuery {
                    response: QueryResponse::Empty,
                    owner: None,
                    current: false,
                    match_model: None,
                    search_confidence: None,
                    matched_triggers: Vec::new(),
                    candidate_version: None,
                    dynamic_triggers: None,
                });
            }
            let scored_candidates = fast_output.candidates;
            let arbiter_signals = fast_output.signals;

            // 行内参数入口检测：查询以空格结尾 + 去掉空格后精确匹配某候选项的触发关键词。
            // 在 ListItem 映射之前检查，避免匹配时废弃已映射的结果。
            if query.raw_query.ends_with(' ') {
                let trimmed = query.search_term.trim();
                for candidate in scored_candidates.iter().take(pipeline.top_k()) {
                    let Some(sc) = cached.get_candidate(candidate.candidate_id) else {
                        warn!(
                            "Inline param check: candidate {} not found in cache, skipping",
                            candidate.candidate_id
                        );
                        continue;
                    };
                    let user_arg_count = TemplateParser::count_user_args(sc.target.payload());
                    if user_arg_count > 0
                        && sc
                            .trigger_keywords
                            .iter()
                            .any(|kw| kw.to_lowercase() == trimmed)
                    {
                        return Ok(EvaluatedQuery {
                            response: QueryResponse::InlineParam {
                                candidate_id: sc.id,
                                trigger_keyword: trimmed.to_string(),
                                user_arg_count,
                            },
                            owner: None,
                            current: true,
                            match_model: None,
                            search_confidence: None,
                            matched_triggers: Vec::new(),
                            candidate_version: Some(cached.version()),
                            dynamic_triggers: None,
                        });
                    }
                }
            }

            let matched_triggers: Vec<String> = dynamic_triggers
                .iter()
                .map(|cand| format!("{}:{}", cand.plugin_id, cand.rule_id))
                .collect();
            let feedback_store = self.feedback_store();
            let signals_opt = (!arbiter_signals.is_empty()).then_some(arbiter_signals.as_slice());
            let arbitrated = arbitrate_results_with_signals(
                &query.raw_query,
                query.is_paste,
                scored_candidates,
                signals_opt,
                &cached,
                dynamic_triggers,
                feedback_store.as_ref(),
                pipeline.top_k(),
            );
            let search_confidence = Some(arbitrated.confidence.as_str());

            let mut results = Vec::with_capacity(arbitrated.entries.len());
            let mut dynamic_entries = HashMap::new();
            let mut seen_static = false;

            for entry in arbitrated.entries {
                match entry {
                    ArbitratedEntry::Static(candidate) => {
                        if let Some(item) =
                            self.build_static_list_item(candidate, &cached, &pipeline, &normalized)
                        {
                            seen_static = true;
                            results.push(item);
                        }
                    }
                    ArbitratedEntry::Dynamic(cand) => {
                        let item = Self::dynamic_trigger_to_list_item(&cand);
                        results.push(item);
                        let was_after_strong = arbitrated.confidence == SearchConfidence::Strong
                            && seen_static
                            && cand.effective_tier != MatchTier::Fallback;
                        let key = (cand.plugin_id.clone(), cand.rule_id.clone());
                        dynamic_entries.insert(
                            key,
                            CachedDynamicTriggerEntry {
                                candidate: cand,
                                was_after_strong,
                            },
                        );
                    }
                }
            }

            let dynamic_snapshot = DynamicTriggerSnapshot {
                raw_query: query.raw_query.clone(),
                top_dynamic_plugin_id: arbitrated.top_dynamic_plugin_id,
                entries: dynamic_entries,
            };

            let mut response = QueryResponse::List { results };
            self.apply_action_hotkey_overrides(None, &mut response);
            Ok(EvaluatedQuery {
                response,
                owner: None,
                current: true,
                match_model: None,
                search_confidence,
                matched_triggers,
                candidate_version: Some(cached.version()),
                dynamic_triggers: Some(dynamic_snapshot),
            })
        }
    }

    /// 组装路由响应：`current == false`（过期/未就绪）时 `evaluate_query` 已给出空响应；
    /// 会话代际优先使用 `committed_generation`（与本次投影提交锁内原子绑定），否则读取当前代际。
    fn routed_from(
        &self,
        evaluated: EvaluatedQuery,
        committed_generation: Option<u64>,
    ) -> RoutedQuery {
        let (panel_type, interaction, input_match, refresh_on_hotkey_change) = if evaluated.current
        {
            if let Some(ref plugin_id) = evaluated.owner {
                let panel_type = match &evaluated.response {
                    QueryResponse::CustomPanel { panel_type, .. } => {
                        let kind = self
                            .plugin_registry
                            .get_metadata(plugin_id)
                            .map(|meta| meta.kind)
                            .unwrap_or(PluginKind::Builtin);
                        Some(Self::normalize_panel_type(
                            &Some(plugin_id.clone()),
                            kind,
                            panel_type,
                        ))
                    }
                    _ => None,
                };
                let interaction = self
                    .plugin_registry
                    .get(plugin_id)
                    .map(|plugin| plugin.interaction_policy());
                let refresh = self.refresh_on_hotkey_change_for(plugin_id);
                (panel_type, interaction, evaluated.match_model, refresh)
            } else {
                (None, None, None, false)
            }
        } else {
            (None, None, None, false)
        };
        RoutedQuery {
            response: evaluated.response,
            generation: committed_generation.unwrap_or_else(|| self.current_generation()),
            candidate_version: evaluated
                .current
                .then_some(evaluated.candidate_version)
                .flatten(),
            plugin_id: evaluated.owner,
            panel_type,
            interaction,
            input_match,
            initial_panel_data: None,
            refresh_on_hotkey_change,
            search_confidence: evaluated.search_confidence,
            matched_triggers: evaluated.matched_triggers,
        }
    }

    /// 仅在开启调试模式且已注入 `Inspector` 时录制一次 UI 路由查询并通知宿主刷新检查器。
    ///
    /// 参数：`trace_id` - 请求追踪 ID；`raw_query` - 原始输入；`started` - 查询起始时刻；`routed` - 路由产出。
    /// 返回：无。
    fn record_ui_query_telemetry(
        &self,
        trace_id: &str,
        raw_query: &str,
        started: Instant,
        routed: &RoutedQuery,
    ) {
        if !self.is_debug_mode() {
            return;
        }
        let Some(inspector) = self.inspector.read().clone() else {
            return;
        };
        let (mode_label, result_count) = match &routed.response {
            QueryResponse::List { results } => ("list", results.len()),
            QueryResponse::Empty => ("empty", 0),
            QueryResponse::CustomPanel {
                keep_search_bar, ..
            } => (
                if *keep_search_bar {
                    "panel"
                } else {
                    "immersive_panel"
                },
                1,
            ),
            QueryResponse::InlineParam { .. } => ("inline_param", 1),
        };
        inspector.record_routed_query(RoutedQueryRecord {
            trace_id,
            raw_query,
            mode: mode_label,
            result_count,
            duration_ms: started.elapsed().as_millis() as u64,
            owner_id: routed.plugin_id.as_deref(),
            search_confidence: routed.search_confidence,
            matched_triggers: &routed.matched_triggers,
        });
        if let Some(host) = self.host.read().clone() {
            host.emit_inspector_state_updated();
        }
    }

    /// 按求值结果写入会话投影 —— 查询链路上唯一允许改写会话状态的函数。
    ///
    /// 在持有 `active_session` 写锁期间复核 `gate.is_current()`（插件会话同时复核启用状态），
    /// 返回本次投影提交对应的权威代际 `Some(generation)`；若提交瞬间已被取代或插件禁用则返回 `None`。
    fn apply_session_projection(
        &self,
        evaluated: &EvaluatedQuery,
        gate: &QueryRevisionGate,
    ) -> Option<u64> {
        if let Some(plugin_id) = &evaluated.owner {
            // 展示形态：keep_search_bar 决定行内/全页面；非面板响应按行内形态进入。
            let view = match &evaluated.response {
                QueryResponse::CustomPanel {
                    keep_search_bar, ..
                } => {
                    if *keep_search_bar {
                        PluginView::Panel
                    } else {
                        PluginView::Immersive
                    }
                }
                _ => PluginView::Panel,
            };
            // 插件面板命中即进入插件会话投影：投递语义（无条件推送，语义见 deliver_plugin_session）。
            return self.deliver_plugin_session_gated(
                PluginIdentity {
                    plugin_id: plugin_id.clone(),
                    view,
                    input_match: evaluated.match_model.clone(),
                },
                None,
                gate,
                None,
            );
        }
        match &evaluated.response {
            QueryResponse::InlineParam { candidate_id, .. } => self.enter_host_session_gated(
                HostView::InlineParam,
                SearchSubState::InlineParam {
                    candidate_id: *candidate_id,
                },
                gate,
            ),
            _ => self.enter_host_session_gated(HostView::Search, SearchSubState::Search, gate),
        }
    }

    /// UI 查询入口（搜索栏输入）——唯一允许改写会话状态的查询入口。
    /// 三条路径：处于 `Locked` 会话 → 即使空查询也直达锁入插件；非锁入空查询且关闭常驻结果框 → 结束会话；其余 → 求值后写入会话投影与动态触发路由表。
    /// 参数：trace_id - 追踪标识；query - 查询。
    /// 返回：路由响应（含会话代际与归属）。
    pub async fn route_query_ui(
        &self,
        trace_id: &str,
        query: &Query,
    ) -> Result<RoutedQuery, SessionDispatcherError> {
        let query_started = Instant::now();
        // 版本门控先分配：空查询同样取代在途查询（慢响应不得覆盖退出后的投影）。
        let gate = self.next_gate();
        // 空查询 = 前端的"无会话"请求：关闭常驻结果框时无可展示的会话内容，
        // 直接结束会话（含默认搜索子状态清理），不进入搜索管道；
        // 但若当前处于胶囊锁入（Locked）会话，空查询仍交给锁入插件渲染空态，不得 reset_session。
        if query.search_term.trim().is_empty()
            && !self.is_home_enabled()
            && !self.is_locked_session()
        {
            self.reset_session(true);
            self.clear_active_dynamic_triggers();
            let routed = RoutedQuery {
                response: QueryResponse::Empty,
                generation: self.current_generation(),
                candidate_version: None,
                plugin_id: None,
                panel_type: None,
                interaction: None,
                input_match: None,
                initial_panel_data: None,
                refresh_on_hotkey_change: false,
                search_confidence: None,
                matched_triggers: Vec::new(),
            };
            self.record_ui_query_telemetry(trace_id, &query.raw_query, query_started, &routed);
            return Ok(routed);
        }
        let mut evaluated = self
            .evaluate_query(trace_id, query, QueryChannel::Ui, None, Some(&gate))
            .await?;
        let committed_generation = if evaluated.current {
            if let Some(generation) = self.apply_session_projection(&evaluated, &gate) {
                let snapshot = evaluated.dynamic_triggers.take();
                self.commit_active_dynamic_triggers_gated(generation, snapshot, &gate);
                Some(generation)
            } else {
                // 提交瞬间已被更新查询、会话重置或插件禁用取代：退化为空响应，避免前端误渲染过期结果。
                evaluated.current = false;
                evaluated.response = QueryResponse::Empty;
                None
            }
        } else {
            None
        };
        let routed = self.routed_from(evaluated, committed_generation);
        self.record_ui_query_telemetry(trace_id, &query.raw_query, query_started, &routed);
        Ok(routed)
    }

    /// CLI 查询入口（/v1/query）——只读辅助路径，不改写会话状态、结果不作废。
    /// 参数：trace_id - 追踪标识；query - 查询。返回：路由响应。
    pub async fn route_query_cli(
        &self,
        trace_id: &str,
        query: &Query,
    ) -> Result<RoutedQuery, SessionDispatcherError> {
        // 启动预热期间索引尚未就绪：只读路径等待上限时长，避免 CLI 拿到空结果集。
        self.wait_candidates_ready(CLI_CANDIDATES_WAIT).await;
        let evaluated = self
            .evaluate_query(trace_id, query, QueryChannel::Cli, None, None)
            .await?;
        Ok(self.routed_from(evaluated, None))
    }

    /// 面板查询入口（面板内 bridge_query 显式指定插件）——只读辅助路径，
    /// 不改写会话状态、结果不作废。
    /// 参数：trace_id - 追踪标识；query - 查询；plugin_id - 目标插件。
    /// 返回：路由响应；插件不存在时返回 `InvalidState`。
    pub async fn route_query_panel(
        &self,
        trace_id: &str,
        query: &Query,
        plugin_id: &str,
    ) -> Result<RoutedQuery, SessionDispatcherError> {
        let evaluated = self
            .evaluate_query(trace_id, query, QueryChannel::Panel, Some(plugin_id), None)
            .await?;
        Ok(self.routed_from(evaluated, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::setting_builders::SchemaBuilder;
    use crate::core::config::{ConfigEvent, ConfigManager, GENERAL_CONFIG_ID};
    use crate::core::host::Host;
    use crate::core::session_state::SessionStateEvent;
    use crate::plugin_framework::inspector::Inspector;
    use crate::plugin_framework::{PluginRegistry, SearchPipeline};
    use async_trait::async_trait;
    use hare_plugin_api::config::{
        ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
    };
    use hare_plugin_api::services::window::MonitorInfo;
    use hare_plugin_api::{CandidateId, PluginRuntimeState};
    use parking_lot::RwLock;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct GeneralDebugStub {
        core: ComponentCore,
        settings: RwLock<Value>,
    }

    #[async_trait]
    impl Configurable for GeneralDebugStub {
        fn core(&self) -> &ComponentCore {
            &self.core
        }

        fn setting_schema(&self) -> Vec<SettingDefinition> {
            vec![SchemaBuilder::boolean("is_debug_mode", "调试模式", "").build()]
        }

        fn get_settings(&self) -> Value {
            self.settings.read().clone()
        }

        async fn apply_settings(&self, settings: Value) -> Result<(), ConfigError> {
            *self.settings.write() = settings;
            Ok(())
        }
    }

    #[derive(Default)]
    struct CountingHost {
        inspector_updates: AtomicUsize,
    }

    impl Host for CountingHost {
        fn hide_main_window(&self) {}
        fn show_main_window(&self) {}
        fn is_main_window_visible(&self) -> bool {
            false
        }
        fn set_main_window_position(&self, _x: i32, _y: i32) {}
        fn main_window_position(&self) -> Option<(i32, i32)> {
            None
        }
        fn monitor_info(&self) -> Vec<MonitorInfo> {
            Vec::new()
        }
        fn show_settings_target(&self, _target: crate::core::host::SettingsNavigationTarget) {}
        fn hide_settings_window(&self) {}
        fn set_settings_window_title(&self, _title: &str) {}
        fn notify(&self, _title: &str, _body: &str) {}
        fn exit(&self) {}
        fn emit_session_state(&self, _event: SessionStateEvent) {}
        fn emit_candidates_ready(&self) {}
        fn emit_config_changed(&self, _config_component_id: &str, _component_type: &str) {}
        fn emit_inspector_state_updated(&self) {
            self.inspector_updates.fetch_add(1, Ordering::SeqCst);
        }
        fn emit_icon_updated(&self, _candidate_generation: u64, _id: CandidateId, _icon: &str) {}
        fn emit_plugin_installed(&self, _plugin_id: &str, _name: &str, _version: &str) {}
        fn emit_plugin_uninstalled(&self, _plugin_id: &str) {}
        fn emit_plugin_state_changed(
            &self,
            _plugin_id: &str,
            _state: PluginRuntimeState,
            _enabled: bool,
        ) {
        }
        fn emit_update_state_changed(&self) {}
        fn tray_set_visible(&self, _visible: bool) {}
        fn tray_update_language(&self) {}
        fn tray_set_game_mode(&self, _checked: bool) {}
        fn tray_set_update_available(&self, _version: Option<&str>) {}
    }

    #[tokio::test]
    async fn route_query_ui_records_inspector_when_debug_enabled() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
        cm.register(Arc::new(GeneralDebugStub {
            core: ComponentCore::new(
                GENERAL_CONFIG_ID.to_string(),
                "通用".to_string(),
                String::new(),
                ComponentType::Core,
                0,
            ),
            settings: RwLock::new(json!({ "is_debug_mode": false })),
        }))
        .await
        .expect("register general-config");

        let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
        dispatcher.set_config_reader(cm.clone());
        dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 10));
        dispatcher.refresh_candidates().await;
        let inspector = Arc::new(Inspector::new(16));
        let host = Arc::new(CountingHost::default());
        dispatcher.set_inspector_and_host(inspector.clone(), host.clone());

        let query = Query {
            id: "trace-1".to_string(),
            raw_query: "hello".to_string(),
            search_term: "hello".to_string(),
            confirm: false,
            is_paste: false,
        };

        // 调试模式关闭时不记录遥测也不触发通知
        dispatcher
            .route_query_ui("trace-off", &query)
            .await
            .expect("query succeeds");
        assert_eq!(inspector.snapshot(&cm).total_queries_logged, 0);
        assert_eq!(host.inspector_updates.load(Ordering::SeqCst), 0);

        // 开启调试模式并通知调度器后，route_query_ui 自动记录并触发 Host::emit_inspector_state_updated
        cm.apply_settings(GENERAL_CONFIG_ID, json!({ "is_debug_mode": true }))
            .await
            .expect("enable debug mode");
        dispatcher
            .handle_config_event(&ConfigEvent::SettingsChanged {
                component_id: GENERAL_CONFIG_ID.to_string(),
                component_type: ComponentType::Core,
            })
            .await;

        dispatcher
            .route_query_ui("trace-on", &query)
            .await
            .expect("query succeeds with debug");
        let snap = inspector.snapshot(&cm);
        assert_eq!(snap.total_queries_logged, 1);
        assert_eq!(snap.recent_queries.len(), 1);
        assert_eq!(snap.recent_queries[0].trace_id, "trace-on");
        assert_eq!(snap.recent_queries[0].raw_query, "hello");
        assert_eq!(snap.recent_queries[0].mode, "list");
        assert_eq!(snap.recent_queries[0].owner_id, "default-search");
        assert_eq!(host.inspector_updates.load(Ordering::SeqCst), 1);

        // CLI 只读通道不得写入 Inspector
        dispatcher
            .route_query_cli("trace-cli", &query)
            .await
            .expect("cli query succeeds");
        assert_eq!(inspector.snapshot(&cm).total_queries_logged, 1);
        assert_eq!(host.inspector_updates.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn builtin_command_list_items_have_localized_subtitles_and_generation_guarded_target_lookup()
     {
        use crate::builtin_plugin::data_source::builtin_command_source::BuiltinCommandSource;
        use crate::builtin_plugin::triggerable::cmd_run_plugin::{CMD_RUN_PLUGIN_ID, CmdRunPlugin};
        use crate::core::i18n::I18nManager;
        use crate::plugin_framework::CandidatePipeline;
        use crate::plugin_framework::plugin_manager::PluginManager;
        use crate::sdk::{HostApi, PluginSdkConfig};
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{
            StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
        };
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::timer::TokioTimerManager;
        use hare_plugin_api::{PluginKind, PluginMetadata, PluginMode, QueryResponse};

        let dir = tempfile::tempdir().unwrap();
        let locales = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
        let i18n = I18nManager::load(locales);
        i18n.set_language("zh-Hans");

        let cm = Arc::new(ConfigManager::new(dir.path().join("config")));
        let cmd_run = Arc::new(CmdRunPlugin::new());
        cm.register(cmd_run.clone()).await.unwrap();

        let dispatcher = Arc::new(SessionDispatcher::new(Arc::new(PluginRegistry::new())));
        dispatcher.set_config_reader(cm.clone());
        dispatcher.set_i18n_manager(i18n.clone());
        dispatcher.register_plugin(
            cmd_run,
            Arc::new(PluginMetadata {
                id: CMD_RUN_PLUGIN_ID.to_string(),
                name: "plugins.cmd-run.name".to_string(),
                version: "1.0.0".to_string(),
                description: String::new(),
                author: "Hare".to_string(),
                trigger_keywords: vec![">".to_string()],
                trigger_description: None,
                supported_os: vec!["windows".to_string(), "linux".to_string()],
                priority: 30,
                kind: PluginKind::Builtin,
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: Vec::new(),
            }),
            true,
        );

        let pm = Arc::new(PluginManager::new());
        pm.set_config_reader(cm.clone());
        pm.set_i18n_manager(i18n.clone());
        dispatcher.set_plugin_manager(Arc::downgrade(&pm));

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        let host_api = Arc::new(
            HostApi::builder("mock_icons".to_string())
                .platform(platform)
                .parameter_resolver(Arc::new(StubParameterResolver))
                .timer_manager(Arc::new(TokioTimerManager::new()))
                .storage_service(Arc::new(StubStorageService))
                .app_resource(Arc::new(AppResourceService::new("mock_icons".to_string())))
                .model_service(Arc::new(StubModelService))
                .notify_callback(|_, _| {})
                .hide_window_callback(|| {})
                .show_window_callback(|| {})
                .is_window_visible_callback(|| false)
                .set_window_position_callback(|_, _| {})
                .build()
                .expect("build mock HostApi"),
        );
        let handle = host_api.register("builtin-command-source", PluginSdkConfig::default());
        let source = Arc::new(BuiltinCommandSource::with_context(
            handle,
            i18n.clone(),
            Arc::downgrade(&pm),
            Arc::downgrade(&dispatcher),
        ));
        let mut pipeline = CandidatePipeline::new();
        pipeline.add_source(source);
        dispatcher.set_candidate_pipeline(pipeline);
        dispatcher.set_search_pipeline(SearchPipeline::without_engine(Vec::new(), 20));
        dispatcher.refresh_candidates().await;

        let routed = dispatcher
            .route_query_cli(
                "trace-sub",
                &Query {
                    id: "q1".to_string(),
                    raw_query: "设置".to_string(),
                    search_term: "设置".to_string(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        let candidate_ver = routed.candidate_version.expect("静态搜索应携带候选版本号");
        let QueryResponse::List { results } = routed.response else {
            panic!("expected list response");
        };

        let settings_item = results
            .iter()
            .find(|item| item.title == "打开设置")
            .expect("应包含打开设置条目");
        assert_eq!(settings_item.subtitle, "打开 Hare 应用设置窗口");
        assert_eq!(
            dispatcher
                .builtin_command_target(settings_item.id, candidate_ver)
                .as_deref(),
            Some("ShowSettings")
        );
        assert_eq!(
            dispatcher.builtin_command_target(settings_item.id, candidate_ver + 1),
            None,
            "过期 candidate_version 查询必须返回 None"
        );

        let cmd_run_label = i18n.t("zh-Hans", "plugins.cmd-run.name");
        let plugin_item = results
            .iter()
            .find(|item| item.title == format!("打开「{cmd_run_label}」插件配置"))
            .expect("应包含命令运行插件配置条目");
        assert_eq!(
            plugin_item.subtitle,
            format!("前往「{cmd_run_label}」插件的配置页面")
        );

        // 禁用插件后，副标题必须如实告知将跳转插件管理页定位。
        cm.set_enabled(CMD_RUN_PLUGIN_ID, false).unwrap();
        let routed_disabled = dispatcher
            .route_query_cli(
                "trace-sub-disabled",
                &Query {
                    id: "q2".to_string(),
                    raw_query: "设置".to_string(),
                    search_term: "设置".to_string(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .unwrap();
        let QueryResponse::List {
            results: disabled_results,
        } = routed_disabled.response
        else {
            panic!("expected list response");
        };
        let disabled_item = disabled_results
            .iter()
            .find(|item| item.title == format!("打开「{cmd_run_label}」插件配置"))
            .expect("禁用插件仍应出现在结果中");
        assert_eq!(
            disabled_item.subtitle,
            format!("插件已禁用，前往插件管理页定位「{cmd_run_label}」")
        );

        // 未运行/Error 态第三方插件应展示 unavailableSubtitle 而非「插件已禁用」。
        let tp_dir = dir.path().join("plugins").join("com.ext.broken");
        std::fs::create_dir_all(&tp_dir).unwrap();
        std::fs::write(
            tp_dir.join("manifest.toml"),
            r#"
[plugin]
id = "com.ext.broken"
name = "Broken Plugin"
version = "1.0.0"
description = "desc"
author = "tester"
mode = "panel"
triggerKeywords = ["brk"]
supportedOs = ["windows", "linux"]
priority = 100

[runtime]
command = "./bin/broken"

[components]
provides = ["plugin"]
"#,
        )
        .unwrap();
        pm.init_host_manager(dir.path(), std::collections::HashSet::new());
        assert_eq!(
            dispatcher.resolve_builtin_command_subtitle("OpenPluginSettings:com.ext.broken"),
            "插件未运行，前往插件管理页定位「Broken Plugin」"
        );

        // 未注入 i18n 时，OpenPluginSettings 也应与其他命令一致回退原始载荷。
        let no_i18n_dispatcher = SessionDispatcher::new(Arc::new(PluginRegistry::new()));
        assert_eq!(
            no_i18n_dispatcher
                .resolve_builtin_command_subtitle("OpenPluginSettings:com.ext.broken"),
            "OpenPluginSettings:com.ext.broken"
        );

        // 刷新候选项后全局单调版本号必然递增，使用旧响应携带的 candidate_version 反查必须返回 None，彻底消除 TOCTOU 错配。
        dispatcher.refresh_candidates().await;
        assert_eq!(
            dispatcher.builtin_command_target(settings_item.id, candidate_ver),
            None,
            "全量刷新重建缓存后，使用旧响应携带的 candidate_version 反查必须返回 None"
        );

        host_api.unregister("builtin-command-source");
    }
}
