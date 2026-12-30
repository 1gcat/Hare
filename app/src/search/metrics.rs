//! 搜索窗外观尺寸与窗口高度计算（基于强类型 `AppearanceSettings`）。

use gpui_kit::ObjectFit;
use hare_core::core::config::ConfigManager;
use hare_core::core::config::appearance_settings::{
    AppearanceSettings, BG_OPACITY_RANGE, BG_SIZE_OPTIONS, DEFAULT_BG_OPACITY, DEFAULT_BG_SIZE,
    DEFAULT_FOOTER_FONT_RATIO, DEFAULT_FOOTER_HEIGHT, DEFAULT_MAX_VISIBLE_RESULTS,
    DEFAULT_RESULT_ITEM_FONT_RATIO, DEFAULT_RESULT_ITEM_HEIGHT, DEFAULT_RESULT_ITEM_ICON_RATIO,
    DEFAULT_RESULT_ITEM_SUBTITLE_FONT_RATIO, DEFAULT_SEARCH_BAR_FONT_RATIO,
    DEFAULT_SEARCH_BAR_HEIGHT, DEFAULT_WINDOW_CORNER_RADIUS, DEFAULT_WINDOW_WIDTH,
    FOOTER_FONT_RATIO_RANGE, FOOTER_HEIGHT_RANGE, MAX_VISIBLE_RESULTS_RANGE,
    RESULT_ITEM_FONT_RATIO_RANGE, RESULT_ITEM_HEIGHT_RANGE, RESULT_ITEM_ICON_RATIO_RANGE,
    RESULT_ITEM_SUBTITLE_FONT_RATIO_RANGE, SEARCH_BAR_FONT_RATIO_RANGE, SEARCH_BAR_HEIGHT_RANGE,
    WINDOW_CORNER_RADIUS_RANGE, WINDOW_WIDTH_RANGE,
};

use crate::theme;

use super::model::Mode;

/// 搜索窗外观与窗口尺寸快照（由 `AppearanceSettings` 派生）。
///
/// 供 `SearchView`、`search::render` 与窗口启动尺寸计算使用。
#[derive(Clone)]
pub struct Metrics {
    /// 窗口逻辑宽度。
    pub width: f32,
    /// 搜索栏高度。
    pub search_bar_height: f32,
    /// 搜索栏字号。
    pub search_bar_font_size: f32,
    /// 搜索栏输入行高（与光标高度 0.85x 精确匹配并垂直居中）。
    pub search_bar_line_height: f32,
    /// 搜索栏字体（空字符串表示跟随系统）。
    pub search_bar_font_family: String,
    /// 单条候选高度。
    pub item_height: f32,
    /// 最多可见候选数。
    pub max_visible_results: usize,
    /// 是否显示候选副标题。
    pub show_subtitle: bool,
    /// 底栏高度。
    pub footer_height: f32,
    /// 底栏字号。
    pub footer_font_size: f32,
    /// 底栏字体（空字符串表示跟随系统）。
    pub footer_font_family: String,
    /// 候选图标边长。
    pub icon_size: f32,
    /// 窗口圆角。
    pub corner_radius: f32,
    /// 候选标题字号。
    pub title_size: f32,
    /// 候选副标题字号。
    pub subtitle_size: f32,
    /// 结果栏字体（空字符串表示跟随系统）。
    pub result_item_font_family: String,
    /// 背景图片缩放方式（cover / contain / auto）。
    pub bg_size: String,
    /// 背景图片不透明度。
    pub bg_opacity: f32,
    /// 浅色模式背景图片资源 ID 或 data URL。
    pub bg_image_light: String,
    /// 深色模式背景图片资源 ID 或 data URL。
    pub bg_image_dark: String,
}

/// 将 `search_bar_height * search_bar_font_ratio` 折算为 GPUI 清晰字号（步进 0.5px）并钳位到 `[14, 26]`。
///
/// 参数：`height` - 搜索栏高度；`ratio` - 字号比例。
/// 返回：步进为 0.5px 的清晰字号。
pub(super) fn compute_search_bar_font_size(height: f64, ratio: f64) -> f32 {
    let raw = ((height * ratio * 0.56) as f32).clamp(14.0, 26.0);
    (raw * 2.0).round() * 0.5
}

/// 计算单行搜索输入框行高，确保字体与 `0.85 * line_height` 光标和谐居中且不被裁切。
///
/// 参数：`font_size` - 输入框字号；`search_bar_height` - 搜索栏高度。
/// 返回：适配光标居中且不溢出上下边界的行高。
pub(super) fn compute_search_bar_line_height(font_size: f32, search_bar_height: f32) -> f32 {
    let ideal = (font_size * 1.35).round();
    let max_h = (search_bar_height - 10.0).max(font_size + 2.0);
    ideal.clamp(font_size + 4.0, max_h)
}

/// 将 `bg_size` 配置值映射为 GPUI `ObjectFit`。
///
/// 参数：`value` - 背景缩放配置字符串（`"cover"` / `"contain"` / `"auto"`）。
/// 返回：对应的 `ObjectFit` 变体。
pub(super) fn parse_bg_fit(value: &str) -> ObjectFit {
    match value {
        "contain" => ObjectFit::Contain,
        "auto" => ObjectFit::None,
        _ => ObjectFit::Cover,
    }
}

/// 搜索栏下方紧凑内联更新条固定高度（逻辑像素，用于失败报错重试与非自动安装形态引导）。
pub(super) const INLINE_UPDATE_STRIP_HEIGHT: f32 = 44.0;

/// 按模式与内容精确计算搜索窗口高度（不含任何冗余留白或裁切）。
///
/// 参数：`mode` - 当前会话形态；`metrics` - 当前尺寸快照；`result_count` - 候选条数；
///       `query_empty` - 搜索框是否为空；`home_enabled` - 空查询是否展示主页；
///       `has_exclude` - 是否正显示隐藏规则选择面板；`param_fields` - 参数面板字段数量；
///       `has_update_strip` - 搜索栏下方是否展开了紧凑内联更新条。
/// 返回：窗口逻辑高度（像素）。
#[allow(clippy::too_many_arguments)] // 窗口高度由 8 项独立布局布尔/尺寸输入纯函数确定，避免为单次调用额外包装 DTO。
pub(super) fn compute_window_height(
    mode: Mode,
    metrics: &Metrics,
    result_count: usize,
    query_empty: bool,
    home_enabled: bool,
    has_exclude: bool,
    param_fields: usize,
    has_update_strip: bool,
) -> f32 {
    let min_height = metrics.search_bar_height + 2.0;
    if has_exclude {
        return (2.0 + metrics.search_bar_height + 1.0 + 236.0).max(min_height);
    }
    let update_strip_block = if has_update_strip && mode == Mode::Search {
        INLINE_UPDATE_STRIP_HEIGHT
    } else {
        0.0
    };
    let show_footer = mode == Mode::Search
        && metrics.footer_height > 0.0
        && (!query_empty || home_enabled || result_count > 0);
    let footer_block = if show_footer {
        1.0 + metrics.footer_height
    } else {
        0.0
    };
    let height = match mode {
        Mode::Search => {
            if result_count == 0 && query_empty && !home_enabled {
                min_height + update_strip_block
            } else if result_count == 0 {
                // 1px 顶底边框 + 搜索栏 + 可选内联更新条 + 1px 分隔线 + 紧凑空态 + 底栏
                2.0 + metrics.search_bar_height + update_strip_block + 1.0 + 72.0 + footer_block
            } else {
                let rows = result_count.min(metrics.max_visible_results);
                // 1px 顶底边框 + 搜索栏 + 可选内联更新条 + 1px 分隔线 + 列表上下 6px 内边距 + 行高与 2px 间距 + 底栏
                2.0 + metrics.search_bar_height
                    + update_strip_block
                    + 1.0
                    + 12.0
                    + rows as f32 * (metrics.item_height + 2.0)
                    + footer_block
            }
        }
        Mode::InlineParam => 2.0 + metrics.search_bar_height + 1.0 + 84.0,
        Mode::ParamPanel => {
            let fields = param_fields.max(1);
            2.0 + metrics.search_bar_height + 1.0 + fields as f32 * 62.0 + 78.0
        }
        Mode::PluginPanel => 2.0 + metrics.search_bar_height + 1.0 + 360.0 + footer_block,
        Mode::PluginImmersive => {
            2.0 + metrics.max_visible_results as f32 * (metrics.item_height + 2.0) + footer_block
        }
    };
    height.max(min_height)
}

impl Metrics {
    /// 从强类型外观配置派生搜索窗尺寸快照，非有限或越界数值钳位到后端导出范围常量。
    /// 参数：`settings` - 强类型外观配置。
    /// 返回：视图使用的固定尺寸快照。
    pub fn from_settings(settings: &AppearanceSettings) -> Self {
        let finite_clamped = |value: f64, default: f64, range: (f64, f64)| -> f64 {
            if value.is_finite() {
                value.clamp(range.0, range.1)
            } else {
                default.clamp(range.0, range.1)
            }
        };

        let width = finite_clamped(
            settings.window_width,
            DEFAULT_WINDOW_WIDTH,
            WINDOW_WIDTH_RANGE,
        );
        let search_bar_height = finite_clamped(
            settings.search_bar_height,
            DEFAULT_SEARCH_BAR_HEIGHT,
            SEARCH_BAR_HEIGHT_RANGE,
        );
        let search_bar_font_ratio = finite_clamped(
            settings.search_bar_font_ratio,
            DEFAULT_SEARCH_BAR_FONT_RATIO,
            SEARCH_BAR_FONT_RATIO_RANGE,
        );
        let item_height = finite_clamped(
            settings.result_item_height,
            DEFAULT_RESULT_ITEM_HEIGHT,
            RESULT_ITEM_HEIGHT_RANGE,
        );
        let max_visible = finite_clamped(
            settings.max_visible_results,
            DEFAULT_MAX_VISIBLE_RESULTS,
            MAX_VISIBLE_RESULTS_RANGE,
        ) as usize;
        let show_subtitle = settings.show_subtitle;
        let footer_height = finite_clamped(
            settings.footer_height,
            DEFAULT_FOOTER_HEIGHT,
            FOOTER_HEIGHT_RANGE,
        );
        let footer_font_ratio = finite_clamped(
            settings.footer_font_ratio,
            DEFAULT_FOOTER_FONT_RATIO,
            FOOTER_FONT_RATIO_RANGE,
        );
        let icon_ratio = finite_clamped(
            settings.result_item_icon_ratio,
            DEFAULT_RESULT_ITEM_ICON_RATIO,
            RESULT_ITEM_ICON_RATIO_RANGE,
        );
        let title_ratio = finite_clamped(
            settings.result_item_font_ratio,
            DEFAULT_RESULT_ITEM_FONT_RATIO,
            RESULT_ITEM_FONT_RATIO_RANGE,
        );
        let subtitle_ratio = finite_clamped(
            settings.result_item_subtitle_font_ratio,
            DEFAULT_RESULT_ITEM_SUBTITLE_FONT_RATIO,
            RESULT_ITEM_SUBTITLE_FONT_RATIO_RANGE,
        );
        let corner_radius = finite_clamped(
            settings.window_corner_radius,
            DEFAULT_WINDOW_CORNER_RADIUS,
            WINDOW_CORNER_RADIUS_RANGE,
        );
        let bg_size = if BG_SIZE_OPTIONS.contains(&settings.bg_size.as_str()) {
            settings.bg_size.clone()
        } else {
            DEFAULT_BG_SIZE.to_string()
        };
        let bg_opacity =
            finite_clamped(settings.bg_opacity, DEFAULT_BG_OPACITY, BG_OPACITY_RANGE) as f32;
        let search_bar_font_size =
            compute_search_bar_font_size(search_bar_height, search_bar_font_ratio);
        let search_bar_line_height =
            compute_search_bar_line_height(search_bar_font_size, search_bar_height as f32);
        let icon_max = (item_height as f32 - 14.0).max(16.0);
        Self {
            width: width as f32,
            search_bar_height: search_bar_height as f32,
            search_bar_font_size,
            search_bar_line_height,
            search_bar_font_family: settings.search_bar_font_family.clone(),
            item_height: item_height as f32,
            max_visible_results: max_visible,
            show_subtitle,
            footer_height: footer_height as f32,
            footer_font_size: ((footer_height * footer_font_ratio) as f32).clamp(10.5, 13.0),
            footer_font_family: settings.footer_font_family.clone(),
            icon_size: ((item_height * icon_ratio) as f32)
                .round()
                .clamp(16.0, icon_max),
            corner_radius: corner_radius as f32,
            title_size: ((item_height * title_ratio) as f32).clamp(12.0, 18.0),
            subtitle_size: ((item_height * subtitle_ratio) as f32).clamp(10.5, 14.0),
            result_item_font_family: settings.result_item_font_family.clone(),
            bg_size,
            bg_opacity,
            bg_image_light: settings.bg_image.clone(),
            bg_image_dark: settings.bg_image_dark.clone(),
        }
    }

    /// 从配置管理器读取 `appearance-config` 并派生界面尺寸，缺失或损坏时记录告警并回退默认值。
    /// 参数：`config` - 配置管理器。
    /// 返回：视图使用的固定尺寸快照。
    pub fn from_config(config: &ConfigManager) -> Self {
        let settings = theme::load_appearance_settings(config);
        Self::from_settings(&settings)
    }

    /// 取当前明暗模式对应的背景图资源键（深色缺失时回退至浅色）。
    pub fn active_bg_image(&self, is_dark: bool) -> &str {
        if is_dark && !self.bg_image_dark.is_empty() {
            &self.bg_image_dark
        } else {
            &self.bg_image_light
        }
    }

    /// 取背景图对应的 GPUI `ObjectFit`。
    pub fn bg_object_fit(&self) -> ObjectFit {
        parse_bg_fit(&self.bg_size)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use gpui_kit::ObjectFit;
    use hare_core::core::config::appearance_settings::{
        APPEARANCE_CONFIG_ID, AppearanceSettings, DEFAULT_BG_OPACITY, DEFAULT_BG_SIZE,
        DEFAULT_DARK_ACCENT_COLOR, DEFAULT_DARK_BG_PRIMARY, DEFAULT_FOOTER_HEIGHT,
        DEFAULT_MAX_VISIBLE_RESULTS, DEFAULT_RESULT_ITEM_HEIGHT, DEFAULT_SEARCH_BAR_HEIGHT,
        DEFAULT_SHOW_SUBTITLE, DEFAULT_WINDOW_CORNER_RADIUS, DEFAULT_WINDOW_WIDTH,
        WINDOW_WIDTH_RANGE,
    };
    use hare_plugin_api::config::{
        ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
    };

    use crate::theme::{self, SearchPalette};

    use super::*;

    #[test]
    fn metrics_computes_clamped_search_font_and_bg_fit() {
        let config = ConfigManager::new(std::path::PathBuf::new());
        let metrics = Metrics::from_config(&config);
        assert_eq!(metrics.width, 680.0);
        assert_eq!(metrics.search_bar_height, 58.0);
        assert_eq!(metrics.search_bar_font_size, 18.0);
        assert_eq!(metrics.search_bar_line_height, 24.0);
        assert_eq!(metrics.item_height, 48.0);
        assert_eq!(metrics.icon_size, 28.0);
        assert_eq!(metrics.footer_height, 36.0);
        assert!(metrics.show_subtitle);
        assert_eq!(metrics.corner_radius, 10.0);
        assert!(matches!(parse_bg_fit("cover"), ObjectFit::Cover));
        assert!(matches!(parse_bg_fit("contain"), ObjectFit::Contain));
        assert!(matches!(parse_bg_fit("auto"), ObjectFit::None));
        assert_eq!(compute_search_bar_font_size(40.0, 0.3), 14.0);
        assert_eq!(compute_search_bar_font_size(120.0, 0.8), 26.0);
        assert_eq!(compute_search_bar_line_height(18.0, 58.0), 24.0);
        assert_eq!(compute_search_bar_line_height(26.0, 40.0), 30.0);
    }

    #[test]
    fn window_height_collapses_on_idle_empty_query() {
        let config = ConfigManager::new(std::path::PathBuf::new());
        let metrics = Metrics::from_config(&config);
        let h = compute_window_height(Mode::Search, &metrics, 0, true, false, false, 0, false);
        assert_eq!(h, metrics.search_bar_height + 2.0);
    }

    #[test]
    fn window_height_omits_footer_when_footer_height_zero() {
        let config = ConfigManager::new(std::path::PathBuf::new());
        let mut metrics = Metrics::from_config(&config);
        metrics.footer_height = 0.0;
        let h = compute_window_height(Mode::Search, &metrics, 3, false, false, false, 0, false);
        let expected =
            2.0 + metrics.search_bar_height + 1.0 + 12.0 + 3.0 * (metrics.item_height + 2.0);
        assert_eq!(h, expected);
    }

    #[test]
    fn window_height_shows_compact_empty_state_for_unmatched_query() {
        let config = ConfigManager::new(std::path::PathBuf::new());
        let metrics = Metrics::from_config(&config);
        let h = compute_window_height(Mode::Search, &metrics, 0, false, false, false, 0, false);
        let expected = 2.0 + metrics.search_bar_height + 1.0 + 72.0 + 1.0 + metrics.footer_height;
        assert_eq!(h, expected);
    }

    #[test]
    fn window_height_accounts_for_inline_update_strip_when_collapsed_and_expanded() {
        let config = ConfigManager::new(std::path::PathBuf::new());
        let metrics = Metrics::from_config(&config);
        let collapsed_without =
            compute_window_height(Mode::Search, &metrics, 0, true, false, false, 0, false);
        let collapsed_with =
            compute_window_height(Mode::Search, &metrics, 0, true, false, false, 0, true);
        assert_eq!(
            collapsed_with,
            collapsed_without + INLINE_UPDATE_STRIP_HEIGHT
        );

        let expanded_without =
            compute_window_height(Mode::Search, &metrics, 3, true, true, false, 0, false);
        let expanded_with =
            compute_window_height(Mode::Search, &metrics, 3, true, true, false, 0, true);
        assert_eq!(expanded_with, expanded_without + INLINE_UPDATE_STRIP_HEIGHT);
    }

    #[test]
    fn metrics_and_palette_derive_from_typed_appearance_settings() {
        /// 内存日志捕获订阅器（仅限本测试函数内使用，断言非法 JSON 反序列化时记录 `tracing::warn!`）。
        struct WarnCapture {
            /// 收集到的 WARN 日志文本列表。
            warnings: Arc<Mutex<Vec<String>>>,
        }

        impl tracing::Subscriber for WarnCapture {
            fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                *metadata.level() <= tracing::Level::WARN
            }

            fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }

            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

            fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {
            }

            fn event(&self, event: &tracing::Event<'_>) {
                if *event.metadata().level() == tracing::Level::WARN {
                    /// 提取日志字段的调试文本（仅限本捕获器使用）。
                    struct Visitor {
                        /// 拼接后的字段字符串。
                        buf: String,
                    }
                    impl tracing::field::Visit for Visitor {
                        fn record_debug(
                            &mut self,
                            field: &tracing::field::Field,
                            value: &dyn std::fmt::Debug,
                        ) {
                            use std::fmt::Write;
                            let _ = write!(self.buf, "{}={:?} ", field.name(), value);
                        }
                    }
                    let mut visitor = Visitor { buf: String::new() };
                    event.record(&mut visitor);
                    self.warnings.lock().expect("warn lock").push(visitor.buf);
                }
            }

            fn enter(&self, _span: &tracing::span::Id) {}

            fn exit(&self, _span: &tracing::span::Id) {}
        }

        /// 测试用可配置外观桩（仅限本测试函数内使用，向 ConfigManager 注入缺损/非法 JSON）。
        struct CorruptAppearanceStub {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 受测试注入的 JSON 载荷。
            payload: serde_json::Value,
        }

        impl Configurable for CorruptAppearanceStub {
            fn core(&self) -> &ComponentCore {
                &self.core
            }

            fn setting_schema(&self) -> Vec<SettingDefinition> {
                Vec::new()
            }

            fn get_settings(&self) -> serde_json::Value {
                self.payload.clone()
            }

            fn validate_settings<'life0, 'life1, 'async_trait>(
                &'life0 self,
                _settings: &'life1 serde_json::Value,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<(), ConfigError>> + Send + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                'life1: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async { Ok(()) })
            }
        }

        // 1. AppearanceSettings::default() 派生 Metrics 与 SearchPalette，且与后端唯一权威一致
        let defaults = AppearanceSettings::default();
        let metrics = Metrics::from_settings(&defaults);
        assert_eq!(metrics.width, DEFAULT_WINDOW_WIDTH as f32);
        assert_eq!(metrics.search_bar_height, DEFAULT_SEARCH_BAR_HEIGHT as f32);
        assert_eq!(metrics.item_height, DEFAULT_RESULT_ITEM_HEIGHT as f32);
        assert_eq!(
            metrics.max_visible_results,
            DEFAULT_MAX_VISIBLE_RESULTS as usize
        );
        assert_eq!(metrics.show_subtitle, DEFAULT_SHOW_SUBTITLE);
        assert_eq!(metrics.footer_height, DEFAULT_FOOTER_HEIGHT as f32);
        assert_eq!(metrics.corner_radius, DEFAULT_WINDOW_CORNER_RADIUS as f32);
        assert_eq!(metrics.bg_size, DEFAULT_BG_SIZE);
        assert_eq!(metrics.bg_opacity, DEFAULT_BG_OPACITY as f32);

        let palette = SearchPalette::from_settings(&defaults, true);
        assert_eq!(
            theme::format_css_color(palette.bg_primary),
            DEFAULT_DARK_BG_PRIMARY
        );
        assert_eq!(
            theme::format_css_color(palette.accent),
            DEFAULT_DARK_ACCENT_COLOR
        );

        // 2. 越界与非有限数值经后端范围常量钳位/回退
        let extreme = AppearanceSettings {
            window_width: 99999.0,
            search_bar_height: f64::NAN,
            bg_size: "invalid-fit".to_string(),
            ..Default::default()
        };
        let clamped = Metrics::from_settings(&extreme);
        assert_eq!(clamped.width, WINDOW_WIDTH_RANGE.1 as f32);
        assert_eq!(clamped.search_bar_height, DEFAULT_SEARCH_BAR_HEIGHT as f32);
        assert_eq!(clamped.bg_size, DEFAULT_BG_SIZE);

        // 3. 非法 JSON 载荷安全回落默认值并记录 tracing::warn!
        let dir = std::env::temp_dir().join("hare-metrics-corrupt-json-test");
        let cm = ConfigManager::new(dir.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(cm.register(Arc::new(CorruptAppearanceStub {
            core: ComponentCore::new(
                APPEARANCE_CONFIG_ID.to_string(),
                "外观".to_string(),
                String::new(),
                ComponentType::Core,
                0,
            ),
            payload: serde_json::json!({ "window_width": "not-a-number" }),
        })))
        .unwrap();

        let warnings = Arc::new(Mutex::new(Vec::new()));
        let subscriber = WarnCapture {
            warnings: Arc::clone(&warnings),
        };
        tracing::subscriber::with_default(subscriber, || {
            let fallback = Metrics::from_config(&cm);
            assert_eq!(fallback.width, DEFAULT_WINDOW_WIDTH as f32);
            assert_eq!(fallback.search_bar_height, DEFAULT_SEARCH_BAR_HEIGHT as f32);
        });
        assert!(
            !warnings.lock().expect("warn lock").is_empty(),
            "反序列化 appearance-config 失败时必须记录 tracing::warn!"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
