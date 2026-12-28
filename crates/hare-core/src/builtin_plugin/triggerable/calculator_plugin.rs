use async_trait::async_trait;
use hare_plugin_api::config::SettingDefinition;
use hare_plugin_api::config::{ComponentCore, ComponentType, ConfigError, Configurable};
use hare_plugin_api::host::PluginHandle;
use hare_plugin_api::services::IconRequest;
use hare_plugin_api::{
    CandidateMatchOutcome, CandidateMatchPreview, CandidateMatchRequest, MatchRule,
    PanelInteraction, PanelKeyAction, PanelKeyBinding, Plugin, PluginContext, PluginError,
    PluginKind, PluginMetadata, PluginMode, Query, QueryChannel, QueryResponse, RefineMode,
    ResultAction, TriggerAction, TriggerActionBehavior,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;

use crate::plugin_framework::builtin_registry::{BuiltinPluginSpec, InventoryContext, PluginEntry};
use crate::plugin_framework::session_dispatcher::panel_policy::BuiltinPanelPolicy;

/// 内置计算器插件唯一 ID（组件、元数据与前端图标映射共用）。
pub const CALCULATOR_PLUGIN_ID: &str = "calculator";

/// 第一候选项匹配规则 ID：数学算式实时求值。
const RULE_ID_EXPR: &str = "expr";

/// 算式粗筛正则：仅匹配数字、空白、括号与基础算术运算符，不命中纯字母哨兵词。
const EXPR_RULE_PATTERN: &str = r"^[\d\s().+\-*/%^]+$";

/// 表达式解析最大递归深度限制，防止深层嵌套括号或右结合幂运算导致栈溢出。
const MAX_PARSE_DEPTH: usize = 64;

/// 数学表达式最大字符长度限制，防止超大输入消耗过多内存与解析时间。
const MAX_EXPR_LENGTH: usize = 4096;

pub struct CalculatorPlugin {
    core: ComponentCore,
    metadata: PluginMetadata,
    inner: RwLock<CalculatorSettings>,
    /// 最近一次计算的结果文本，供 execute_action 写入剪贴板。
    last_result: RwLock<Option<String>>,
    /// PluginHandle（init 时发放），供 execute_action 经句柄访问平台能力。
    handle: RwLock<Option<Arc<PluginHandle>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CalculatorSettings {}

impl Default for CalculatorPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl CalculatorPlugin {
    pub fn new() -> Self {
        Self {
            core: ComponentCore::new(
                CALCULATOR_PLUGIN_ID.to_string(),
                t_key!("calculator", "name").to_string(),
                t_key!("calculator", "description").to_string(),
                ComponentType::Plugin,
                0,
            ),
            metadata: PluginMetadata {
                id: CALCULATOR_PLUGIN_ID.to_string(),
                // name/description 与 ComponentCore 同用 i18n key（key-or-literal），
                // 消除插件级与组件级元数据的双源硬编码
                name: t_key!("calculator", "name").to_string(),
                // 内置插件无独立版本/作者（随应用分发），UI 按内置标识展示
                version: String::new(),
                description: t_key!("calculator", "description").to_string(),
                author: String::new(),
                trigger_keywords: vec!["=".to_string()],
                trigger_description: None,
                supported_os: vec![
                    "windows".to_string(),
                    "macos".to_string(),
                    "linux".to_string(),
                ],
                priority: 100,
                kind: PluginKind::Builtin,
                // 行内插件：保留显式短指令（=），并声明算式第一候选项智能触发
                hotkey: None,
                icon: None,
                mode: PluginMode::Inline,
                match_rules: vec![MatchRule::Regex {
                    id: RULE_ID_EXPR.to_string(),
                    label: t_key!("calculator", "trigger.label").to_string(),
                    description: Some(t_key!("calculator", "trigger.desc").to_string()),
                    pattern: EXPR_RULE_PATTERN.to_string(),
                    ambiguous: false,
                    min_length: 3,
                    max_length: 2048,
                    refine: RefineMode::Required,
                }],
            },
            inner: RwLock::new(CalculatorSettings::default()),
            last_result: RwLock::new(None),
            handle: RwLock::new(None),
        }
    }

    /// 对数学表达式求值，返回计算结果。
    ///
    /// 参数：`expr` - 待求值的数学表达式文本。
    /// 返回：成功返回 `Ok(f64)`；超长、递归超深或语法/除零错误返回描述性字符串。
    fn evaluate(&self, expr: &str) -> Result<f64, String> {
        if expr.len() > MAX_EXPR_LENGTH {
            return Err(format!(
                "Expression exceeds maximum length of {MAX_EXPR_LENGTH}"
            ));
        }
        let mut parser = ExprParser::new(expr);
        parser.parse()
    }
}

/// 将有限浮点计算结果格式化为展示与剪贴板文本（整数值去 `.0` 尾缀）。
fn format_calc_result(result: f64) -> String {
    let rounded = result.round();
    if (result - rounded).abs() < 1e-10 && rounded.abs() < 9_007_199_254_740_992.0 {
        format!("{}", rounded as i64)
    } else {
        format!("{}", result)
    }
}

/// 判断表达式是否包含至少一个二元运算符（`+`/`-`/`*`/`/`/`%`）或幂运算符（`^`）。
///
/// 扫描时跳过表达式首字符及 `(` 后紧跟的一元 `+/-`，避免把 `"-123"`、`"(123)"`、`"(-123)"` 误判为算式。
fn has_binary_or_power_operator(expr: &str) -> bool {
    let mut expect_operand = true;
    for ch in expr.chars() {
        if ch.is_whitespace() {
            continue;
        }
        match ch {
            '(' => expect_operand = true,
            ')' => expect_operand = false,
            '0'..='9' | '.' => expect_operand = false,
            '*' | '/' | '%' | '^' => {
                if !expect_operand {
                    return true;
                }
                expect_operand = true;
            }
            '+' | '-' => {
                if !expect_operand {
                    return true;
                }
                expect_operand = true;
            }
            _ => return false,
        }
    }
    false
}

// ---- Configurable impl ----

#[async_trait]
impl Configurable for CalculatorPlugin {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.inner.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: CalculatorSettings = serde_json::from_value(settings).unwrap_or_default();
        *self.inner.write() = parsed;
        Ok(())
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

// ---- Plugin impl ----

#[async_trait]
impl Plugin for CalculatorPlugin {
    /// CalculatorPlugin 无需异步初始化，所有状态在构造时已就绪；
    /// 仅保存 init 发放的服务句柄，供 execute_action 访问平台能力。
    async fn init(
        &self,
        _ctx: &PluginContext,
        handle: Option<Arc<PluginHandle>>,
    ) -> Result<(), PluginError> {
        *self.handle.write() = handle;
        Ok(())
    }

    /// 第一候选项精判：要求含至少一个二元/幂运算符且 `ExprParser` 求值为有限数。
    async fn match_candidate(
        &self,
        _ctx: &PluginContext,
        req: &CandidateMatchRequest,
    ) -> CandidateMatchOutcome {
        if req.rule_id != RULE_ID_EXPR {
            return CandidateMatchOutcome::Rejected;
        }
        let expr = req.raw_query.trim();
        if expr.is_empty() || expr.len() > MAX_EXPR_LENGTH || !has_binary_or_power_operator(expr) {
            return CandidateMatchOutcome::Rejected;
        }
        let Ok(value) = self.evaluate(expr) else {
            return CandidateMatchOutcome::Rejected;
        };
        if !value.is_finite() {
            return CandidateMatchOutcome::Rejected;
        }
        let formatted = format_calc_result(value);

        CandidateMatchOutcome::Matched(CandidateMatchPreview {
            title: format!("= {formatted}"),
            subtitle: expr.to_string(),
            icon: None,
            tier_override: None,
            actions: vec![
                TriggerAction {
                    id: "copy_result".to_string(),
                    label: t_key!("calculator", "trigger.copyResult").to_string(),
                    icon: Some(IconRequest::Path("copy".to_string())),
                    is_default: true,
                    shortcut_key: "Enter".to_string(),
                    behavior: TriggerActionBehavior::Direct { hide_window: true },
                },
                TriggerAction {
                    id: "open_panel".to_string(),
                    label: t_key!("calculator", "trigger.openPanel").to_string(),
                    icon: None,
                    is_default: false,
                    shortcut_key: "Ctrl+Enter".to_string(),
                    behavior: TriggerActionBehavior::EnterSession {
                        initial_query: Some(expr.to_string()),
                        auto_confirm: true,
                    },
                },
            ],
        })
    }

    fn interaction_policy(&self) -> PanelInteraction {
        PanelInteraction {
            // 计算面板为行内形态（保留搜索栏），按键声明即接管：
            // - Enter：Confirm —— 宿主三分支：面板有可执行动作（计算成功，actions=[复制结果]）
            //   时执行默认动作（复制结果写入剪贴板）；无动作（空/错误面板）时发起确认查询（重新计算）；
            // - Escape：GoBack —— 退出计算面板（返回默认搜索）。
            bindings: vec![
                PanelKeyBinding {
                    key: "Enter".to_string(),
                    action: PanelKeyAction::Confirm,
                },
                PanelKeyBinding {
                    key: "Escape".to_string(),
                    action: PanelKeyAction::GoBack,
                },
            ],
            ..Default::default()
        }
    }

    async fn query(
        &self,
        ctx: &PluginContext,
        query: &Query,
    ) -> Result<QueryResponse, PluginError> {
        let expr = query.search_term.trim().to_string();

        if expr.is_empty() {
            return Ok(QueryResponse::CustomPanel {
                panel_type: "calculator".to_string(),
                data: json!({
                    "expression": "",
                    "result": null,
                    "history": []
                }),
                actions: vec![],
                keep_search_bar: true,
            });
        }

        match self.evaluate(&expr) {
            Ok(result) => {
                let result_str = format_calc_result(result);

                // 缓存结果文本，供 execute_action 写入剪贴板。
                // 仅 GUI 通道且查询仍最新可写入：CLI/调试查询为只读辅助路径，
                // 不得改写 GUI 剪贴板缓存（复制动作无通道区分）。
                if ctx.is_query_current() && ctx.query_channel == QueryChannel::Ui {
                    *self.last_result.write() = Some(result_str.clone());
                }

                Ok(QueryResponse::CustomPanel {
                    panel_type: "calculator".to_string(),
                    data: json!({
                        "expression": expr,
                        "result": result_str,
                        "rawValue": result,
                    }),
                    actions: vec![ResultAction {
                        id: "copy_result".to_string(),
                        label: t_key!("calculator", "row.copyResult").to_string(),
                        icon: IconRequest::Path("copy".to_string()),
                        is_default: true,
                        shortcut_key: "Enter".to_string(),
                        enters_session: false,
                        keep_window_open: false,
                    }],
                    keep_search_bar: true,
                })
            }
            Err(error) => Ok(QueryResponse::CustomPanel {
                panel_type: "calculator".to_string(),
                data: json!({
                    "expression": expr,
                    "result": null,
                    "error": error,
                }),
                actions: vec![],
                keep_search_bar: true,
            }),
        }
    }

    async fn execute_action(
        &self,
        _ctx: &PluginContext,
        action_id: &str,
        payload: serde_json::Value,
    ) -> Result<(), PluginError> {
        match action_id {
            "copy_result" => {
                let text =
                    if let Some(raw_query) = payload.get("raw_query").and_then(|v| v.as_str()) {
                        let expr = raw_query.trim();
                        if expr.is_empty() || !has_binary_or_power_operator(expr) {
                            return Err(PluginError::ActionFailed("无效的数学表达式".to_string()));
                        }
                        let value = self.evaluate(expr).map_err(|e| {
                            PluginError::ActionFailed(format!("表达式求值失败: {e}"))
                        })?;
                        if !value.is_finite() {
                            return Err(PluginError::ActionFailed(
                                "计算结果不是有限数值".to_string(),
                            ));
                        }
                        Some(format_calc_result(value))
                    } else {
                        self.last_result.read().clone()
                    };
                if let Some(text) = text {
                    // 经 PluginHandle 访问剪贴板能力（init 时发放）。
                    let handle = self.handle.read().clone().ok_or_else(|| {
                        PluginError::ActionFailed("插件服务句柄不可用".to_string())
                    })?;
                    handle
                        .set_clipboard_text(&text)
                        .map_err(|e| PluginError::ActionFailed(format!("剪贴板写入失败: {}", e)))?;
                }
                Ok(())
            }
            _ => Err(PluginError::ActionFailed(format!(
                "Unknown action: {}",
                action_id
            ))),
        }
    }
}

// ---- Expression Parser ----

/// 递归下降数学表达式解析器（仅限本模块计算器插件内部使用）。
///
/// 通过 `depth` 限制括号嵌套与右结合幂运算递归深度，并以迭代方式处理一元正负号，
/// 防止恶意或异常超深表达式引发栈溢出。
struct ExprParser {
    /// 输入表达式字符切片。
    chars: Vec<char>,
    /// 当前读取字符索引。
    pos: usize,
    /// 当前递归解析深度（受 [`MAX_PARSE_DEPTH`] 约束）。
    depth: usize,
}

impl ExprParser {
    /// 构造数学表达式解析器。
    ///
    /// 参数：`input` - 原始表达式字符串。
    /// 返回：位于起始位置且递归深度为 0 的 `ExprParser`。
    fn new(input: &str) -> Self {
        Self {
            chars: input.chars().collect(),
            pos: 0,
            depth: 0,
        }
    }

    /// 进入一层递归解析并在结束后恢复深度；超过 [`MAX_PARSE_DEPTH`] 时返回错误。
    ///
    /// 参数：`f` - 需在递增深度上下文中执行的子解析函数。
    /// 返回：子解析结果或深度超限错误。
    fn with_depth<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(format!(
                "Expression nesting exceeds maximum depth of {MAX_PARSE_DEPTH}"
            ));
        }
        self.depth += 1;
        let result = f(self);
        self.depth -= 1;
        result
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn skip_whitespace(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.advance();
            } else {
                break;
            }
        }
    }

    /// 执行完整表达式解析与求值，入口先校验长度上限并要求消耗全部字符。
    ///
    /// 返回：求值结果 `Ok(f64)`；超长、语法错误、除零或深度超限时返回 `Err(String)`。
    fn parse(&mut self) -> Result<f64, String> {
        if self.chars.len() > MAX_EXPR_LENGTH {
            return Err(format!(
                "Expression exceeds maximum length of {MAX_EXPR_LENGTH}"
            ));
        }
        self.skip_whitespace();
        let result = self.parse_expr()?;
        self.skip_whitespace();
        if let Some(unexpected) = self.peek() {
            return Err(format!(
                "Unexpected character '{}' at position {}",
                unexpected, self.pos
            ));
        }
        Ok(result)
    }

    fn parse_expr(&mut self) -> Result<f64, String> {
        let mut left = self.parse_term()?;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some('+') => {
                    self.advance();
                    left += self.parse_term()?;
                }
                Some('-') => {
                    self.advance();
                    left -= self.parse_term()?;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    fn parse_term(&mut self) -> Result<f64, String> {
        let mut left = self.parse_factor()?;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some('*') => {
                    self.advance();
                    left *= self.parse_factor()?;
                }
                Some('/') => {
                    self.advance();
                    let rhs = self.parse_factor()?;
                    if rhs == 0.0 {
                        return Err("Division by zero".to_string());
                    }
                    left /= rhs;
                }
                Some('%') => {
                    self.advance();
                    let rhs = self.parse_factor()?;
                    if rhs == 0.0 {
                        return Err("Modulo by zero".to_string());
                    }
                    left %= rhs;
                }
                _ => break,
            }
        }
        Ok(left)
    }

    /// 解析幂运算因子（右结合 `^`），右分支受 [`MAX_PARSE_DEPTH`] 保护。
    ///
    /// 返回：因子求值结果；深度超限或子表达式非法时返回错误。
    fn parse_factor(&mut self) -> Result<f64, String> {
        let base = self.parse_unary()?;
        self.skip_whitespace();
        if self.peek() == Some('^') {
            self.advance();
            let exp = self.with_depth(Self::parse_factor)?;
            return Ok(base.powf(exp));
        }
        Ok(base)
    }

    /// 迭代解析任意数量的前置一元正负号，避免连续 `----...1` 引发递归栈溢出。
    ///
    /// 返回：应用符号后的一元表达式结果；主表达式非法时返回错误。
    fn parse_unary(&mut self) -> Result<f64, String> {
        let mut negate = false;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some('-') => {
                    self.advance();
                    negate = !negate;
                }
                Some('+') => {
                    self.advance();
                }
                _ => break,
            }
        }
        let value = self.parse_primary()?;
        Ok(if negate { -value } else { value })
    }

    /// 解析括号子表达式或数值字面量；括号递归受 [`MAX_PARSE_DEPTH`] 保护。
    ///
    /// 返回：主表达式求值结果；括号不匹配、深度超限或非法字符时返回错误。
    fn parse_primary(&mut self) -> Result<f64, String> {
        self.skip_whitespace();
        match self.peek() {
            Some('(') => {
                self.advance();
                let result = self.with_depth(Self::parse_expr)?;
                self.skip_whitespace();
                match self.advance() {
                    Some(')') => Ok(result),
                    _ => Err("Missing closing ')'".to_string()),
                }
            }
            Some(c) if c.is_ascii_digit() || c == '.' => self.parse_number(),
            Some(c) => Err(format!("Unexpected character '{}'", c)),
            None => Err("Unexpected end of expression".to_string()),
        }
    }

    fn parse_number(&mut self) -> Result<f64, String> {
        let start = self.pos;
        let mut has_dot = false;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                self.advance();
            } else if c == '.' && !has_dot {
                has_dot = true;
                self.advance();
            } else {
                break;
            }
        }
        let num_str: String = self.chars[start..self.pos].iter().collect();
        num_str
            .parse::<f64>()
            .map_err(|_| format!("Invalid number: {}", num_str))
    }
}

/// 构造计算器插件的面板策略（两阶段锁入时 0ms 回显初始表达式占位）。
///
/// 返回：供 `calculator` `BuiltinPluginSpec` 注入的 `BuiltinPanelPolicy`。
fn calculator_panel_policy() -> BuiltinPanelPolicy {
    BuiltinPanelPolicy {
        initial_placeholder: Some(Arc::new(
            |initial_input| json!({ "expression": initial_input }),
        )),
        loading_predicate: None,
        refresh_on_hotkey_change: false,
    }
}

/// 构造 `calculator` 内置插件装配规格并注入面板策略。
///
/// 参数：`_ctx` - 内置组件工厂上下文。
/// 返回：包含表达式占位策略的 `BuiltinPluginSpec`。
fn build_calculator_plugin(_ctx: &InventoryContext) -> BuiltinPluginSpec {
    let plugin = Arc::new(CalculatorPlugin::new());
    let metadata = plugin.metadata.clone();
    let configurable: Arc<dyn Configurable> = plugin.clone();
    let plugin: Arc<dyn Plugin> = plugin;
    BuiltinPluginSpec::new(configurable, plugin, metadata)
        .with_panel_policy(calculator_panel_policy())
}

::inventory::submit! {
    PluginEntry {
        component_id: CALCULATOR_PLUGIN_ID,
        priority: 0,
        factory: build_calculator_plugin,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::mock::helpers::mock_plugin_handle_recording;
    use hare_plugin_api::{
        CandidateMatchOutcome, CandidateMatchRequest, MatchRule, RefineMode, TriggerActionBehavior,
    };

    #[tokio::test]
    async fn match_candidate_evaluates_expressions_and_rejects_plain_numbers() {
        let plugin = CalculatorPlugin::new();
        assert_eq!(plugin.metadata.trigger_keywords, vec!["=".to_string()]);
        assert!(
            matches!(
                plugin.metadata.match_rules.as_slice(),
                [MatchRule::Regex {
                    id,
                    pattern,
                    ambiguous: false,
                    min_length: 3,
                    refine: RefineMode::Required,
                    ..
                }] if id == "expr" && pattern == r"^[\d\s().+\-*/%^]+$"
            ),
            "calculator 应声明 id=expr 的 Strict Required Regex 规则，实际: {:?}",
            plugin.metadata.match_rules
        );

        let ctx = PluginContext::new("trace-calc-match");
        let matched = plugin
            .match_candidate(
                &ctx,
                &CandidateMatchRequest {
                    rule_id: "expr".to_string(),
                    raw_query: "1+2*3".to_string(),
                    is_paste: false,
                },
            )
            .await;
        match matched {
            CandidateMatchOutcome::Matched(preview) => {
                assert_eq!(preview.title, "= 7");
                assert_eq!(preview.subtitle, "1+2*3");
                assert_eq!(preview.tier_override, None);
                assert_eq!(preview.actions.len(), 2);
                assert_eq!(preview.actions[0].id, "copy_result");
                assert!(preview.actions[0].is_default);
                assert_eq!(
                    preview.actions[0].behavior,
                    TriggerActionBehavior::Direct { hide_window: true }
                );
                assert_eq!(preview.actions[1].id, "open_panel");
                assert!(!preview.actions[1].is_default);
                assert!(matches!(
                    preview.actions[1].behavior,
                    TriggerActionBehavior::EnterSession { .. }
                ));
            }
            other => panic!("1+2*3 应返回 Matched(= 7)，实际: {other:?}"),
        }

        for rejected in ["360", "-123", "(123)", "(-123)", "1+", "1/0", "10^400"] {
            let outcome = plugin
                .match_candidate(
                    &ctx,
                    &CandidateMatchRequest {
                        rule_id: "expr".to_string(),
                        raw_query: rejected.to_string(),
                        is_paste: false,
                    },
                )
                .await;
            assert_eq!(
                outcome,
                CandidateMatchOutcome::Rejected,
                "{rejected:?} 应被拒绝"
            );
        }
    }

    #[tokio::test]
    async fn calculator_direct_copy_uses_payload_raw_query_not_cached_last_result() {
        let plugin = CalculatorPlugin::new();
        let (handle, _shell, clipboard) = mock_plugin_handle_recording();
        let ctx = PluginContext::new("trace-calc-copy");
        plugin.init(&ctx, Some(handle)).await.expect("init ok");

        // 先通过面板查询缓存旧结果 "999"
        let _ = plugin
            .query(
                &ctx,
                &Query {
                    id: "q-old".to_string(),
                    raw_query: "= 999".to_string(),
                    search_term: "999".to_string(),
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("panel query ok");
        assert_eq!(plugin.last_result.read().as_deref(), Some("999"));

        // Direct 动作携带 raw_query = "2+3"：必须实时求值写入 "5"，绝不能读旧缓存 "999"
        plugin
            .execute_action(&ctx, "copy_result", json!({ "raw_query": "2+3" }))
            .await
            .expect("direct copy ok");
        assert_eq!(
            clipboard.writes.lock().as_slice(),
            &["5".to_string()],
            "Direct 复制必须使用 payload.raw_query 实时求值而非 last_result 缓存"
        );
    }

    #[tokio::test]
    async fn parser_guards_deep_nesting_unary_chains_and_power_chains_without_stack_overflow() {
        let plugin = CalculatorPlugin::new();

        // 1. 深层嵌套括号超过 MAX_PARSE_DEPTH：返回清晰错误而不栈溢出
        let deep_parens = format!("{}1{}", "(".repeat(500), ")".repeat(500));
        let paren_err = plugin
            .evaluate(&deep_parens)
            .expect_err("500 层嵌套括号应返回深度超限错误");
        assert!(
            paren_err.contains("depth"),
            "期望深度超限错误，实际: {paren_err}"
        );

        // 2. 10,000 个连续一元负号：超过长度上限返回错误；长度内的长负号链按迭代正常求值
        let huge_unary = format!("{}1", "-".repeat(10_000));
        let unary_err = plugin
            .evaluate(&huge_unary)
            .expect_err("超长负号链应触发长度限制错误");
        assert!(
            unary_err.contains("length"),
            "期望长度超限错误，实际: {unary_err}"
        );

        let even_unary = format!("{}1", "-".repeat(3_000));
        assert_eq!(
            plugin.evaluate(&even_unary).expect("迭代解析偶数负号链"),
            1.0
        );
        let odd_unary = format!("{}1", "-".repeat(3_001));
        assert_eq!(
            plugin.evaluate(&odd_unary).expect("迭代解析奇数负号链"),
            -1.0
        );

        // 3. 500 层右结合幂运算：返回深度超限错误而不栈溢出
        let deep_power = format!("{}2", "2^".repeat(500));
        let power_err = plugin
            .evaluate(&deep_power)
            .expect_err("500 层幂运算应返回深度超限错误");
        assert!(
            power_err.contains("depth"),
            "期望深度超限错误，实际: {power_err}"
        );

        // 4. 合法深度内的嵌套括号与右结合幂运算正常求值（2^3^2 == 2^(3^2) == 512）
        let valid_parens = format!(
            "{}42{}",
            "(".repeat(MAX_PARSE_DEPTH),
            ")".repeat(MAX_PARSE_DEPTH)
        );
        assert_eq!(
            plugin.evaluate(&valid_parens).expect("边界深度应通过"),
            42.0
        );
        assert_eq!(plugin.evaluate("2^3^2").expect("右结合幂运算"), 512.0);

        // 5. Plugin::query 收到恶意超深表达式返回带 error 字段的面板而非崩溃
        let ctx = PluginContext::new("trace-calc-depth");
        let resp = plugin
            .query(
                &ctx,
                &Query {
                    id: "q-deep".to_string(),
                    raw_query: format!("= {deep_parens}"),
                    search_term: deep_parens,
                    confirm: false,
                    is_paste: false,
                },
            )
            .await
            .expect("query 应返回错误面板而非 Err");
        match resp {
            QueryResponse::CustomPanel { data, actions, .. } => {
                assert!(data["result"].is_null());
                assert!(data["error"].as_str().is_some_and(|e| e.contains("depth")));
                assert!(actions.is_empty());
            }
            other => panic!("期望 CustomPanel 错误面板，实际: {other:?}"),
        }
    }
}
