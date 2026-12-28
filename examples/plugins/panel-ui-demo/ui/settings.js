import { View, div } from "gpui-kit";
import { h_flex, v_flex, Button, Checkbox, Input, InputState } from "gpui-base";
import * as hare from "hare";

export default class PanelUiDemoSettings extends View {
  init(_props, _cx) {
    const entries = hare.settings();
    const primary = Array.isArray(entries) && entries.length > 0 ? entries[0] : null;
    this.componentId = primary ? primary.componentId : "com.example.panel-ui-demo";
    const initial = (primary && primary.settings) || {};
    this.compactMode = Boolean(initial.compactMode);
    const maxItems = Number.isFinite(initial.maxItems) ? Number(initial.maxItems) : 8;
    this.maxItemsInput = InputState.new({
      value: String(maxItems),
      placeholder: "8",
    });
  }

  saveSettings(cx) {
    const parsed = Number.parseInt(this.maxItemsInput.value().trim(), 10);
    const maxItems = Number.isFinite(parsed) && parsed > 0 ? parsed : 8;
    cx.spawn(async (cx) => {
      try {
        await hare.settingsSet(this.componentId, {
          maxItems,
          compactMode: this.compactMode,
        });
        hare.toast(hare.translate("settings.savedToast"));
      } catch (err) {
        hare.toast(String(err));
      }
      cx.notify();
    });
  }

  clearCache(cx) {
    cx.spawn(async (cx) => {
      try {
        await hare.settingsAction(this.componentId, "reset-notes", {});
        hare.toast(hare.translate("settings.resetToast"));
      } catch (err) {
        hare.toast(String(err));
      }
      cx.notify();
    });
  }

  render(cx) {
    const { colors, radius } = cx.theme();

    return v_flex()
      .size_full()
      .p(20)
      .gap(16)
      .bg(colors.background)
      .text_color(colors.foreground)
      .child(
        v_flex()
          .gap(4)
          .child(div().text_lg().font_semibold().child(hare.translate("settings.title")))
          .child(div().text_xs().text_color(colors.muted_foreground).child(hare.translate("settings.subtitle"))),
      )
      .child(
        v_flex()
          .gap(8)
          .p(12)
          .rounded(radius.lg)
          .border_1()
          .border_color(colors.border)
          .child(div().text_sm().font_medium().child(hare.translate("settings.maxItems.label")))
          .child(div().text_xs().text_color(colors.muted_foreground).child(hare.translate("settings.maxItems.description")))
          .child(
            div()
              .px(8)
              .py(4)
              .rounded(radius.md)
              .border_1()
              .border_color(colors.border)
              .child(Input.new(this.maxItemsInput)),
          ),
      )
      .child(
        h_flex()
          .items_center()
          .justify_between()
          .p(12)
          .rounded(radius.lg)
          .border_1()
          .border_color(colors.border)
          .child(
            v_flex()
              .gap(4)
              .child(div().text_sm().font_medium().child(hare.translate("settings.compactMode.label")))
              .child(div().text_xs().text_color(colors.muted_foreground).child(hare.translate("settings.compactMode.description"))),
          )
          .child(
            Checkbox.new("settings-compact-mode")
              .px(8)
              .py(4)
              .rounded(radius.sm)
              .border_1()
              .border_color(colors.border)
              .checked(this.compactMode)
              .on_change((checked, cx) => {
                this.compactMode = Boolean(checked);
                cx.notify();
              })
              .child(this.compactMode ? "ON" : "OFF"),
          ),
      )
      .child(
        h_flex()
          .gap(10)
          .child(
            Button.new("settings-save")
              .px(14)
              .py(6)
              .rounded(radius.md)
              .bg(colors.primary)
              .text_color(colors.primary_foreground)
              .text_sm()
              .on_click((_ev, cx) => this.saveSettings(cx))
              .child(hare.translate("settings.saveBtn")),
          )
          .child(
            Button.new("settings-reset-notes")
              .px(12)
              .py(6)
              .rounded(radius.md)
              .bg(colors.secondary)
              .text_color(colors.secondary_foreground)
              .text_sm()
              .on_click((_ev, cx) => this.clearCache(cx))
              .child(hare.translate("settings.resetAction")),
          ),
      );
  }
}
