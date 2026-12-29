//! GPUI 图像资产有界回收注册表：对搜索结果位图执行 256 项 LRU 淘汰，并对壁纸/设置页/插件图标执行引用计数槽位托管。

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use gpui_kit::{App, Global, Image, Window};
use lru::LruCache;

/// 搜索结果位图图标在 GPUI 图像资产缓存与图集中的 LRU 容量上限。
pub const MAX_CACHED_ICONS: usize = 256;

/// `BoundedImageRegistry` 的纯状态内核（无窗口/图集副作用，便于单元测试引用计数与 LRU 不变量）。
///
/// 失效点与触发者：
/// - `icon_lru`：插入第 `MAX_CACHED_ICONS + 1` 张不同图像时淘汰最久未注册/访问的条目；
///   若该图像 ID 仍被任意槽位引用（`slot_refs > 0`），暂缓释放资产，留待最后一个槽位释放时回收。
/// - `slots` / `slot_refs`：通过 `retain_slot` 替换旧图、`release_slot` 释放单个槽位或
///   `release_slots_with_prefix` 批量释放（如关闭设置窗口时释放 `"settings:"` 前缀）；
///   仅当 `slot_refs` 归零 **且** 图像 ID 不在 `icon_lru` 中时，才产出待回收的 `Arc<Image>`。
struct ImageRegistryState {
    /// 结果位图图标 LRU（键为 `Image::id()`）。
    icon_lru: LruCache<u64, Arc<Image>>,
    /// 命名槽位（如 `"search:bg"`、`"settings:form:bg_image"`、`"settings:plugin:<id>"`）到图像句柄映射。
    slots: HashMap<String, Arc<Image>>,
    /// 各图像 ID 当前被多少个命名槽位引用（支持搜索窗与设置窗共享同一背景壁纸）。
    slot_refs: HashMap<u64, usize>,
}

impl ImageRegistryState {
    /// 以指定 LRU 容量创建状态内核。
    fn new(max_icons: usize) -> Self {
        let cap = NonZeroUsize::new(max_icons.max(1)).expect("max_icons >= 1");
        Self {
            icon_lru: LruCache::new(cap),
            slots: HashMap::new(),
            slot_refs: HashMap::new(),
        }
    }

    /// 注册或刷新一张搜索结果位图图标；若淘汰出最旧条目且未被任何槽位引用，则返回待回收图像。
    fn register_icon(&mut self, img: Arc<Image>) -> Option<Arc<Image>> {
        let id = img.id();
        if self.icon_lru.contains(&id) {
            self.icon_lru.promote(&id);
            return None;
        }
        let (evicted_id, evicted_img) = self.icon_lru.push(id, img)?;
        if self.slot_refs.get(&evicted_id).copied().unwrap_or(0) > 0 {
            return None;
        }
        Some(evicted_img)
    }

    /// 将命名槽位绑定至指定图像；同图重复绑定为幂等空操作，换图时递减旧图引用并按双重不变量决定是否回收。
    fn retain_slot(&mut self, slot_key: impl Into<String>, img: Arc<Image>) -> Option<Arc<Image>> {
        let slot_key = slot_key.into();
        let new_id = img.id();
        if let Some(existing) = self.slots.get(&slot_key)
            && existing.id() == new_id
        {
            return None;
        }
        *self.slot_refs.entry(new_id).or_insert(0) += 1;
        let old_img = self.slots.insert(slot_key, img)?;
        self.decrement_slot_ref(old_img)
    }

    /// 释放指定命名槽位；仅当该图 `slot_refs` 归零且不在 `icon_lru` 中时返回待回收图像。
    fn release_slot(&mut self, slot_key: &str) -> Option<Arc<Image>> {
        let old_img = self.slots.remove(slot_key)?;
        self.decrement_slot_ref(old_img)
    }

    /// 批量释放所有匹配 `prefix` 的命名槽位，返回所有已无任何持有者的待回收图像。
    fn release_slots_with_prefix(&mut self, prefix: &str) -> Vec<Arc<Image>> {
        let keys: Vec<String> = self
            .slots
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        let mut evicted = Vec::new();
        for key in keys {
            if let Some(img) = self.release_slot(&key) {
                evicted.push(img);
            }
        }
        evicted
    }

    /// 递减图像槽位引用计数，并在引用归零且未驻留于 `icon_lru` 时返回待回收图像。
    fn decrement_slot_ref(&mut self, old_img: Arc<Image>) -> Option<Arc<Image>> {
        let old_id = old_img.id();
        match self.slot_refs.get_mut(&old_id) {
            Some(count) if *count > 1 => {
                *count -= 1;
                return None;
            }
            Some(_) => {
                self.slot_refs.remove(&old_id);
            }
            None => {}
        }
        if self.icon_lru.contains(&old_id) {
            return None;
        }
        Some(old_img)
    }

    /// 查询指定图像 ID 当前的槽位引用计数（供单元测试验证）。
    #[cfg(test)]
    fn slot_ref_count(&self, image_id: u64) -> usize {
        self.slot_refs.get(&image_id).copied().unwrap_or(0)
    }
}

/// 进程级 GPUI 图像资产有界回收注册表（`Global` 单例，在 `app/src/main.rs` 初始化）。
///
/// 统一托管两类 GPUI 解码图像资产：
/// - 搜索结果行位图图标（256 项 LRU 上限，经 `register_icon` 登记与淘汰）；
/// - 命名持久槽位图像（搜索窗背景 `"search:bg"`、设置表单预览 `"settings:form:<field>"`、
///   插件列表图标 `"settings:plugin:<id>"`，经 `retain_slot` / `release_slot` / `release_slots_with_prefix` 管理）。
///
/// 失效与回收规则：
/// - 仅当图像的 `slot_refs == 0` **且** 不在 `icon_lru` 中时，才执行
///   `window.drop_image(render_img)`（若传入 `Some(window)`）+ `image.remove_asset(cx)`；
/// - 跨窗口共享同一张壁纸时（如 `"search:bg"` 与 `"settings:form:bg_image"`），关闭设置窗口仅递减引用计数，
///   不会误删仍在搜索窗显示中的图像资产。
pub struct BoundedImageRegistry {
    /// 纯状态引用计数与 LRU 内核。
    state: ImageRegistryState,
}

impl Default for BoundedImageRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Global for BoundedImageRegistry {}

impl BoundedImageRegistry {
    /// 使用默认 `MAX_CACHED_ICONS` 容量创建图像资产回收注册表。
    pub fn new() -> Self {
        Self {
            state: ImageRegistryState::new(MAX_CACHED_ICONS),
        }
    }

    /// 注册或刷新搜索结果位图图标；若发生 LRU 淘汰且无槽位引用，则立即回收 GPUI 图集与资产缓存。
    ///
    /// 参数：`img` - 待登记图像；`window` - 当前窗口（提供时同步释放 GPU 图集条目）；`cx` - GPUI 应用上下文。
    pub fn register_icon(img: Arc<Image>, window: Option<&mut Window>, cx: &mut App) {
        let evicted = cx
            .default_global::<BoundedImageRegistry>()
            .state
            .register_icon(img);
        if let Some(evicted) = evicted {
            evict_image(evicted, window, cx);
        }
    }

    /// 绑定或替换命名槽位图像，并回收不再被任何槽位或 LRU 持有的旧图像。
    ///
    /// 参数：`slot_key` - 命名槽位键；`img` - 目标图像；`window` - 可选窗口句柄；`cx` - GPUI 应用上下文。
    pub fn retain_slot(
        slot_key: impl Into<String>,
        img: Arc<Image>,
        window: Option<&mut Window>,
        cx: &mut App,
    ) {
        let evicted = cx
            .default_global::<BoundedImageRegistry>()
            .state
            .retain_slot(slot_key, img);
        if let Some(evicted) = evicted {
            evict_image(evicted, window, cx);
        }
    }

    /// 释放单个命名槽位；若目标图像不再被任何槽位或 LRU 持有，则回收其 GPUI 资产。
    ///
    /// 参数：`slot_key` - 命名槽位键；`window` - 可选窗口句柄；`cx` - GPUI 应用上下文。
    pub fn release_slot(slot_key: &str, window: Option<&mut Window>, cx: &mut App) {
        let evicted = cx
            .default_global::<BoundedImageRegistry>()
            .state
            .release_slot(slot_key);
        if let Some(evicted) = evicted {
            evict_image(evicted, window, cx);
        }
    }

    /// 批量释放所有匹配前缀的命名槽位（例如关闭设置窗口时释放 `"settings:"`），并回收无持有者图像。
    ///
    /// 参数：`prefix` - 槽位键前缀；`window` - 可选窗口句柄；`cx` - GPUI 应用上下文。
    pub fn release_slots_with_prefix(prefix: &str, window: Option<&mut Window>, cx: &mut App) {
        let evicted = cx
            .default_global::<BoundedImageRegistry>()
            .state
            .release_slots_with_prefix(prefix);
        if evicted.is_empty() {
            return;
        }
        if let Some(window) = window {
            for img in evicted {
                evict_image(img, Some(window), cx);
            }
        } else {
            for img in evicted {
                evict_image(img, None, cx);
            }
        }
    }
}

/// 从当前窗口的 GPU 精灵图集（若提供 `window`）以及 GPUI 资产缓存中移除指定图像。
///
/// 参数：`image` - 已确认无任何槽位和 LRU 引用的图像；`window` - 可选窗口句柄；`cx` - GPUI 应用上下文。
fn evict_image(image: Arc<Image>, window: Option<&mut Window>, cx: &mut App) {
    if let Some(window) = window
        && let Some(render_image) = image.clone().get_render_image(window, cx)
    {
        let _ = window.drop_image(render_image);
    }
    image.remove_asset(cx);
}

#[cfg(test)]
mod tests {
    use gpui_kit::ImageFormat;

    use super::*;

    /// 构造具有唯一 `Image::id()` 的测试图像。
    fn make_image(seed: u32) -> Arc<Image> {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            seed.to_le_bytes().to_vec(),
        ))
    }

    /// Review Focus #1：共享壁纸在设置窗关闭释放前缀槽位后仍被搜索窗引用，必须保留至最后一个持有者释放。
    #[test]
    fn shared_wallpaper_slot_is_not_evicted_until_last_holder_releases() {
        let mut reg = ImageRegistryState::new(MAX_CACHED_ICONS);
        let wallpaper = make_image(1001);
        let wallpaper_id = wallpaper.id();

        assert!(
            reg.retain_slot("search:bg", Arc::clone(&wallpaper))
                .is_none()
        );
        assert_eq!(reg.slot_ref_count(wallpaper_id), 1);

        assert!(
            reg.retain_slot("settings:form:bg_image", Arc::clone(&wallpaper))
                .is_none()
        );
        assert_eq!(reg.slot_ref_count(wallpaper_id), 2);

        // 关闭设置窗口释放 settings:form:* 前缀：引用 2 -> 1，不得回收壁纸
        let evicted = reg.release_slots_with_prefix("settings:form:");
        assert!(evicted.is_empty(), "搜索窗仍引用壁纸时不得回收");
        assert_eq!(reg.slot_ref_count(wallpaper_id), 1);

        // 搜索窗释放 search:bg：引用 1 -> 0，此时应产出待回收图像
        let evicted = reg.release_slot("search:bg").expect("最后引用释放后应回收");
        assert_eq!(evicted.id(), wallpaper_id);
        assert_eq!(reg.slot_ref_count(wallpaper_id), 0);
    }

    /// 验证 `icon_lru` 在插入第 257 张不同图标时淘汰最久未访问条目，访问过的首项得以保留。
    #[test]
    fn icon_lru_evicts_oldest_entry_on_257th_distinct_icon() {
        let mut reg = ImageRegistryState::new(MAX_CACHED_ICONS);
        let first = make_image(0);
        let second = make_image(1);

        for i in 0..MAX_CACHED_ICONS as u32 {
            assert!(
                reg.register_icon(make_image(i)).is_none(),
                "前 {MAX_CACHED_ICONS} 张图标不应触发淘汰"
            );
        }
        // 重新访问 first 提升为 MRU，则 second 成为最旧 LRU
        assert!(reg.register_icon(Arc::clone(&first)).is_none());

        let evicted = reg
            .register_icon(make_image(MAX_CACHED_ICONS as u32))
            .expect("第 257 张不同图标必须触发淘汰");
        assert_eq!(evicted.id(), second.id(), "应淘汰最久未访问的第 2 张图标");
        assert_ne!(evicted.id(), first.id());
    }

    /// 验证 `slot_refs` 与 `icon_lru` 交叉保护：任一持有者尚在时均不得提前回收图像资产。
    #[test]
    fn icon_lru_and_slot_ref_cross_check_prevents_premature_eviction() {
        let mut reg = ImageRegistryState::new(MAX_CACHED_ICONS);

        // 场景 A：先被槽位持有，后被 LRU 淘汰 -> 不回收，直到槽位释放才回收
        let img_a = make_image(5000);
        assert!(reg.retain_slot("search:bg", Arc::clone(&img_a)).is_none());
        assert!(reg.register_icon(Arc::clone(&img_a)).is_none());
        for i in 0..MAX_CACHED_ICONS as u32 {
            let evicted = reg.register_icon(make_image(10_000 + i));
            if let Some(e) = evicted {
                assert_ne!(e.id(), img_a.id(), "槽位仍引用时 LRU 淘汰不得回收 img_a");
            }
        }
        let released = reg
            .release_slot("search:bg")
            .expect("LRU 已淘汰且槽位归零时应回收 img_a");
        assert_eq!(released.id(), img_a.id());

        // 场景 B：使用全新注册表，同时在槽位与 LRU 中，先释放槽位 -> 不回收，直到 LRU 淘汰才回收
        let mut reg = ImageRegistryState::new(MAX_CACHED_ICONS);
        let img_b = make_image(6000);
        assert!(
            reg.retain_slot("settings:form:bg_image", Arc::clone(&img_b))
                .is_none()
        );
        assert!(reg.register_icon(Arc::clone(&img_b)).is_none());
        assert!(
            reg.release_slot("settings:form:bg_image").is_none(),
            "LRU 仍持有时释放槽位不得回收 img_b"
        );
        let mut evicted_b = false;
        for i in 0..MAX_CACHED_ICONS as u32 {
            if let Some(e) = reg.register_icon(make_image(20_000 + i))
                && e.id() == img_b.id()
            {
                evicted_b = true;
            }
        }
        assert!(evicted_b, "槽位已归零后 LRU 淘汰必须回收 img_b");
    }

    /// 验证同槽位重复绑定同图保持幂等，替换不同图时仅递减并回收旧图。
    #[test]
    fn replacing_slot_with_same_image_is_idempotent_and_different_image_releases_old() {
        let mut reg = ImageRegistryState::new(MAX_CACHED_ICONS);
        let a = make_image(42);
        let b = make_image(43);

        assert!(
            reg.retain_slot("settings:form:bg", Arc::clone(&a))
                .is_none()
        );
        assert!(
            reg.retain_slot("settings:form:bg", Arc::clone(&a))
                .is_none()
        );
        assert_eq!(reg.slot_ref_count(a.id()), 1);

        let evicted = reg
            .retain_slot("settings:form:bg", Arc::clone(&b))
            .expect("替换为不同图应回收旧图");
        assert_eq!(evicted.id(), a.id());
        assert_eq!(reg.slot_ref_count(a.id()), 0);
        assert_eq!(reg.slot_ref_count(b.id()), 1);
    }
}
