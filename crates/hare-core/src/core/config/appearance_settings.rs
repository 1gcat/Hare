//! 外观配置（`appearance-config`）的强类型存储结构、默认常量与范围常量。
//!
//! 属于 L2 `core/config/`：作为所有外观默认尺寸、颜色与允许范围的唯一权威来源，
//! 供 L3（`window` 窗口定位）、L4（`AppearanceConfigComponent` schema/校验）、
//! L6（`kernel` 主题同步）与宿主 GPUI 视图共同引用。

use serde::{Deserialize, Serialize};

/// 外观配置组件 ID —— 组件注册、窗口定位、主题同步与前端渲染共用的唯一来源。
pub const APPEARANCE_CONFIG_ID: &str = "appearance-config";

// ============ 唯一默认常量与取值范围常量 ============

/// 默认主题模式（跟随系统）。
pub const DEFAULT_THEME: &str = "system";
/// 允许的主题模式枚举值。
pub const THEME_OPTIONS: [&str; 3] = ["system", "light", "dark"];

/// 搜索栏默认高度（px）。
pub const DEFAULT_SEARCH_BAR_HEIGHT: f64 = 58.0;
/// 搜索栏高度允许范围（px）。
pub const SEARCH_BAR_HEIGHT_RANGE: (f64, f64) = (40.0, 120.0);

/// 搜索栏字体占搜索栏高度默认比例。
pub const DEFAULT_SEARCH_BAR_FONT_RATIO: f64 = 0.56;
/// 搜索栏字体比例允许范围。
pub const SEARCH_BAR_FONT_RATIO_RANGE: (f64, f64) = (0.3, 0.8);

/// 搜索栏默认占位文本。
pub const DEFAULT_SEARCH_BAR_PLACEHOLDER: &str = "Run,Hare!";

/// 结果条目默认高度（px）。
pub const DEFAULT_RESULT_ITEM_HEIGHT: f64 = 48.0;
/// 结果条目高度允许范围（px）。
pub const RESULT_ITEM_HEIGHT_RANGE: (f64, f64) = (36.0, 80.0);

/// 结果条目标题字体占行高默认比例。
pub const DEFAULT_RESULT_ITEM_FONT_RATIO: f64 = 0.29;
/// 结果条目标题字体比例允许范围。
pub const RESULT_ITEM_FONT_RATIO_RANGE: (f64, f64) = (0.2, 0.5);

/// 结果条目副标题字体占行高默认比例。
pub const DEFAULT_RESULT_ITEM_SUBTITLE_FONT_RATIO: f64 = 0.24;
/// 结果条目副标题字体比例允许范围。
pub const RESULT_ITEM_SUBTITLE_FONT_RATIO_RANGE: (f64, f64) = (0.15, 0.4);

/// 结果条目图标边长占行高默认比例。
pub const DEFAULT_RESULT_ITEM_ICON_RATIO: f64 = 0.58;
/// 结果条目图标比例允许范围。
pub const RESULT_ITEM_ICON_RATIO_RANGE: (f64, f64) = (0.3, 0.9);

/// 结果列表默认最多可见条目数。
pub const DEFAULT_MAX_VISIBLE_RESULTS: f64 = 8.0;
/// 最多可见条目数允许范围。
pub const MAX_VISIBLE_RESULTS_RANGE: (f64, f64) = (3.0, 20.0);

/// 默认是否显示结果副标题。
pub const DEFAULT_SHOW_SUBTITLE: bool = true;

/// 底栏默认高度（px，0 表示隐藏）。
pub const DEFAULT_FOOTER_HEIGHT: f64 = 36.0;
/// 底栏高度允许范围（px）。
pub const FOOTER_HEIGHT_RANGE: (f64, f64) = (0.0, 60.0);

/// 底栏字体占底栏高度默认比例。
pub const DEFAULT_FOOTER_FONT_RATIO: f64 = 0.32;
/// 底栏字体比例允许范围。
pub const FOOTER_FONT_RATIO_RANGE: (f64, f64) = (0.15, 0.35);

/// 搜索窗口默认宽度（px）。
pub const DEFAULT_WINDOW_WIDTH: f64 = 680.0;
/// 搜索窗口宽度允许范围（px）。
pub const WINDOW_WIDTH_RANGE: (f64, f64) = (400.0, 1200.0);

/// 搜索窗口默认圆角半径（px）。
pub const DEFAULT_WINDOW_CORNER_RADIUS: f64 = 12.0;
/// 搜索窗口圆角半径允许范围（px）。
pub const WINDOW_CORNER_RADIUS_RANGE: (f64, f64) = (0.0, 24.0);

/// 搜索窗口垂直定位默认比例（距屏幕顶部比例）。
pub const DEFAULT_VERTICAL_POSITION_RATIO: f64 = 0.28;
/// 搜索窗口垂直定位比例允许范围。
pub const VERTICAL_POSITION_RATIO_RANGE: (f64, f64) = (0.0, 1.0);

/// 浅色主背景默认色值。
pub const DEFAULT_BG_PRIMARY: &str = "#ffffff";
/// 浅色次背景默认色值。
pub const DEFAULT_BG_SECONDARY: &str = "#f4f4f4";
/// 浅色主文字默认色值。
pub const DEFAULT_TEXT_PRIMARY: &str = "#141414";
/// 浅色次文字默认色值。
pub const DEFAULT_TEXT_SECONDARY: &str = "#6e6e73";
/// 浅色边框默认色值。
pub const DEFAULT_BORDER_COLOR: &str = "#dfdfdf";
/// 浅色强调色（朱砂红）默认值。
pub const DEFAULT_ACCENT_COLOR: &str = "#d94826";
/// 浅色悬停高亮默认色值。
pub const DEFAULT_HOVER_COLOR: &str = "#ebebed";

/// 深色主背景默认色值。
pub const DEFAULT_DARK_BG_PRIMARY: &str = "#181818";
/// 深色次背景默认色值。
pub const DEFAULT_DARK_BG_SECONDARY: &str = "#121212";
/// 深色主文字默认色值。
pub const DEFAULT_DARK_TEXT_PRIMARY: &str = "#ececec";
/// 深色次文字默认色值。
pub const DEFAULT_DARK_TEXT_SECONDARY: &str = "#8a8a8e";
/// 深色边框默认色值。
pub const DEFAULT_DARK_BORDER_COLOR: &str = "#2b2b2b";
/// 深色强调色（朱砂红）默认值。
pub const DEFAULT_DARK_ACCENT_COLOR: &str = "#e55934";
/// 深色悬停高亮默认色值。
pub const DEFAULT_DARK_HOVER_COLOR: &str = "#282828";

/// 背景图片默认缩放模式。
pub const DEFAULT_BG_SIZE: &str = "cover";
/// 允许的背景图片缩放模式枚举值。
pub const BG_SIZE_OPTIONS: [&str; 3] = ["cover", "contain", "auto"];

/// 背景图片默认不透明度。
pub const DEFAULT_BG_OPACITY: f64 = 1.0;
/// 背景图片不透明度允许范围。
pub const BG_OPACITY_RANGE: (f64, f64) = (0.0, 1.0);

// ============ Serde 默认值桥接函数 ============

fn default_theme() -> String {
    DEFAULT_THEME.to_string()
}
fn default_search_bar_height() -> f64 {
    DEFAULT_SEARCH_BAR_HEIGHT
}
fn default_search_bar_font_ratio() -> f64 {
    DEFAULT_SEARCH_BAR_FONT_RATIO
}
fn default_search_bar_placeholder() -> String {
    DEFAULT_SEARCH_BAR_PLACEHOLDER.to_string()
}
fn default_result_item_height() -> f64 {
    DEFAULT_RESULT_ITEM_HEIGHT
}
fn default_result_item_font_ratio() -> f64 {
    DEFAULT_RESULT_ITEM_FONT_RATIO
}
fn default_result_item_subtitle_font_ratio() -> f64 {
    DEFAULT_RESULT_ITEM_SUBTITLE_FONT_RATIO
}
fn default_show_subtitle() -> bool {
    DEFAULT_SHOW_SUBTITLE
}
fn default_result_item_icon_ratio() -> f64 {
    DEFAULT_RESULT_ITEM_ICON_RATIO
}
fn default_max_visible_results() -> f64 {
    DEFAULT_MAX_VISIBLE_RESULTS
}
fn default_footer_height() -> f64 {
    DEFAULT_FOOTER_HEIGHT
}
fn default_footer_font_ratio() -> f64 {
    DEFAULT_FOOTER_FONT_RATIO
}
fn default_window_width() -> f64 {
    DEFAULT_WINDOW_WIDTH
}
fn default_window_corner_radius() -> f64 {
    DEFAULT_WINDOW_CORNER_RADIUS
}
fn default_vertical_position_ratio() -> f64 {
    DEFAULT_VERTICAL_POSITION_RATIO
}
fn default_bg_primary() -> String {
    DEFAULT_BG_PRIMARY.to_string()
}
fn default_bg_secondary() -> String {
    DEFAULT_BG_SECONDARY.to_string()
}
fn default_text_primary() -> String {
    DEFAULT_TEXT_PRIMARY.to_string()
}
fn default_text_secondary() -> String {
    DEFAULT_TEXT_SECONDARY.to_string()
}
fn default_border_color() -> String {
    DEFAULT_BORDER_COLOR.to_string()
}
fn default_accent_color() -> String {
    DEFAULT_ACCENT_COLOR.to_string()
}
fn default_hover_color() -> String {
    DEFAULT_HOVER_COLOR.to_string()
}
fn default_dark_bg_primary() -> String {
    DEFAULT_DARK_BG_PRIMARY.to_string()
}
fn default_dark_bg_secondary() -> String {
    DEFAULT_DARK_BG_SECONDARY.to_string()
}
fn default_dark_text_primary() -> String {
    DEFAULT_DARK_TEXT_PRIMARY.to_string()
}
fn default_dark_text_secondary() -> String {
    DEFAULT_DARK_TEXT_SECONDARY.to_string()
}
fn default_dark_border_color() -> String {
    DEFAULT_DARK_BORDER_COLOR.to_string()
}
fn default_dark_accent_color() -> String {
    DEFAULT_DARK_ACCENT_COLOR.to_string()
}
fn default_dark_hover_color() -> String {
    DEFAULT_DARK_HOVER_COLOR.to_string()
}
fn default_bg_size() -> String {
    DEFAULT_BG_SIZE.to_string()
}
fn default_bg_opacity() -> f64 {
    DEFAULT_BG_OPACITY
}

// ============ 强类型配置结构 ============

/// 外观设置的强类型配置结构。
/// 每个字段标注 `#[serde(default)]`，确保老 JSON 缺失新字段时回退到业务默认值，
/// 且 `get_settings()` 返回的 JSON 始终包含完整字段。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppearanceSettings {
    // ---- 主题 ----
    #[serde(rename = "theme", default = "default_theme")]
    pub theme: String,

    // ---- 搜索栏 ----
    #[serde(rename = "search_bar_height", default = "default_search_bar_height")]
    pub search_bar_height: f64,
    #[serde(
        rename = "search_bar_font_ratio",
        default = "default_search_bar_font_ratio"
    )]
    pub search_bar_font_ratio: f64,
    #[serde(rename = "search_bar_font_family", default)]
    pub search_bar_font_family: String,
    #[serde(
        rename = "search_bar_placeholder",
        default = "default_search_bar_placeholder"
    )]
    pub search_bar_placeholder: String,

    // ---- 结果栏 ----
    #[serde(rename = "result_item_height", default = "default_result_item_height")]
    pub result_item_height: f64,
    #[serde(
        rename = "result_item_font_ratio",
        default = "default_result_item_font_ratio"
    )]
    pub result_item_font_ratio: f64,
    #[serde(
        rename = "result_item_subtitle_font_ratio",
        default = "default_result_item_subtitle_font_ratio"
    )]
    pub result_item_subtitle_font_ratio: f64,
    #[serde(
        rename = "result_item_icon_ratio",
        default = "default_result_item_icon_ratio"
    )]
    pub result_item_icon_ratio: f64,
    #[serde(rename = "result_item_font_family", default)]
    pub result_item_font_family: String,
    #[serde(
        rename = "max_visible_results",
        default = "default_max_visible_results"
    )]
    pub max_visible_results: f64,
    #[serde(rename = "show_subtitle", default = "default_show_subtitle")]
    pub show_subtitle: bool,

    // ---- 底栏 ----
    #[serde(rename = "footer_height", default = "default_footer_height")]
    pub footer_height: f64,
    #[serde(rename = "footer_font_ratio", default = "default_footer_font_ratio")]
    pub footer_font_ratio: f64,
    #[serde(rename = "footer_font_family", default)]
    pub footer_font_family: String,

    // ---- 窗口 ----
    #[serde(rename = "window_width", default = "default_window_width")]
    pub window_width: f64,
    #[serde(
        rename = "window_corner_radius",
        default = "default_window_corner_radius"
    )]
    pub window_corner_radius: f64,
    #[serde(
        rename = "vertical_position_ratio",
        default = "default_vertical_position_ratio"
    )]
    pub vertical_position_ratio: f64,

    // ---- 浅色配色 ----
    #[serde(rename = "bg_primary", default = "default_bg_primary")]
    pub bg_primary: String,
    #[serde(rename = "bg_secondary", default = "default_bg_secondary")]
    pub bg_secondary: String,
    #[serde(rename = "text_primary", default = "default_text_primary")]
    pub text_primary: String,
    #[serde(rename = "text_secondary", default = "default_text_secondary")]
    pub text_secondary: String,
    #[serde(rename = "border_color", default = "default_border_color")]
    pub border_color: String,
    #[serde(rename = "accent_color", default = "default_accent_color")]
    pub accent_color: String,
    #[serde(rename = "hover_color", default = "default_hover_color")]
    pub hover_color: String,

    // ---- 深色配色 ----
    #[serde(rename = "dark_bg_primary", default = "default_dark_bg_primary")]
    pub dark_bg_primary: String,
    #[serde(rename = "dark_bg_secondary", default = "default_dark_bg_secondary")]
    pub dark_bg_secondary: String,
    #[serde(rename = "dark_text_primary", default = "default_dark_text_primary")]
    pub dark_text_primary: String,
    #[serde(
        rename = "dark_text_secondary",
        default = "default_dark_text_secondary"
    )]
    pub dark_text_secondary: String,
    #[serde(rename = "dark_border_color", default = "default_dark_border_color")]
    pub dark_border_color: String,
    #[serde(rename = "dark_accent_color", default = "default_dark_accent_color")]
    pub dark_accent_color: String,
    #[serde(rename = "dark_hover_color", default = "default_dark_hover_color")]
    pub dark_hover_color: String,

    // ---- 背景图片 ----
    #[serde(rename = "bg_image", default)]
    pub bg_image: String,
    #[serde(rename = "bg_image_dark", default)]
    pub bg_image_dark: String,
    #[serde(rename = "bg_size", default = "default_bg_size")]
    pub bg_size: String,
    #[serde(rename = "bg_opacity", default = "default_bg_opacity")]
    pub bg_opacity: f64,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            search_bar_height: default_search_bar_height(),
            search_bar_font_ratio: default_search_bar_font_ratio(),
            search_bar_font_family: String::new(),
            search_bar_placeholder: default_search_bar_placeholder(),
            result_item_height: default_result_item_height(),
            result_item_font_ratio: default_result_item_font_ratio(),
            result_item_subtitle_font_ratio: default_result_item_subtitle_font_ratio(),
            result_item_icon_ratio: default_result_item_icon_ratio(),
            result_item_font_family: String::new(),
            max_visible_results: default_max_visible_results(),
            show_subtitle: default_show_subtitle(),
            footer_height: default_footer_height(),
            footer_font_ratio: default_footer_font_ratio(),
            footer_font_family: String::new(),
            window_width: default_window_width(),
            window_corner_radius: default_window_corner_radius(),
            vertical_position_ratio: default_vertical_position_ratio(),
            bg_primary: default_bg_primary(),
            bg_secondary: default_bg_secondary(),
            text_primary: default_text_primary(),
            text_secondary: default_text_secondary(),
            border_color: default_border_color(),
            accent_color: default_accent_color(),
            hover_color: default_hover_color(),
            dark_bg_primary: default_dark_bg_primary(),
            dark_bg_secondary: default_dark_bg_secondary(),
            dark_text_primary: default_dark_text_primary(),
            dark_text_secondary: default_dark_text_secondary(),
            dark_border_color: default_dark_border_color(),
            dark_accent_color: default_dark_accent_color(),
            dark_hover_color: default_dark_hover_color(),
            bg_image: String::new(),
            bg_image_dark: String::new(),
            bg_size: default_bg_size(),
            bg_opacity: default_bg_opacity(),
        }
    }
}
