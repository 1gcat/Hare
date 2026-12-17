//! 窗口拖拽位置持久化集成测试（未启用拖拽/未移动跳过、移动后写入并广播）。

use std::sync::Arc;

use hare_core::builtin_plugin::config::window_behavior_config::WindowBehaviorConfigComponent;
use hare_core::core::config::{
    ConfigEvent, ConfigManager, WindowBehaviorSettings, WINDOW_BEHAVIOR_CONFIG_ID,
};
use hare_core::window::save_window_position_value_if_drag;
use tokio::sync::broadcast::error::TryRecvError;

#[tokio::test]
async fn save_window_position_skips_unchanged_and_persists_when_moved() {
    let dir = tempfile::tempdir().expect("创建临时配置目录");
    let cm = Arc::new(ConfigManager::new(dir.path().to_path_buf()));
    cm.register(Arc::new(WindowBehaviorConfigComponent::new()))
        .await
        .unwrap();

    let mut rx = cm.event_sender().subscribe();

    // 1. drag disabled -> 不写入
    save_window_position_value_if_drag(&cm, (240, 160)).await;
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    let saved: WindowBehaviorSettings = serde_json::from_value(
        cm.get_settings(WINDOW_BEHAVIOR_CONFIG_ID)
            .expect("window-behavior-config 已注册"),
    )
    .expect("反序列化 WindowBehaviorSettings");
    assert!(!saved.is_enable_drag_window);
    assert_eq!((saved.window_position_x, saved.window_position_y), (0, 0));

    // 2. drag enabled, 初始 (0, 0) -> 传 (240, 160) 写入成功且监听收到变更
    let enabled_settings = WindowBehaviorSettings {
        is_enable_drag_window: true,
        ..Default::default()
    };
    cm.apply_settings(
        WINDOW_BEHAVIOR_CONFIG_ID,
        serde_json::to_value(&enabled_settings).expect("序列化 WindowBehaviorSettings"),
    )
    .await
    .expect("启用窗口拖动配置");
    let _ = rx.try_recv();

    save_window_position_value_if_drag(&cm, (240, 160)).await;
    match rx.try_recv() {
        Ok(ConfigEvent::SettingsChanged { component_id, .. }) => {
            assert_eq!(component_id, WINDOW_BEHAVIOR_CONFIG_ID);
        }
        other => panic!("预期收到 SettingsChanged 事件，实际为: {other:?}"),
    }
    let persisted: WindowBehaviorSettings = serde_json::from_value(
        cm.get_settings(WINDOW_BEHAVIOR_CONFIG_ID)
            .expect("window-behavior-config 已注册"),
    )
    .expect("反序列化 WindowBehaviorSettings");
    assert_eq!(
        (persisted.window_position_x, persisted.window_position_y),
        (240, 160)
    );

    // 3. 再次传相同 (240, 160) -> 不再调用 apply_settings（不广播多余 ConfigChanged）
    save_window_position_value_if_drag(&cm, (240, 160)).await;
    assert!(
        matches!(rx.try_recv(), Err(TryRecvError::Empty)),
        "坐标未变化时不应再次广播 ConfigChanged"
    );
}
