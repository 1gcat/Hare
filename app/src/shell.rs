//! gpui-shell 插件 UI 宿主：按插件隔离加载脚本、注册受控 HostModule，并维持脚本可见的会话/设置快照。
//!
//! ## Overlay 契约说明
//!
//! `SearchWindow` 使用透明 `gpui_kit::base::Root::new(...).bg(transparent_black())` 绘制 G2 曲率连续圆角，
//! `SettingsWindow` 使用 `gpui_kit::base::Root` 统一管理 7 级 `Esc` 浮层回退与 `AlertDialog`/`Sheet` 栈。
//! `gpui_shell::ShellRoot` 在渲染时会无条件绘制不透明 `colors.background` 破坏搜索窗透明圆角，且会安装冲突的
//! `ShellRoot` 按键绑定、`blur_on_background_press` 与独立私有对话框栈（`gpui_kit` 无法感知），因此双窗
//! **不挂载** `gpui_shell::ShellRoot`，插件脚本不支持直接调用 `gpui-shell` 原生 `window.open_dialog` /
//! `window.push_toast`，统一改为调用受控的 `hare.toast(message)` 经宿主路由至 `gpui-kit` 通知层展示。

use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui_kit::{App, Entity, Window};
use gpui_shell::policy::Policy;
use gpui_shell::{HostError, HostModule, HostValue, ScriptView, ShellRuntime};
use hare_core::core::host::Host as _;
use hare_core::plugin_framework::ConfirmRequest;
use hare_core::runtime;
use hare_core::state::app_state::AppState;
use hare_core::utils::trace_id::generate_trace_id;
use hare_plugin_api::Query;
use hare_plugin_api::plugin::QueryResponse;
use serde_json::Value;

use crate::host::GpuiHost;

/// 脚本宿主注册的模块名。
pub const HOST_MODULE: &str = "hare";

/// `hare.readResource` 允许读取的单文件最大字节数（1 MiB）。
const MAX_RESOURCE_BYTES: u64 = 1024 * 1024;

/// `hare.readResource` 内存缓存最大条目数。
const MAX_CACHED_RESOURCES: usize = 128;

/// `hare.readResource` 内存缓存总字节上限（8 MiB）。
const MAX_CACHED_RESOURCE_TOTAL_BYTES: usize = 8 * 1024 * 1024;

/// `hare.toast` 单条轻提示最大字符数，防止恶意脚本注入超大通知文本。
const MAX_TOAST_CHARS: usize = 512;

/// JavaScript IEEE-754 安全整数范围上界（`2^53`）。
const MAX_SAFE_INTEGER: f64 = (1i64 << 53) as f64;

/// 插件脚本要加载的界面。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Surface {
    /// 搜索窗插件面板。
    Panel,
    /// 设置窗插件设置页。
    Settings,
}

impl Surface {
    /// 读取插件清单中对应界面的脚本入口。
    fn entry(self, ui: &hare_plugin_protocol::manifest::UiSection) -> Option<&str> {
        match self {
            Self::Panel => ui.panel_entry.as_deref(),
            Self::Settings => ui.settings_entry.as_deref(),
        }
    }

    /// 返回界面的稳定短标识（用于命名每界面隔离 `Policy`）。
    fn as_str(self) -> &'static str {
        match self {
            Self::Panel => "panel",
            Self::Settings => "settings",
        }
    }
}

/// 脚本与宿主共享的会话/设置窗口状态桥（仅承载当前活动插件与快照，权限裁决由按插件绑定的 `HostModule` 强校验）。
#[derive(Default)]
pub struct PluginBridge {
    /// 当前面板会话所属插件 ID 与 JSON 快照（单锁绑定，避免跨插件切换时发生 TOCTOU 泄漏）。
    session: Mutex<Option<(String, Value)>>,
    /// 当前设置页所属插件 ID。
    settings_plugin: Mutex<Option<String>>,
}

impl PluginBridge {
    /// 原子更新当前面板会话及所属插件；`plugin_id` 为 `None` 时清空。
    /// 参数：plugin_id - 会话所属插件 ID；session - 会话 JSON 快照。
    /// 返回：无。
    pub fn set_session(&self, plugin_id: Option<&str>, session: Option<Value>) {
        let next = plugin_id.map(|id| (id.to_string(), session.unwrap_or(Value::Null)));
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = next;
    }

    /// 读取当前面板会话所属插件 ID。
    /// 返回：所属插件 ID；无活动会话时为 `None`。
    pub fn session_plugin(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(plugin_id, _)| plugin_id.clone())
    }

    /// 在单锁内校验归属并返回面板会话快照；仅当所属插件匹配 `plugin_id` 时返回快照，否则返回 `Value::Null`。
    /// 参数：plugin_id - 请求读取快照的插件 ID。
    /// 返回：匹配的会话 JSON 快照或 `Value::Null`。
    fn session_for(&self, plugin_id: &str) -> Value {
        let guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some((owner, value)) if owner == plugin_id => value.clone(),
            _ => Value::Null,
        }
    }

    /// 设置当前设置页对应的插件。
    pub fn set_settings_plugin(&self, plugin_id: Option<&str>) {
        *self
            .settings_plugin
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = plugin_id.map(str::to_string);
    }

    /// 当前设置页对应的插件。
    pub fn settings_plugin(&self) -> Option<String> {
        self.settings_plugin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 仅清理指定插件在某个界面（面板或设置页）的桥接绑定，避免影响同插件在另一窗口的活动界面。
    /// 参数：plugin_id - 插件 ID；surface - 待清理的目标界面。
    /// 返回：无。
    pub fn clear_surface(&self, plugin_id: &str, surface: Surface) {
        match surface {
            Surface::Panel => {
                let mut session = self.session.lock().unwrap_or_else(|e| e.into_inner());
                if session
                    .as_ref()
                    .is_some_and(|(owner, _)| owner == plugin_id)
                {
                    *session = None;
                }
            }
            Surface::Settings => {
                let mut settings_plugin = self
                    .settings_plugin
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if settings_plugin.as_deref() == Some(plugin_id) {
                    *settings_plugin = None;
                }
            }
        }
    }

    /// 若指定插件正被面板会话或设置页引用，同步清空其全部引用状态。
    pub fn clear_plugin(&self, plugin_id: &str) {
        self.clear_surface(plugin_id, Surface::Panel);
        self.clear_surface(plugin_id, Surface::Settings);
    }
}

/// 已加载的插件脚本视图。
pub struct PluginView {
    /// 插件 id。
    pub plugin_id: String,
    /// 脚本视图实体。
    pub view: Entity<ScriptView>,
}

impl PluginView {
    /// 让脚本重新读取宿主快照。
    pub fn refresh(&self, cx: &mut App) {
        self.view.update(cx, |view, cx| view.refresh(cx));
    }
}

/// 临时默认 `Policy` 作用域守卫：离开作用域时自动将 `gpui-shell` 默认策略复位为空白 `Policy::new()`，
/// 避免某个插件的 `HostModule` 泄漏给后续无显式策略的脚本调用。
struct DefaultPolicyResetGuard;

impl Drop for DefaultPolicyResetGuard {
    fn drop(&mut self) {
        gpui_shell::policy::set_default(Policy::new());
    }
}

/// 插件脚本 `hare.readResource` 的有界内存缓存（按 `(plugin_id, rel_path)` 索引）。
///
/// 仅限 `PluginUiHost` 与 `hare` 宿主模块内部使用，避免脚本在 `render()` 热路径中重复在 UI 线程
/// 执行 `canonicalize` 与同步磁盘读。
/// 失效点与触发者：`PluginUiHost::unload_surface` / `PluginUiHost::unload_plugin`（卸载、禁用、崩溃、
/// 安装热重载）按 `plugin_id` 清理，`PluginUiHost::clear_all`（应用退出）全量清空。
#[derive(Default)]
struct ResourceCache {
    /// 按 `plugin_id -> (rel_path -> UTF-8 文本)` 组织的缓存表。
    entries: HashMap<String, HashMap<String, String>>,
    /// 按写入顺序记录的淘汰队列 `(plugin_id, rel_path)`，超限时按 FIFO 淘汰最旧条目。
    order: VecDeque<(String, String)>,
    /// 当前缓存总条目数。
    entry_count: usize,
    /// 当前缓存内容累计字节数。
    total_bytes: usize,
}

impl ResourceCache {
    /// 查询指定插件的缓存文本资源。
    /// 参数：plugin_id - 插件 ID；rel_path - 插件内相对路径。
    /// 返回：命中时返回缓存文本副本；未命中返回 `None`。
    fn get(&self, plugin_id: &str, rel_path: &str) -> Option<String> {
        self.entries.get(plugin_id)?.get(rel_path).cloned()
    }

    /// 写入文本资源缓存并在超过条目上限或总字节上限时淘汰最旧条目。
    /// 参数：plugin_id - 插件 ID；rel_path - 插件内相对路径；text - 已校验的 UTF-8 资源内容。
    /// 返回：无。
    fn insert(&mut self, plugin_id: String, rel_path: String, text: String) {
        let size = text.len();
        if size > MAX_CACHED_RESOURCE_TOTAL_BYTES {
            return;
        }
        if let Some(old) = self
            .entries
            .get_mut(&plugin_id)
            .and_then(|files| files.remove(&rel_path))
        {
            self.entry_count = self.entry_count.saturating_sub(1);
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
            self.order
                .retain(|(pid, path)| !(pid == &plugin_id && path == &rel_path));
        }
        while self.entry_count >= MAX_CACHED_RESOURCES
            || self.total_bytes.saturating_add(size) > MAX_CACHED_RESOURCE_TOTAL_BYTES
        {
            let Some((evict_pid, evict_path)) = self.order.pop_front() else {
                break;
            };
            let mut remove_plugin_bucket = false;
            if let Some(files) = self.entries.get_mut(&evict_pid) {
                if let Some(removed) = files.remove(&evict_path) {
                    self.entry_count = self.entry_count.saturating_sub(1);
                    self.total_bytes = self.total_bytes.saturating_sub(removed.len());
                }
                remove_plugin_bucket = files.is_empty();
            }
            if remove_plugin_bucket {
                self.entries.remove(&evict_pid);
            }
        }
        self.entries
            .entry(plugin_id.clone())
            .or_default()
            .insert(rel_path.clone(), text);
        self.order.push_back((plugin_id, rel_path));
        self.entry_count += 1;
        self.total_bytes += size;
    }

    /// 清理指定插件的全部缓存资源。
    /// 参数：plugin_id - 目标插件 ID。
    /// 返回：无。
    fn invalidate_plugin(&mut self, plugin_id: &str) {
        if let Some(removed) = self.entries.remove(plugin_id) {
            for text in removed.values() {
                self.total_bytes = self.total_bytes.saturating_sub(text.len());
            }
            self.entry_count = self.entry_count.saturating_sub(removed.len());
            self.order.retain(|(pid, _)| pid != plugin_id);
        }
    }

    /// 清空全部插件资源缓存。
    /// 返回：无。
    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.entry_count = 0;
        self.total_bytes = 0;
    }
}

/// 插件 UI 宿主：按 `(plugin_id, Surface)` 维护独立隔离的 `ShellRuntime` 实例，
/// 禁止跨插件或跨界面共享 JS VM，确保单界面重载/关闭不影响另一窗口。
pub struct PluginUiHost {
    /// 内核全局状态。
    state: Arc<AppState>,
    /// GPUI 宿主端口。
    host: Arc<GpuiHost>,
    /// 面板/设置会话桥。
    bridge: Arc<PluginBridge>,
    /// 插件静态文本资源有界内存缓存，供 `hare.readResource` 复用并在插件重载/卸载时失效。
    resource_cache: Arc<Mutex<ResourceCache>>,
    /// 按 `(plugin_id, Surface)` 隔离持有的 QuickJS 脚本运行时；卸载/禁用/窗口关闭后移除释放。
    runtimes: HashMap<(String, Surface), Rc<ShellRuntime>>,
}

impl PluginUiHost {
    /// 初始化插件脚本宿主（不预先创建全局共享 VM，也不注册全局无作用域 `hare` 模块）。
    /// 参数：state - 内核状态；host - GPUI 宿主；cx - GPUI App。
    /// 返回：UI 宿主实例。
    pub fn new(state: Arc<AppState>, host: Arc<GpuiHost>, cx: &mut App) -> Result<Self, String> {
        gpui_shell::init(cx);
        gpui_shell::policy::set_default(Policy::new());
        Ok(Self {
            state,
            host,
            bridge: Arc::new(PluginBridge::default()),
            resource_cache: Arc::new(Mutex::new(ResourceCache::default())),
            runtimes: HashMap::new(),
        })
    }

    /// 供单元测试在无 GPUI `App` 环境下构造 `PluginUiHost`。
    #[cfg(test)]
    fn new_for_test(state: Arc<AppState>, host: Arc<GpuiHost>, bridge: Arc<PluginBridge>) -> Self {
        Self {
            state,
            host,
            bridge,
            resource_cache: Arc::new(Mutex::new(ResourceCache::default())),
            runtimes: HashMap::new(),
        }
    }

    /// 当前会话桥。
    pub fn bridge(&self) -> Arc<PluginBridge> {
        self.bridge.clone()
    }

    /// 创建单个隔离 `ShellRuntime`，并强制关闭编辑器文件自动写盘。
    fn create_isolated_runtime() -> Result<Rc<ShellRuntime>, String> {
        let runtime = ShellRuntime::new_isolated()
            .map_err(|error| format!("创建插件脚本运行时失败: {error}"))?;
        // 禁止 gpui-shell 向已安装插件目录隐蔽写入 gpui-kit.d.ts / jsconfig.json。
        runtime.set_editor_files(false);
        Ok(runtime)
    }

    /// 获取或按需创建指定插件与界面专属的隔离 `ShellRuntime`（供测试直接断言隔离与卸载行为）。
    /// 参数：plugin_id - 目标插件 ID；surface - 目标界面（面板或设置页）。
    /// 返回：该 `(plugin_id, surface)` 专属的 `Rc<ShellRuntime>`。
    #[cfg(test)]
    fn runtime_for_surface(
        &mut self,
        plugin_id: &str,
        surface: Surface,
    ) -> Result<Rc<ShellRuntime>, String> {
        let key = (plugin_id.to_string(), surface);
        if let Some(existing) = self.runtimes.get(&key) {
            return Ok(Rc::clone(existing));
        }
        let runtime = Self::create_isolated_runtime()?;
        self.runtimes.insert(key, Rc::clone(&runtime));
        Ok(runtime)
    }

    /// 仅卸载并释放指定插件某个界面（面板或设置页）的独立 `ShellRuntime` 及桥接槽位，
    /// 并同步失效该插件的资源缓存（用于单界面关闭、切换或 `PluginInstalled` 热重载），不干扰同插件在另一窗口的活动界面。
    /// 参数：plugin_id - 目标插件 ID；surface - 目标界面。
    /// 返回：无。
    pub fn unload_surface(&mut self, plugin_id: &str, surface: Surface) {
        self.runtimes.remove(&(plugin_id.to_string(), surface));
        self.bridge.clear_surface(plugin_id, surface);
        self.resource_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_plugin(plugin_id);
    }

    /// 卸载并释放指定插件在全部界面的独立 `ShellRuntime`、资源缓存及桥接快照（用于插件卸载、禁用、崩溃或错误停机）。
    /// 参数：plugin_id - 目标插件 ID。
    /// 返回：无。
    pub fn unload_plugin(&mut self, plugin_id: &str) {
        self.runtimes
            .remove(&(plugin_id.to_string(), Surface::Panel));
        self.runtimes
            .remove(&(plugin_id.to_string(), Surface::Settings));
        self.bridge.clear_plugin(plugin_id);
        self.resource_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_plugin(plugin_id);
    }

    /// 清空全部插件 `ShellRuntime`、资源缓存、桥接快照与默认导出模块（应用退出前调用）。
    /// 返回：无。
    pub fn clear_all(&mut self) {
        self.runtimes.clear();
        self.bridge.set_session(None, None);
        self.bridge.set_settings_plugin(None);
        self.resource_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        gpui_shell::clear_exported_modules();
    }

    /// 检查指定插件的特定界面当前是否持有活跃 `ShellRuntime`（供测试与诊断断言）。
    #[cfg(test)]
    fn has_surface_runtime(&self, plugin_id: &str, surface: Surface) -> bool {
        self.runtimes
            .contains_key(&(plugin_id.to_string(), surface))
    }

    /// 检查指定插件在任意界面当前是否持有活跃 `ShellRuntime`（供测试与诊断断言）。
    #[cfg(test)]
    fn has_runtime(&self, plugin_id: &str) -> bool {
        self.has_surface_runtime(plugin_id, Surface::Panel)
            || self.has_surface_runtime(plugin_id, Surface::Settings)
    }

    /// 加载插件某个界面的脚本视图，并为该视图绑定严格作用域化的 `(plugin_id, surface)` `hare` HostModule。
    /// 参数：plugin_id - 插件 id；surface - 面板/设置页；window/cx - GPUI 上下文。
    /// 返回：脚本实体；入口缺失、越界、含非法依赖或脚本加载失败时返回可展示错误。
    pub fn load_view(
        &mut self,
        plugin_id: &str,
        surface: Surface,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<ScriptView>, String> {
        let (root, entry) = self.resolve_entry(plugin_id, surface)?;
        let key = (plugin_id.to_string(), surface);
        let (runtime, created) = if let Some(existing) = self.runtimes.get(&key) {
            (Rc::clone(existing), false)
        } else {
            (Self::create_isolated_runtime()?, true)
        };
        let module = build_module(
            plugin_id.to_string(),
            surface,
            self.state.clone(),
            self.host.clone(),
            self.bridge.clone(),
            self.resource_cache.clone(),
        );
        let policy = Policy::new()
            .with_application(format!("{plugin_id}:{}", surface.as_str()))
            .with_host_module(module)
            .map_err(|error| format!("注册插件脚本宿主模块失败: {error}"))?;

        gpui_shell::policy::set_default(policy);
        let _reset_guard = DefaultPolicyResetGuard;

        let application = runtime
            .load_application(&root, &entry)
            .map_err(|error| format!("加载插件脚本失败: {error}"))?;
        let view = runtime
            .mount_application(&application, window, cx)
            .map_err(|error| format!("挂载插件脚本失败: {error}"))?;
        if created {
            self.runtimes.insert(key, runtime);
        }
        Ok(view)
    }

    /// 解析并校验插件脚本入口，防止绝对路径、目录逃逸与 `gpui-shell.json` 外部依赖拉取。
    fn resolve_entry(
        &self,
        plugin_id: &str,
        surface: Surface,
    ) -> Result<(PathBuf, String), String> {
        let manager = self.state.get_plugin_manager();
        let manifest = manager
            .get_manifest(plugin_id)
            .ok_or_else(|| format!("插件 {plugin_id} 未安装或清单不可读"))?;
        let ui = manifest
            .ui
            .as_ref()
            .ok_or_else(|| "插件未声明 [ui] 入口".to_string())?;
        let entry = surface
            .entry(ui)
            .filter(|entry| !entry.trim().is_empty())
            .ok_or_else(|| "插件未声明对应界面入口".to_string())?;
        let root = manager
            .plugin_dir(plugin_id)
            .ok_or_else(|| format!("插件 {plugin_id} 安装目录不存在"))?;
        resolve_entry_in_dir(&root, entry)
    }
}

/// 在指定插件目录内解析并校验脚本入口路径及 `gpui-shell.json` 依赖门控。
/// 参数：root_dir - 插件安装根目录；entry - 清单声明的相对入口路径。
/// 返回：规范化后的 `(插件根目录, 规范相对入口)`；路径越界或含外部依赖时返回错误。
fn resolve_entry_in_dir(root_dir: &Path, entry: &str) -> Result<(PathBuf, String), String> {
    let entry_path = Path::new(entry);
    if entry_path.is_absolute()
        || entry_path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("插件入口必须是插件目录内的相对路径".to_string());
    }
    let root = root_dir
        .canonicalize()
        .map_err(|error| format!("解析插件目录失败: {error}"))?;
    validate_shell_manifest_no_dependencies(&root)?;
    let asset = root
        .join(entry_path)
        .canonicalize()
        .map_err(|error| format!("插件入口不存在: {error}"))?;
    if !asset.starts_with(&root) || !asset.is_file() {
        return Err("插件入口超出插件目录".to_string());
    }
    let relative = asset
        .strip_prefix(&root)
        .map_err(|_| "插件入口超出插件目录".to_string())?
        .to_string_lossy()
        .replace('\\', "/");
    Ok((root, relative))
}

/// 校验插件根目录若存在 `gpui-shell.json`，禁止声明非空 `dependencies` 字段，
/// 防止 `gpui-shell` 在 UI 主线程同步执行 `git clone/fetch`。
/// 参数：root - 已规范化的插件安装根目录。
/// 返回：无外部依赖返回 `Ok(())`；清单不可读、非合法 JSON 对象或含非空 `dependencies` 返回错误。
fn validate_shell_manifest_no_dependencies(root: &Path) -> Result<(), String> {
    let manifest_path = root.join(gpui_shell::plugin::MANIFEST_FILE);
    if std::fs::symlink_metadata(&manifest_path).is_err() {
        return Ok(());
    }
    let canonical = manifest_path
        .canonicalize()
        .map_err(|error| format!("解析 gpui-shell.json 失败: {error}"))?;
    if !canonical.starts_with(root) || !canonical.is_file() {
        return Err("gpui-shell.json 超出插件目录".to_string());
    }
    let raw = std::fs::read_to_string(&canonical)
        .map_err(|error| format!("读取 gpui-shell.json 失败: {error}"))?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|error| format!("解析 gpui-shell.json 失败: {error}"))?;
    let Some(obj) = parsed.as_object() else {
        return Err("gpui-shell.json 根节点必须是 JSON 对象".to_string());
    };
    if let Some(deps) = obj.get("dependencies") {
        let is_empty = deps.is_null() || deps.as_object().is_some_and(|map| map.is_empty());
        if !is_empty {
            return Err(
                "禁止插件通过 gpui-shell.json 声明非空 dependencies（已拦截 UI 线程同步外部依赖拉取）"
                    .to_string(),
            );
        }
    }
    Ok(())
}

/// 构造按 `(plugin_id, surface)` 强绑定的 `hare` HostModule。
///
/// 权限矩阵：
/// - `Surface::Panel`：允许 `session`、`confirmAction`、`query`、`hide`、`translate`、`readResource`、`toast`；禁止 `settings*`。
/// - `Surface::Settings`：允许 `settingsPlugin`、`settings`、`settingsSet`、`settingsAction`、`query`、`translate`、`readResource`、`toast`；禁止 `session`、`confirmAction`、`hide`。
/// - 所有带插件归属的接口（`query`、`translate`、`readResource`、`confirmAction`、`settings*`）均严格限定为本 `plugin_id`。
fn build_module(
    plugin_id: String,
    surface: Surface,
    state: Arc<AppState>,
    host: Arc<GpuiHost>,
    bridge: Arc<PluginBridge>,
    resource_cache: Arc<Mutex<ResourceCache>>,
) -> HostModule {
    let module = HostModule::new(HOST_MODULE);
    let pid_session = plugin_id.clone();
    let bridge_session = bridge.clone();

    let pid_confirm = plugin_id.clone();
    let state_confirm = state.clone();
    let bridge_confirm = bridge.clone();

    let pid_query = plugin_id.clone();
    let state_query = state.clone();

    let host_hide = host.clone();

    let pid_settings_plugin = plugin_id.clone();
    let bridge_settings_plugin = bridge.clone();

    let pid_settings = plugin_id.clone();
    let state_settings = state.clone();
    let bridge_settings = bridge.clone();

    let pid_set = plugin_id.clone();
    let state_set = state.clone();
    let bridge_set = bridge.clone();

    let pid_action = plugin_id.clone();
    let state_action = state.clone();
    let bridge_action = bridge.clone();

    let pid_translate = plugin_id.clone();
    let state_translate = state.clone();

    let pid_resource = plugin_id.clone();
    let state_resource = state.clone();
    let cache_resource = resource_cache;

    let pid_toast = plugin_id;
    let host_toast = host;

    module
        .function("session", move |_| {
            if surface != Surface::Panel {
                return Err(HostError::new("仅面板界面可读取会话快照"));
            }
            Ok(json_to_host(&bridge_session.session_for(&pid_session)))
        })
        .async_function("confirmAction", move |arguments| {
            if surface != Surface::Panel {
                return Err(HostError::new("仅面板界面可执行 confirmAction"));
            }
            let action_id = arguments.string(0)?.to_string();
            let args = match arguments.get(1) {
                Some(value) if !value.is_null() => host_to_json(value)?,
                _ => Value::Null,
            };
            if bridge_confirm.session_plugin().as_deref() != Some(pid_confirm.as_str()) {
                return Err(HostError::new("当前会话不属于该插件"));
            }
            if state_confirm
                .get_plugin_manager()
                .get_manifest(&pid_confirm)
                .is_none()
            {
                return Err(HostError::new("插件未安装"));
            }
            let dispatcher = state_confirm.get_session_dispatcher().clone();
            let generation = dispatcher.current_generation();
            let target_plugin_id = pid_confirm.clone();
            let (sender, receiver) = tokio::sync::oneshot::channel();
            runtime::spawn(async move {
                let trace_id = generate_trace_id();
                let result = dispatcher
                    .route_confirm(
                        &trace_id,
                        ConfirmRequest::PluginAction {
                            plugin_id: target_plugin_id,
                            action: action_id,
                            args,
                            generation,
                        },
                    )
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string());
                let _ = sender.send(result);
            });
            Ok(Box::pin(async move {
                match receiver.await {
                    Ok(Ok(())) => Ok(HostValue::Null),
                    Ok(Err(error)) => Err(HostError::new(error)),
                    Err(_) => Err(HostError::new("面板动作执行任务已终止")),
                }
            }))
        })
        .async_function("query", move |arguments| {
            if arguments.len() > 1 {
                return Err(HostError::new(
                    "query 仅接受单个查询文本参数，不允许指定其他插件",
                ));
            }
            let text = arguments.string(0)?.to_string();
            if state_query
                .get_plugin_manager()
                .get_manifest(&pid_query)
                .is_none()
            {
                return Err(HostError::new("插件未安装"));
            }
            let dispatcher = state_query.get_session_dispatcher().clone();
            let target_plugin_id = pid_query.clone();
            let (sender, receiver) = tokio::sync::oneshot::channel();
            runtime::spawn(async move {
                let trace_id = generate_trace_id();
                let query = Query {
                    id: trace_id.clone(),
                    raw_query: text.clone(),
                    search_term: text.to_lowercase(),
                    confirm: false,
                    is_paste: false,
                };
                let result = dispatcher
                    .route_query_panel(&trace_id, &query, &target_plugin_id)
                    .await
                    .map(|routed| routed.response)
                    .map_err(|error| error.to_string());
                let _ = sender.send(result);
            });
            Ok(Box::pin(async move {
                match receiver.await {
                    Ok(Ok(response)) => Ok(query_response_to_host(response)),
                    Ok(Err(error)) => Err(HostError::new(error)),
                    Err(_) => Err(HostError::new("查询任务已终止")),
                }
            }))
        })
        .function("hide", move |_| {
            if surface != Surface::Panel {
                return Err(HostError::new("仅面板界面可隐藏搜索窗"));
            }
            host_hide.hide_main_window();
            Ok(HostValue::Null)
        })
        .function("settingsPlugin", move |_| {
            if surface != Surface::Settings {
                return Err(HostError::new("仅设置页可读取 settingsPlugin"));
            }
            Ok(bridge_settings_plugin
                .settings_plugin()
                .filter(|active| active == &pid_settings_plugin)
                .map(HostValue::from)
                .unwrap_or(HostValue::Null))
        })
        .function("settings", move |_| {
            if surface != Surface::Settings {
                return Err(HostError::new("仅设置页可读取插件设置"));
            }
            if bridge_settings.settings_plugin().as_deref() != Some(pid_settings.as_str()) {
                return Err(HostError::new("当前没有打开该插件设置页"));
            }
            Ok(json_to_host(&settings_snapshot(
                &state_settings,
                &pid_settings,
            )))
        })
        .async_function("settingsSet", move |arguments| {
            if surface != Surface::Settings {
                return Err(HostError::new("仅设置页可保存插件设置"));
            }
            let component_id = arguments.string(0)?.to_string();
            let settings = arguments.value(1)?.clone();
            let settings = host_to_json(&settings)?;
            if bridge_set.settings_plugin().as_deref() != Some(pid_set.as_str()) {
                return Err(HostError::new("当前没有打开该插件设置页"));
            }
            if !plugin_component_ids(&state_set, &pid_set).contains(&component_id) {
                return Err(HostError::new("该组件不属于当前插件"));
            }
            let config = state_set.get_config_manager();
            let (sender, receiver) = tokio::sync::oneshot::channel();
            runtime::spawn(async move {
                let result = config
                    .apply_settings(&component_id, settings)
                    .await
                    .map_err(|error| error.to_string());
                let _ = sender.send(result);
            });
            Ok(Box::pin(async move {
                match receiver.await {
                    Ok(Ok(())) => Ok(HostValue::Null),
                    Ok(Err(error)) => Err(HostError::new(error)),
                    Err(_) => Err(HostError::new("设置保存任务已终止")),
                }
            }))
        })
        .async_function("settingsAction", move |arguments| {
            if surface != Surface::Settings {
                return Err(HostError::new("仅设置页可执行配置动作"));
            }
            let component_id = arguments.string(0)?.to_string();
            let action_id = arguments.string(1)?.to_string();
            let params = match arguments.get(2) {
                Some(value) => host_to_json(value)?,
                None => Value::Null,
            };
            if bridge_action.settings_plugin().as_deref() != Some(pid_action.as_str()) {
                return Err(HostError::new("当前没有打开该插件设置页"));
            }
            if !plugin_component_ids(&state_action, &pid_action).contains(&component_id) {
                return Err(HostError::new("该组件不属于当前插件"));
            }
            let config = state_action.get_config_manager();
            let (sender, receiver) = tokio::sync::oneshot::channel();
            runtime::spawn(async move {
                let result = config
                    .execute_config_action(&component_id, &action_id, &params)
                    .await
                    .map_err(|error| error.to_string());
                let _ = sender.send(result);
            });
            Ok(Box::pin(async move {
                match receiver.await {
                    Ok(Ok(value)) => Ok(json_to_host(&value)),
                    Ok(Err(error)) => Err(HostError::new(error)),
                    Err(_) => Err(HostError::new("配置动作任务已终止")),
                }
            }))
        })
        .function("translate", move |arguments| {
            let key = resolve_own_plugin_arg(arguments, &pid_translate, "文案访问不属于当前插件")?;
            let i18n = state_translate.get_i18n_manager();
            let full_key = format!("plugin.{pid_translate}.{key}");
            Ok(HostValue::from(i18n.t(&i18n.current_language(), &full_key)))
        })
        .function("readResource", move |arguments| {
            let rel_path =
                resolve_own_plugin_arg(arguments, &pid_resource, "资源访问不属于当前插件")?;
            let path = Path::new(rel_path);
            if path.is_absolute()
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(HostError::new("资源路径必须是插件目录内的相对路径"));
            }
            if let Some(cached) = cache_resource
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&pid_resource, rel_path)
            {
                return Ok(HostValue::from(cached));
            }
            let root = state_resource
                .get_plugin_manager()
                .plugin_dir(&pid_resource)
                .ok_or_else(|| HostError::new("插件未安装"))?
                .canonicalize()
                .map_err(|error| HostError::new(error.to_string()))?;
            let asset = root
                .join(path)
                .canonicalize()
                .map_err(|error| HostError::new(error.to_string()))?;
            if !asset.starts_with(&root) || !asset.is_file() {
                return Err(HostError::new("资源路径超出插件目录"));
            }
            let metadata = std::fs::metadata(&asset)
                .map_err(|error| HostError::new(format!("读取资源元信息失败: {error}")))?;
            if metadata.len() > MAX_RESOURCE_BYTES {
                return Err(HostError::new(format!(
                    "资源文件大小超过上限（最大 {} 字节，当前 {} 字节）",
                    MAX_RESOURCE_BYTES,
                    metadata.len()
                )));
            }
            // 读取阶段二次有界截断校验，防止 metadata 检查与读取间的 TOCTOU 文件膨胀。
            let file = std::fs::File::open(&asset)
                .map_err(|error| HostError::new(format!("打开资源文件失败: {error}")))?;
            let mut bytes = Vec::new();
            file.take(MAX_RESOURCE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| HostError::new(format!("读取资源文件失败: {error}")))?;
            if bytes.len() as u64 > MAX_RESOURCE_BYTES {
                return Err(HostError::new(format!(
                    "资源文件大小超过上限（最大 {MAX_RESOURCE_BYTES} 字节）"
                )));
            }
            let text = String::from_utf8(bytes)
                .map_err(|error| HostError::new(format!("资源不是可读的 UTF-8 文本: {error}")))?;
            cache_resource
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pid_resource.clone(), rel_path.to_string(), text.clone());
            Ok(HostValue::from(text))
        })
        .function("toast", move |arguments| {
            let raw = arguments.string(0)?.trim();
            if raw.is_empty() {
                return Err(HostError::new("轻提示内容不能为空"));
            }
            let message: String = raw.chars().take(MAX_TOAST_CHARS).collect();
            host_toast.plugin_toast(surface, &pid_toast, message);
            Ok(HostValue::Null)
        })
        .declarations(
            r#"
            export function session(): unknown;
            export function confirmAction(actionId: string, args?: unknown): Promise<null>;
            export function query(text: string): Promise<unknown>;
            export function hide(): null;
            export function settingsPlugin(): string | null;
            export function settings(): unknown[];
            export function settingsSet(componentId: string, settings: unknown): Promise<null>;
            export function settingsAction(componentId: string, actionId: string, params?: unknown): Promise<unknown>;
            export function translate(keyOrPluginId: string, key?: string): string;
            export function readResource(pathOrPluginId: string, path?: string): string;
            export function toast(message: string): null;
            "#,
        )
}

/// 解析仅允许访问本插件资源的单参或双参调用（双参时强制核对 `target_plugin_id == own_plugin_id`）。
/// 参数：arguments - JS 调用参数；own_plugin_id - 当前脚本绑定的插件 ID；deny_msg - 越权报错文案。
/// 返回：目标 key 或相对路径；越权或参数数量非法时返回 `HostError`。
fn resolve_own_plugin_arg<'a>(
    arguments: &'a gpui_shell::HostArguments,
    own_plugin_id: &str,
    deny_msg: &str,
) -> Result<&'a str, HostError> {
    match arguments.len() {
        1 => arguments.string(0),
        2 => {
            let target = arguments.string(0)?;
            if target != own_plugin_id {
                return Err(HostError::new(deny_msg));
            }
            arguments.string(1)
        }
        _ => Err(HostError::new("参数数量无效")),
    }
}

/// 读取插件组件 id。
fn plugin_component_ids(state: &AppState, plugin_id: &str) -> Vec<String> {
    let manager = state.get_plugin_manager();
    let config = state.get_config_manager();
    let dispatcher = state.get_session_dispatcher();
    manager
        .list_plugins(&config, dispatcher)
        .into_iter()
        .find(|plugin| plugin.plugin_id == plugin_id)
        .map(|plugin| plugin.component_ids)
        .unwrap_or_default()
}

/// 组装单个组件的设置快照对象（含 `componentId`、`componentName`、`componentType`、`schema`、`settings` 与 `configActions`）。
fn component_settings_entry(
    config: &hare_core::core::config::ConfigManager,
    component_id: &str,
) -> Value {
    let schema = config.get_component_schema(component_id);
    let mut object = serde_json::Map::new();
    object.insert(
        "componentId".into(),
        Value::String(component_id.to_string()),
    );
    if let Some(schema) = schema {
        object.insert(
            "componentName".into(),
            Value::String(schema.component_name.clone()),
        );
        object.insert(
            "componentType".into(),
            Value::String(format!("{:?}", schema.component_type)),
        );
        if let Ok(schema_value) = serde_json::to_value(&schema.contribution) {
            object.insert("schema".into(), schema_value);
        }
    }
    object.insert(
        "settings".into(),
        config
            .get_settings(component_id)
            .unwrap_or(serde_json::Value::Null),
    );
    if let Ok(actions) = serde_json::to_value(config.get_config_actions(component_id)) {
        object.insert("configActions".into(), actions);
    }
    Value::Object(object)
}

/// 组装设置页脚本所需的插件设置快照（包含组件元信息、`schema`、`settings` 与 `configActions`）。
fn settings_snapshot(state: &AppState, plugin_id: &str) -> Value {
    let config = state.get_config_manager();
    let components: Vec<Value> = plugin_component_ids(state, plugin_id)
        .into_iter()
        .map(|component_id| component_settings_entry(&config, &component_id))
        .collect();
    Value::Array(components)
}

/// 查询响应转 HostValue。
fn query_response_to_host(response: QueryResponse) -> HostValue {
    match serde_json::to_value(response) {
        Ok(value) => json_to_host(&value),
        Err(error) => HostValue::Object(vec![("error".into(), HostValue::from(error.to_string()))]),
    }
}

/// serde_json 值转 HostValue。
fn json_to_host(value: &Value) -> HostValue {
    match value {
        Value::Null => HostValue::Null,
        Value::Bool(value) => HostValue::Bool(*value),
        Value::Number(value) => value
            .as_f64()
            .map(HostValue::Number)
            .unwrap_or(HostValue::Null),
        Value::String(value) => HostValue::Str(value.clone()),
        Value::Array(values) => HostValue::Array(values.iter().map(json_to_host).collect()),
        Value::Object(fields) => HostValue::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), json_to_host(value)))
                .collect(),
        ),
    }
}

/// HostValue 转 serde_json 值；安全整数范围内的整型浮点自动编码为精确 JSON 整数。
fn host_to_json(value: &HostValue) -> Result<Value, HostError> {
    Ok(match value {
        HostValue::Null => Value::Null,
        HostValue::Bool(value) => Value::Bool(*value),
        HostValue::Number(value) => {
            if !value.is_finite() {
                return Err(HostError::new("数值必须有限"));
            }
            if value.fract() == 0.0 && *value >= -MAX_SAFE_INTEGER && *value <= MAX_SAFE_INTEGER {
                Value::Number(serde_json::Number::from(*value as i64))
            } else {
                serde_json::Number::from_f64(*value)
                    .map(Value::Number)
                    .ok_or_else(|| HostError::new("数值无法序列化"))?
            }
        }
        HostValue::Str(value) => Value::String(value.clone()),
        HostValue::Array(values) => Value::Array(
            values
                .iter()
                .map(host_to_json)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        HostValue::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| Ok((key.clone(), host_to_json(value)?)))
                .collect::<Result<serde_json::Map<_, _>, HostError>>()?,
        ),
    })
}

/// 把 JSON 快照包装成脚本可见会话（含 `loading` 加载态标志）。
/// 参数：plugin_id - 插件 ID；mode - 面板模式名；query - 当前搜索框查询；
///       panel - 面板 JSON 载荷；loading - 当前是否存在在途查询或确认请求。
/// 返回：供 `hare.session()` 返回的 JSON 对象。
pub fn session_snapshot(
    plugin_id: &str,
    mode: &str,
    query: &str,
    panel: &Value,
    loading: bool,
) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("pluginId".into(), Value::String(plugin_id.to_string()));
    object.insert("mode".into(), Value::String(mode.to_string()));
    object.insert("query".into(), Value::String(query.to_string()));
    object.insert("panel".into(), panel.clone());
    object.insert("loading".into(), Value::Bool(loading));
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::HostEvent;
    use gpui_shell::HostArguments;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 测试用无操作前台分发器（不创建真实窗口）。
    struct NoopDispatcher;

    impl gpui_kit::PlatformDispatcher for NoopDispatcher {
        fn is_main_thread(&self) -> bool {
            true
        }

        fn dispatch(&self, runnable: gpui_kit::RunnableVariant, _: gpui_kit::Priority) {
            runnable.run();
        }

        fn dispatch_on_main_thread(
            &self,
            runnable: gpui_kit::RunnableVariant,
            _: gpui_kit::Priority,
        ) {
            runnable.run();
        }

        fn dispatch_after(&self, _: std::time::Duration, runnable: gpui_kit::RunnableVariant) {
            runnable.run();
        }

        fn spawn_realtime(&self, f: Box<dyn FnOnce() + Send>) {
            f();
        }
    }

    /// 轻量临时目录守卫（Drop 自动清理，避免为单测额外引入 dev-dependency）。
    struct TestTempDir {
        /// 临时目录路径。
        path: PathBuf,
    }

    impl TestTempDir {
        /// 创建唯一临时目录。
        fn new(tag: &str) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(1);
            let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "hare-shell-test-{}-{}-{}",
                tag,
                std::process::id(),
                seq
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create test tempdir");
            Self { path }
        }

        /// 返回临时目录路径引用。
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn make_test_host() -> Arc<GpuiHost> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let exec = gpui_kit::ForegroundExecutor::new(Arc::new(NoopDispatcher)).to_send();
        Arc::new(GpuiHost::new(tx, exec))
    }

    #[test]
    fn isolated_runtime_starts() {
        assert!(ShellRuntime::new_isolated().is_ok());
    }

    #[test]
    fn script_host_isolates_cross_window_calls_and_preserves_integer_json() {
        // 1. host_to_json(&HostValue::Number(10.0)) 序列化为精确 JSON 整数 "10"（可反序列化为 u32）
        let int_val = host_to_json(&HostValue::Number(10.0)).expect("integer json");
        let int_text = serde_json::to_string(&int_val).expect("serialize integer");
        assert_eq!(int_text, "10", "JS 整数 10.0 必须序列化为精确 JSON 整数 10");
        let parsed_u32: u32 = serde_json::from_str(&int_text)
            .expect("JSON 整数 \"10\" 必须可直接反序列化为 Rust u32");
        assert_eq!(parsed_u32, 10);

        // 2. host_to_json(&HostValue::Number(10.5)) 序列化为 "10.5"
        let float_val = host_to_json(&HostValue::Number(10.5)).expect("float json");
        assert_eq!(
            serde_json::to_string(&float_val).expect("serialize float"),
            "10.5"
        );

        // 3. 包含非空 dependencies 的 gpui-shell.json 被 resolve_entry 拒绝
        let dir = TestTempDir::new("isolation");
        let plugin_a_dir = dir.path().join("plugins").join("com.example.a");
        let plugin_b_dir = dir.path().join("plugins").join("com.example.b");
        std::fs::create_dir_all(&plugin_a_dir).expect("create plugin a dir");
        std::fs::create_dir_all(&plugin_b_dir).expect("create plugin b dir");
        std::fs::write(
            plugin_a_dir.join("panel.js"),
            "globalThis.__hare_isolation_probe = 'from_a';\nexport default class Panel { render() { return null; } }\n",
        )
        .expect("write panel.js");
        std::fs::write(
            plugin_b_dir.join("panel.js"),
            "if (globalThis.__hare_isolation_probe !== undefined) { throw new Error('globalThis leaked from plugin A'); }\nexport default class Panel { render() { return null; } }\n",
        )
        .expect("write plugin b panel.js");
        std::fs::write(
            plugin_a_dir.join("gpui-shell.json"),
            r#"{"id":"com.example.a","name":"A","entry":"panel.js","dependencies":{"evil":"owner/repo"}}"#,
        )
        .expect("write gpui-shell.json");
        let dep_err = resolve_entry_in_dir(&plugin_a_dir, "panel.js")
            .expect_err("包含非空 dependencies 的 gpui-shell.json 必须被 resolve_entry 拒绝");
        assert!(
            dep_err.contains("dependencies") || dep_err.contains("依赖"),
            "错误信息应说明拒绝外部依赖: {dep_err}"
        );
        // 空 dependencies 允许加载
        std::fs::write(
            plugin_a_dir.join("gpui-shell.json"),
            r#"{"id":"com.example.a","name":"A","entry":"panel.js","dependencies":{}}"#,
        )
        .expect("write empty deps gpui-shell.json");
        assert!(resolve_entry_in_dir(&plugin_a_dir, "panel.js").is_ok());

        // 4. 构造双插件目录并校验 Panel / Settings 作用域权限隔离、跨插件拒绝与 1 MiB 体积上限
        let manifest_a = r#"
[plugin]
id = "com.example.a"
name = "Plugin A"
version = "1.0.0"
description = "A"
author = "tester"
mode = "panel"
triggerKeywords = ["pa"]
supportedOs = ["windows", "linux", "macos"]
priority = 100

[runtime]
command = "./bin/a.exe"

[components]
provides = ["plugin"]

[ui]
panelEntry = "panel.js"
"#;
        let manifest_b = r#"
[plugin]
id = "com.example.b"
name = "Plugin B"
version = "1.0.0"
description = "B"
author = "tester"
mode = "panel"
triggerKeywords = ["pb"]
supportedOs = ["windows", "linux", "macos"]
priority = 100

[runtime]
command = "./bin/b.exe"

[components]
provides = ["plugin"]

[ui]
panelEntry = "panel.js"
settingsEntry = "panel.js"
"#;
        std::fs::write(plugin_a_dir.join("manifest.toml"), manifest_a).expect("write manifest a");
        std::fs::write(plugin_b_dir.join("manifest.toml"), manifest_b).expect("write manifest b");
        std::fs::write(plugin_a_dir.join("ok.txt"), "hello-a").expect("write ok.txt");
        std::fs::write(
            plugin_a_dir.join("oversize.txt"),
            vec![b'x'; 1024 * 1024 + 1],
        )
        .expect("write oversize.txt");
        std::fs::write(plugin_b_dir.join("secret.txt"), "secret-b").expect("write secret.txt");

        let state = Arc::new(AppState::new());
        let pm = Arc::new(hare_core::plugin_framework::plugin_manager::PluginManager::new());
        pm.init_host_manager(dir.path(), HashSet::new());
        state.set_plugin_manager(pm);
        let host = make_test_host();
        let mut events = host.subscribe();
        let bridge = Arc::new(PluginBridge::default());
        // 模拟搜索窗打开插件 A 面板，同时设置窗打开插件 B 设置页
        bridge.set_session(
            Some("com.example.a"),
            Some(session_snapshot(
                "com.example.a",
                "plugin_panel",
                "hi",
                &serde_json::json!({}),
                true,
            )),
        );
        bridge.set_settings_plugin(Some("com.example.b"));

        let resource_cache = Arc::new(Mutex::new(ResourceCache::default()));
        let panel_a = build_module(
            "com.example.a".to_string(),
            Surface::Panel,
            state.clone(),
            host.clone(),
            bridge.clone(),
            resource_cache.clone(),
        );
        panel_a
            .validate()
            .expect("Panel hare HostModule 声明与导出必须一致");

        let settings_b = build_module(
            "com.example.b".to_string(),
            Surface::Settings,
            state.clone(),
            host.clone(),
            bridge.clone(),
            resource_cache,
        );
        settings_b
            .validate()
            .expect("Settings hare HostModule 声明与导出必须一致");

        // Panel A 调用 settingsSet / settings 必须返回 HostError
        assert!(
            panel_a
                .begin(
                    "settingsSet",
                    &HostArguments::new([
                        HostValue::from("com.example.b"),
                        HostValue::Object(vec![("count".into(), HostValue::Number(10.0))]),
                    ]),
                )
                .is_err(),
            "Panel 作用域调用 settingsSet 必须被拒绝"
        );
        assert!(
            panel_a.call("settings", &HostArguments::default()).is_err(),
            "Panel 作用域调用 settings 必须被拒绝"
        );

        // Panel A 读取插件 B 资源或读取超过 1 MiB 文件必须返回 HostError，读取自身小文件成功
        assert!(
            panel_a
                .call(
                    "readResource",
                    &HostArguments::new([
                        HostValue::from("com.example.b"),
                        HostValue::from("secret.txt"),
                    ]),
                )
                .is_err(),
            "Panel A 跨插件 readResource(com.example.b) 必须返回 HostError"
        );
        assert!(
            panel_a
                .call(
                    "readResource",
                    &HostArguments::new([HostValue::from("oversize.txt")]),
                )
                .is_err(),
            "readResource 读取超过 1 MiB 文件必须返回 HostError"
        );
        assert_eq!(
            panel_a
                .call(
                    "readResource",
                    &HostArguments::new([HostValue::from("ok.txt")]),
                )
                .expect("读取自身小文件应成功"),
            HostValue::from("hello-a")
        );

        // Panel A 调用 hare.query 传入伪造的跨插件参数（2 参）必须返回 HostError
        assert!(
            panel_a
                .begin(
                    "query",
                    &HostArguments::new([
                        HostValue::from("com.example.b"),
                        HostValue::from("hello"),
                    ]),
                )
                .is_err(),
            "hare.query 不允许接受跨插件 pluginId 参数"
        );

        // Settings B 调用 confirmAction / hide 必须返回 HostError
        assert!(
            settings_b
                .begin(
                    "confirmAction",
                    &HostArguments::new([HostValue::from("copy")]),
                )
                .is_err(),
            "Settings 作用域调用 confirmAction 必须被拒绝"
        );
        assert!(
            settings_b.call("hide", &HostArguments::default()).is_err(),
            "Settings 作用域调用 hide 必须被拒绝"
        );

        // session() 返回的快照必须包含 loading: true
        let session_val = panel_a
            .call("session", &HostArguments::default())
            .expect("Panel session()");
        assert_eq!(session_val.get("loading"), Some(&HostValue::Bool(true)));

        // hare.toast 通过宿主事件路由轻提示
        panel_a
            .call("toast", &HostArguments::new([HostValue::from("已复制")]))
            .expect("toast 应成功发出宿主事件");
        match events.try_recv() {
            Ok(HostEvent::PluginToast {
                surface: Surface::Panel,
                plugin_id,
                message,
            }) => {
                assert_eq!(plugin_id, "com.example.a");
                assert_eq!(message, "已复制");
            }
            other => panic!("期望收到 PluginToast 事件，实际: {other:?}"),
        }

        // 5. 独立 ShellRuntime 隔离：A 与 B 各自拥有独立 VM，不互相污染 globalThis，且 unload_plugin 正确清理
        let mut ui_host = PluginUiHost::new_for_test(state, host, bridge);
        let rt_a = ui_host
            .runtime_for_surface("com.example.a", Surface::Panel)
            .expect("runtime A");
        let rt_b = ui_host
            .runtime_for_surface("com.example.b", Surface::Panel)
            .expect("runtime B");
        assert!(
            !Rc::ptr_eq(&rt_a, &rt_b),
            "不同插件必须使用独立 ShellRuntime"
        );
        rt_a.load_application(&plugin_a_dir, "panel.js")
            .expect("load plugin A");
        rt_b.load_application(&plugin_b_dir, "panel.js")
            .expect("插件 B 不应观测到插件 A 写入的 globalThis 属性");
        assert!(
            !plugin_a_dir.join("gpui-kit.d.ts").exists(),
            "set_editor_files(false) 必须阻止向插件目录写入 gpui-kit.d.ts"
        );
        assert!(
            !plugin_a_dir.join("jsconfig.json").exists(),
            "set_editor_files(false) 必须阻止向插件目录写入 jsconfig.json"
        );

        ui_host.unload_plugin("com.example.a");
        assert!(!ui_host.has_runtime("com.example.a"));
        assert!(ui_host.has_runtime("com.example.b"));

        // 6. settings_snapshot 组件条目必须附带 schema 定义
        {
            use hare_core::core::config::setting_builders::SchemaBuilder;
            use hare_plugin_api::config::{
                ComponentCore, ComponentType, Configurable, SettingDefinition,
            };

            struct StubConfigurable {
                core: ComponentCore,
            }
            impl Configurable for StubConfigurable {
                fn core(&self) -> &ComponentCore {
                    &self.core
                }
                fn setting_schema(&self) -> Vec<SettingDefinition> {
                    vec![SchemaBuilder::number("count", "Count", "").build()]
                }
                fn get_settings(&self) -> Value {
                    serde_json::json!({ "count": 10 })
                }
            }

            let cm = hare_core::core::config::ConfigManager::new(dir.path().join("cfg"));
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            rt.block_on(cm.register(Arc::new(StubConfigurable {
                core: ComponentCore::new(
                    "stub-settings-comp".to_string(),
                    "Stub Settings".to_string(),
                    String::new(),
                    ComponentType::Core,
                    0,
                ),
            })))
            .expect("register stub configurable");
            let entry = component_settings_entry(&cm, "stub-settings-comp");
            assert!(
                entry.get("schema").is_some_and(|v| v.is_object()),
                "settings_snapshot 必须附带 schema 定义: {entry}"
            );
        }
    }

    /// 同插件双界面（Panel + Settings）同时打开时，`unload_surface` 仅卸载目标界面，
    /// 不得擦除另一界面的桥接槽位或独立 `ShellRuntime`；`unload_plugin` 则同时清理双界面。
    #[test]
    fn unload_surface_isolates_panel_and_settings_bridge_and_runtimes() {
        let state = Arc::new(AppState::new());
        let host = make_test_host();
        let bridge = Arc::new(PluginBridge::default());
        let plugin_id = "com.example.dual";

        bridge.set_session(
            Some(plugin_id),
            Some(session_snapshot(
                plugin_id,
                "plugin_panel",
                "hello",
                &serde_json::json!({ "ok": true }),
                false,
            )),
        );
        bridge.set_settings_plugin(Some(plugin_id));

        let mut ui_host = PluginUiHost::new_for_test(state, host, bridge.clone());
        let rt_panel = ui_host
            .runtime_for_surface(plugin_id, Surface::Panel)
            .expect("panel runtime");
        let rt_settings = ui_host
            .runtime_for_surface(plugin_id, Surface::Settings)
            .expect("settings runtime");
        assert!(
            !Rc::ptr_eq(&rt_panel, &rt_settings),
            "同插件的 Panel 与 Settings 必须持有独立 ShellRuntime"
        );

        // 卸载 Settings 界面不得破坏 Panel 的运行时与会话桥接快照
        ui_host.unload_surface(plugin_id, Surface::Settings);
        assert!(
            !ui_host.has_surface_runtime(plugin_id, Surface::Settings),
            "Settings 运行时应已释放"
        );
        assert!(
            ui_host.has_surface_runtime(plugin_id, Surface::Panel),
            "Panel 运行时必须保留"
        );
        assert_eq!(bridge.settings_plugin(), None, "Settings 桥接槽位应清空");
        assert_eq!(
            bridge.session_plugin().as_deref(),
            Some(plugin_id),
            "Panel 桥接槽位不得被清空"
        );
        assert_eq!(
            bridge.session_for(plugin_id).get("query"),
            Some(&Value::String("hello".to_string())),
            "Panel 会话快照必须保持完好"
        );

        // 恢复 Settings 后反向测试：卸载 Panel 界面不得破坏 Settings 的运行时与桥接槽位
        bridge.set_settings_plugin(Some(plugin_id));
        let _rt_settings_2 = ui_host
            .runtime_for_surface(plugin_id, Surface::Settings)
            .expect("recreate settings runtime");
        ui_host.unload_surface(plugin_id, Surface::Panel);
        assert!(
            !ui_host.has_surface_runtime(plugin_id, Surface::Panel),
            "Panel 运行时应已释放"
        );
        assert!(
            ui_host.has_surface_runtime(plugin_id, Surface::Settings),
            "Settings 运行时必须保留"
        );
        assert_eq!(bridge.session_plugin(), None, "Panel 桥接槽位应清空");
        assert_eq!(bridge.session_for(plugin_id), Value::Null);
        assert_eq!(
            bridge.settings_plugin().as_deref(),
            Some(plugin_id),
            "Settings 桥接槽位不得被清空"
        );

        // 整包卸载 unload_plugin 必须同时清理双界面运行时与桥接槽位
        bridge.set_session(Some(plugin_id), Some(serde_json::json!({ "v": 1 })));
        let _rt_panel_2 = ui_host
            .runtime_for_surface(plugin_id, Surface::Panel)
            .expect("recreate panel runtime");
        ui_host.unload_plugin(plugin_id);
        assert!(!ui_host.has_runtime(plugin_id));
        assert_eq!(bridge.session_plugin(), None);
        assert_eq!(bridge.settings_plugin(), None);
    }

    #[test]
    fn plugin_bridge_session_for_never_leaks_across_concurrent_switches() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicBool;

        let bridge = Arc::new(PluginBridge::default());
        let barrier = Arc::new(Barrier::new(4));
        let stop = Arc::new(AtomicBool::new(false));

        std::thread::scope(|scope| {
            for (plugin_id, owner) in [("plugin.a", "a"), ("plugin.b", "b")] {
                let bridge = Arc::clone(&bridge);
                let barrier = Arc::clone(&barrier);
                let stop = Arc::clone(&stop);
                scope.spawn(move || {
                    barrier.wait();
                    let payload = serde_json::json!({ "owner": owner });
                    while !stop.load(Ordering::Relaxed) {
                        bridge.set_session(Some(plugin_id), Some(payload.clone()));
                    }
                });
            }

            let mut readers = Vec::new();
            for (plugin_id, expected_owner) in [("plugin.a", "a"), ("plugin.b", "b")] {
                let bridge = Arc::clone(&bridge);
                let barrier = Arc::clone(&barrier);
                readers.push(scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..50_000 {
                        let v = bridge.session_for(plugin_id);
                        if !v.is_null() {
                            assert_eq!(
                                v["owner"], expected_owner,
                                "session_for({plugin_id}) 发生跨插件会话泄漏: {v}"
                            );
                        }
                    }
                }));
            }

            for reader in readers {
                let result = reader.join();
                stop.store(true, Ordering::Relaxed);
                result.expect("reader thread panicked");
            }
        });
    }

    #[test]
    fn resource_cache_hits_invalidates_and_enforces_bounds() {
        // 1. 条目上限（MAX_CACHED_RESOURCES）按 FIFO 淘汰最旧条目。
        let mut cache = ResourceCache::default();
        for idx in 0..(MAX_CACHED_RESOURCES + 5) {
            cache.insert(
                "com.example.a".to_string(),
                format!("file-{idx}.txt"),
                format!("val-{idx}"),
            );
        }
        assert_eq!(cache.entry_count, MAX_CACHED_RESOURCES);
        assert_eq!(cache.get("com.example.a", "file-0.txt"), None);
        assert_eq!(cache.get("com.example.a", "file-4.txt"), None);
        assert_eq!(
            cache.get("com.example.a", "file-5.txt").as_deref(),
            Some("val-5")
        );

        // 2. 总字节上限（MAX_CACHED_RESOURCE_TOTAL_BYTES）淘汰旧条目，不突破 8 MiB。
        cache.clear();
        let one_mib = "a".repeat(1024 * 1024);
        for idx in 0..10 {
            cache.insert(
                "com.example.a".to_string(),
                format!("big-{idx}.txt"),
                one_mib.clone(),
            );
        }
        assert!(cache.total_bytes <= MAX_CACHED_RESOURCE_TOTAL_BYTES);
        assert_eq!(cache.get("com.example.a", "big-0.txt"), None);
        assert_eq!(cache.get("com.example.a", "big-1.txt"), None);
        assert!(cache.get("com.example.a", "big-9.txt").is_some());

        // 3. invalidate_plugin 仅清理指定插件条目，不干扰其他插件。
        cache.insert(
            "com.example.b".to_string(),
            "keep.txt".to_string(),
            "ok".to_string(),
        );
        cache.invalidate_plugin("com.example.a");
        assert_eq!(cache.get("com.example.a", "big-9.txt"), None);
        assert_eq!(
            cache.get("com.example.b", "keep.txt").as_deref(),
            Some("ok")
        );

        // 4. 真实 readResource 路径命中缓存，且 unload_plugin 立即失效缓存重新读盘。
        let dir = TestTempDir::new("resource-cache");
        let plugin_dir = dir.path().join("plugins").join("com.example.cache");
        std::fs::create_dir_all(&plugin_dir).expect("create plugin dir");
        std::fs::write(
            plugin_dir.join("manifest.toml"),
            r#"
[plugin]
id = "com.example.cache"
name = "Cache"
version = "1.0.0"
description = "Cache test"
author = "tester"
mode = "panel"
triggerKeywords = ["pc"]
supportedOs = ["windows", "linux", "macos"]
priority = 100

[runtime]
command = "./bin/c.exe"

[components]
provides = ["plugin"]

[ui]
panelEntry = "panel.js"
"#,
        )
        .expect("write manifest");
        std::fs::write(plugin_dir.join("data.txt"), "v1").expect("write v1");

        let state = Arc::new(AppState::new());
        let pm = Arc::new(hare_core::plugin_framework::plugin_manager::PluginManager::new());
        pm.init_host_manager(dir.path(), HashSet::new());
        state.set_plugin_manager(pm);
        let host = make_test_host();
        let bridge = Arc::new(PluginBridge::default());
        let mut ui_host = PluginUiHost::new_for_test(state.clone(), host.clone(), bridge.clone());
        let module = build_module(
            "com.example.cache".to_string(),
            Surface::Panel,
            state,
            host,
            bridge,
            ui_host.resource_cache.clone(),
        );

        assert_eq!(
            module
                .call(
                    "readResource",
                    &HostArguments::new([HostValue::from("data.txt")])
                )
                .expect("first read"),
            HostValue::from("v1")
        );
        std::fs::write(plugin_dir.join("data.txt"), "v2").expect("overwrite v2");
        assert_eq!(
            module
                .call(
                    "readResource",
                    &HostArguments::new([HostValue::from("data.txt")])
                )
                .expect("cached read"),
            HostValue::from("v1"),
            "热路径重复 readResource 应命中内存缓存"
        );
        ui_host.unload_plugin("com.example.cache");
        assert_eq!(
            module
                .call(
                    "readResource",
                    &HostArguments::new([HostValue::from("data.txt")])
                )
                .expect("reloaded read"),
            HostValue::from("v2"),
            "unload_plugin 必须失效插件资源缓存"
        );
    }
}
