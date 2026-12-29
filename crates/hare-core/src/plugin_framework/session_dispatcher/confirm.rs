//! 会话确认与执行分发子模块：宿主候选执行、插件面板动作转发、动态触发确认与唤醒优先策略。

use hare_plugin_api::services::ParameterSnapshot;
use hare_plugin_api::services::parameter::template_parser::TemplateParser;
use hare_plugin_api::{
    CachedCandidateData, CandidateId, ExecutionContext, ExecutionError, ExecutionTarget,
    PanelInteraction, PluginContext, PluginKind, PluginMode, TriggerActionBehavior,
};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tracing::info;

use super::super::intent_arbiter::normalize_keyword;
use super::{DynamicTriggerTable, SearchSubState, SessionDispatcher, SessionDispatcherError};
use crate::core::action_ids::{ACTION_ACTIVATE_WINDOW, ACTION_EXECUTE};
use crate::core::session_state::{
    ActiveSession, HostView, InputMatch, PluginIdentity, PluginView, SessionOwner,
};
use crate::runtime;

/// 确认结局 —— Dispatcher 层语义，核心程序专属（无流程抽象）。
///
/// 仅由 `route_confirm` 返回并经命令层映射为 IPC 响应
/// （`BridgeConfirmResponse` 承担序列化契约，本类型不跨 IPC）。
#[derive(Debug, Clone, PartialEq)]
pub enum ConfirmOutcome {
    /// 动作已执行完成。
    Executed,
    /// 进入参数面板（输入收集形态）：携带参数面板专属载荷
    /// （候选 ID + 参数个数），前端据此构造输入字段，无需依赖列表项。
    EnterParamPanel {
        /// 目标候选项 ID（参数面板收集完成后确认时使用）。
        candidate_id: CandidateId,
        /// 模板参数个数（与后端 TemplateParser 计算同源）。
        user_arg_count: usize,
    },
    /// 已切换进入插件会话：
    /// - Inline（保留搜索栏）采用两阶段即时锁入：载荷与策略随本变体返回，视图 0ms 挂载胶囊并异步发起首次查询；
    /// - Panel（沉浸式全窗口）已完成带载唤醒，面板内容已随 `SessionStateEvent::Plugin.panelContent` 投递。
    EnteredPluginSession {
        /// 目标插件唯一 ID。
        plugin_id: String,
        /// 目标插件展示名称（或 i18n key），供视图 0ms 挂载胶囊。
        plugin_name: String,
        /// 视图是否需要在挂载胶囊后立刻发起首次异步查询（Inline 两阶段锁入为 `true`；Panel 沉浸式为 `false`）。
        dispatch_initial_query: bool,
        /// 填入输入框或传入首次 `Plugin::query` 的纯净初始输入。
        initial_input: String,
        /// 首次进入会话时是否将 `Query.confirm` 置为 `true`。
        auto_confirm: bool,
        /// 规范化面板类型（第三方统一为 `third-party:<id>`，内置插件为自身标识）。
        panel_type: String,
        /// 目标插件声明的面板交互契约（装箱避免撑大 `ConfirmOutcome` 枚举体积）。
        interaction: Box<PanelInteraction>,
        /// 进入会话后的输入匹配模型（Inline 为 `Locked`，Panel 按 `trigger_keywords` 推导）。
        input_match: Option<InputMatch>,
        /// 两阶段锁入时的 0ms 初始占位面板载荷（由 `BuiltinPanelPolicy` 派生；无占位或 Panel 唤醒为 `None`）。
        initial_panel_data: Option<Box<Value>>,
        /// 目标插件是否声明在动作快捷键变更时立即重查刷新列表（来自 `BuiltinPanelPolicy`）。
        refresh_on_hotkey_change: bool,
    },
}

/// 路由确认结果 —— 确认结局 + 会话代际。
///
/// 与 `RoutedQuery` 同模式：Dispatcher 对命令层的返回类型，承载「结局 + 会话元数据」，
/// 不含会话内部语义（子状态由 Dispatcher 自持，IPC 序列化由命令层完成）。
/// 供 `bridge_confirm` 构造 `BridgeConfirmResponse`。
#[derive(Debug)]
pub struct RoutedConfirm {
    /// 确认结局。
    pub outcome: ConfirmOutcome,
    /// 路由完成后的会话代际（进入输入收集面板会递增代际，随响应回传前端单调更新）。
    pub generation: u64,
}

/// 执行错误（确认/执行链路的错误载荷）。
#[derive(Debug, thiserror::Error)]
#[error("执行失败: {0}")]
pub struct ConfirmError(pub String);

/// 确认请求 —— 两条确认路径的显式建模（命令层构造，Dispatcher 消费，统一经 bridge_confirm 通道）：
/// - `Candidate`：宿主确认（默认搜索：列表/行内参数/参数面板执行；插件面板内执行默认动作），全程类型化；
/// - `PluginAction`：插件面板动作（面板按键契约 Custom / GotoPanel），载荷为插件自由 JSON
///   （`execute_action` 的 IPC 契约，宿主不做形状约束）。
#[derive(Debug)]
pub enum ConfirmRequest {
    /// 宿主候选确认：执行候选项（缺参数时引导参数面板）。
    Candidate {
        /// 目标候选项 ID。
        candidate_id: CandidateId,
        /// 动作 ID。
        action_id: String,
        /// 发起确认时的查询文本。
        query_text: String,
        /// 用户参数（行内参数/参数面板场景）。
        user_args: Vec<String>,
        /// 前端最后一次观测到的会话代际。
        generation: u64,
        /// 前端最后一次观测到的候选缓存世代（refresh_candidates 递增）。
        /// 后端校验与当前缓存一致，防止刷新后 id 漂移执行错误候选。
        candidate_generation: u64,
    },
    /// 插件面板动作：自定义能力调用（面板按键契约 Custom / GotoPanel 回插件）。
    PluginAction {
        /// 声明发起动作的插件（Dispatcher 路由时校验归属，须与活动会话一致）。
        plugin_id: String,
        /// 插件动作 ID（插件 `execute_action` 的分支名）。
        action: String,
        /// 插件自定义载荷（自由 JSON）。
        args: serde_json::Value,
        /// 当前会话代际（Dispatcher 路由面板动作时填充）。
        generation: u64,
    },
    /// 动态第一候选项触发确认：执行直执行动作或进入插件会话（两阶段 Inline 锁入 / Panel 带载唤醒）。
    PluginTrigger {
        /// 所属插件唯一 ID。
        plugin_id: String,
        /// 命中的 `MatchRule` 唯一 ID。
        rule_id: String,
        /// 目标动作 ID（匹配当前动态触发列表缓存中的动作）。
        action_id: String,
        /// 发起确认时的原始查询文本（须与最近一次 UI 查询一致，防过期误触）。
        raw_query: String,
        /// 前端最后一次观测到的会话代际。
        generation: u64,
    },
}

impl ConfirmRequest {
    /// 请求携带的会话代际（各确认路径共用，供调度器校验会话归属）。
    pub fn generation(&self) -> u64 {
        match self {
            ConfirmRequest::Candidate { generation, .. }
            | ConfirmRequest::PluginAction { generation, .. }
            | ConfirmRequest::PluginTrigger { generation, .. } => *generation,
        }
    }
}

impl SessionDispatcher {
    /// 路由一次确认：校验会话代际 → 按活动会话归属分发（插件执行 / 默认搜索执行 / 动态触发确认）。
    ///
    /// 请求为 `ConfirmRequest`（Candidate / PluginAction / PluginTrigger 三变体统一入口）；
    /// 归属校验 + 代际校验在此完成。
    /// 返回确认结局 + 会话代际——进入输入收集面板或插件会话会递增代际，随响应回传前端。
    #[tracing::instrument(skip(self, req), fields(trace_id = %trace_id))]
    pub async fn route_confirm(
        &self,
        trace_id: &str,
        req: ConfirmRequest,
    ) -> Result<RoutedConfirm, SessionDispatcherError> {
        let session = self.active_session_checked(req.generation())?;
        match &session.owner {
            SessionOwner::Plugin(identity) => {
                let plugin_id = &identity.plugin_id;
                // 插件面板内执行：面板动作/默认动作统一经 execute_action 转发。
                let plugin = self.plugin_registry.get(plugin_id).ok_or_else(|| {
                    SessionDispatcherError::InvalidState(format!("插件不存在: {}", plugin_id))
                })?;
                let mut plugin_ctx = PluginContext::new(trace_id);
                plugin_ctx.with_plugin_id(plugin_id.clone());
                plugin_ctx.locale = self.current_locale();
                let (action_id, payload) = match req {
                    ConfirmRequest::PluginAction {
                        plugin_id: req_plugin_id,
                        action,
                        args,
                        ..
                    } => {
                        // 归属校验：动作声明的插件必须与活动会话一致（防跨插件动作/身份错乱）。
                        if req_plugin_id != *plugin_id {
                            return Err(SessionDispatcherError::InvalidState(format!(
                                "当前会话不属于插件 {}，无法执行面板动作",
                                req_plugin_id
                            )));
                        }
                        (action, args)
                    }
                    ConfirmRequest::Candidate {
                        candidate_id,
                        action_id,
                        query_text,
                        user_args,
                        ..
                    } => (
                        action_id,
                        serde_json::json!({
                            "candidate_id": candidate_id,
                            "query_text": query_text,
                            "user_args": user_args,
                        }),
                    ),
                    ConfirmRequest::PluginTrigger { .. } => {
                        return Err(SessionDispatcherError::InvalidState(
                            "插件会话中不接受动态第一候选项确认".to_string(),
                        ));
                    }
                };
                match plugin
                    .execute_action(&plugin_ctx, &action_id, payload)
                    .await
                {
                    Ok(()) => {
                        self.schedule_runtime_state_flush();
                        Ok(RoutedConfirm {
                            outcome: ConfirmOutcome::Executed,
                            generation: session.generation,
                        })
                    }
                    Err(e) => Err(SessionDispatcherError::PluginError(e.to_string())),
                }
            }
            SessionOwner::Host(_) => match req {
                ConfirmRequest::PluginAction { .. } => Err(SessionDispatcherError::InvalidState(
                    "默认搜索不接受插件面板动作".to_string(),
                )),
                ConfirmRequest::PluginTrigger {
                    plugin_id,
                    rule_id,
                    action_id,
                    raw_query,
                    generation,
                } => {
                    self.confirm_plugin_trigger(
                        trace_id, generation, plugin_id, rule_id, action_id, raw_query,
                    )
                    .await
                }
                ConfirmRequest::Candidate {
                    candidate_id,
                    candidate_generation,
                    action_id,
                    query_text,
                    user_args,
                    ..
                } => {
                    let state = self.search_state.read().clone();
                    match state {
                        SearchSubState::InlineParam { candidate_id }
                        | SearchSubState::ParamPanel { candidate_id } => {
                            match self
                                .execute_candidate(
                                    candidate_id,
                                    candidate_generation,
                                    &action_id,
                                    &query_text,
                                    &user_args,
                                )
                                .await
                            {
                                Ok(()) => Ok(RoutedConfirm {
                                    outcome: ConfirmOutcome::Executed,
                                    generation: session.generation,
                                }),
                                Err(e) => Err(SessionDispatcherError::ExecutionError(e.0)),
                            }
                        }
                        SearchSubState::Search => {
                            // 单次读锁克隆候选快照并立即校验世代，杜绝参数面板裁决与执行之间的跨锁 TOCTOU。
                            let cached = self.cached_candidates.read().clone();
                            if candidate_generation != 0
                                && cached.generation() != candidate_generation
                            {
                                return Err(SessionDispatcherError::ExecutionError(format!(
                                    "候选缓存已刷新（世代 {} != {}），请重试",
                                    cached.generation(),
                                    candidate_generation
                                )));
                            }
                            // 参数缺失的裁决留在后端：候选项需要参数但用户未提供 → 引导进入参数面板。
                            let (user_arg_count, is_plugin_candidate) = cached
                                .get_candidate(candidate_id)
                                .map(|c| {
                                    (
                                        TemplateParser::count_user_args(c.target.payload()),
                                        matches!(c.target, ExecutionTarget::Plugin(_)),
                                    )
                                })
                                .unwrap_or((0, false));
                            if user_arg_count > 0 && user_args.is_empty() {
                                // 参数面板是默认搜索的子形态：子状态与投影在同一次写锁内原子提交；
                                // 同时推进查询版本，使此前尚未返回的在途 UI 查询过期，避免覆写参数面板态。
                                self.query_revision.fetch_add(1, Ordering::AcqRel);
                                let generation = self.enter_host_session_with_sub_state(
                                    HostView::ParamPanel,
                                    SearchSubState::ParamPanel { candidate_id },
                                );
                                self.clear_active_dynamic_triggers();
                                return Ok(RoutedConfirm {
                                    outcome: ConfirmOutcome::EnterParamPanel {
                                        candidate_id,
                                        user_arg_count,
                                    },
                                    generation,
                                });
                            }
                            match self
                                .execute_candidate_from_cache(
                                    cached,
                                    candidate_id,
                                    candidate_generation,
                                    &action_id,
                                    &query_text,
                                    &user_args,
                                )
                                .await
                            {
                                Ok(()) => {
                                    if !is_plugin_candidate {
                                        self.record_skip_if_applicable(
                                            session.generation,
                                            &query_text,
                                        );
                                    }
                                    Ok(RoutedConfirm {
                                        outcome: ConfirmOutcome::Executed,
                                        generation: session.generation,
                                    })
                                }
                                Err(e) => Err(SessionDispatcherError::ExecutionError(e.0)),
                            }
                        }
                    }
                }
            },
        }
    }

    /// 处理动态第一候选项的确认路由：校验状态与归属 → 执行直执行动作或进入插件会话 → 成功后记录正反馈。
    async fn confirm_plugin_trigger(
        &self,
        trace_id: &str,
        session_generation: u64,
        plugin_id: String,
        rule_id: String,
        action_id: String,
        raw_query: String,
    ) -> Result<RoutedConfirm, SessionDispatcherError> {
        if plugin_id.is_empty() || !self.is_plugin_enabled(&plugin_id) {
            return Err(SessionDispatcherError::InvalidState(format!(
                "动态触发插件不可用或未启用: {}",
                plugin_id
            )));
        }
        let plugin = self.plugin_registry.get(&plugin_id).ok_or_else(|| {
            SessionDispatcherError::InvalidState(format!("插件不存在: {}", plugin_id))
        })?;

        let (behavior, was_after_strong, plugin_mode, plugin_name) = {
            let table = self.active_dynamic_triggers.read();
            if table.generation != session_generation || table.raw_query != raw_query {
                return Err(SessionDispatcherError::InvalidState(
                    "动态触发候选项已过期（查询或会话代际不匹配）".to_string(),
                ));
            }
            let Some(entry) = table.entries.get(&(plugin_id.clone(), rule_id.clone())) else {
                return Err(SessionDispatcherError::InvalidState(format!(
                    "动态触发项不存在或已刷新: {}:{}",
                    plugin_id, rule_id
                )));
            };
            let Some(action) = entry
                .candidate
                .actions
                .iter()
                .find(|act| act.id == action_id)
            else {
                return Err(SessionDispatcherError::InvalidState(format!(
                    "动态触发项 {} 不包含动作 {}",
                    rule_id, action_id
                )));
            };
            (
                action.behavior.clone(),
                entry.was_after_strong,
                entry.candidate.plugin_mode,
                entry.candidate.plugin_name.clone(),
            )
        };

        let normalized_query = normalize_keyword(&raw_query);

        match behavior {
            TriggerActionBehavior::Direct { .. } => {
                let mut plugin_ctx = PluginContext::new(trace_id);
                plugin_ctx.with_plugin_id(plugin_id.clone());
                plugin_ctx.locale = self.current_locale();
                let payload = serde_json::json!({
                    "rule_id": rule_id,
                    "raw_query": raw_query,
                    "action_id": action_id,
                });
                plugin
                    .execute_action(&plugin_ctx, &action_id, payload)
                    .await
                    .map_err(|e| SessionDispatcherError::PluginError(e.to_string()))?;
                self.feedback_store().record_confirm(
                    &plugin_id,
                    &rule_id,
                    &normalized_query,
                    was_after_strong,
                );
                self.schedule_runtime_state_flush();
                Ok(RoutedConfirm {
                    outcome: ConfirmOutcome::Executed,
                    generation: session_generation,
                })
            }
            TriggerActionBehavior::EnterSession {
                initial_query,
                auto_confirm,
            } => {
                let initial_input = initial_query.unwrap_or_else(|| raw_query.clone());
                match plugin_mode {
                    PluginMode::Inline => {
                        let host_api = self.host_api.read().clone();
                        let include_selection = self.plugin_needs_selection(&plugin_id);
                        let snapshot = match host_api {
                            Some(api) => {
                                api.capture_parameter_snapshot_with(include_selection).await
                            }
                            None => ParameterSnapshot::empty(),
                        };
                        if self.current_generation() != session_generation {
                            return Err(SessionDispatcherError::InvalidState(
                                "捕获参数快照期间会话已变更，请重试".to_string(),
                            ));
                        }
                        {
                            let mut table = self.active_dynamic_triggers.write();
                            if table.generation != session_generation
                                || table.raw_query != raw_query
                                || !table
                                    .entries
                                    .contains_key(&(plugin_id.clone(), rule_id.clone()))
                            {
                                return Err(SessionDispatcherError::InvalidState(
                                    "捕获参数快照期间查询已变更，请重试".to_string(),
                                ));
                            }
                            *table = DynamicTriggerTable::default();
                        }
                        *self.parameter_snapshot.lock() = snapshot;
                        // 锁入后使此前尚未返回的默认搜索在途查询过期，避免覆写插件会话
                        self.query_revision.fetch_add(1, Ordering::AcqRel);
                        let identity = PluginIdentity {
                            plugin_id: plugin_id.clone(),
                            view: PluginView::Panel,
                            input_match: Some(InputMatch::Locked {
                                plugin_name: plugin_name.clone(),
                            }),
                        };
                        let interaction = plugin.interaction_policy();
                        let kind = self
                            .plugin_registry
                            .get_metadata(&plugin_id)
                            .map(|meta| meta.kind)
                            .unwrap_or(PluginKind::Builtin);
                        let panel_type =
                            Self::normalize_panel_type(&Some(plugin_id.clone()), kind, &plugin_id);
                        let initial_panel_data =
                            self.initial_placeholder_for(&plugin_id, &initial_input);
                        let refresh_on_hotkey_change =
                            self.refresh_on_hotkey_change_for(&plugin_id);
                        let Some(generation) = self.deliver_plugin_session(identity.clone(), None)
                        else {
                            return Err(SessionDispatcherError::InvalidState(format!(
                                "动态触发插件在进入会话前已禁用或注销: {}",
                                plugin_id
                            )));
                        };
                        self.feedback_store().record_confirm(
                            &plugin_id,
                            &rule_id,
                            &normalized_query,
                            was_after_strong,
                        );
                        self.schedule_runtime_state_flush();
                        Ok(RoutedConfirm {
                            outcome: ConfirmOutcome::EnteredPluginSession {
                                plugin_id,
                                plugin_name,
                                dispatch_initial_query: true,
                                initial_input,
                                auto_confirm,
                                panel_type,
                                interaction: Box::new(interaction),
                                input_match: identity.input_match,
                                initial_panel_data: initial_panel_data.map(Box::new),
                                refresh_on_hotkey_change,
                            },
                            generation,
                        })
                    }
                    PluginMode::Panel => {
                        let Some(panel_type) = self
                            .wake_plugin_with_input_checked(
                                &plugin_id,
                                &initial_input,
                                auto_confirm,
                            )
                            .await?
                        else {
                            return Err(SessionDispatcherError::InvalidState(
                                "唤醒插件期间查询或会话已变更，已放弃切换".to_string(),
                            ));
                        };
                        let interaction = plugin.interaction_policy();
                        let trigger_keywords = self
                            .plugin_registry
                            .get_metadata(&plugin_id)
                            .map(|meta| meta.trigger_keywords.clone())
                            .unwrap_or_default();
                        let input_match = (!trigger_keywords.is_empty())
                            .then_some(InputMatch::Keywords { trigger_keywords });
                        let refresh_on_hotkey_change =
                            self.refresh_on_hotkey_change_for(&plugin_id);
                        self.feedback_store().record_confirm(
                            &plugin_id,
                            &rule_id,
                            &normalized_query,
                            was_after_strong,
                        );
                        self.schedule_runtime_state_flush();
                        Ok(RoutedConfirm {
                            outcome: ConfirmOutcome::EnteredPluginSession {
                                plugin_id,
                                plugin_name,
                                dispatch_initial_query: false,
                                initial_input,
                                auto_confirm,
                                panel_type,
                                interaction: Box::new(interaction),
                                input_match,
                                initial_panel_data: None,
                                refresh_on_hotkey_change,
                            },
                            generation: self.current_generation(),
                        })
                    }
                }
            }
        }
    }

    /// 当普通搜索候选项在当前轮被确认且首位曾为动态插件时，记录跳过负反馈并调度运行态落盘。
    fn record_skip_if_applicable(&self, session_generation: u64, query_text: &str) {
        let skip_info = {
            let table = self.active_dynamic_triggers.read();
            if table.generation != session_generation {
                None
            } else {
                table
                    .top_dynamic_plugin_id
                    .as_ref()
                    .map(|pid| (pid.clone(), table.raw_query.clone()))
            }
        };
        let Some((top_pid, table_raw_query)) = skip_info else {
            return;
        };
        let norm_table = normalize_keyword(&table_raw_query);
        let norm_req = normalize_keyword(query_text);
        let effective_query = if norm_req.is_empty() || norm_req == norm_table {
            norm_table
        } else {
            return;
        };
        if !effective_query.is_empty() {
            self.feedback_store()
                .record_skip(&effective_query, &top_pid);
            self.schedule_runtime_state_flush();
        }
    }

    /// 共享骨架：读取并克隆活动会话，校验会话未结束与请求代际一致。
    /// 参数：request_generation - 请求携带的代际。
    /// 返回：校验通过的活动会话快照（确认入口共用）。
    fn active_session_checked(
        &self,
        request_generation: u64,
    ) -> Result<ActiveSession, SessionDispatcherError> {
        let session = self.active_session.read().clone();
        if session.owner.is_ended() {
            return Err(SessionDispatcherError::InvalidState(
                "No active session".to_string(),
            ));
        }
        self.validate_generation(request_generation, session.generation)?;
        Ok(session)
    }

    /// 校验请求携带的代际与当前会话一致（会话归属切换后过期请求不得执行到新会话）。
    /// 参数：request_generation - 请求携带的代际；session_generation - 当前会话代际。
    /// 返回：Ok(()) 或 InvalidState 错误。
    fn validate_generation(
        &self,
        request_generation: u64,
        session_generation: u64,
    ) -> Result<(), SessionDispatcherError> {
        if request_generation != session_generation {
            return Err(SessionDispatcherError::InvalidState(format!(
                "会话已过期（期望代际 {}，实际 {}），请重试",
                session_generation, request_generation
            )));
        }
        Ok(())
    }

    /// 判断本次确认是否应把默认动作改写为显式唤醒动作（「回车等同 Shift+Enter」）。
    /// 参数：action_id - 请求动作 ID；ctx - 执行上下文。
    /// 返回：请求的是默认动作、开关开启、且该目标类型已注册唤醒动作时为 true。
    fn enter_wakes_first(&self, action_id: &str, ctx: &ExecutionContext) -> bool {
        if action_id != ACTION_EXECUTE {
            return false;
        }
        let enabled = self
            .window_behavior_settings()
            .map(|s| s.wake_existing_first)
            .unwrap_or(false);
        if !enabled {
            return false;
        }
        self.executor_registry
            .read()
            .resolve(ctx, ACTION_ACTIVATE_WINDOW)
            .is_ok()
    }

    /// 执行候选项：单次读锁快照缓存后委托 `execute_candidate_from_cache` 完成校验、记录与执行。
    /// 参数：candidate_id - 候选项 ID；candidate_generation - 前端观测到的候选缓存世代；
    ///       action_id - 动作 ID；query_text - 发起确认时的查询文本；
    ///       user_args - 用户参数（行内参数/参数面板场景）。
    /// 返回：Ok(()) 或执行错误。
    pub(super) async fn execute_candidate(
        &self,
        candidate_id: CandidateId,
        candidate_generation: u64,
        action_id: &str,
        query_text: &str,
        user_args: &[String],
    ) -> Result<(), ConfirmError> {
        let cached = self.cached_candidates.read().clone();
        self.execute_candidate_from_cache(
            cached,
            candidate_id,
            candidate_generation,
            action_id,
            query_text,
            user_args,
        )
        .await
    }

    /// 基于调用方已单次持锁克隆的 `CachedCandidateData` 快照执行候选项，
    /// 保证世代校验、候选查找与搜索行为记录读取完全一致的快照（零跨锁 TOCTOU）。
    ///
    /// 参数：`cached` - 单次读锁克隆的候选缓存快照；`candidate_id` - 候选项 ID；
    ///       `candidate_generation` - 期望缓存世代（0 表示跳过世代校验）；
    ///       `action_id` - 动作 ID；`query_text` - 查询文本；`user_args` - 用户参数列表。
    /// 返回：`Ok(())` 或 [`ConfirmError`]。
    async fn execute_candidate_from_cache(
        &self,
        cached: Arc<CachedCandidateData>,
        candidate_id: CandidateId,
        candidate_generation: u64,
        action_id: &str,
        query_text: &str,
        user_args: &[String],
    ) -> Result<(), ConfirmError> {
        // 候选世代校验：缓存刷新（安装监控/配置变更事件驱动的 `auto_refresh`）后 id 重排，
        // 旧世代确认载荷可能指向错误候选，直接拒绝。
        if candidate_generation != 0 && cached.generation() != candidate_generation {
            return Err(ConfirmError(format!(
                "候选缓存已刷新（世代 {} != {}），请重试",
                cached.generation(),
                candidate_generation
            )));
        }
        let candidate = cached
            .get_candidate(candidate_id)
            .ok_or_else(|| ConfirmError(format!("候选项未找到: id={}", candidate_id)))?;
        let snapshot = self.parameter_snapshot.lock().clone();
        let exec_ctx = ExecutionContext {
            target: candidate.target.clone(),
            display_name: candidate.name.clone(),
            user_args: user_args.to_vec(),
            parameter_snapshot: snapshot,
            locale: self.current_locale(),
        };
        // 记录搜索行为：通知式 fire-and-forget（远端增强器 record RPC 超时 2s×N，
        // 不阻塞执行器解析与执行；失败仅告警，见 RemoteComponent::record）。
        let pipeline = {
            let guard = self.search_pipeline.read();
            guard.clone()
        };
        if let Some(pipeline) = pipeline {
            let query_text = query_text.to_string();
            let flusher = self.runtime_state_flusher.read().clone();
            let index = cached.shared_index();
            runtime::spawn(async move {
                pipeline.record(candidate_id, &index, &query_text).await;
                // 记录后触发组件运行态落盘（生产装配层注入 5s 防抖调度；经阻塞线程池调用以兼容同步刷盘回调）。
                // 未注入回调（CLI 场景）时跳过。
                if let Some(flusher) = flusher {
                    let _ = runtime::spawn_blocking(move || {
                        flusher();
                    })
                    .await;
                }
            });
        }
        // 回车等同 Shift+Enter：开启后默认动作改走显式唤醒动作，失败回退与
        // Shift+Enter 完全一致（launch_new_on_failure 决定是否启动新实例）。
        // 目标类型未注册唤醒动作时保持原动作（网址、命令、插件候选等）。
        let action_id = if self.enter_wakes_first(action_id, &exec_ctx) {
            ACTION_ACTIVATE_WINDOW
        } else {
            action_id
        };

        // 锁在 await 前已全部释放；插件候选（ExecutionTarget::Plugin）由宿主内置
        // PluginWakeExecutor 处理，统一经本管道。
        let executor = {
            let registry = self.executor_registry.read();
            registry
                .resolve(&exec_ctx, action_id)
                .map_err(|e| ConfirmError(e.to_string()))?
        };

        match executor.execute(&exec_ctx, action_id).await {
            Ok(()) => {
                info!(
                    "[执行成功] candidate='{}' (id={}), action='{}'",
                    exec_ctx.display_name, candidate_id, action_id
                );
                Ok(())
            }
            Err(ExecutionError::ActivationFailed { fallback_action }) => {
                // 窗口唤醒失败：按配置决定是否回退执行。
                let launch_new = self
                    .window_behavior_settings()
                    .map(|s| s.launch_new_on_failure)
                    .unwrap_or(true);
                if launch_new {
                    let fallback_executor = {
                        let registry = self.executor_registry.read();
                        registry
                            .resolve_fallback(&exec_ctx, &fallback_action)
                            .map_err(|e| ConfirmError(e.to_string()))?
                    };
                    fallback_executor
                        .execute(&exec_ctx, &fallback_action)
                        .await
                        .map_err(|e| ConfirmError(e.to_string()))?;
                    info!(
                        "[执行成功] candidate='{}' (id={}), action='{}' (fallback from '{}')",
                        exec_ctx.display_name, candidate_id, fallback_action, action_id
                    );
                } else {
                    info!(
                        "[执行忽略] candidate='{}' (id={}), activation failed for '{}', fallback disabled",
                        exec_ctx.display_name, candidate_id, action_id
                    );
                }
                Ok(())
            }
            Err(e) => Err(ConfirmError(e.to_string())),
        }
    }
}
