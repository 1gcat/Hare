//! 搜索候选项隐藏方式选择流与排除规则提交。

use gpui_kit::component::input::InputState;
use gpui_kit::{AppContext as _, Context, Window};
use hare_core::core::config::exclusion_settings::ExclusionKind;
use hare_core::plugin_framework::CandidateExcludeOptions;
use hare_core::runtime;

use super::model::{available_exclude_kinds, ExcludeState};
use super::view::{tr, SearchView};

/// 根据候选项可用隐藏方式在选项列表中循环步进。
///
/// 参数：`options` - 候选项支持的排除能力元数据；`current` - 当前选中的隐藏方式；`delta` - 步进方向（`-1` / `+1`）。
/// 返回：步进后的隐藏方式。
fn cycle_exclude_kind(
    options: &CandidateExcludeOptions,
    current: ExclusionKind,
    delta: i32,
) -> ExclusionKind {
    let kinds = available_exclude_kinds(options);
    let idx = kinds.iter().position(|kind| *kind == current).unwrap_or(0) as i32;
    let next = (idx + delta).rem_euclid(kinds.len() as i32) as usize;
    kinds[next]
}

/// 校验当前隐藏规则的输入是否允许提交。
///
/// 参数：`kind` - 选中的隐藏方式；`keyword` - 关键词输入框文本。
/// 返回：非 `Contains` 或关键词去空白非空时返回 `true`。
fn is_exclude_input_valid(kind: ExclusionKind, keyword: &str) -> bool {
    kind != ExclusionKind::Contains || !keyword.trim().is_empty()
}

impl SearchView {
    /// 打开隐藏方式选择面板。
    /// 参数：window/cx - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn open_exclude(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.list_plugin_id.is_some() {
            return;
        }
        let Some(item) = self.results.get(self.selected) else {
            return;
        };
        if item.plugin_trigger.is_some() {
            return;
        }
        let options = match self
            .state
            .get_session_dispatcher()
            .candidate_exclude_options(item.id, self.candidate_generation)
        {
            Ok(options) => options,
            Err(error) => {
                self.status = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let keyword = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(&self.state, "search.excludeKeywordPlaceholder"))
        });
        self.exclude = Some(ExcludeState {
            candidate_id: item.id,
            title: item.title.clone(),
            options,
            kind: ExclusionKind::Exact,
            keyword,
        });
        self.ensure_valid_focus(window, cx);
        self.resize(window);
        cx.notify();
    }

    /// 切换隐藏方式并同步焦点：切入「包含关键词」聚焦关键词输入框，离开则回到根句柄避免悬空焦点。
    ///
    /// 参数：`kind` - 目标隐藏方式；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn set_exclude_kind(
        &mut self,
        kind: ExclusionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(exclude) = self.exclude.as_mut() else {
            return;
        };
        exclude.kind = kind;
        self.ensure_valid_focus(window, cx);
        cx.notify();
    }

    /// 在可用的隐藏方式间循环并同步焦点。
    ///
    /// 参数：`delta` - 步进方向（`-1` / `+1`）；`window`/`cx` - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn move_exclude_kind(
        &mut self,
        delta: i32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(exclude) = self.exclude.as_ref() else {
            return;
        };
        let next = cycle_exclude_kind(&exclude.options, exclude.kind, delta);
        self.set_exclude_kind(next, window, cx);
    }

    /// 提交隐藏规则并关闭面板。
    /// 参数：window/cx - GPUI 窗口与视图上下文。
    /// 返回：无。
    pub(super) fn apply_exclude(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(exclude) = self.exclude.as_ref() else {
            return;
        };
        let keyword = exclude.keyword.read(cx).value().to_string();
        if !is_exclude_input_valid(exclude.kind, &keyword) {
            return;
        }
        let candidate_id = exclude.candidate_id;
        let kind = exclude.kind;
        let candidate_generation = self.candidate_generation;
        let state = self.state.clone();
        self.exclude = None;
        self.hide_main_window_and_persist_position();
        self.reset_local(window, cx);
        runtime::spawn(async move {
            if let Err(error) = state
                .exclude_candidate(candidate_id, candidate_generation, kind, &keyword)
                .await
            {
                tracing::warn!("隐藏候选项失败: {error}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclude_kind_cycles_and_validates_contains_keyword() {
        let options = CandidateExcludeOptions {
            exact: "C:\\Apps\\demo.exe".to_string(),
            folder: Some("C:\\Apps".to_string()),
            keyword: "demo".to_string(),
        };
        let mut kind = ExclusionKind::Exact;
        kind = cycle_exclude_kind(&options, kind, 1);
        assert_eq!(kind, ExclusionKind::PathPrefix);
        kind = cycle_exclude_kind(&options, kind, 1);
        assert_eq!(kind, ExclusionKind::Contains);
        kind = cycle_exclude_kind(&options, kind, 1);
        assert_eq!(kind, ExclusionKind::Exact);
        assert_eq!(
            cycle_exclude_kind(&options, kind, -1),
            ExclusionKind::Contains
        );

        assert!(!is_exclude_input_valid(ExclusionKind::Contains, "   "));
        assert!(is_exclude_input_valid(ExclusionKind::Contains, "cache"));
        assert!(is_exclude_input_valid(ExclusionKind::Exact, ""));
    }
}
