import { View, div } from "gpui-kit";
import { h_flex, v_flex, Button, Input, InputState } from "gpui-base";
import * as hare from "hare";

function extractPanelData(response) {
  if (!response) return null;
  if (response.customPanel && response.customPanel.data) {
    return response.customPanel.data;
  }
  return response.data || null;
}

export default class PanelUiDemoPanel extends View {
  init(_props, _cx) {
    this.input = InputState.new({
      placeholder: hare.translate("panel.placeholder"),
    });
    this.overrideData = null;
  }

  refreshWithQuery(cx) {
    const keyword = this.input.value().trim();
    cx.spawn(async (cx) => {
      try {
        const resp = await hare.query(keyword);
        this.overrideData = extractPanelData(resp);
      } catch (err) {
        hare.toast(String(err));
      }
      cx.notify();
    });
  }

  submitSaveNote(cx) {
    const text = this.input.value().trim();
    if (text === "") return;
    cx.spawn(async (cx) => {
      try {
        await hare.confirmAction("save-note", { text });
        this.input.set_value("");
        const resp = await hare.query("");
        this.overrideData = extractPanelData(resp);
        hare.toast(hare.translate("panel.savedToast"));
      } catch (err) {
        hare.toast(String(err));
      }
      cx.notify();
    });
  }

  render(cx) {
    const { colors, radius } = cx.theme();
    const snap = hare.session();
    const sessionData = snap && snap.panel ? snap.panel.data : null;
    const data = this.overrideData || sessionData || {};
    const notes = Array.isArray(data.notes) ? data.notes : [];
    const compact = Boolean(data.compactMode);

    return v_flex()
      .size_full()
      .p(16)
      .gap(12)
      .bg(colors.background)
      .text_color(colors.foreground)
      .child(
        h_flex()
          .items_center()
          .justify_between()
          .child(
            v_flex()
              .gap(4)
              .child(div().text_base().font_semibold().child(hare.translate("panel.title")))
              .child(div().text_xs().text_color(colors.muted_foreground).child(hare.translate("panel.subtitle"))),
          )
          .child(
            Button.new("panel-hide")
              .px(10)
              .py(6)
              .rounded(radius.md)
              .bg(colors.secondary)
              .text_color(colors.secondary_foreground)
              .text_xs()
              .on_click(() => hare.hide())
              .child(hare.translate("panel.closeBtn")),
          ),
      )
      .child(
        h_flex()
          .gap(8)
          .items_center()
          .child(
            div()
              .flex_1()
              .px(8)
              .py(4)
              .rounded(radius.md)
              .border_1()
              .border_color(colors.border)
              .child(Input.new(this.input)),
          )
          .child(
            Button.new("panel-add-note")
              .px(12)
              .py(6)
              .rounded(radius.md)
              .bg(colors.primary)
              .text_color(colors.primary_foreground)
              .text_xs()
              .on_click((_ev, cx) => this.submitSaveNote(cx))
              .child(hare.translate("panel.addNote")),
          )
          .child(
            Button.new("panel-refresh-query")
              .px(10)
              .py(6)
              .rounded(radius.md)
              .bg(colors.secondary)
              .text_color(colors.secondary_foreground)
              .text_xs()
              .on_click((_ev, cx) => this.refreshWithQuery(cx))
              .child(hare.translate("panel.filterBtn")),
          ),
      )
      .child(
        notes.length === 0
          ? div().py(16).text_sm().text_color(colors.muted_foreground).child(hare.translate("panel.empty"))
          : v_flex()
              .gap(compact ? 4 : 8)
              .children(
                notes.map((note) =>
                  div()
                    .px(12)
                    .py(compact ? 6 : 10)
                    .rounded(radius.md)
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.secondary)
                    .text_sm()
                    .child(String(note)),
                ),
              ),
      );
  }
}
