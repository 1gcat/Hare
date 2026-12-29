//! 搜索视图的数据模型与纯函数。

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use gpui_kit::component::input::InputState;
use gpui_kit::{Entity, Image, ImageFormat, Subscription};
use hare_core::builtin_plugin::triggerable::cmd_run_plugin::CMD_RUN_PLUGIN_ID;
use hare_core::builtin_plugin::triggerable::file_search::{
    FILE_SEARCH_TARGET_STATUS, FILE_SEARCH_TARGET_SYNTAX, FILE_SEARCH_TARGET_WARNING,
};
use hare_core::core::config::exclusion_settings::ExclusionKind;
use hare_core::core::session_state::{InputMatch, ResultActionDto};
use hare_core::plugin_framework::CandidateExcludeOptions;
use hare_plugin_api::PanelInteraction;
use hare_plugin_api::keyword_trigger_match;
use hare_plugin_api::plugin::{ListItem, PluginTriggerRef, ResultAction};
use hare_plugin_api::services::IconRequest;
use serde_json::Value;

use crate::builtin_icons::BuiltinPluginIcon;

/// 当前会话形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 默认搜索/空查询主页。
    Search,
    /// 行内参数输入。
    InlineParam,
    /// 参数面板。
    ParamPanel,
    /// 行内插件面板（保留搜索栏）。
    PluginPanel,
    /// 沉浸式插件面板（全窗口）。
    PluginImmersive,
}

/// 候选动作的展示数据。
#[derive(Debug, Clone)]
pub struct ActionInfo {
    /// 动作 id（回传内核执行）。
    pub id: String,
    /// 已本地化的动作文案。
    pub label: String,
    /// 是否为默认动作。
    pub is_default: bool,
    /// 快捷键提示（如 Shift+Enter）。
    pub shortcut_key: String,
    /// 为 true 时表示该动作将切入插件会话，确认前不隐藏搜索窗。
    pub enters_session: bool,
    /// 为 true 时表示直执行完成后仍保持搜索窗打开。
    pub keep_window_open: bool,
}

impl From<ResultAction> for ActionInfo {
    fn from(action: ResultAction) -> Self {
        Self {
            id: action.id,
            label: action.label,
            is_default: action.is_default,
            shortcut_key: action.shortcut_key,
            enters_session: action.enters_session,
            keep_window_open: action.keep_window_open,
        }
    }
}

impl From<ResultActionDto> for ActionInfo {
    /// 从会话事件动作 DTO 构造展示动作（面板推送动作不含 `enters_session` / `keep_window_open`）。
    /// 参数：action - 后端 `ResultActionDto`。
    /// 返回：视图展示用 `ActionInfo`。
    fn from(action: ResultActionDto) -> Self {
        Self {
            id: action.id,
            label: action.label,
            is_default: action.is_default,
            shortcut_key: action.shortcut_key,
            enters_session: false,
            keep_window_open: false,
        }
    }
}

/// 文件搜索语法提示图标矢量 SVG（24×24 Lucide `sliders-horizontal` 线性风格，`currentColor` 自动适配浅/深色主题）。
pub(crate) const SYNTAX_FILTER_SVG: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="21" x2="14" y1="4" y2="4"/><line x1="10" x2="3" y1="4" y2="4"/><line x1="21" x2="12" y1="12" y2="12"/><line x1="8" x2="3" y1="12" y2="12"/><line x1="21" x2="16" y1="20" y2="20"/><line x1="12" x2="3" y1="20" y2="20"/><line x1="14" x2="14" y1="2" y2="6"/><line x1="8" x2="8" y1="10" y2="14"/><line x1="16" x2="16" y1="18" y2="22"/></svg>"#;

/// 文件搜索插件非文件行的主题自适应矢量图标类型（由搜索窗按当前 `SearchPalette` 实时着色渲染）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSearchIcon {
    /// 索引就绪 / 同步中 / 本地目录就绪等正常状态行。
    Status,
    /// 搜索语法提示行。
    Syntax,
    /// 离线、协议不兼容、管道不可信、索引未完成或语法错误等告警行。
    Warning,
}

/// 搜索列表行的图标载荷：区分静态位图与主题自适应矢量徽章。
#[derive(Clone)]
pub enum SearchItemIcon {
    /// 已解码位图图标（应用程序、文件类型、网站 favicon、第三方插件图标）。
    Raster(Arc<Image>),
    /// 内置插件主题自适应矢量徽章（智能触发条目、`cmd-run` 命令结果行，随搜索窗浅/深色与自定义强调色实时着色）。
    BuiltinPlugin(BuiltinPluginIcon),
    /// 文件搜索非文件行的主题自适应矢量图标（随搜索窗浅/深色与自定义色板实时着色，不经磁盘缓存）。
    FileSearch(FileSearchIcon),
}

impl SearchItemIcon {
    /// 判断是否为主题自适应矢量图标（由搜索窗实时着色，禁止被异步位图覆写）。
    /// 参数：无。
    /// 返回：命中内置插件图标或文件搜索语义图标时返回 `true`，位图返回 `false`。
    pub fn is_theme_adaptive(&self) -> bool {
        matches!(self, Self::BuiltinPlugin(_) | Self::FileSearch(_))
    }
}

/// 根据后端列表项的语义 `target_type` 解析对应的文件搜索内置矢量图标；非语义行返回 `None`。
/// 参数：`target_type` - 列表项的 `target_type` 字段。
/// 返回：命中文件搜索语义提示行时返回 `Some(FileSearchIcon)`，其余返回 `None`。
pub fn resolve_file_search_icon(target_type: &str) -> Option<FileSearchIcon> {
    match target_type {
        FILE_SEARCH_TARGET_STATUS => Some(FileSearchIcon::Status),
        FILE_SEARCH_TARGET_SYNTAX => Some(FileSearchIcon::Syntax),
        FILE_SEARCH_TARGET_WARNING => Some(FileSearchIcon::Warning),
        _ => None,
    }
}

/// 为内置插件的智能触发条目或 `cmd-run` 命令结果行解析主题自适应矢量图标。
///
/// 智能触发条目仅在未提供非空动态图标覆盖时映射到内置插件矢量图标（保留插件自定义覆写优先权）；
/// `cmd-run` 会话列表中的命令结果行固定映射为终端矢量图标，避免深色主题下退化为低对比位图。
/// 参数：`plugin_trigger` - 条目智能触发引用；`owner_plugin_id` - 当前列表归属插件 ID；`item_icon` - 条目原始图标请求。
/// 返回：命中内置插件语义图标返回 `Some(BuiltinPluginIcon)`，否则返回 `None`。
pub(crate) fn resolve_builtin_plugin_icon(
    plugin_trigger: Option<&PluginTriggerRef>,
    owner_plugin_id: Option<&str>,
    item_icon: &IconRequest,
) -> Option<BuiltinPluginIcon> {
    if let Some(trigger) = plugin_trigger {
        if item_icon.is_empty() {
            return BuiltinPluginIcon::from_plugin_id(&trigger.plugin_id);
        }
        return None;
    }
    if owner_plugin_id == Some(CMD_RUN_PLUGIN_ID) {
        return Some(BuiltinPluginIcon::CmdRun);
    }
    None
}

/// 一条候选结果。
#[derive(Clone)]
pub struct SearchItem {
    /// 候选 id。
    pub id: u64,
    /// 标题。
    pub title: String,
    /// 副标题（路径/URL/描述）。
    pub subtitle: String,
    /// 已解析图标（位图或主题自适应语义矢量图标）。
    pub icon: Option<SearchItemIcon>,
    /// 可执行动作。
    pub actions: Vec<ActionInfo>,
    /// 目标类型（Plugin 等）。
    pub target_type: String,
    /// 用户参数数量。
    pub user_arg_count: usize,
    /// 动态第一候选项的来源徽章文案（已本地化）；None 表示普通候选项。
    pub source_badge: Option<String>,
    /// 动态第一候选项关联的插件与规则引用；None 表示普通候选项。
    pub plugin_trigger: Option<PluginTriggerRef>,
}

impl SearchItem {
    /// 从内核候选项构造展示数据。
    /// 参数：item - 内核候选项；icon - 已解析图标（位图或语义矢量）。
    /// 返回：视图使用的候选项。
    pub fn from_list_item(item: ListItem, icon: Option<SearchItemIcon>) -> Self {
        Self {
            id: item.id,
            title: item.title,
            subtitle: item.subtitle,
            icon,
            actions: item.actions.into_iter().map(ActionInfo::from).collect(),
            target_type: item.target_type,
            user_arg_count: item.user_arg_count,
            source_badge: item.source_badge,
            plugin_trigger: item.plugin_trigger,
        }
    }

    /// 判断当前条目是否具备可执行动作（唯一权威判据：`!actions.is_empty()`）。
    ///
    /// 参数：无。
    /// 返回：至少存在一个动作时返回 `true`；空动作的只读提示/状态/告警行返回 `false`。
    pub fn is_actionable(&self) -> bool {
        !self.actions.is_empty()
    }

    /// 获取当前动作索引对应的动作信息（越界时钳位，缺失时回落默认动作）。
    /// 参数：action_index - 当前选中的动作下标。
    /// 返回：对应的动作信息；无动作时返回 None。
    pub fn selected_action(&self, action_index: usize) -> Option<&ActionInfo> {
        self.actions
            .get(action_index.min(self.actions.len().saturating_sub(1)))
            .or_else(|| self.actions.iter().find(|action| action.is_default))
    }
}

/// 返回列表中首条可执行候选项的下标；列表为空或全为只读提示行时返回 `None`。
///
/// 参数：`items` - 当前搜索结果列表。
/// 返回：首个 `is_actionable()` 条目的下标，或 `None`。
pub(super) fn first_actionable_index(items: &[SearchItem]) -> Option<usize> {
    items.iter().position(SearchItem::is_actionable)
}

/// 统计列表中可执行候选项的数量（供搜索栏右上角计数显示，排除只读提示/告警行）。
///
/// 参数：`items` - 当前搜索结果列表。
/// 返回：可执行候选项条数。
pub(super) fn actionable_result_count(items: &[SearchItem]) -> usize {
    items.iter().filter(|item| item.is_actionable()).count()
}

/// 在列表中按方向循环步进选中下一个可执行候选项，自动跳过所有无动作只读行。
///
/// 参数：`items` - 当前搜索结果列表；`current` - 当前选中下标；`forward` - `true` 向下，`false` 向上。
/// 返回：目标可执行项下标；列表为空或不存在任何可执行项时返回 `None`。
pub(super) fn step_actionable_selection(
    items: &[SearchItem],
    current: Option<usize>,
    forward: bool,
) -> Option<usize> {
    let len = items.len();
    if len == 0 {
        return None;
    }
    match current.filter(|&idx| idx < len) {
        Some(cur) => {
            for offset in 1..=len {
                let candidate = if forward {
                    (cur + offset) % len
                } else {
                    (cur + len - offset % len) % len
                };
                if items[candidate].is_actionable() {
                    return Some(candidate);
                }
            }
            None
        }
        None => {
            if forward {
                first_actionable_index(items)
            } else {
                items.iter().rposition(SearchItem::is_actionable)
            }
        }
    }
}

/// 行内参数模式状态（输入复用主搜索框）。
#[derive(Debug, Clone)]
pub struct InlineState {
    /// 目标候选 id。
    pub candidate_id: u64,
    /// 命中的触发词。
    pub trigger_keyword: String,
    /// 必需参数数量。
    pub user_arg_count: usize,
}

/// 参数面板中的一个输入字段。
pub struct ParamField {
    /// 字段标签。
    pub label: String,
    /// 字段输入状态。
    pub input: Entity<InputState>,
}

/// 参数面板状态。
pub struct ParamState {
    /// 目标候选 id。
    pub candidate_id: u64,
    /// 目标候选标题。
    pub candidate_title: String,
    /// 参数字段。
    pub fields: Vec<ParamField>,
    /// 各参数字段输入变更订阅句柄（随退出/确认释放）。
    pub _subscriptions: Vec<Subscription>,
    /// 当前聚焦字段下标。
    pub focused: usize,
    /// 是否因缺参数被拒绝提交。
    pub invalid: bool,
}

/// 插件面板的本地输入匹配模型（镜像后端 `InputMatch`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelInputMatch {
    /// 关键词触发：首词命中触发词 + 空格（与 `keyword_trigger_match` 同源）。
    Keywords(Vec<String>),
    /// 插件自决：非空输入视为仍属于当前面板，空输入退出。
    Custom,
    /// 胶囊锁入：用户确认动态第一候选进入插件会话，所有输入（含空串）均保持在当前插件内，
    /// 仅由 `Esc` / 空输入 `Backspace` / 失焦或点击胶囊退出。
    Locked {
        /// 展示在搜索栏左侧胶囊上的插件名称（已解析文案或 i18n key，渲染时经 `tr()` 本地化）。
        plugin_name: String,
    },
}

impl From<InputMatch> for PanelInputMatch {
    /// 将强类型后端 `InputMatch` 映射为视图本地输入匹配模型。
    /// 参数：input_match - 后端下发的输入匹配模型。
    /// 返回：对应的 `PanelInputMatch`。
    fn from(input_match: InputMatch) -> Self {
        match input_match {
            InputMatch::Keywords { trigger_keywords } => Self::Keywords(trigger_keywords),
            InputMatch::Custom => Self::Custom,
            InputMatch::Locked { plugin_name } => Self::Locked { plugin_name },
        }
    }
}

impl PanelInputMatch {
    /// 判断当前输入是否仍归属该插件面板。
    /// 参数：raw_query - 搜索框原始输入文本。
    /// 返回：仍归属本面板时返回 true。
    pub fn matches(&self, raw_query: &str) -> bool {
        match self {
            Self::Keywords(keywords) => keyword_trigger_match(keywords, raw_query).is_some(),
            Self::Custom => !raw_query.trim().is_empty(),
            Self::Locked { .. } => true,
        }
    }
}

/// 插件面板容器状态。
#[derive(Clone)]
pub struct PanelState {
    /// 规范化后的面板类型。
    pub panel_type: String,
    /// 面板自由数据。
    pub data: Value,
    /// 面板动作。
    pub actions: Vec<ActionInfo>,
    /// 面板所属插件 id。
    pub plugin_id: Option<String>,
}

/// 隐藏方式选择面板状态。
pub struct ExcludeState {
    /// 目标候选 id。
    pub candidate_id: u64,
    /// 目标候选标题。
    pub title: String,
    /// 后端推导的可用隐藏方式取值。
    pub options: CandidateExcludeOptions,
    /// 当前选中的隐藏方式。
    pub kind: ExclusionKind,
    /// 关键字输入框（Contains 方式使用）。
    pub keyword: Entity<InputState>,
}

/// 一次查询的完整结果。
pub struct QueryOutcome {
    /// 会话代际。
    pub generation: u64,
    /// 候选缓存世代。
    pub candidate_generation: u64,
    /// 会话形态。
    pub mode: Mode,
    /// 列表结果。
    pub results: Vec<SearchItem>,
    /// 行内参数状态。
    pub inline: Option<InlineState>,
    /// 插件面板状态。
    pub panel: Option<PanelState>,
    /// 尚未解析、需要后台补图的候选（首屏 `max_visible_results + 4` 范围内）。
    pub pending_icons: Vec<(u64, IconRequest)>,
    /// 超出首屏预留边距的延迟补图候选（仅在滚动进入视口后按需拉取与解码）。
    pub deferred_icons: Vec<(u64, IconRequest)>,
    /// 行内列表/空响应的归属插件 id（None 表示宿主默认搜索或非列表响应）。
    pub owner_plugin_id: Option<String>,
    /// 行内列表/空响应对应插件的交互策略（仅 owner_plugin_id 为 Some 时存在）。
    pub list_interaction: Option<PanelInteraction>,
    /// 行内列表/空响应对应插件的本地输入匹配模型（仅 owner_plugin_id 为 Some 时存在）。
    pub list_input_match: Option<PanelInputMatch>,
    /// 当前列表归属插件是否要求在快捷键配置变更后立即重查刷新。
    pub refresh_on_hotkey_change: bool,
}

/// 可选的隐藏方式；无文件夹目标时不提供目录方式。
/// 参数：options - 后端推导的取值。
/// 返回：按展示顺序排列的方式列表。
pub fn available_exclude_kinds(options: &CandidateExcludeOptions) -> Vec<ExclusionKind> {
    if options.folder.is_none() {
        vec![ExclusionKind::Exact, ExclusionKind::Contains]
    } else {
        vec![
            ExclusionKind::Exact,
            ExclusionKind::PathPrefix,
            ExclusionKind::Contains,
        ]
    }
}

/// 行内参数解析：空格分隔，`\ ` 表示字面空格，`\\` 表示反斜杠。
/// 参数：input - 用户输入。
/// 返回：参数列表。
pub fn parse_inline_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.peek().copied() {
                Some(' ') => {
                    current.push(' ');
                    chars.next();
                }
                Some('\\') => {
                    current.push('\\');
                    chars.next();
                }
                _ => current.push('\\'),
            },
            ' ' => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// 把 data URL 解成 GPUI 图像。
/// 参数：data_url - 图标 data URL。
/// 返回：可渲染图像；格式不支持或解码失败时 None。
pub fn decode_icon(data_url: &str) -> Option<Arc<Image>> {
    let (meta, payload) = data_url.split_once(',')?;
    if !meta.contains("base64") {
        return None;
    }
    let bytes = BASE64.decode(payload).ok()?;
    let format = if meta.contains("svg") {
        ImageFormat::Svg
    } else if meta.contains("jpeg") || meta.contains("jpg") {
        ImageFormat::Jpeg
    } else if meta.contains("webp") {
        ImageFormat::Webp
    } else if meta.contains("gif") {
        ImageFormat::Gif
    } else if meta.contains("bmp") {
        ImageFormat::Bmp
    } else if meta.contains("ico") || meta.contains("x-icon") {
        ImageFormat::Ico
    } else {
        ImageFormat::Png
    };
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

/// 根据原始图像字节魔数直接构建 GPUI 图像，避免大图在 UI 线程做 base64 往返编解码。
/// 参数：bytes - 图像文件原始字节。
/// 返回：可渲染图像；空字节或无法识别格式时 None。
pub fn decode_image_bytes(bytes: Vec<u8>) -> Option<Arc<Image>> {
    if bytes.is_empty() {
        return None;
    }
    let format = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ImageFormat::Png
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        ImageFormat::Jpeg
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        ImageFormat::Webp
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ImageFormat::Gif
    } else if bytes.starts_with(b"BM") {
        ImageFormat::Bmp
    } else if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
        ImageFormat::Ico
    } else {
        let head_len = bytes.len().min(512);
        let head = String::from_utf8_lossy(&bytes[..head_len]);
        let prefix = head.trim_start_matches('\u{feff}').trim_start();
        if prefix.starts_with("<svg") || (prefix.starts_with("<?xml") && prefix.contains("<svg")) {
            ImageFormat::Svg
        } else {
            return None;
        }
    };
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

#[cfg(test)]
mod tests {
    use super::{
        ActionInfo, FileSearchIcon, PanelInputMatch, SYNTAX_FILTER_SVG, SearchItem, SearchItemIcon,
        actionable_result_count, decode_image_bytes, first_actionable_index,
        resolve_builtin_plugin_icon, resolve_file_search_icon, step_actionable_selection,
    };
    use crate::builtin_icons::{BuiltinPluginIcon, FILE_SEARCH_SVG};
    use gpui_kit::ImageFormat;
    use hare_core::builtin_plugin::detector::path_detect::PATH_DETECT_PLUGIN_ID;
    use hare_core::builtin_plugin::detector::url_detect::URL_DETECT_PLUGIN_ID;
    use hare_core::builtin_plugin::triggerable::calculator_plugin::CALCULATOR_PLUGIN_ID;
    use hare_core::builtin_plugin::triggerable::cmd_run_plugin::CMD_RUN_PLUGIN_ID;
    use hare_core::builtin_plugin::triggerable::file_search::{
        FILE_SEARCH_TARGET_STATUS, FILE_SEARCH_TARGET_SYNTAX, FILE_SEARCH_TARGET_WARNING,
    };
    use hare_core::builtin_plugin::triggerable::translator::TRANSLATOR_PLUGIN_ID;
    use hare_core::core::session_state::InputMatch;
    use hare_plugin_api::plugin::PluginTriggerRef;
    use hare_plugin_api::services::IconRequest;

    #[test]
    fn resolve_file_search_icon_maps_semantic_targets_and_keeps_svgs_theme_adaptive() {
        assert_eq!(
            resolve_file_search_icon(FILE_SEARCH_TARGET_STATUS),
            Some(FileSearchIcon::Status)
        );
        assert_eq!(
            resolve_file_search_icon(FILE_SEARCH_TARGET_SYNTAX),
            Some(FileSearchIcon::Syntax)
        );
        assert_eq!(
            resolve_file_search_icon(FILE_SEARCH_TARGET_WARNING),
            Some(FileSearchIcon::Warning)
        );
        assert_eq!(resolve_file_search_icon("File"), None);
        assert_eq!(resolve_file_search_icon("Plugin"), None);

        // 内置矢量图标必须使用 currentColor 描边，确保 GPUI 按浅/深色主题动态染色。
        let file_search_svg = std::str::from_utf8(FILE_SEARCH_SVG).expect("utf8 svg");
        let syntax_svg = std::str::from_utf8(SYNTAX_FILTER_SVG).expect("utf8 svg");
        assert!(file_search_svg.contains("currentColor"));
        assert!(syntax_svg.contains("currentColor"));
        assert!(!file_search_svg.contains("#000"));
        assert!(!syntax_svg.contains("#000"));
    }

    #[test]
    fn resolve_builtin_plugin_icon_handles_smart_triggers_overrides_and_cmd_run() {
        let empty = IconRequest::Data(String::new());
        for (plugin_id, expected) in [
            (CALCULATOR_PLUGIN_ID, BuiltinPluginIcon::Calculator),
            (TRANSLATOR_PLUGIN_ID, BuiltinPluginIcon::Translator),
            (URL_DETECT_PLUGIN_ID, BuiltinPluginIcon::UrlDetect),
            (PATH_DETECT_PLUGIN_ID, BuiltinPluginIcon::PathDetect),
        ] {
            let trigger = PluginTriggerRef {
                plugin_id: plugin_id.to_string(),
                rule_id: "rule".to_string(),
            };
            assert_eq!(
                resolve_builtin_plugin_icon(Some(&trigger), None, &empty),
                Some(expected)
            );
            // 显式动态图标覆盖优先于默认内置矢量图标。
            let explicit = IconRequest::Url("https://example.com".to_string());
            assert_eq!(
                resolve_builtin_plugin_icon(Some(&trigger), None, &explicit),
                None
            );
        }

        // 第三方智能触发插件不走内置矢量映射。
        let third_party = PluginTriggerRef {
            plugin_id: "com.example.smart".to_string(),
            rule_id: "r1".to_string(),
        };
        assert_eq!(
            resolve_builtin_plugin_icon(Some(&third_party), None, &empty),
            None
        );

        // cmd-run 行内命令结果行使用主题自适应终端图标，普通搜索行不命中。
        assert_eq!(
            resolve_builtin_plugin_icon(
                None,
                Some(CMD_RUN_PLUGIN_ID),
                &IconRequest::Path("terminal.png".to_string()),
            ),
            Some(BuiltinPluginIcon::CmdRun)
        );
        assert_eq!(resolve_builtin_plugin_icon(None, None, &empty), None);

        assert!(SearchItemIcon::BuiltinPlugin(BuiltinPluginIcon::Calculator).is_theme_adaptive());
        assert!(SearchItemIcon::FileSearch(FileSearchIcon::Status).is_theme_adaptive());
    }

    #[test]
    fn decode_image_bytes_detects_formats_and_rejects_invalid_bytes() {
        let png = decode_image_bytes(b"\x89PNG\r\n\x1a\nrest".to_vec()).expect("png");
        assert_eq!(png.format(), ImageFormat::Png);

        let jpeg = decode_image_bytes(vec![0xFF, 0xD8, 0xFF, 0xE0]).expect("jpeg");
        assert_eq!(jpeg.format(), ImageFormat::Jpeg);

        let webp = decode_image_bytes(b"RIFF\x00\x00\x00\x00WEBPdata".to_vec()).expect("webp");
        assert_eq!(webp.format(), ImageFormat::Webp);

        let gif = decode_image_bytes(b"GIF89a\x01\x00".to_vec()).expect("gif");
        assert_eq!(gif.format(), ImageFormat::Gif);

        let bmp = decode_image_bytes(b"BM\x00\x00".to_vec()).expect("bmp");
        assert_eq!(bmp.format(), ImageFormat::Bmp);

        let ico = decode_image_bytes(vec![0x00, 0x00, 0x01, 0x00, 0x01, 0x00]).expect("ico");
        assert_eq!(ico.format(), ImageFormat::Ico);

        let svg = decode_image_bytes(b"  <svg xmlns='http://www.w3.org/2000/svg'></svg>".to_vec())
            .expect("svg");
        assert_eq!(svg.format(), ImageFormat::Svg);

        assert!(decode_image_bytes(Vec::new()).is_none());
        assert!(decode_image_bytes(b"not an image".to_vec()).is_none());
    }

    #[test]
    fn panel_input_match_maps_and_evaluates_keywords_and_custom() {
        let kw = PanelInputMatch::from(InputMatch::Keywords {
            trigger_keywords: vec!["fy".to_string(), "tr".to_string()],
        });
        assert!(kw.matches("fy "));
        assert!(kw.matches("FY hello world"));
        assert!(kw.matches("tr test"));
        assert!(!kw.matches("fy"));
        assert!(!kw.matches("fyhello"));
        assert!(!kw.matches(""));

        let custom = PanelInputMatch::from(InputMatch::Custom);
        assert!(custom.matches("1+1"));
        assert!(!custom.matches("   "));
    }

    #[test]
    fn panel_input_match_maps_locked_and_stays_sticky() {
        let locked = PanelInputMatch::from(InputMatch::Locked {
            plugin_name: "plugin.translator.name".to_string(),
        });
        assert_eq!(
            locked,
            PanelInputMatch::Locked {
                plugin_name: "plugin.translator.name".to_string(),
            }
        );
        assert!(locked.matches(""));
        assert!(locked.matches("hello"));
    }

    #[test]
    fn actionable_selection_helpers_skip_readonly_rows_and_count_only_executable() {
        let make_item = |id: u64, actionable: bool| SearchItem {
            id,
            title: format!("item-{id}"),
            subtitle: String::new(),
            icon: None,
            actions: if actionable {
                vec![ActionInfo {
                    id: "open".to_string(),
                    label: "打开".to_string(),
                    is_default: true,
                    shortcut_key: "Enter".to_string(),
                    enters_session: false,
                    keep_window_open: false,
                }]
            } else {
                Vec::new()
            },
            target_type: "File".to_string(),
            user_arg_count: 0,
            source_badge: None,
            plugin_trigger: None,
        };

        // 1. 全只读列表：无默认选中、可执行计数为 0、上下步进恒为 None。
        let readonly_only = vec![make_item(1, false), make_item(2, false)];
        assert_eq!(first_actionable_index(&readonly_only), None);
        assert_eq!(actionable_result_count(&readonly_only), 0);
        assert_eq!(step_actionable_selection(&readonly_only, None, true), None);
        assert_eq!(step_actionable_selection(&readonly_only, None, false), None);

        // 2. 真实结果 + 末尾只读告警行：跳过末尾告警并准确统计可执行条数。
        let trailing_warning = vec![make_item(1, true), make_item(2, true), make_item(3, false)];
        assert_eq!(first_actionable_index(&trailing_warning), Some(0));
        assert_eq!(actionable_result_count(&trailing_warning), 2);
        assert_eq!(
            step_actionable_selection(&trailing_warning, Some(0), true),
            Some(1)
        );
        assert_eq!(
            step_actionable_selection(&trailing_warning, Some(1), true),
            Some(0)
        );
        assert_eq!(
            step_actionable_selection(&trailing_warning, Some(0), false),
            Some(1)
        );

        // 3. 首中尾穿插只读行：首选中定位首条可执行项，循环双向跳过所有只读行。
        let interspersed = vec![
            make_item(1, false),
            make_item(2, true),
            make_item(3, false),
            make_item(4, true),
            make_item(5, false),
        ];
        assert_eq!(first_actionable_index(&interspersed), Some(1));
        assert_eq!(actionable_result_count(&interspersed), 2);
        assert_eq!(
            step_actionable_selection(&interspersed, Some(1), true),
            Some(3)
        );
        assert_eq!(
            step_actionable_selection(&interspersed, Some(3), true),
            Some(1)
        );
        assert_eq!(
            step_actionable_selection(&interspersed, Some(1), false),
            Some(3)
        );
        assert_eq!(
            step_actionable_selection(&interspersed, None, false),
            Some(3)
        );

        // 4. 仅单条可执行项夹在只读行之间：双向步进稳定停留在唯一可执行项。
        let single_actionable = vec![make_item(1, false), make_item(2, true), make_item(3, false)];
        assert_eq!(
            step_actionable_selection(&single_actionable, Some(1), true),
            Some(1)
        );
        assert_eq!(
            step_actionable_selection(&single_actionable, Some(1), false),
            Some(1)
        );
    }
}
