use crate::core::config::appearance_settings::{
    AppearanceSettings, APPEARANCE_CONFIG_ID, BG_OPACITY_RANGE, BG_SIZE_OPTIONS,
    DEFAULT_ACCENT_COLOR, DEFAULT_BG_OPACITY, DEFAULT_BG_PRIMARY, DEFAULT_BG_SECONDARY,
    DEFAULT_BG_SIZE, DEFAULT_BORDER_COLOR, DEFAULT_DARK_ACCENT_COLOR, DEFAULT_DARK_BG_PRIMARY,
    DEFAULT_DARK_BG_SECONDARY, DEFAULT_DARK_BORDER_COLOR, DEFAULT_DARK_HOVER_COLOR,
    DEFAULT_DARK_TEXT_PRIMARY, DEFAULT_DARK_TEXT_SECONDARY, DEFAULT_FOOTER_FONT_RATIO,
    DEFAULT_FOOTER_HEIGHT, DEFAULT_HOVER_COLOR, DEFAULT_MAX_VISIBLE_RESULTS,
    DEFAULT_RESULT_ITEM_FONT_RATIO, DEFAULT_RESULT_ITEM_HEIGHT, DEFAULT_RESULT_ITEM_ICON_RATIO,
    DEFAULT_RESULT_ITEM_SUBTITLE_FONT_RATIO, DEFAULT_SEARCH_BAR_FONT_RATIO,
    DEFAULT_SEARCH_BAR_HEIGHT, DEFAULT_SEARCH_BAR_PLACEHOLDER, DEFAULT_SHOW_SUBTITLE,
    DEFAULT_TEXT_PRIMARY, DEFAULT_TEXT_SECONDARY, DEFAULT_THEME, DEFAULT_VERTICAL_POSITION_RATIO,
    DEFAULT_WINDOW_CORNER_RADIUS, DEFAULT_WINDOW_WIDTH, FOOTER_FONT_RATIO_RANGE,
    FOOTER_HEIGHT_RANGE, MAX_VISIBLE_RESULTS_RANGE, RESULT_ITEM_FONT_RATIO_RANGE,
    RESULT_ITEM_HEIGHT_RANGE, RESULT_ITEM_ICON_RATIO_RANGE, RESULT_ITEM_SUBTITLE_FONT_RATIO_RANGE,
    SEARCH_BAR_FONT_RATIO_RANGE, SEARCH_BAR_HEIGHT_RANGE, THEME_OPTIONS,
    VERTICAL_POSITION_RATIO_RANGE, WINDOW_CORNER_RADIUS_RANGE, WINDOW_WIDTH_RANGE,
};
use crate::core::config::setting_builders::SchemaBuilder;
use crate::plugin_framework::builtin_registry::{ConfigEntry, InventoryContext};
use crate::runtime;
use crate::sdk::HostApi;
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigActionDef, ConfigError, Configurable, SettingDefinition,
};
use parking_lot::RwLock;
use std::sync::Arc;
use tracing::{info, warn};

// ============ 配置组件 ============

/// 外观配置组件。
/// 管理主题（浅色/深色/跟随系统）、语言偏好、搜索栏/结果栏/底栏尺寸与字体、窗口参数、配色方案。
pub struct AppearanceConfigComponent {
    core: ComponentCore,
    /// 宿主能力节点，用于 `list_fonts` 动作经平台层枚举系统字体。
    host_api: Arc<HostApi>,
    settings: RwLock<AppearanceSettings>,
}

impl AppearanceConfigComponent {
    /// 创建外观配置组件。
    /// 参数：`host_api` - 宿主执行节点（供只读查询系统字体清单）。
    /// 返回：初始化后的 `AppearanceConfigComponent`。
    pub fn new(host_api: Arc<HostApi>) -> Self {
        Self {
            core: ComponentCore::new(
                APPEARANCE_CONFIG_ID.to_string(),
                t_key!("appearance-config", "name").to_string(),
                t_key!("appearance-config", "description").to_string(),
                ComponentType::Core,
                0,
            ),
            host_api,
            settings: RwLock::new(AppearanceSettings::default()),
        }
    }
}

#[async_trait]
impl Configurable for AppearanceConfigComponent {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            // ---- 主题 & 语言 ----
            SchemaBuilder::select(
                "theme",
                t_key!("appearance-config", "fields.theme.label"),
                t_key!("appearance-config", "fields.theme.desc"),
            )
            .group(t_key!("appearance-config", "groups.theme"))
            .order(0)
            // 主题选项标签由 i18n 控制（跟随系统/浅色/深色），不直接显示原始枚举值
            .options_with_labels(&[
                (
                    "system",
                    t_key!("appearance-config", "options.theme.system"),
                ),
                ("light", t_key!("appearance-config", "options.theme.light")),
                ("dark", t_key!("appearance-config", "options.theme.dark")),
            ])
            .default(DEFAULT_THEME)
            .build(),
            // ---- 搜索栏 ----
            SchemaBuilder::number(
                "search_bar_height",
                t_key!("appearance-config", "fields.search_bar_height.label"),
                t_key!("appearance-config", "fields.search_bar_height.desc"),
            )
            .note(t_key!("appearance-config", "fields.search_bar_height.note"))
            .group(t_key!("appearance-config", "groups.searchBar"))
            .order(10)
            .default(DEFAULT_SEARCH_BAR_HEIGHT)
            .min(SEARCH_BAR_HEIGHT_RANGE.0)
            .max(SEARCH_BAR_HEIGHT_RANGE.1)
            .step(1.0)
            .build(),
            SchemaBuilder::number(
                "search_bar_font_ratio",
                t_key!("appearance-config", "fields.search_bar_font_ratio.label"),
                t_key!("appearance-config", "fields.search_bar_font_ratio.desc"),
            )
            .group(t_key!("appearance-config", "groups.searchBar"))
            .order(11)
            .default(DEFAULT_SEARCH_BAR_FONT_RATIO)
            .min(SEARCH_BAR_FONT_RATIO_RANGE.0)
            .max(SEARCH_BAR_FONT_RATIO_RANGE.1)
            .step(0.01)
            .build(),
            SchemaBuilder::font(
                "search_bar_font_family",
                t_key!("appearance-config", "fields.search_bar_font_family.label"),
                t_key!("appearance-config", "fields.search_bar_font_family.desc"),
            )
            .note(t_key!(
                "appearance-config",
                "fields.search_bar_font_family.note"
            ))
            .group(t_key!("appearance-config", "groups.searchBar"))
            .order(12)
            .default("")
            .build(),
            SchemaBuilder::text(
                "search_bar_placeholder",
                t_key!("appearance-config", "fields.search_bar_placeholder.label"),
                t_key!("appearance-config", "fields.search_bar_placeholder.desc"),
            )
            .note(t_key!(
                "appearance-config",
                "fields.search_bar_placeholder.note"
            ))
            .group(t_key!("appearance-config", "groups.searchBar"))
            .order(13)
            .default(DEFAULT_SEARCH_BAR_PLACEHOLDER)
            .build(),
            // ---- 结果栏 ----
            SchemaBuilder::number(
                "result_item_height",
                t_key!("appearance-config", "fields.result_item_height.label"),
                t_key!("appearance-config", "fields.result_item_height.desc"),
            )
            .note(t_key!(
                "appearance-config",
                "fields.result_item_height.note"
            ))
            .group(t_key!("appearance-config", "groups.resultList"))
            .order(20)
            .default(DEFAULT_RESULT_ITEM_HEIGHT)
            .min(RESULT_ITEM_HEIGHT_RANGE.0)
            .max(RESULT_ITEM_HEIGHT_RANGE.1)
            .step(1.0)
            .build(),
            SchemaBuilder::number(
                "result_item_font_ratio",
                t_key!("appearance-config", "fields.result_item_font_ratio.label"),
                t_key!("appearance-config", "fields.result_item_font_ratio.desc"),
            )
            .note(t_key!(
                "appearance-config",
                "fields.result_item_font_ratio.note"
            ))
            .group(t_key!("appearance-config", "groups.resultList"))
            .order(21)
            .default(DEFAULT_RESULT_ITEM_FONT_RATIO)
            .min(RESULT_ITEM_FONT_RATIO_RANGE.0)
            .max(RESULT_ITEM_FONT_RATIO_RANGE.1)
            .step(0.01)
            .build(),
            SchemaBuilder::number(
                "result_item_subtitle_font_ratio",
                t_key!(
                    "appearance-config",
                    "fields.result_item_subtitle_font_ratio.label"
                ),
                t_key!(
                    "appearance-config",
                    "fields.result_item_subtitle_font_ratio.desc"
                ),
            )
            .note(t_key!(
                "appearance-config",
                "fields.result_item_subtitle_font_ratio.note"
            ))
            .group(t_key!("appearance-config", "groups.resultList"))
            .order(22)
            .default(DEFAULT_RESULT_ITEM_SUBTITLE_FONT_RATIO)
            .min(RESULT_ITEM_SUBTITLE_FONT_RATIO_RANGE.0)
            .max(RESULT_ITEM_SUBTITLE_FONT_RATIO_RANGE.1)
            .step(0.01)
            .build(),
            SchemaBuilder::number(
                "result_item_icon_ratio",
                t_key!("appearance-config", "fields.result_item_icon_ratio.label"),
                t_key!("appearance-config", "fields.result_item_icon_ratio.desc"),
            )
            .note(t_key!(
                "appearance-config",
                "fields.result_item_icon_ratio.note"
            ))
            .group(t_key!("appearance-config", "groups.resultList"))
            .order(23)
            .default(DEFAULT_RESULT_ITEM_ICON_RATIO)
            .min(RESULT_ITEM_ICON_RATIO_RANGE.0)
            .max(RESULT_ITEM_ICON_RATIO_RANGE.1)
            .step(0.01)
            .build(),
            SchemaBuilder::font(
                "result_item_font_family",
                t_key!("appearance-config", "fields.result_item_font_family.label"),
                t_key!("appearance-config", "fields.result_item_font_family.desc"),
            )
            .note(t_key!(
                "appearance-config",
                "fields.result_item_font_family.note"
            ))
            .group(t_key!("appearance-config", "groups.resultList"))
            .order(24)
            .default("")
            .build(),
            SchemaBuilder::number(
                "max_visible_results",
                t_key!("appearance-config", "fields.max_visible_results.label"),
                t_key!("appearance-config", "fields.max_visible_results.desc"),
            )
            .group(t_key!("appearance-config", "groups.resultList"))
            .order(25)
            .default(DEFAULT_MAX_VISIBLE_RESULTS)
            .min(MAX_VISIBLE_RESULTS_RANGE.0)
            .max(MAX_VISIBLE_RESULTS_RANGE.1)
            .step(1.0)
            .build(),
            SchemaBuilder::boolean(
                "show_subtitle",
                t_key!("appearance-config", "fields.show_subtitle.label"),
                t_key!("appearance-config", "fields.show_subtitle.desc"),
            )
            .note(t_key!("appearance-config", "fields.show_subtitle.note"))
            .group(t_key!("appearance-config", "groups.resultList"))
            .order(27)
            .default(DEFAULT_SHOW_SUBTITLE)
            .build(),
            // ---- 底栏 ----
            SchemaBuilder::number(
                "footer_height",
                t_key!("appearance-config", "fields.footer_height.label"),
                t_key!("appearance-config", "fields.footer_height.desc"),
            )
            .note(t_key!("appearance-config", "fields.footer_height.note"))
            .group(t_key!("appearance-config", "groups.footer"))
            .order(30)
            .default(DEFAULT_FOOTER_HEIGHT)
            .min(FOOTER_HEIGHT_RANGE.0)
            .max(FOOTER_HEIGHT_RANGE.1)
            .step(1.0)
            .build(),
            SchemaBuilder::number(
                "footer_font_ratio",
                t_key!("appearance-config", "fields.footer_font_ratio.label"),
                t_key!("appearance-config", "fields.footer_font_ratio.desc"),
            )
            .note(t_key!("appearance-config", "fields.footer_font_ratio.note"))
            .group(t_key!("appearance-config", "groups.footer"))
            .order(31)
            .default(DEFAULT_FOOTER_FONT_RATIO)
            .min(FOOTER_FONT_RATIO_RANGE.0)
            .max(FOOTER_FONT_RATIO_RANGE.1)
            .step(0.01)
            .build(),
            SchemaBuilder::font(
                "footer_font_family",
                t_key!("appearance-config", "fields.footer_font_family.label"),
                t_key!("appearance-config", "fields.footer_font_family.desc"),
            )
            .note(t_key!(
                "appearance-config",
                "fields.footer_font_family.note"
            ))
            .group(t_key!("appearance-config", "groups.footer"))
            .order(32)
            .default("")
            .build(),
            // ---- 窗口 ----
            SchemaBuilder::number(
                "window_width",
                t_key!("appearance-config", "fields.window_width.label"),
                t_key!("appearance-config", "fields.window_width.desc"),
            )
            .note(t_key!("appearance-config", "fields.window_width.note"))
            .group(t_key!("appearance-config", "groups.window"))
            .order(40)
            .default(DEFAULT_WINDOW_WIDTH)
            .min(WINDOW_WIDTH_RANGE.0)
            .max(WINDOW_WIDTH_RANGE.1)
            .step(10.0)
            .build(),
            SchemaBuilder::number(
                "window_corner_radius",
                t_key!("appearance-config", "fields.window_corner_radius.label"),
                t_key!("appearance-config", "fields.window_corner_radius.desc"),
            )
            .group(t_key!("appearance-config", "groups.window"))
            .order(41)
            .default(DEFAULT_WINDOW_CORNER_RADIUS)
            .min(WINDOW_CORNER_RADIUS_RANGE.0)
            .max(WINDOW_CORNER_RADIUS_RANGE.1)
            .step(1.0)
            .build(),
            SchemaBuilder::number(
                "vertical_position_ratio",
                t_key!("appearance-config", "fields.vertical_position_ratio.label"),
                t_key!("appearance-config", "fields.vertical_position_ratio.desc"),
            )
            .note(t_key!(
                "appearance-config",
                "fields.vertical_position_ratio.note"
            ))
            .group(t_key!("appearance-config", "groups.window"))
            .order(42)
            .default(DEFAULT_VERTICAL_POSITION_RATIO)
            .min(VERTICAL_POSITION_RATIO_RANGE.0)
            .max(VERTICAL_POSITION_RATIO_RANGE.1)
            .step(0.01)
            .build(),
            // ---- 浅色配色 ----
            SchemaBuilder::color(
                "bg_primary",
                t_key!("appearance-config", "fields.bg_primary.label"),
                t_key!("appearance-config", "fields.bg_primary.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsLight"))
            .order(50)
            .default(DEFAULT_BG_PRIMARY)
            .build(),
            SchemaBuilder::color(
                "bg_secondary",
                t_key!("appearance-config", "fields.bg_secondary.label"),
                t_key!("appearance-config", "fields.bg_secondary.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsLight"))
            .order(51)
            .default(DEFAULT_BG_SECONDARY)
            .build(),
            SchemaBuilder::color(
                "text_primary",
                t_key!("appearance-config", "fields.text_primary.label"),
                t_key!("appearance-config", "fields.text_primary.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsLight"))
            .order(52)
            .default(DEFAULT_TEXT_PRIMARY)
            .build(),
            SchemaBuilder::color(
                "text_secondary",
                t_key!("appearance-config", "fields.text_secondary.label"),
                t_key!("appearance-config", "fields.text_secondary.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsLight"))
            .order(53)
            .default(DEFAULT_TEXT_SECONDARY)
            .build(),
            SchemaBuilder::color(
                "border_color",
                t_key!("appearance-config", "fields.border_color.label"),
                t_key!("appearance-config", "fields.border_color.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsLight"))
            .order(54)
            .default(DEFAULT_BORDER_COLOR)
            .build(),
            SchemaBuilder::color(
                "accent_color",
                t_key!("appearance-config", "fields.accent_color.label"),
                t_key!("appearance-config", "fields.accent_color.desc"),
            )
            .note(t_key!("appearance-config", "fields.accent_color.note"))
            .group(t_key!("appearance-config", "groups.colorsLight"))
            .order(55)
            .default(DEFAULT_ACCENT_COLOR)
            .build(),
            SchemaBuilder::color(
                "hover_color",
                t_key!("appearance-config", "fields.hover_color.label"),
                t_key!("appearance-config", "fields.hover_color.desc"),
            )
            .note(t_key!("appearance-config", "fields.hover_color.note"))
            .group(t_key!("appearance-config", "groups.colorsLight"))
            .order(56)
            .default(DEFAULT_HOVER_COLOR)
            .build(),
            // ---- 深色配色 ----
            SchemaBuilder::color(
                "dark_bg_primary",
                t_key!("appearance-config", "fields.dark_bg_primary.label"),
                t_key!("appearance-config", "fields.dark_bg_primary.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsDark"))
            .order(60)
            .default(DEFAULT_DARK_BG_PRIMARY)
            .build(),
            SchemaBuilder::color(
                "dark_bg_secondary",
                t_key!("appearance-config", "fields.dark_bg_secondary.label"),
                t_key!("appearance-config", "fields.dark_bg_secondary.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsDark"))
            .order(61)
            .default(DEFAULT_DARK_BG_SECONDARY)
            .build(),
            SchemaBuilder::color(
                "dark_text_primary",
                t_key!("appearance-config", "fields.dark_text_primary.label"),
                t_key!("appearance-config", "fields.dark_text_primary.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsDark"))
            .order(62)
            .default(DEFAULT_DARK_TEXT_PRIMARY)
            .build(),
            SchemaBuilder::color(
                "dark_text_secondary",
                t_key!("appearance-config", "fields.dark_text_secondary.label"),
                t_key!("appearance-config", "fields.dark_text_secondary.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsDark"))
            .order(63)
            .default(DEFAULT_DARK_TEXT_SECONDARY)
            .build(),
            SchemaBuilder::color(
                "dark_border_color",
                t_key!("appearance-config", "fields.dark_border_color.label"),
                t_key!("appearance-config", "fields.dark_border_color.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsDark"))
            .order(64)
            .default(DEFAULT_DARK_BORDER_COLOR)
            .build(),
            SchemaBuilder::color(
                "dark_accent_color",
                t_key!("appearance-config", "fields.dark_accent_color.label"),
                t_key!("appearance-config", "fields.dark_accent_color.desc"),
            )
            .note(t_key!("appearance-config", "fields.dark_accent_color.note"))
            .group(t_key!("appearance-config", "groups.colorsDark"))
            .order(65)
            .default(DEFAULT_DARK_ACCENT_COLOR)
            .build(),
            SchemaBuilder::color(
                "dark_hover_color",
                t_key!("appearance-config", "fields.dark_hover_color.label"),
                t_key!("appearance-config", "fields.dark_hover_color.desc"),
            )
            .group(t_key!("appearance-config", "groups.colorsDark"))
            .order(66)
            .default(DEFAULT_DARK_HOVER_COLOR)
            .build(),
            // ---- 背景图片 ----
            SchemaBuilder::image(
                "bg_image",
                t_key!("appearance-config", "fields.bg_image.label"),
                t_key!("appearance-config", "fields.bg_image.desc"),
            )
            .note(t_key!("appearance-config", "fields.bg_image.note"))
            .group(t_key!("appearance-config", "groups.background"))
            .order(70)
            .default("")
            .max_image_size(20 * 1024 * 1024) // 限制最大图片大小为 20MB
            .build(),
            SchemaBuilder::image(
                "bg_image_dark",
                t_key!("appearance-config", "fields.bg_image_dark.label"),
                t_key!("appearance-config", "fields.bg_image_dark.desc"),
            )
            .group(t_key!("appearance-config", "groups.background"))
            .order(71)
            .default("")
            .max_image_size(20 * 1024 * 1024) // 限制最大图片大小为 20MB
            .build(),
            SchemaBuilder::select(
                "bg_size",
                t_key!("appearance-config", "fields.bg_size.label"),
                t_key!("appearance-config", "fields.bg_size.desc"),
            )
            .note(t_key!("appearance-config", "fields.bg_size.note"))
            .group(t_key!("appearance-config", "groups.background"))
            .order(72)
            .options_with_labels(&[
                (
                    "cover",
                    t_key!("appearance-config", "options.bg_size.cover"),
                ),
                (
                    "contain",
                    t_key!("appearance-config", "options.bg_size.contain"),
                ),
                ("auto", t_key!("appearance-config", "options.bg_size.auto")),
            ])
            .default(DEFAULT_BG_SIZE)
            .build(),
            SchemaBuilder::number(
                "bg_opacity",
                t_key!("appearance-config", "fields.bg_opacity.label"),
                t_key!("appearance-config", "fields.bg_opacity.desc"),
            )
            .group(t_key!("appearance-config", "groups.background"))
            .order(73)
            .default(DEFAULT_BG_OPACITY)
            .min(BG_OPACITY_RANGE.0)
            .max(BG_OPACITY_RANGE.1)
            .step(0.01)
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(self.settings.read().clone()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: AppearanceSettings = serde_json::from_value(settings).unwrap_or_else(|e| {
            warn!(
                "failed to parse settings for {}, using defaults: {e}",
                self.component_id()
            );
            Default::default()
        });
        *self.settings.write() = parsed;
        Ok(())
    }

    async fn validate_settings(&self, settings: &serde_json::Value) -> Result<(), ConfigError> {
        // 主题
        if let Some(theme) = settings.get("theme").and_then(|v| v.as_str()) {
            if !THEME_OPTIONS.contains(&theme) {
                return Err(ConfigError::ValidationFailed(format!(
                    "Invalid theme value: {}",
                    theme
                )));
            }
        }
        // 数值范围校验
        let numeric_validations: [(&str, f64, f64); 11] = [
            (
                "search_bar_height",
                SEARCH_BAR_HEIGHT_RANGE.0,
                SEARCH_BAR_HEIGHT_RANGE.1,
            ),
            (
                "search_bar_font_ratio",
                SEARCH_BAR_FONT_RATIO_RANGE.0,
                SEARCH_BAR_FONT_RATIO_RANGE.1,
            ),
            (
                "result_item_height",
                RESULT_ITEM_HEIGHT_RANGE.0,
                RESULT_ITEM_HEIGHT_RANGE.1,
            ),
            (
                "result_item_font_ratio",
                RESULT_ITEM_FONT_RATIO_RANGE.0,
                RESULT_ITEM_FONT_RATIO_RANGE.1,
            ),
            (
                "result_item_subtitle_font_ratio",
                RESULT_ITEM_SUBTITLE_FONT_RATIO_RANGE.0,
                RESULT_ITEM_SUBTITLE_FONT_RATIO_RANGE.1,
            ),
            (
                "result_item_icon_ratio",
                RESULT_ITEM_ICON_RATIO_RANGE.0,
                RESULT_ITEM_ICON_RATIO_RANGE.1,
            ),
            (
                "max_visible_results",
                MAX_VISIBLE_RESULTS_RANGE.0,
                MAX_VISIBLE_RESULTS_RANGE.1,
            ),
            (
                "footer_height",
                FOOTER_HEIGHT_RANGE.0,
                FOOTER_HEIGHT_RANGE.1,
            ),
            (
                "footer_font_ratio",
                FOOTER_FONT_RATIO_RANGE.0,
                FOOTER_FONT_RATIO_RANGE.1,
            ),
            ("window_width", WINDOW_WIDTH_RANGE.0, WINDOW_WIDTH_RANGE.1),
            (
                "window_corner_radius",
                WINDOW_CORNER_RADIUS_RANGE.0,
                WINDOW_CORNER_RADIUS_RANGE.1,
            ),
        ];
        for (key, min, max) in &numeric_validations {
            if let Some(val) = settings.get(*key).and_then(|v| v.as_f64()) {
                if val < *min || val > *max {
                    return Err(ConfigError::ValidationFailed(format!(
                        "{} value {} is out of range [{}, {}]",
                        key, val, min, max
                    )));
                }
            }
        }
        // verticalPositionRatio
        if let Some(val) = settings
            .get("vertical_position_ratio")
            .and_then(|v| v.as_f64())
        {
            if !(VERTICAL_POSITION_RATIO_RANGE.0..=VERTICAL_POSITION_RATIO_RANGE.1).contains(&val) {
                return Err(ConfigError::ValidationFailed(format!(
                    "verticalPositionRatio value {} is out of range [{:.1}, {:.1}]",
                    val, VERTICAL_POSITION_RATIO_RANGE.0, VERTICAL_POSITION_RATIO_RANGE.1
                )));
            }
        }
        // bgOpacity
        if let Some(val) = settings.get("bg_opacity").and_then(|v| v.as_f64()) {
            if !(BG_OPACITY_RANGE.0..=BG_OPACITY_RANGE.1).contains(&val) {
                return Err(ConfigError::ValidationFailed(format!(
                    "bgOpacity value {} is out of range [{:.1}, {:.1}]",
                    val, BG_OPACITY_RANGE.0, BG_OPACITY_RANGE.1
                )));
            }
        }
        // 背景图片缩放枚举校验
        if let Some(v) = settings.get("bg_size").and_then(|v| v.as_str()) {
            if !BG_SIZE_OPTIONS.contains(&v) {
                return Err(ConfigError::ValidationFailed(format!(
                    "Invalid bgSize value: {}",
                    v
                )));
            }
        }
        Ok(())
    }

    fn config_actions(&self) -> Vec<ConfigActionDef> {
        vec![ConfigActionDef {
            action: "list_fonts".to_string(),
            label: t_key!("appearance-config", "actions.list_fonts.label").to_string(),
            description: t_key!("appearance-config", "actions.list_fonts.description").to_string(),
        }]
    }

    async fn execute_config_action(
        &self,
        action: &str,
        _params: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match action {
            // 只读枚举系统字体，供字体选择器填充候选列表，不修改任何状态
            "list_fonts" => {
                let host_api = self.host_api.clone();
                let mut fonts: Vec<String> =
                    runtime::spawn_blocking(move || host_api.list_system_fonts())
                        .await
                        .map_err(|error| format!("枚举系统字体任务异常: {error}"))?;
                fonts.sort();
                Ok(serde_json::json!({ "fonts": fonts }))
            }
            _ => Err(format!("未知动作: {}", action)),
        }
    }

    fn on_settings_changed(&self) {
        info!("Appearance config changed — frontend will apply CSS variables via config-changed event");
    }

    fn default_enabled(&self) -> bool {
        true
    }
}

fn build_appearance_config(ctx: &InventoryContext) -> Arc<dyn Configurable> {
    Arc::new(AppearanceConfigComponent::new(ctx.host_api().clone()))
}

::inventory::submit! {
    ConfigEntry {
        component_id: APPEARANCE_CONFIG_ID,
        priority: 20,
        factory: build_appearance_config,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hare_plugin_api::config::SchemaKind;
    use hare_plugin_api::mock::helpers::mock_platform_services;
    use hare_plugin_api::mock::{
        StubModelService, StubParameterResolver, StubStorageService, StubThemeProvider,
    };
    use hare_plugin_api::services::resource::AppResourceService;
    use hare_plugin_api::services::system::SystemInfoProvider;
    use hare_plugin_api::services::timer::TokioTimerManager;
    use serde_json::json;

    /// 构造带可替换 `SystemInfoProvider` 的测试用 `HostApi`。
    fn test_host_api_with_fonts(fonts: Vec<String>) -> Arc<HostApi> {
        /// 测试桩：返回预设字体列表以验证 `list_fonts` 动作经 `HostApi` 转发排序。
        struct StaticFontsSystemInfo(Vec<String>);
        impl SystemInfoProvider for StaticFontsSystemInfo {
            fn list_system_fonts(&self) -> Vec<String> {
                self.0.clone()
            }
            fn os_version(&self) -> Option<String> {
                None
            }
            fn is_regular_disk_file(&self, _file: &std::fs::File) -> bool {
                true
            }
        }

        let mut platform = mock_platform_services();
        platform.theme_provider = Arc::new(StubThemeProvider);
        platform.system_info = Arc::new(StaticFontsSystemInfo(fonts));
        Arc::new(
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
                .expect("build HostApi"),
        )
    }

    fn test_host_api() -> Arc<HostApi> {
        test_host_api_with_fonts(Vec::new())
    }

    #[test]
    fn defaults_use_monochrome_ink_and_vermilion_palette() {
        let s = AppearanceSettings::default();
        assert_eq!(s.window_width, 680.0);
        assert_eq!(s.window_corner_radius, 12.0);
        assert_eq!(s.search_bar_height, 58.0);
        assert_eq!(s.result_item_height, 48.0);
        assert_eq!(s.footer_height, 36.0);
        assert_eq!(s.bg_primary, "#ffffff");
        assert_eq!(s.bg_secondary, "#f4f4f4");
        assert_eq!(s.text_primary, "#141414");
        assert_eq!(s.text_secondary, "#6e6e73");
        assert_eq!(s.border_color, "#dfdfdf");
        assert_eq!(s.accent_color, "#d94826");
        assert_eq!(s.hover_color, "#ebebed");

        assert_eq!(s.dark_bg_primary, "#181818");
        assert_eq!(s.dark_bg_secondary, "#121212");
        assert_eq!(s.dark_text_primary, "#ececec");
        assert_eq!(s.dark_text_secondary, "#8a8a8e");
        assert_eq!(s.dark_border_color, "#2b2b2b");
        assert_eq!(s.dark_accent_color, "#e55934");
        assert_eq!(s.dark_hover_color, "#282828");
    }

    #[test]
    fn schema_excludes_removed_css_fields_and_width100() {
        let schema = AppearanceConfigComponent::new(test_host_api()).setting_schema();
        let keys: Vec<&str> = schema.iter().map(|d| d.key.as_str()).collect();
        for removed in [
            "search_bar_placeholder_align",
            "search_bar_input_follow_align",
            "bg_position",
            "bg_repeat",
        ] {
            assert!(
                !keys.contains(&removed),
                "obsolete CSS field {removed} should be removed from schema"
            );
        }

        let bg_size = schema
            .iter()
            .find(|d| d.key == "bg_size")
            .expect("bg_size field should exist");
        let opts: Vec<String> = match &bg_size.schema.kind {
            SchemaKind::String { enum_values, .. } => enum_values.clone(),
            other => panic!("bg_size should be string enum, got {other:?}"),
        };
        assert_eq!(opts, vec!["cover", "contain", "auto"]);
    }

    #[tokio::test]
    async fn validation_rejects_removed_bg_size_option() {
        let comp = AppearanceConfigComponent::new(test_host_api());
        assert!(comp
            .validate_settings(&json!({ "bg_size": "100% auto" }))
            .await
            .is_err());
        for valid in ["cover", "contain", "auto"] {
            assert!(comp
                .validate_settings(&json!({ "bg_size": valid }))
                .await
                .is_ok());
        }
    }

    #[tokio::test]
    async fn list_fonts_action_delegates_to_host_api_and_sorts() {
        let comp = AppearanceConfigComponent::new(test_host_api_with_fonts(vec![
            "Segoe UI".into(),
            "Arial".into(),
            "Consolas".into(),
        ]));
        let result = comp
            .execute_config_action("list_fonts", &json!({}))
            .await
            .expect("list_fonts 动作应成功");
        assert_eq!(
            result,
            json!({ "fonts": ["Arial", "Consolas", "Segoe UI"] })
        );
    }

    #[test]
    fn locale_files_have_new_settings_keys_and_no_removed_appearance_keys() {
        let locales_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("locales");
        let required_paths: &[&[&str]] = &[
            &["settings", "filterPlaceholder"],
            &["settings", "unsavedIndicator"],
            &["settings", "themeShort", "system"],
            &["settings", "themeShort", "light"],
            &["settings", "themeShort", "dark"],
            &["settings", "sidebar", "groupCore"],
            &["settings", "sidebar", "groupExtensions"],
            &["settings", "sidebar", "groupSystem"],
        ];
        let removed_paths: &[&[&str]] = &[
            &[
                "components",
                "appearance-config",
                "options",
                "search_bar_placeholder_align",
            ],
            &["components", "appearance-config", "options", "bg_position"],
            &["components", "appearance-config", "options", "bg_repeat"],
            &[
                "components",
                "appearance-config",
                "options",
                "bg_size",
                "width100",
            ],
            &[
                "components",
                "appearance-config",
                "fields",
                "search_bar_placeholder_align",
            ],
            &[
                "components",
                "appearance-config",
                "fields",
                "search_bar_input_follow_align",
            ],
            &["components", "appearance-config", "fields", "bg_position"],
            &["components", "appearance-config", "fields", "bg_repeat"],
        ];

        for file in ["zh-Hans.json", "zh-Hant.json", "en.json"] {
            let content = std::fs::read_to_string(locales_dir.join(file))
                .unwrap_or_else(|e| panic!("failed to read {file}: {e}"));
            let json: serde_json::Value = serde_json::from_str(&content)
                .unwrap_or_else(|e| panic!("failed to parse {file}: {e}"));
            for path in required_paths {
                let mut cur = &json;
                for seg in *path {
                    cur = cur
                        .get(*seg)
                        .unwrap_or_else(|| panic!("{file} missing key {:?}", path));
                }
                assert!(
                    cur.as_str().is_some_and(|s| !s.trim().is_empty()),
                    "{file} key {:?} should be non-empty string",
                    path
                );
            }
            for path in removed_paths {
                let mut cur = Some(&json);
                for seg in *path {
                    cur = cur.and_then(|v| v.get(*seg));
                }
                assert!(
                    cur.is_none(),
                    "{file} still contains removed obsolete key {:?}",
                    path
                );
            }
        }
    }
}
