//! 软件更新通道运行时策略定义。
//!
//! 属于 L2 `core/` 运行时纯值层：供配置转换（`core/config/general_settings.rs`）、
//! 应用状态（`state/app_state.rs`）、更新器（`updater/`）与 GPUI 设置视图共同消费，
//! 不包含任何持久化或序列化逻辑。

/// 软件更新通道策略（运行时纯值类型，不直接做 serde 持久化）。
///
/// 由 `general_settings::settings_to_update_channel` 从通用配置转换得到，
/// 供 `UpdateManager` 决定本次检查的候选清单端点集合，并供设置「关于」页展示当前选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateChannel {
    /// 自动择优：并发竞速 CNB 与 GitHub，短宽限窗内版本优先、同版本延迟优先，并自动沉淀备用下载源。
    #[default]
    Auto,
    /// 仅使用 CNB 国内发版产物镜像，不请求 GitHub。
    Cnb,
    /// 仅使用 GitHub Releases 官方源。
    Github,
}

impl UpdateChannel {
    /// 返回所有支持通道的有序列表（供 UI 按固定顺序渲染切换选项）。
    ///
    /// 返回：按 `[Auto, Cnb, Github]` 排列的常量切片。
    pub const fn all() -> [Self; 3] {
        [Self::Auto, Self::Cnb, Self::Github]
    }
}
