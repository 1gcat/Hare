//! 双层响应式主题系统：
//! 1. 全局 `gpui_kit::component::Theme` 严格锁定「纯墨灰阶 × 朱砂红」明暗双模（驱动设置窗与共享组件）。
//! 2. 搜索窗专属 `SearchPalette` 独立消费 `appearance-config` 的 14 项自定义浅/深配色。

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Hsla, Rgba, px, rgb};
use hare_core::core::config::ConfigManager;
use hare_core::core::config::appearance_settings::{
    APPEARANCE_CONFIG_ID, AppearanceSettings, DEFAULT_ACCENT_COLOR, DEFAULT_BG_PRIMARY,
    DEFAULT_BG_SECONDARY, DEFAULT_BORDER_COLOR, DEFAULT_DARK_ACCENT_COLOR, DEFAULT_DARK_BG_PRIMARY,
    DEFAULT_DARK_BG_SECONDARY, DEFAULT_DARK_BORDER_COLOR, DEFAULT_DARK_HOVER_COLOR,
    DEFAULT_DARK_TEXT_PRIMARY, DEFAULT_DARK_TEXT_SECONDARY, DEFAULT_HOVER_COLOR,
    DEFAULT_TEXT_PRIMARY, DEFAULT_TEXT_SECONDARY,
};
use hare_core::sdk::HostApi;
use hare_core::state::app_state::AppState;
use hare_plugin_api::services::theme::Theme as SystemTheme;

use crate::host::GpuiHost;

/// 将配置 JSON 反序列化为强类型 `AppearanceSettings`，失败时记录 `tracing::warn!` 并返回 `None`。
/// 参数：`value` - `appearance-config` 的 JSON 载荷。
/// 返回：解析成功返回 `Some(AppearanceSettings)`，失败返回 `None`。
pub(crate) fn try_parse_appearance_settings(
    value: serde_json::Value,
) -> Option<AppearanceSettings> {
    match serde_json::from_value::<AppearanceSettings>(value) {
        Ok(settings) => Some(settings),
        Err(error) => {
            tracing::warn!(error = %error, "反序列化 appearance-config 失败，回退默认值");
            None
        }
    }
}

/// 从配置管理器读取强类型外观配置，缺失或反序列化失败时记录告警并回退默认值。
/// 参数：`config` - 配置管理器。
/// 返回：当前生效的 `AppearanceSettings`。
pub(crate) fn load_appearance_settings(config: &ConfigManager) -> AppearanceSettings {
    config
        .get_settings(APPEARANCE_CONFIG_ID)
        .and_then(try_parse_appearance_settings)
        .unwrap_or_default()
}

/// 唤醒搜索窗的独立色板。
#[derive(Debug, Clone, Copy)]
pub struct SearchPalette {
    /// 主表面背景色。
    pub bg_primary: Hsla,
    /// 次级表面背景色（底栏、胶囊、次级徽章底座）。
    pub bg_secondary: Hsla,
    /// 主文本前景色（可执行候选标题、搜索框输入）。
    pub text_primary: Hsla,
    /// 次级文本前景色（副标题、快捷键提示、占位文案）。
    pub text_secondary: Hsla,
    /// 只读信息行标题前景色（主/次文本实色混色，比可执行候选轻半阶，兼容自定义背景图）。
    pub text_readonly: Hsla,
    /// 边框与轻分隔线颜色。
    pub border: Hsla,
    /// 主题强调色（默认朱砂红）。
    pub accent: Hsla,
    /// 匹配片段高亮色（派生自 `accent`，搭配字重抬升实现双通道辨识）。
    pub match_highlight: Hsla,
    /// 选中行背景色。
    pub hover_bg: Hsla,
    /// 未选中行悬停背景色。
    pub row_hover: Hsla,
    /// 告警与错误语义色。
    pub danger: Hsla,
    /// 成功语义色（用于重启核验后的更新完成提示等）。
    pub success: Hsla,
}

impl SearchPalette {
    /// 从强类型外观配置派生当前深浅模式的搜索窗色板，非法色值自动回落后端默认常量。
    /// 参数：`settings` - 强类型外观配置；`is_dark` - 是否处于深色模式。
    /// 返回：搜索窗独立色板。
    pub fn from_settings(settings: &AppearanceSettings, is_dark: bool) -> Self {
        let (
            (raw_bg, def_bg),
            (raw_sub, def_sub),
            (raw_fg, def_fg),
            (raw_muted, def_muted),
            (raw_border, def_border),
            (raw_accent, def_accent),
            (raw_hover, def_hover),
            danger,
            success,
        ) = if is_dark {
            (
                (&settings.dark_bg_primary, DEFAULT_DARK_BG_PRIMARY),
                (&settings.dark_bg_secondary, DEFAULT_DARK_BG_SECONDARY),
                (&settings.dark_text_primary, DEFAULT_DARK_TEXT_PRIMARY),
                (&settings.dark_text_secondary, DEFAULT_DARK_TEXT_SECONDARY),
                (&settings.dark_border_color, DEFAULT_DARK_BORDER_COLOR),
                (&settings.dark_accent_color, DEFAULT_DARK_ACCENT_COLOR),
                (&settings.dark_hover_color, DEFAULT_DARK_HOVER_COLOR),
                rgb(0xe5484d).into(),
                rgb(0x3fb950).into(),
            )
        } else {
            (
                (&settings.bg_primary, DEFAULT_BG_PRIMARY),
                (&settings.bg_secondary, DEFAULT_BG_SECONDARY),
                (&settings.text_primary, DEFAULT_TEXT_PRIMARY),
                (&settings.text_secondary, DEFAULT_TEXT_SECONDARY),
                (&settings.border_color, DEFAULT_BORDER_COLOR),
                (&settings.accent_color, DEFAULT_ACCENT_COLOR),
                (&settings.hover_color, DEFAULT_HOVER_COLOR),
                rgb(0xc62828).into(),
                rgb(0x1a7f37).into(),
            )
        };
        let pick = |raw: &str, default_css: &str| -> Hsla {
            parse_css_color(raw)
                .or_else(|| parse_css_color(default_css))
                .unwrap_or_else(|| rgb(0x000000).into())
        };
        let bg_primary = pick(raw_bg, def_bg);
        let bg_secondary = pick(raw_sub, def_sub);
        let text_primary = pick(raw_fg, def_fg);
        let text_secondary = pick(raw_muted, def_muted);
        let text_readonly = derive_readonly_text(text_primary, text_secondary);
        let border = pick(raw_border, def_border);
        let accent = pick(raw_accent, def_accent);
        let match_highlight = derive_match_highlight(accent, is_dark);
        let hover_bg = pick(raw_hover, def_hover);
        let row_hover = derive_subtle_hover(bg_primary, hover_bg, hover_bg);

        Self {
            bg_primary,
            bg_secondary,
            text_primary,
            text_secondary,
            text_readonly,
            border,
            accent,
            match_highlight,
            hover_bg,
            row_hover,
            danger,
            success,
        }
    }
}

/// 由主题强调色派生匹配片段高亮色：保持色相与饱和度，按明暗模式微调明度并锁定不透明，
/// 配合字重抬升在选中底与常规底上维持清晰对比度。
///
/// 参数：`accent` - 主题强调色；`is_dark` - 是否处于深色模式。
/// 返回：不透明的匹配高亮色；任一通道非有限值时回落 `accent`。
fn derive_match_highlight(accent: Hsla, is_dark: bool) -> Hsla {
    if !(accent.h.is_finite()
        && accent.s.is_finite()
        && accent.l.is_finite()
        && accent.a.is_finite())
    {
        return accent;
    }
    Hsla {
        l: if is_dark {
            accent.l.max(0.62)
        } else {
            accent.l.min(0.45)
        },
        a: 1.0,
        ..accent
    }
}

/// 由主/次前景色按 65%/35% 实色混色派生只读信息行标题色，避免半透明文字在背景图上透底发脏。
///
/// 参数：`primary` - 主文本色；`secondary` - 次级文本色。
/// 返回：对比度介于主次前景色之间的实色 `Hsla`；任一通道异常时回落 `primary`。
fn derive_readonly_text(primary: Hsla, secondary: Hsla) -> Hsla {
    let p: Rgba = primary.into();
    let s: Rgba = secondary.into();
    let mixed = Rgba {
        r: p.r * 0.65 + s.r * 0.35,
        g: p.g * 0.65 + s.g * 0.35,
        b: p.b * 0.65 + s.b * 0.35,
        a: p.a,
    };
    if mixed.r.is_finite() && mixed.g.is_finite() && mixed.b.is_finite() && mixed.a.is_finite() {
        mixed.into()
    } else {
        primary
    }
}

/// 在背景色与选中色之间派生轻柔悬停态（避免半透明自定义 hover 色被过度稀释）。
fn derive_subtle_hover(bg: Hsla, selected: Hsla, fallback: Hsla) -> Hsla {
    let bg_rgba: Rgba = bg.into();
    let sel_rgba: Rgba = selected.into();
    if sel_rgba.a < 0.99 {
        return Rgba {
            r: sel_rgba.r,
            g: sel_rgba.g,
            b: sel_rgba.b,
            a: (sel_rgba.a * 0.7).clamp(0.02, 1.0),
        }
        .into();
    }
    let mixed = Rgba {
        r: bg_rgba.r * 0.45 + sel_rgba.r * 0.55,
        g: bg_rgba.g * 0.45 + sel_rgba.g * 0.55,
        b: bg_rgba.b * 0.45 + sel_rgba.b * 0.55,
        a: 1.0,
    };
    if mixed.r.is_finite() && mixed.g.is_finite() && mixed.b.is_finite() {
        mixed.into()
    } else {
        fallback
    }
}

/// 解析常见 CSS 颜色字符串：`#RGB`、`#RRGGBB`、`#RRGGBBAA`、`rgb(r, g, b)`、`rgba(r, g, b, a)`。
pub fn parse_css_color(text: &str) -> Option<Hsla> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hex) = trimmed.strip_prefix('#') {
        return parse_hex(hex);
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgba(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return None;
        }
        let r = parse_u8_channel(parts[0])?;
        let g = parse_u8_channel(parts[1])?;
        let b = parse_u8_channel(parts[2])?;
        let a = parts[3].parse::<f32>().ok()?;
        if !a.is_finite() {
            return None;
        }
        return Some(
            Rgba {
                r,
                g,
                b,
                a: a.clamp(0.0, 1.0),
            }
            .into(),
        );
    }
    if let Some(inner) = lower.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 3 {
            return None;
        }
        let r = parse_u8_channel(parts[0])?;
        let g = parse_u8_channel(parts[1])?;
        let b = parse_u8_channel(parts[2])?;
        return Some(Rgba { r, g, b, a: 1.0 }.into());
    }
    None
}

fn parse_u8_channel(part: &str) -> Option<f32> {
    let value = part.parse::<f32>().ok()?;
    if !value.is_finite() {
        return None;
    }
    Some((value.clamp(0.0, 255.0)) / 255.0)
}

fn parse_hex(hex: &str) -> Option<Hsla> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some(
                Rgba {
                    r: r as f32 / 255.0,
                    g: g as f32 / 255.0,
                    b: b as f32 / 255.0,
                    a: 1.0,
                }
                .into(),
            )
        }
        6 => {
            let raw = u32::from_str_radix(hex, 16).ok()?;
            Some(rgb(raw).into())
        }
        8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some(
                Rgba {
                    r: r as f32 / 255.0,
                    g: g as f32 / 255.0,
                    b: b as f32 / 255.0,
                    a: a as f32 / 255.0,
                }
                .into(),
            )
        }
        _ => None,
    }
}

/// 将 `Hsla` 格式化为 CSS 十六进制颜色字符串。
///
/// 参数：color - 待格式化的颜色。
/// 返回：不透明（`a == 255`）时返回 `#rrggbb`，半透明或全透明（`a < 255`）时返回 `#rrggbbaa`（小写），
///       与 `parse_css_color` 无损往返。
pub fn format_css_color(color: Hsla) -> String {
    let rgba: Rgba = color.into();
    let channel = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    let r = channel(rgba.r);
    let g = channel(rgba.g);
    let b = channel(rgba.b);
    let a = channel(rgba.a);
    if a == 255 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
    }
}

/// 根据背景相对亮度选择可读前景色（白字 `#FFFFFF` 或墨黑 `#141414`）。
pub fn contrast_foreground(bg: Hsla) -> Hsla {
    let rgba: Rgba = bg.into();
    let luminance = 0.2126 * rgba.r + 0.7152 * rgba.g + 0.0722 * rgba.b;
    if luminance > 0.58 {
        rgb(0x141414).into()
    } else {
        rgb(0xffffff).into()
    }
}

/// 解析主题模式配置字符串与系统深浅状态。
pub fn resolve_is_dark(mode: &str, system_is_dark: impl FnOnce() -> bool) -> bool {
    match mode {
        "dark" => true,
        "light" => false,
        _ => system_is_dark(),
    }
}

/// 按指定主题模式字符串与宿主系统主题解析当前应生效的深浅模式。
///
/// 参数：`mode` - 主题模式字符串（`"dark"` / `"light"` / `"system"`）；`host_api` - 宿主执行节点。
/// 返回：深色模式返回 `true`，浅色模式或查询系统主题失败时返回 `false`。
pub(crate) fn resolve_mode_is_dark(mode: &str, host_api: &HostApi) -> bool {
    resolve_is_dark(mode, || match host_api.system_theme() {
        Ok(theme) => matches!(theme, SystemTheme::Dark),
        Err(error) => {
            tracing::warn!(error = %error, "查询系统主题失败，回退浅色模式");
            false
        }
    })
}

/// 从配置与宿主读取当前应生效的深浅模式（`system` 时经 `HostApi::system_theme()` 查询系统主题）。
/// 参数：`config` - 配置管理器；`host_api` - 宿主执行节点。
/// 返回：深色模式返回 `true`，浅色模式或查询系统主题失败时返回 `false`。
pub fn resolve_current_is_dark(config: &ConfigManager, host_api: &HostApi) -> bool {
    let settings = load_appearance_settings(config);
    resolve_mode_is_dark(&settings.theme, host_api)
}

/// 为全局 GPUI `Theme` 写入 Hare「纯墨灰阶 × 朱砂红」语义色板。
///
/// 参数：`theme` - 待写入的主题实例；`is_dark` - 是否处于深色模式。
pub(crate) fn apply_hare_theme_colors(theme: &mut Theme, is_dark: bool) {
    if is_dark {
        theme.colors.background = rgb(0x181818).into();
        theme.colors.foreground = rgb(0xececec).into();
        theme.colors.border = rgb(0x2b2b2b).into();
        theme.colors.input = rgb(0x3d3d3d).into();
        theme.colors.muted = rgb(0x282828).into();
        theme.colors.muted_foreground = rgb(0x8a8a8e).into();
        theme.colors.secondary = rgb(0x121212).into();
        theme.colors.secondary_hover = rgb(0x222222).into();
        theme.colors.secondary_active = rgb(0x2b2b2b).into();
        theme.colors.secondary_foreground = rgb(0xececec).into();
        let primary: Hsla = rgb(0xe55934).into();
        let primary_fg = contrast_foreground(primary);
        theme.colors.primary = primary;
        theme.colors.primary_hover = rgb(0xec6d4b).into();
        theme.colors.primary_active = rgb(0xcf4d2b).into();
        theme.colors.primary_foreground = primary_fg;
        theme.colors.button = rgb(0x212121).into();
        theme.colors.button_hover = rgb(0x282828).into();
        theme.colors.button_active = rgb(0x303030).into();
        theme.colors.button_foreground = rgb(0xececec).into();
        theme.colors.button_primary = primary;
        theme.colors.button_primary_hover = rgb(0xec6d4b).into();
        theme.colors.button_primary_active = rgb(0xcf4d2b).into();
        theme.colors.button_primary_foreground = primary_fg;
        theme.colors.button_secondary = rgb(0x212121).into();
        theme.colors.button_secondary_hover = rgb(0x282828).into();
        theme.colors.button_secondary_active = rgb(0x303030).into();
        theme.colors.button_secondary_foreground = rgb(0xececec).into();
        theme.colors.button_danger = rgb(0xe5484d).into();
        theme.colors.button_danger_hover = rgb(0xee6266).into();
        theme.colors.button_danger_active = rgb(0xcc3a3f).into();
        theme.colors.button_danger_foreground = rgb(0xffffff).into();
        theme.colors.button_warning = rgb(0xe5933a).into();
        theme.colors.button_warning_hover = rgb(0xeda454).into();
        theme.colors.button_warning_active = rgb(0xce7f2a).into();
        theme.colors.button_warning_foreground = rgb(0x141414).into();
        theme.colors.accent = rgb(0x282828).into();
        theme.colors.accent_foreground = rgb(0xececec).into();
        theme.colors.list = rgb(0x181818).into();
        theme.colors.list_hover = rgb(0x222222).into();
        theme.colors.list_active = rgb(0x282828).into();
        theme.colors.list_active_border = rgb(0x3d3d3d).into();
        theme.colors.list_even = rgb(0x181818).into();
        theme.colors.sidebar = rgb(0x121212).into();
        theme.colors.sidebar_foreground = rgb(0xececec).into();
        theme.colors.sidebar_accent = rgb(0x282828).into();
        theme.colors.sidebar_accent_foreground = rgb(0xececec).into();
        theme.colors.sidebar_border = rgb(0x2b2b2b).into();
        theme.colors.title_bar = rgb(0x121212).into();
        theme.colors.title_bar_border = rgb(0x2b2b2b).into();
        theme.colors.tab_bar = rgb(0x121212).into();
        theme.colors.tab_bar_segmented = rgb(0x282828).into();
        theme.colors.tab = rgb(0x181818).into();
        theme.colors.tab_active = rgb(0x181818).into();
        theme.colors.tab_foreground = rgb(0x8a8a8e).into();
        theme.colors.tab_active_foreground = rgb(0xececec).into();
        theme.colors.link = primary;
        theme.colors.link_hover = rgb(0xec6d4b).into();
        theme.colors.link_active = rgb(0xcf4d2b).into();
        theme.colors.ring = rgb(0xe55934).into();
        theme.colors.caret = rgb(0xe55934).into();
        theme.colors.switch = rgb(0x3d3d3d).into();
        theme.colors.switch_thumb = rgb(0xffffff).into();
        theme.colors.selection = rgb(0x3a3a3d).into();
        theme.colors.scrollbar = rgb(0x181818).into();
        theme.colors.scrollbar_thumb = rgb(0x383838).into();
        theme.colors.scrollbar_thumb_hover = rgb(0x525252).into();
        theme.colors.popover = rgb(0x212121).into();
        theme.colors.popover_foreground = rgb(0xececec).into();
        theme.colors.group_box = rgb(0x1e1e1e).into();
        theme.colors.group_box_foreground = rgb(0xececec).into();
        theme.colors.danger = rgb(0xe5484d).into();
        theme.colors.danger_hover = rgb(0xee6266).into();
        theme.colors.danger_active = rgb(0xcc3a3f).into();
        theme.colors.danger_foreground = rgb(0xffffff).into();
        theme.colors.warning = rgb(0xe5933a).into();
        theme.colors.warning_hover = rgb(0xeda454).into();
        theme.colors.warning_active = rgb(0xce7f2a).into();
        theme.colors.warning_foreground = rgb(0x141414).into();
    } else {
        theme.colors.background = rgb(0xffffff).into();
        theme.colors.foreground = rgb(0x141414).into();
        theme.colors.border = rgb(0xdfdfdf).into();
        theme.colors.input = rgb(0xc8c8cc).into();
        theme.colors.muted = rgb(0xebebed).into();
        theme.colors.muted_foreground = rgb(0x6e6e73).into();
        theme.colors.secondary = rgb(0xf4f4f4).into();
        theme.colors.secondary_hover = rgb(0xe8e8ec).into();
        theme.colors.secondary_active = rgb(0xdddde2).into();
        theme.colors.secondary_foreground = rgb(0x141414).into();
        let primary: Hsla = rgb(0xd94826).into();
        let primary_fg = contrast_foreground(primary);
        theme.colors.primary = primary;
        theme.colors.primary_hover = rgb(0xc53e1e).into();
        theme.colors.primary_active = rgb(0xae3519).into();
        theme.colors.primary_foreground = primary_fg;
        theme.colors.button = rgb(0xf4f4f4).into();
        theme.colors.button_hover = rgb(0xebebed).into();
        theme.colors.button_active = rgb(0xe2e2e5).into();
        theme.colors.button_foreground = rgb(0x141414).into();
        theme.colors.button_primary = primary;
        theme.colors.button_primary_hover = rgb(0xc53e1e).into();
        theme.colors.button_primary_active = rgb(0xae3519).into();
        theme.colors.button_primary_foreground = primary_fg;
        theme.colors.button_secondary = rgb(0xffffff).into();
        theme.colors.button_secondary_hover = rgb(0xf0f0f2).into();
        theme.colors.button_secondary_active = rgb(0xe5e5e8).into();
        theme.colors.button_secondary_foreground = rgb(0x141414).into();
        theme.colors.button_danger = rgb(0xc62828).into();
        theme.colors.button_danger_hover = rgb(0xb32020).into();
        theme.colors.button_danger_active = rgb(0x9a1a1a).into();
        theme.colors.button_danger_foreground = rgb(0xffffff).into();
        theme.colors.button_warning = rgb(0xb45309).into();
        theme.colors.button_warning_hover = rgb(0x9f4908).into();
        theme.colors.button_warning_active = rgb(0x883e06).into();
        theme.colors.button_warning_foreground = rgb(0xffffff).into();
        theme.colors.accent = rgb(0xebebed).into();
        theme.colors.accent_foreground = rgb(0x141414).into();
        theme.colors.list = rgb(0xffffff).into();
        theme.colors.list_hover = rgb(0xf0f0f2).into();
        theme.colors.list_active = rgb(0xebebed).into();
        theme.colors.list_active_border = rgb(0xc8c8cc).into();
        theme.colors.list_even = rgb(0xffffff).into();
        theme.colors.sidebar = rgb(0xf4f4f4).into();
        theme.colors.sidebar_foreground = rgb(0x141414).into();
        theme.colors.sidebar_accent = rgb(0xebebed).into();
        theme.colors.sidebar_accent_foreground = rgb(0x141414).into();
        theme.colors.sidebar_border = rgb(0xdfdfdf).into();
        theme.colors.title_bar = rgb(0xf4f4f4).into();
        theme.colors.title_bar_border = rgb(0xdfdfdf).into();
        theme.colors.tab_bar = rgb(0xf4f4f4).into();
        theme.colors.tab_bar_segmented = rgb(0xebebed).into();
        theme.colors.tab = rgb(0xffffff).into();
        theme.colors.tab_active = rgb(0xffffff).into();
        theme.colors.tab_foreground = rgb(0x6e6e73).into();
        theme.colors.tab_active_foreground = rgb(0x141414).into();
        theme.colors.link = primary;
        theme.colors.link_hover = rgb(0xc53e1e).into();
        theme.colors.link_active = rgb(0xae3519).into();
        theme.colors.ring = rgb(0xd94826).into();
        theme.colors.caret = rgb(0xd94826).into();
        theme.colors.switch = rgb(0xc8c8cc).into();
        theme.colors.switch_thumb = rgb(0xffffff).into();
        theme.colors.selection = rgb(0xdcdce2).into();
        theme.colors.scrollbar = rgb(0xffffff).into();
        theme.colors.scrollbar_thumb = rgb(0xd4d4d8).into();
        theme.colors.scrollbar_thumb_hover = rgb(0xa1a1aa).into();
        theme.colors.popover = rgb(0xffffff).into();
        theme.colors.popover_foreground = rgb(0x141414).into();
        theme.colors.group_box = rgb(0xfafafa).into();
        theme.colors.group_box_foreground = rgb(0x141414).into();
        theme.colors.danger = rgb(0xc62828).into();
        theme.colors.danger_hover = rgb(0xb32020).into();
        theme.colors.danger_active = rgb(0x9a1a1a).into();
        theme.colors.danger_foreground = rgb(0xffffff).into();
        theme.colors.warning = rgb(0xb45309).into();
        theme.colors.warning_hover = rgb(0x9f4908).into();
        theme.colors.warning_active = rgb(0x883e06).into();
        theme.colors.warning_foreground = rgb(0xffffff).into();
    }
}

/// 应用全局「纯墨灰阶 × 朱砂红」主题到 GPUI，并同步设置窗 Win32 DWM 与原生菜单深浅色模式。
/// 参数：state - 内核状态；host - GPUI 宿主；cx - GPUI 应用上下文。
/// 返回：当前是否处于深色模式。
pub fn apply_global_theme(state: &AppState, host: &GpuiHost, cx: &mut App) -> bool {
    let config = state.get_config_manager();
    let host_api = state.get_host_api();
    let is_dark = resolve_current_is_dark(&config, &host_api);
    let mode = if is_dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };

    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| {
        theme.font_size = px(16.);
        theme.mono_font_size = px(13.);
        theme.radius = px(6.);
        theme.radius_lg = px(8.);
        // Windows 11 / macOS 走 OS 原生装饰（Server）；Linux CSD 由 WindowBorder 呈现 8px 圆角并在贴边/最大化时自动归零。
        theme.window_radius = px(8.);
        theme.shadow = false;
        apply_hare_theme_colors(theme, is_dark);
    });
    host.sync_window_dark_mode(is_dark);
    is_dark
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_rgba_near(actual: Hsla, expected: Rgba) {
        let actual: Rgba = actual.into();
        assert!(
            (actual.r - expected.r).abs() < 0.015
                && (actual.g - expected.g).abs() < 0.015
                && (actual.b - expected.b).abs() < 0.015
                && (actual.a - expected.a).abs() < 0.015,
            "color mismatch: actual={actual:?}, expected={expected:?}"
        );
    }

    #[test]
    fn group_box_color_contrasts_with_background_in_light_and_dark_themes() {
        let mut light = Theme::default();
        apply_hare_theme_colors(&mut light, false);
        assert_rgba_near(light.colors.background, rgb(0xffffff));
        assert_rgba_near(light.colors.group_box, rgb(0xfafafa));
        assert_ne!(light.colors.group_box, light.colors.background);

        let mut dark = Theme::default();
        apply_hare_theme_colors(&mut dark, true);
        assert_rgba_near(dark.colors.background, rgb(0x181818));
        assert_rgba_near(dark.colors.group_box, rgb(0x1e1e1e));
        assert_ne!(dark.colors.group_box, dark.colors.background);
    }

    #[test]
    fn parse_css_color_supports_hex_rgb_and_rgba() {
        assert_rgba_near(
            parse_css_color("#fff").expect("#fff"),
            Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            },
        );
        assert_rgba_near(parse_css_color("#d94826").expect("#d94826"), rgb(0xd94826));
        assert_rgba_near(
            parse_css_color("#181818cc").expect("#181818cc"),
            Rgba {
                r: 0x18 as f32 / 255.0,
                g: 0x18 as f32 / 255.0,
                b: 0x18 as f32 / 255.0,
                a: 0xcc as f32 / 255.0,
            },
        );
        assert_rgba_near(
            parse_css_color("rgb(20, 20, 20)").expect("rgb"),
            rgb(0x141414),
        );
        assert_rgba_near(
            parse_css_color("rgba(0, 0, 0, 0.04)").expect("rgba dark"),
            Rgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.04,
            },
        );
        assert_rgba_near(
            parse_css_color("rgba(255,255,255,0.06)").expect("rgba light"),
            Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.06,
            },
        );
        assert!(parse_css_color("").is_none());
        assert!(parse_css_color("not-a-color").is_none());
        assert!(parse_css_color("#12345").is_none());
    }

    #[test]
    fn parse_css_color_rejects_non_ascii_and_signed_hex_without_panicking() {
        assert!(parse_css_color("#红").is_none());
        assert!(parse_css_color("#红绿ab").is_none());
        assert!(parse_css_color("#+12345").is_none());
        assert!(parse_css_color("#-12345").is_none());
    }

    #[test]
    fn resolve_is_dark_handles_all_modes() {
        assert!(resolve_is_dark("dark", || false));
        assert!(!resolve_is_dark("light", || true));
        assert!(resolve_is_dark("system", || true));
        assert!(!resolve_is_dark("system", || false));
        assert!(resolve_is_dark("unknown", || true));
    }

    #[test]
    fn search_palette_uses_ink_defaults_and_falls_back_on_invalid_config() {
        let defaults = AppearanceSettings::default();
        let light = SearchPalette::from_settings(&defaults, false);
        assert_rgba_near(light.bg_primary, rgb(0xffffff));
        assert_rgba_near(light.bg_secondary, rgb(0xf4f4f4));
        assert_rgba_near(light.text_primary, rgb(0x141414));
        assert_rgba_near(light.text_secondary, rgb(0x6e6e73));
        assert_rgba_near(light.border, rgb(0xdfdfdf));
        assert_rgba_near(light.accent, rgb(0xd94826));
        assert_rgba_near(light.hover_bg, rgb(0xebebed));

        let dark = SearchPalette::from_settings(&defaults, true);
        assert_rgba_near(dark.bg_primary, rgb(0x181818));
        assert_rgba_near(dark.bg_secondary, rgb(0x121212));
        assert_rgba_near(dark.text_primary, rgb(0xececec));
        assert_rgba_near(dark.text_secondary, rgb(0x8a8a8e));
        assert_rgba_near(dark.border, rgb(0x2b2b2b));
        assert_rgba_near(dark.accent, rgb(0xe55934));
        assert_rgba_near(dark.hover_bg, rgb(0x282828));

        let config = ConfigManager::new(std::path::PathBuf::new());
        let fallback = SearchPalette::from_settings(&load_appearance_settings(&config), true);
        assert_rgba_near(fallback.bg_primary, rgb(0x181818));
        assert_rgba_near(fallback.accent, rgb(0xe55934));

        let custom: AppearanceSettings = serde_json::from_value(serde_json::json!({
            "dark_bg_primary": "#111111",
            "dark_accent_color": "not-a-color",
            "dark_hover_color": "rgba(255,255,255,0.06)"
        }))
        .expect("deserialize partial AppearanceSettings");
        let parsed = SearchPalette::from_settings(&custom, true);
        assert_rgba_near(parsed.bg_primary, rgb(0x111111));
        assert_rgba_near(parsed.accent, rgb(0xe55934));
        assert_rgba_near(
            parsed.hover_bg,
            Rgba {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.06,
            },
        );
    }

    #[test]
    fn contrast_foreground_picks_readable_text_color() {
        assert_rgba_near(contrast_foreground(rgb(0xd94826).into()), rgb(0xffffff));
        assert_rgba_near(contrast_foreground(rgb(0xffee58).into()), rgb(0x141414));
    }

    #[test]
    fn color_css_roundtrip_opaque_translucent_and_fully_transparent() {
        let opaque = parse_css_color("#c0392b").unwrap();
        assert_eq!(format_css_color(opaque), "#c0392b");

        let translucent = parse_css_color("#18181b80").unwrap();
        let formatted = format_css_color(translucent);
        assert_eq!(formatted.len(), 9);
        let reparsed = parse_css_color(&formatted).unwrap();
        assert!((translucent.a - reparsed.a).abs() <= 1.0 / 255.0 + 1e-4);

        let transparent = parse_css_color("#ffffff00").unwrap();
        assert_eq!(format_css_color(transparent), "#ffffff00");
    }

    #[test]
    fn metrics_and_palette_derive_from_typed_appearance_settings() {
        use std::sync::{Arc, Mutex};

        use hare_core::core::config::appearance_settings::{
            APPEARANCE_CONFIG_ID, AppearanceSettings, DEFAULT_ACCENT_COLOR, DEFAULT_BG_PRIMARY,
            DEFAULT_BG_SECONDARY, DEFAULT_BORDER_COLOR, DEFAULT_DARK_ACCENT_COLOR,
            DEFAULT_DARK_BG_PRIMARY, DEFAULT_DARK_BG_SECONDARY, DEFAULT_DARK_BORDER_COLOR,
            DEFAULT_DARK_HOVER_COLOR, DEFAULT_DARK_TEXT_PRIMARY, DEFAULT_DARK_TEXT_SECONDARY,
            DEFAULT_HOVER_COLOR, DEFAULT_TEXT_PRIMARY, DEFAULT_TEXT_SECONDARY,
        };
        use hare_core::sdk::{HostApi, HostApiError};
        use hare_plugin_api::config::{
            ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
        };
        use hare_plugin_api::mock::helpers::mock_platform_services;
        use hare_plugin_api::mock::{StubModelService, StubParameterResolver, StubStorageService};
        use hare_plugin_api::services::resource::AppResourceService;
        use hare_plugin_api::services::theme::{Theme as ApiTheme, ThemeProvider};
        use hare_plugin_api::services::timer::TokioTimerManager;

        /// 固定返回指定系统主题的测试桩（仅限本测试函数内构造 mock HostApi 使用）。
        struct FixedThemeProvider {
            /// 预设返回的系统主题。
            theme: ApiTheme,
        }

        impl ThemeProvider for FixedThemeProvider {
            fn current_system_theme(&self) -> Result<ApiTheme, HostApiError> {
                Ok(self.theme)
            }
        }

        /// 内存日志捕获订阅器（仅限本测试函数内使用，断言反序列化失败时记录 `tracing::warn!`）。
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
                    /// 提取日志事件调试字段（仅限本捕获器内部使用）。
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

        /// 测试用可配置外观桩（仅限本测试函数内使用，可注入缺损或类型错误的 JSON）。
        struct AppearanceStub {
            /// 组件身份元数据。
            core: ComponentCore,
            /// 受测试注入的配置 JSON 载荷。
            payload: serde_json::Value,
        }

        impl Configurable for AppearanceStub {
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

        let build_host_api = |sys_theme: ApiTheme| -> Arc<HostApi> {
            let mut platform = mock_platform_services();
            platform.theme_provider = Arc::new(FixedThemeProvider { theme: sys_theme });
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
                    .expect("构建测试 HostApi 失败"),
            )
        };

        // 1. AppearanceSettings::default() 派生的 SearchPalette 与后端唯一权威默认值完全一致
        let defaults = AppearanceSettings::default();
        let light = SearchPalette::from_settings(&defaults, false);
        assert_eq!(format_css_color(light.bg_primary), DEFAULT_BG_PRIMARY);
        assert_eq!(format_css_color(light.bg_secondary), DEFAULT_BG_SECONDARY);
        assert_eq!(format_css_color(light.text_primary), DEFAULT_TEXT_PRIMARY);
        assert_eq!(
            format_css_color(light.text_secondary),
            DEFAULT_TEXT_SECONDARY
        );
        assert_eq!(format_css_color(light.border), DEFAULT_BORDER_COLOR);
        assert_eq!(format_css_color(light.accent), DEFAULT_ACCENT_COLOR);
        assert_eq!(format_css_color(light.hover_bg), DEFAULT_HOVER_COLOR);

        let dark = SearchPalette::from_settings(&defaults, true);
        assert_eq!(format_css_color(dark.bg_primary), DEFAULT_DARK_BG_PRIMARY);
        assert_eq!(
            format_css_color(dark.bg_secondary),
            DEFAULT_DARK_BG_SECONDARY
        );
        assert_eq!(
            format_css_color(dark.text_primary),
            DEFAULT_DARK_TEXT_PRIMARY
        );
        assert_eq!(
            format_css_color(dark.text_secondary),
            DEFAULT_DARK_TEXT_SECONDARY
        );
        assert_eq!(format_css_color(dark.border), DEFAULT_DARK_BORDER_COLOR);
        assert_eq!(format_css_color(dark.accent), DEFAULT_DARK_ACCENT_COLOR);
        assert_eq!(format_css_color(dark.hover_bg), DEFAULT_DARK_HOVER_COLOR);

        // 只读信息行标题色为不透明实色，且亮度严格介于主/次文本色之间。
        let luminance = |c: Hsla| {
            let rgba: Rgba = c.into();
            0.2126 * rgba.r + 0.7152 * rgba.g + 0.0722 * rgba.b
        };
        let light_ro: Rgba = light.text_readonly.into();
        let dark_ro: Rgba = dark.text_readonly.into();
        assert!((light_ro.a - 1.0).abs() < 1e-4);
        assert!((dark_ro.a - 1.0).abs() < 1e-4);
        assert!(luminance(light.text_primary) < luminance(light.text_readonly));
        assert!(luminance(light.text_readonly) < luminance(light.text_secondary));
        assert!(luminance(dark.text_primary) > luminance(dark.text_readonly));
        assert!(luminance(dark.text_readonly) > luminance(dark.text_secondary));

        // 匹配高亮色派生自强调色且完全不透明，浅色更深、深色更亮以保障对比度。
        assert!((light.match_highlight.a - 1.0).abs() < 1e-4);
        assert!((dark.match_highlight.a - 1.0).abs() < 1e-4);
        assert!((light.match_highlight.h - light.accent.h).abs() < 1e-4);
        assert!((dark.match_highlight.h - dark.accent.h).abs() < 1e-4);
        assert!(light.match_highlight.l <= 0.45 + 1e-4);
        assert!(dark.match_highlight.l >= 0.62 - 1e-4);

        // 2. HostApi::system_theme 与 resolve_current_is_dark(&ConfigManager, &HostApi) 覆盖明/暗/跟随系统三种模式
        let host_light = build_host_api(ApiTheme::Light);
        let host_dark = build_host_api(ApiTheme::Dark);
        assert_eq!(host_light.system_theme().unwrap(), ApiTheme::Light);
        assert_eq!(host_dark.system_theme().unwrap(), ApiTheme::Dark);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let register_payload = |dir_name: &str, payload: serde_json::Value| -> ConfigManager {
            let cm = ConfigManager::new(std::env::temp_dir().join(dir_name));
            rt.block_on(cm.register(Arc::new(AppearanceStub {
                core: ComponentCore::new(
                    APPEARANCE_CONFIG_ID.to_string(),
                    "外观".to_string(),
                    String::new(),
                    ComponentType::Core,
                    0,
                ),
                payload,
            })))
            .unwrap();
            cm
        };

        let cm_light = register_payload(
            "hare-theme-light-mode",
            serde_json::json!({ "theme": "light" }),
        );
        assert!(!resolve_current_is_dark(&cm_light, &host_dark));

        let cm_dark = register_payload(
            "hare-theme-dark-mode",
            serde_json::json!({ "theme": "dark" }),
        );
        assert!(resolve_current_is_dark(&cm_dark, &host_light));

        let cm_system = register_payload(
            "hare-theme-system-mode",
            serde_json::json!({ "theme": "system" }),
        );
        assert!(!resolve_current_is_dark(&cm_system, &host_light));
        assert!(resolve_current_is_dark(&cm_system, &host_dark));

        // 3. 缺损/非法 JSON 安全回落并记录 tracing::warn!
        let cm_corrupt = register_payload(
            "hare-theme-corrupt-json",
            serde_json::json!({ "theme": 12345, "dark_bg_primary": false }),
        );
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let subscriber = WarnCapture {
            warnings: Arc::clone(&warnings),
        };
        tracing::subscriber::with_default(subscriber, || {
            assert!(resolve_current_is_dark(&cm_corrupt, &host_dark));
            assert!(!resolve_current_is_dark(&cm_corrupt, &host_light));
            let fallback_palette =
                SearchPalette::from_settings(&load_appearance_settings(&cm_corrupt), true);
            assert_eq!(
                format_css_color(fallback_palette.bg_primary),
                DEFAULT_DARK_BG_PRIMARY
            );
        });
        assert!(
            !warnings.lock().expect("warn lock").is_empty(),
            "反序列化 appearance-config 失败时必须记录 tracing::warn!"
        );

        for dir_name in [
            "hare-theme-light-mode",
            "hare-theme-dark-mode",
            "hare-theme-system-mode",
            "hare-theme-corrupt-json",
        ] {
            let _ = std::fs::remove_dir_all(std::env::temp_dir().join(dir_name));
        }
    }
}
