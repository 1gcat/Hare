//! 翻译插件内置面板：解析后端翻译载荷并按词典印刷级排版渲染。
//!
//! 遵循 GPUI Kit Design Guides 与「纯墨灰阶 × 朱砂红」：
//! - 全部色彩来自 `SearchPalette` 语义色板，兼容浅/深模式与自定义配色；
//! - 全部间距与字阶基于 `rem`，通过 1px 细线与清晰对齐脊组织信息，避免卡片套娃；
//! - 完整覆盖 `empty`、`ready`、`ok`、`error` 及真实异步在途加载态。

use gpui_kit::base::StyledExt as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{AnyElement, App, IntoElement, ParentElement, Pixels, Styled, div, rems};
use hare_core::state::app_state::AppState;
use serde_json::Value;

use crate::theme::SearchPalette;

use super::view::tr;

/// 更多释义最大展示条数（与后端 `MAX_MORE_SENSES` 契约一致）。
const MAX_DISPLAY_SENSES: usize = 4;

/// 主译文采用大字英雄排版的单行字符数阈值；超出或含换行时切换为舒适正文排版。
const HERO_TEXT_MAX_CHARS: usize = 36;

/// 翻译面板的展示状态。
///
/// 仅限 `app/src/search/translator.rs` 内使用，由后端 `panel.data["status"]` 派生。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranslatorStatus {
    /// 空输入引导态（用户仅输入触发词，尚无待译文本）。
    Empty,
    /// 待确认态（按 Enter 模式下等待用户确认触发翻译）。
    Ready,
    /// 翻译成功态（展示主译文及可选音标、计算机释义与更多释义）。
    Ok,
    /// 翻译失败态（展示报错信息与恢复提示）。
    Error,
}

/// 翻译查询元信息（源语言、目标语言与待译原文）。
///
/// 仅限本模块内使用，用于渲染顶部元信息条。
#[derive(Debug, Clone, PartialEq, Eq)]
struct TranslatorQuery {
    /// 源语言码（`auto` 表示自动检测）。
    source: String,
    /// 目标语言码。
    target: String,
    /// 待翻译原文。
    text: String,
}

/// 单条补充释义（可选词性/领域标签 + 释义正文）。
///
/// 仅限本模块内使用，由 `primary.moreSenses` 解析。
#[derive(Debug, Clone, PartialEq, Eq)]
struct TranslatorSense {
    /// 可选词性或领域标签（如 `v.`、`n.`）；无标签时为 None。
    label: Option<String>,
    /// 释义文本（保证非空）。
    text: String,
}

/// 主翻译结果条目。
///
/// 仅限本模块内使用，由 `panel.data["primary"]` 解析。
#[derive(Debug, Clone, PartialEq, Eq)]
struct TranslatorEntry {
    /// 主译文文本。
    text: String,
    /// 可选音标或读音。
    phonetic: Option<String>,
    /// 可选计算机/IT 领域释义。
    computer_sense: Option<String>,
    /// 补充释义列表（最多 `MAX_DISPLAY_SENSES` 条）。
    more_senses: Vec<TranslatorSense>,
    /// 可选检测到的源语言码。
    detected_source: Option<String>,
    /// 可选条目级错误信息。
    error: Option<String>,
}

/// 翻译面板的只读展示快照。
///
/// 仅限本模块内使用，直接由后端 `panel.data` JSON 投影，不保存任何副本状态。
#[derive(Debug, Clone, PartialEq, Eq)]
struct TranslatorPanelData {
    /// 当前面板状态。
    status: TranslatorStatus,
    /// 查询元信息；空引导态或解析错误时为 None。
    query: Option<TranslatorQuery>,
    /// 主译结果；非成功态为 None。
    primary: Option<TranslatorEntry>,
    /// 提示或错误消息；无消息时为 None。
    message: Option<String>,
}

impl TranslatorPanelData {
    /// 从后端 `CustomPanel.data` 解析只读翻译面板快照。
    ///
    /// 参数：value - 后端下发的面板 JSON 数据。
    /// 返回：规范化后的展示结构（空白可选字段归一化为 None，更多释义截断至上限）。
    fn from_json(value: &Value) -> Self {
        let raw_status = value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("empty");
        let query = value.get("query").and_then(parse_query);
        let primary = value.get("primary").and_then(parse_entry);
        let message = non_empty_str(value.get("message"));

        let status = match raw_status {
            "empty" => TranslatorStatus::Empty,
            "ready" => TranslatorStatus::Ready,
            "error" => TranslatorStatus::Error,
            "ok" | "partial" => {
                let has_text = primary
                    .as_ref()
                    .is_some_and(|entry| !entry.text.is_empty() && entry.error.is_none());
                if has_text {
                    TranslatorStatus::Ok
                } else {
                    TranslatorStatus::Error
                }
            }
            _ => TranslatorStatus::Empty,
        };

        Self {
            status,
            query,
            primary,
            message,
        }
    }

    /// 计算展示用的源语言码（当 `query.source` 为 `auto` 且返回了 `detected_source` 时优先展示识别结果）。
    fn effective_source(&self) -> Option<&str> {
        let query = self.query.as_ref()?;
        if query.source.eq_ignore_ascii_case("auto")
            && let Some(detected) = self
                .primary
                .as_ref()
                .and_then(|entry| entry.detected_source.as_deref())
        {
            return Some(detected);
        }
        Some(query.source.as_str())
    }
}

/// 渲染翻译插件面板正文。
///
/// 参数：data - 后端 `CustomPanel.data`；loading - 是否有真实翻译请求在途；
///       palette - 搜索窗色板；state - 应用状态（用于 i18n）；cx - GPUI 应用上下文。
/// 返回：可直接挂载到 `panel-body` 的渲染元素。
pub(super) fn render_translator_panel(
    data: &Value,
    loading: bool,
    palette: SearchPalette,
    state: &AppState,
    cx: &App,
) -> AnyElement {
    let parsed = TranslatorPanelData::from_json(data);
    let mono = cx.theme().mono_font_family.clone();
    let radius = cx.theme().radius;

    match parsed.status {
        TranslatorStatus::Empty => render_empty_state(palette, state, mono),
        TranslatorStatus::Ready => render_ready_state(&parsed, loading, palette, state),
        TranslatorStatus::Error => render_error_state(&parsed, loading, palette, state),
        TranslatorStatus::Ok => render_ok_state(&parsed, loading, palette, state, mono, radius),
    }
}

/// 渲染空引导态：标题、简短说明与两列对齐的语法示例。
fn render_empty_state(
    palette: SearchPalette,
    state: &AppState,
    mono: gpui_kit::SharedString,
) -> AnyElement {
    let hint = tr(state, "translator.usageHint");
    let hint = hint.trim_end_matches([':', '：']).to_string();
    let examples = [
        ("fy hello", tr(state, "translator.usageAutoDetect")),
        ("fy @en 你好", tr(state, "translator.usageSpecifyTarget")),
        ("fy @zh @en hello", tr(state, "translator.usageSpecifyBoth")),
    ];
    let total = examples.len();

    v_flex()
        .w_full()
        .gap_3()
        .child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_base()
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .child(tr(state, "translator.title")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(palette.text_secondary)
                        .child(hint),
                ),
        )
        .child(
            v_flex()
                .w_full()
                .border_t_1()
                .border_color(palette.border)
                .children(examples.into_iter().enumerate().map(|(ix, (cmd, desc))| {
                    h_flex()
                        .w_full()
                        .items_baseline()
                        .gap_4()
                        .py_2()
                        .when(ix + 1 < total, |this| {
                            this.border_b_1().border_color(palette.border)
                        })
                        .child(
                            div()
                                .w(rems(10.5))
                                .flex_shrink_0()
                                .font_family(mono.clone())
                                .text_xs()
                                .font_medium()
                                .text_color(palette.text_primary)
                                .child(cmd),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(palette.text_secondary)
                                .child(desc),
                        )
                })),
        )
        .into_any_element()
}

/// 渲染按 Enter 模式待确认态：保留元信息条，未发请求时显示确认提示，在途时切换为 Spinner。
fn render_ready_state(
    data: &TranslatorPanelData,
    loading: bool,
    palette: SearchPalette,
    state: &AppState,
) -> AnyElement {
    let mut root = v_flex().w_full().gap_3();
    if let Some(header) = render_meta_header(data, false, palette, state) {
        root = root.child(header);
    }

    let body = if loading {
        h_flex()
            .py_2()
            .items_center()
            .gap_2()
            .child(Spinner::new().small().color(palette.text_secondary))
            .child(
                div()
                    .text_sm()
                    .text_color(palette.text_secondary)
                    .child(tr(state, "translator.translating")),
            )
    } else {
        h_flex().py_2().items_center().child(
            div()
                .text_sm()
                .text_color(palette.text_secondary)
                .child(tr(state, "translator.pressEnterToTranslate")),
        )
    };

    root.child(body).into_any_element()
}

/// 渲染错误态：有原文时保留顶部元信息条，正文展示图标 + 完整错误文案与重试提示。
fn render_error_state(
    data: &TranslatorPanelData,
    loading: bool,
    palette: SearchPalette,
    state: &AppState,
) -> AnyElement {
    let error_text = data
        .primary
        .as_ref()
        .and_then(|entry| entry.error.clone())
        .or_else(|| data.message.clone())
        .unwrap_or_else(|| tr(state, "translator.translateFailed"));

    let mut root = v_flex().w_full().gap_3();
    if let Some(header) = render_meta_header(data, loading, palette, state) {
        root = root.child(header);
    }

    root = root.child(
        v_flex()
            .w_full()
            .gap_2()
            .pt_1()
            .child(
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2()
                    .child(
                        div().pt(rems(0.125)).flex_shrink_0().child(
                            Icon::new(IconName::CircleAlert)
                                .small()
                                .text_color(palette.danger),
                        ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .line_height(rems(1.45))
                            .text_color(palette.danger)
                            .child(error_text),
                    ),
            )
            .when(data.query.is_some() && !loading, |this| {
                this.child(
                    div()
                        .pl(rems(1.5))
                        .text_xs()
                        .text_color(palette.text_secondary)
                        .child(tr(state, "translator.pressEnterToRetry")),
                )
            }),
    );

    root.into_any_element()
}

/// 渲染翻译成功态：元信息条 → 主译文与音标 → 计算机释义带 → 细线分隔的更多释义对齐列表。
fn render_ok_state(
    data: &TranslatorPanelData,
    loading: bool,
    palette: SearchPalette,
    state: &AppState,
    mono: gpui_kit::SharedString,
    radius: Pixels,
) -> AnyElement {
    let Some(entry) = data.primary.as_ref() else {
        return render_error_state(data, loading, palette, state);
    };

    let mut root = v_flex().w_full().gap_3();
    if let Some(header) = render_meta_header(data, loading, palette, state) {
        root = root.child(header);
    }

    // 主译文与音标块：短词用英雄大字，长句/多行切回舒适正文行高。
    let compact = is_compact_translation(&entry.text);
    let primary_block = v_flex()
        .w_full()
        .gap_1()
        .pt_0p5()
        .child(
            div()
                .w_full()
                .text_color(palette.text_primary)
                .when(compact, |this| {
                    this.text_size(rems(1.5))
                        .line_height(rems(2.0))
                        .font_semibold()
                })
                .when(!compact, |this| {
                    this.text_size(rems(1.0625))
                        .line_height(rems(1.6))
                        .font_medium()
                })
                .child(entry.text.clone()),
        )
        .when_some(entry.phonetic.clone(), |this, phonetic| {
            this.child(
                div()
                    .font_family(mono.clone())
                    .text_xs()
                    .text_color(palette.text_secondary)
                    .child(phonetic),
            )
        });
    root = root.child(primary_block);

    // 计算机/IT 领域释义：单一克制的次级平面信息带，朱砂红仅用于领域标识。
    if let Some(computer_sense) = entry.computer_sense.clone() {
        root = root.child(
            h_flex()
                .w_full()
                .items_start()
                .gap_2p5()
                .px_3()
                .py_2()
                .rounded(radius)
                .bg(palette.bg_secondary)
                .border_1()
                .border_color(palette.border)
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_1()
                        .pt(rems(0.125))
                        .child(Icon::new(IconName::Cpu).xsmall().text_color(palette.accent))
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .text_color(palette.accent)
                                .child(tr(state, "translator.computerSense")),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .line_height(rems(1.4))
                        .text_color(palette.text_primary)
                        .child(computer_sense),
                ),
        );
    }

    // 更多释义：1px 顶部细线分隔，有词性标签时使用固定宽度左列保持对齐脊。
    if !entry.more_senses.is_empty() {
        let has_labels = entry.more_senses.iter().any(|sense| sense.label.is_some());
        root = root.child(
            v_flex()
                .w_full()
                .gap_2()
                .pt_3()
                .border_t_1()
                .border_color(palette.border)
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(palette.text_secondary)
                        .child(tr(state, "translator.moreSenses")),
                )
                .child(
                    v_flex()
                        .w_full()
                        .gap_1p5()
                        .children(entry.more_senses.iter().map(|sense| {
                            h_flex()
                                .w_full()
                                .items_baseline()
                                .gap_2p5()
                                .when(has_labels, |this| {
                                    this.child(
                                        div()
                                            .w(rems(3.5))
                                            .flex_shrink_0()
                                            .truncate()
                                            .font_family(mono.clone())
                                            .text_xs()
                                            .text_color(palette.text_secondary)
                                            .child(sense.label.clone().unwrap_or_default()),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .line_height(rems(1.4))
                                        .text_color(palette.text_secondary)
                                        .child(sense.text.clone()),
                                )
                        })),
                ),
        );
    }

    root.into_any_element()
}

/// 渲染顶部元信息条：语言方向、单行截断原文与可选右侧在途加载指示。
///
/// 参数：data - 翻译面板快照；loading - 是否在右侧展示在途加载态；palette - 色板；state - 应用状态。
/// 返回：存在查询元信息时返回元素，否则返回 None。
fn render_meta_header(
    data: &TranslatorPanelData,
    loading: bool,
    palette: SearchPalette,
    state: &AppState,
) -> Option<AnyElement> {
    let query = data.query.as_ref()?;
    let auto_label = tr(state, "translator.autoDetect");
    let source = format_language_label(
        data.effective_source().unwrap_or(&query.source),
        &auto_label,
    );
    let target = format_language_label(&query.target, &auto_label);

    Some(
        h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_3()
            .pb_2p5()
            .border_b_1()
            .border_color(palette.border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .font_medium()
                            .text_color(palette.text_secondary)
                            .child(source)
                            .child(
                                Icon::new(IconName::ArrowRight)
                                    .xsmall()
                                    .text_color(palette.text_secondary),
                            )
                            .child(target),
                    )
                    .when(!query.text.is_empty(), |this| {
                        this.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(palette.text_secondary)
                                .child("·"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(palette.text_secondary)
                                .child(query.text.clone()),
                        )
                    }),
            )
            .when(loading, |this| {
                this.child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_1p5()
                        .child(Spinner::new().xsmall().color(palette.text_secondary))
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.text_secondary)
                                .child(tr(state, "translator.translating")),
                        ),
                )
            })
            .into_any_element(),
    )
}

/// 从 JSON 值提取非空去首尾空白的字符串。
fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// 解析 `panel.data["query"]` 对象。
fn parse_query(value: &Value) -> Option<TranslatorQuery> {
    let obj = value.as_object()?;
    let source = non_empty_str(obj.get("source")).unwrap_or_else(|| "auto".to_string());
    let target = non_empty_str(obj.get("target"))?;
    let text = obj
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    Some(TranslatorQuery {
        source,
        target,
        text,
    })
}

/// 解析 `panel.data["primary"]` 条目。
fn parse_entry(value: &Value) -> Option<TranslatorEntry> {
    let obj = value.as_object()?;
    let text = non_empty_str(obj.get("text")).unwrap_or_default();
    let phonetic = non_empty_str(obj.get("phonetic"));
    let computer_sense = non_empty_str(obj.get("computerSense"));
    let detected_source = non_empty_str(obj.get("detectedSource"));
    let error = non_empty_str(obj.get("error"));
    let more_senses = obj
        .get("moreSenses")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let obj = item.as_object()?;
                    let text = non_empty_str(obj.get("text"))?;
                    let label = non_empty_str(obj.get("label"));
                    Some(TranslatorSense { label, text })
                })
                .take(MAX_DISPLAY_SENSES)
                .collect()
        })
        .unwrap_or_default();

    Some(TranslatorEntry {
        text,
        phonetic,
        computer_sense,
        more_senses,
        detected_source,
        error,
    })
}

/// 判断译文是否适合大字英雄排版（单行且不超过 `HERO_TEXT_MAX_CHARS` 字符）。
fn is_compact_translation(text: &str) -> bool {
    !text.contains('\n') && text.chars().count() <= HERO_TEXT_MAX_CHARS
}

/// 将语言代码格式化为可读语言名称；`auto` 使用本地化文案，未知代码原样返回。
fn format_language_label(code: &str, auto_label: &str) -> String {
    if code.eq_ignore_ascii_case("auto") {
        return auto_label.to_string();
    }
    match code {
        "zh" => "简体中文".to_string(),
        "zh-TR" => "繁體中文".to_string(),
        "yue" => "粵語".to_string(),
        "en" => "English".to_string(),
        "ja" => "日本語".to_string(),
        "ko" => "한국어".to_string(),
        "fr" => "Français".to_string(),
        "de" => "Deutsch".to_string(),
        "es" => "Español".to_string(),
        "pt" => "Português".to_string(),
        "ru" => "Русский".to_string(),
        "ar" => "العربية".to_string(),
        "th" => "ไทย".to_string(),
        "vi" => "Tiếng Việt".to_string(),
        "it" => "Italiano".to_string(),
        "tr" => "Türkçe".to_string(),
        "ms" => "Bahasa Melayu".to_string(),
        "id" => "Bahasa Indonesia".to_string(),
        "nl" => "Nederlands".to_string(),
        "pl" => "Polski".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_full_ok_payload_with_phonetic_computer_sense_and_more_senses() {
        let data = json!({
            "query": {
                "text": "cache",
                "source": "auto",
                "target": "zh",
                "raw": "cache"
            },
            "primary": {
                "providerId": "host-model",
                "providerName": "宿主模型",
                "text": "缓存",
                "phonetic": " /kæʃ/ ",
                "computerSense": "高速缓冲存储器",
                "moreSenses": [
                    { "label": "v.", "text": "存入缓存" },
                    { "label": "n.", "text": "隐藏处" },
                    { "label": "", "text": "秘藏物" },
                    { "label": "n.", "text": "地窖" },
                    { "label": "n.", "text": "超出上限会被截断" }
                ],
                "detectedSource": "en",
                "error": null
            },
            "status": "ok",
            "message": null
        });

        let parsed = TranslatorPanelData::from_json(&data);
        assert_eq!(parsed.status, TranslatorStatus::Ok);
        assert_eq!(parsed.effective_source(), Some("en"));
        let entry = parsed.primary.expect("primary 应存在");
        assert_eq!(entry.text, "缓存");
        assert_eq!(entry.phonetic.as_deref(), Some("/kæʃ/"));
        assert_eq!(entry.computer_sense.as_deref(), Some("高速缓冲存储器"));
        assert_eq!(entry.more_senses.len(), MAX_DISPLAY_SENSES);
        assert_eq!(entry.more_senses[0].label.as_deref(), Some("v."));
        assert_eq!(entry.more_senses[2].label, None);
    }

    #[test]
    fn parses_empty_ready_and_error_states() {
        let empty = TranslatorPanelData::from_json(&json!({
            "query": null,
            "primary": null,
            "status": "empty",
            "message": "用法提示"
        }));
        assert_eq!(empty.status, TranslatorStatus::Empty);
        assert!(empty.query.is_none());

        let ready = TranslatorPanelData::from_json(&json!({
            "query": { "text": "hello", "source": "auto", "target": "zh" },
            "primary": null,
            "status": "ready",
            "message": "按 Enter 翻译"
        }));
        assert_eq!(ready.status, TranslatorStatus::Ready);
        assert_eq!(ready.effective_source(), Some("auto"));

        let err = TranslatorPanelData::from_json(&json!({
            "query": { "text": "hello", "source": "en", "target": "zh" },
            "primary": null,
            "status": "error",
            "message": "翻译超时，请重试"
        }));
        assert_eq!(err.status, TranslatorStatus::Error);
        assert_eq!(err.message.as_deref(), Some("翻译超时，请重试"));
    }

    #[test]
    fn typography_scale_switches_for_long_or_multiline_translations() {
        assert!(is_compact_translation("缓存"));
        assert!(is_compact_translation("缓存失效策略使用 LRU 淘汰"));
        assert!(!is_compact_translation("第一行\n第二行"));
        assert!(!is_compact_translation(
            "这是一段超过三十六个字符的较长中文译文内容，应当回落到舒适的正文字号与行高。"
        ));
    }

    #[test]
    fn formats_known_and_auto_language_labels() {
        assert_eq!(format_language_label("auto", "自动检测"), "自动检测");
        assert_eq!(format_language_label("zh", "自动检测"), "简体中文");
        assert_eq!(format_language_label("zh-TR", "自动检测"), "繁體中文");
        assert_eq!(format_language_label("en", "Auto"), "English");
        assert_eq!(format_language_label("xx", "Auto"), "xx");
    }
}
