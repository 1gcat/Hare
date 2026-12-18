//! 后端翻译服务。
//!
//! 内置 catalog 读取 `resource_dir/locales/<lang>.json`（构建时从
//! `crates/hare-core/locales` 复制到 exe 同级目录），供托盘菜单、
//! CLI 等后端用户可见文本查表；插件 catalog 由 PluginManager 在插件加载/卸载时
//! 注册/移除，经插件设置与 HostModule 下发给前端合并
//! （命名空间 `plugin.<id>.`）。
//!
//! 当前界面语言由本管理器内部持有：启动时按系统语言初始化，之后由 `kernel`
//! 在持久化配置加载完成及 general-config 语言变更时同步（`set_language`），
//! 消费方（托盘、host_handler、session_dispatcher）仅依赖本管理器，
//! 无需各自访问 ConfigManager。

use parking_lot::RwLock;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::warn;

use crate::utils::locale::get_default_app_language;

/// 宿主支持的语言列表。
pub const SUPPORTED_LANGUAGES: &[&str] = &["zh-Hans", "zh-Hant", "en"];

/// 插件语言包单文件大小上限（64 KiB），防止异常插件拖垮下发链路。
const PLUGIN_CATALOG_MAX_BYTES: u64 = 64 * 1024;

/// 插件语言包点分隔/嵌套键最大允许深度，防止深层键展开导致栈溢出或深度嵌套 DoS。
const PLUGIN_CATALOG_MAX_DEPTH: usize = 16;

/// 后端翻译服务。
pub struct I18nManager {
    /// 内置 catalog：语言码 → 扁平 key → 译文
    builtin: HashMap<String, HashMap<String, String>>,
    /// 插件 catalog：plugin_id → 语言码 → 原始嵌套 JSON（保留结构，下发时统一加前缀）
    plugins: RwLock<HashMap<String, HashMap<String, Value>>>,
    /// 当前界面语言（如 "zh-Hans"）
    current: RwLock<String>,
}

impl I18nManager {
    /// 加载内置语言包并创建管理器。
    /// 参数：locales_dir - 资源目录下的 locales 目录（含 `<lang>.json` 三份）。
    /// 返回：管理器实例；单份语言包缺失/损坏仅告警，不影响启动。
    pub fn load(locales_dir: PathBuf) -> Arc<Self> {
        let mut builtin = HashMap::new();
        for lang in SUPPORTED_LANGUAGES {
            let path = locales_dir.join(format!("{lang}.json"));
            let mut flat: HashMap<String, String> = HashMap::new();
            match std::fs::read_to_string(&path) {
                Ok(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(Value::Object(map)) => flatten_json(&Value::Object(map), "", &mut flat),
                    Ok(_) => warn!("语言包 {} 顶层不是对象，已跳过", lang),
                    Err(e) => warn!("语言包 {} 解析失败: {}", lang, e),
                },
                Err(e) => warn!("语言包 {} 读取失败（{}），t() 将回退到 key 原文", lang, e),
            }
            builtin.insert(lang.to_string(), flat);
        }
        Arc::new(Self {
            builtin,
            plugins: RwLock::new(HashMap::new()),
            current: RwLock::new(get_default_app_language()),
        })
    }

    /// 构造空语言包的翻译管理器（无文件 I/O，用于缺少上下文时的兜底与测试）。
    ///
    /// 返回：内置与插件译文表均为空的 `Arc<I18nManager>`，`t()` 将原样回退到 key。
    pub fn empty() -> Arc<Self> {
        Arc::new(Self {
            builtin: HashMap::new(),
            plugins: RwLock::new(HashMap::new()),
            current: RwLock::new(get_default_app_language()),
        })
    }

    /// 按语言解析 key：当前语言 → en → 插件 catalog → 原样返回 key。
    /// 参数：lang - 语言码；key - 翻译键（内置如 "tray.showSettings"，插件如 "plugin.<id>.plugin.name"）。
    /// 返回：译文；内置与插件均未命中时返回 key 原文。
    pub fn t(&self, lang: &str, key: &str) -> String {
        if let Some(catalog) = self.builtin.get(lang) {
            if let Some(value) = catalog.get(key) {
                return value.clone();
            }
        }
        if lang != "en" {
            if let Some(catalog) = self.builtin.get("en") {
                if let Some(value) = catalog.get(key) {
                    return value.clone();
                }
            }
        }
        if let Some(value) = self.plugin_translation(lang, key) {
            return value;
        }
        key.to_string()
    }

    /// 按语言解析带 `{name}` 占位符的翻译模板，并将传入参数单遍替换为对应文本。
    ///
    /// 参数：`lang` - 语言码；`key` - 翻译键；`args` - `(占位符名, 替换值)` 切片。
    /// 返回：完成占位符替换后的译文；未命中 key 时回退为 key 原文；未匹配的 `{name}` 原样保留。
    /// 注：采用单遍扫描，替换值内部出现的 `{...}` 不会被二次展开。
    pub fn t_args(&self, lang: &str, key: &str, args: &[(&str, &str)]) -> String {
        let template = self.t(lang, key);
        if args.is_empty() || !template.contains('{') {
            return template;
        }
        let mut out = String::with_capacity(template.len());
        let mut rest = template.as_str();
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after_open = &rest[open + 1..];
            if let Some(close) = after_open.find('}') {
                let placeholder = &after_open[..close];
                // 若截获区间内仍含 `{`，说明前一个 `{` 仅是普通字符，推进到内层 `{` 再尝试匹配。
                if let Some(inner_open) = placeholder.find('{') {
                    out.push('{');
                    out.push_str(&after_open[..inner_open]);
                    rest = &after_open[inner_open..];
                    continue;
                }
                if let Some((_, value)) = args.iter().find(|(k, _)| *k == placeholder) {
                    out.push_str(value);
                } else {
                    out.push('{');
                    out.push_str(placeholder);
                    out.push('}');
                }
                rest = &after_open[close + 1..];
            } else {
                out.push('{');
                rest = after_open;
            }
        }
        out.push_str(rest);
        out
    }

    /// 解析插件翻译键（`plugin.<插件 id>.<…>`）：直接查该插件的语言包，不做整树合并。
    ///
    /// 插件 id 含点、与 key 的路径分隔符同形，无法从 key 反推边界，故取注册表中
    /// 「是 key 前缀」的最长 id（同时注册 `com.example` 与 `com.example.hello-world` 时按后者解析）。
    /// 插件语言包缺请求语言时按 `lang → zh-Hans → en` 回落。
    /// 参数：lang - 语言码；key - 翻译键。
    /// 返回：命中的译文；key 不属任何已注册插件、或路径缺失/叶子非字符串时返回 None。
    fn plugin_translation(&self, lang: &str, key: &str) -> Option<String> {
        let rest = key.strip_prefix("plugin.")?;
        let plugins = self.plugins.read();
        let (plugin_id, path) = plugins
            .keys()
            .filter_map(|id| {
                rest.strip_prefix(id.as_str())
                    .and_then(|path| path.strip_prefix('.'))
                    .map(|path| (id, path))
            })
            .max_by_key(|(id, _)| id.len())?;
        let mut current = plugin_catalog_language(plugins.get(plugin_id)?, lang)?;
        for segment in path.split('.') {
            current = current.get(segment)?;
        }
        match current {
            Value::String(text) => Some(text.clone()),
            _ => None,
        }
    }

    /// 当前界面语言。
    pub fn current_language(&self) -> String {
        self.current.read().clone()
    }

    /// 更新当前界面语言（bootstrap 在配置加载与语言变更时调用）。
    /// 非法值忽略并告警，保持原语言不变。
    pub fn set_language(&self, lang: &str) {
        if SUPPORTED_LANGUAGES.contains(&lang) {
            *self.current.write() = lang.to_string();
        } else {
            warn!("非法语言值 '{}'，忽略语言更新", lang);
        }
    }

    /// 注册插件翻译目录（`<plugin_dir>/i18n/<lang>.json`）。
    /// 参数：plugin_id - 插件 id（下发时作为 `plugin.<id>.` 前缀）；dir - 插件目录。
    /// 未发现 i18n/ 目录时静默跳过（旧插件无翻译资源）。
    pub fn register_plugin_catalog(&self, plugin_id: &str, dir: &Path) {
        let i18n_dir = dir.join("i18n");
        if !i18n_dir.is_dir() {
            return;
        }
        let canonical_plugin_dir = match dir.canonicalize() {
            Ok(p) => p,
            Err(e) => {
                warn!("规范化插件 {} 目录失败: {}", plugin_id, e);
                return;
            }
        };
        let canonical_i18n_dir = match i18n_dir.canonicalize() {
            Ok(p) => p,
            Err(e) => {
                warn!("规范化插件 {} 的 i18n 目录失败: {}", plugin_id, e);
                return;
            }
        };
        if !canonical_i18n_dir.starts_with(&canonical_plugin_dir) {
            warn!(
                "插件 {} 的 i18n 目录超出插件根目录，已跳过: {}",
                plugin_id,
                canonical_i18n_dir.display()
            );
            return;
        }
        let entries = match std::fs::read_dir(&canonical_i18n_dir) {
            Ok(entries) => entries,
            Err(e) => {
                warn!("读取插件 {} 的 i18n 目录失败: {}", plugin_id, e);
                return;
            }
        };
        let mut catalogs = HashMap::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(lang) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if !SUPPORTED_LANGUAGES.contains(&lang.as_str()) {
                warn!(
                    "插件 {} 的语言包 '{}' 不在支持列表，已跳过",
                    plugin_id, lang
                );
                continue;
            }
            let canonical_file = match path.canonicalize() {
                Ok(p) => p,
                Err(e) => {
                    warn!("规范化插件 {} 的语言包 '{}' 失败: {}", plugin_id, lang, e);
                    continue;
                }
            };
            if !canonical_file.starts_with(&canonical_plugin_dir) {
                warn!(
                    "插件 {} 的语言包 '{}' 超出插件目录，已跳过: {}",
                    plugin_id,
                    lang,
                    canonical_file.display()
                );
                continue;
            }
            let file = match std::fs::File::open(&canonical_file) {
                Ok(f) => f,
                Err(e) => {
                    warn!("打开插件 {} 的语言包 '{}' 失败: {}", plugin_id, lang, e);
                    continue;
                }
            };
            let mut raw = Vec::new();
            if let Err(e) = file
                .take(PLUGIN_CATALOG_MAX_BYTES + 1)
                .read_to_end(&mut raw)
            {
                warn!("读取插件 {} 的语言包 '{}' 失败: {}", plugin_id, lang, e);
                continue;
            }
            if raw.len() as u64 > PLUGIN_CATALOG_MAX_BYTES {
                warn!(
                    "插件 {} 的语言包 '{}' 超过 {} 字节限制，已跳过",
                    plugin_id, lang, PLUGIN_CATALOG_MAX_BYTES
                );
                continue;
            }
            let parsed = serde_json::from_slice::<Value>(&raw).map_err(|e| e.to_string());
            match parsed {
                Ok(value @ Value::Object(_)) if validate_plugin_catalog(&value) => {
                    match expand_dotted_keys_checked(&value, PLUGIN_CATALOG_MAX_DEPTH) {
                        Ok(expanded) => {
                            catalogs.insert(lang, expanded);
                        }
                        Err(e) => warn!(
                            "插件 {} 的语言包 '{}' 展开失败（{}），已跳过",
                            plugin_id, lang, e
                        ),
                    }
                }
                Ok(_) => warn!(
                    "插件 {} 的语言包 '{}' 结构非法（仅允许对象与字符串），已跳过",
                    plugin_id, lang
                ),
                Err(e) => warn!("插件 {} 的语言包 '{}' 解析失败: {}", plugin_id, lang, e),
            }
        }
        if catalogs.is_empty() {
            return;
        }
        self.plugins.write().insert(plugin_id.to_string(), catalogs);
    }

    /// 移除插件翻译目录（插件卸载时调用）。
    pub fn unregister_plugin_catalog(&self, plugin_id: &str) {
        self.plugins.write().remove(plugin_id);
    }
}

/// 取插件在请求语言下的语言包：按 `lang → zh-Hans → en` 顺序回落到首个可用者。
/// 参数：catalogs - 某插件的「语言码 → 语言包」表；lang - 请求语言码。
/// 返回：命中的插件语言包；三种语言均无时返回 None。
fn plugin_catalog_language<'a>(
    catalogs: &'a HashMap<String, Value>,
    lang: &str,
) -> Option<&'a Value> {
    [lang, "zh-Hans", "en"]
        .into_iter()
        .find_map(|candidate| catalogs.get(candidate))
}

/// 递归展平嵌套 JSON 对象为 `.` 连接 key 的字符串 map；非字符串叶子跳过。
fn flatten_json(value: &Value, prefix: &str, out: &mut HashMap<String, String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten_json(v, &key, out);
            }
        }
        Value::String(s) => {
            out.insert(prefix.to_string(), s.clone());
        }
        _ => {}
    }
}

/// 校验插件语言包结构：迭代遍历，仅允许嵌套对象与字符串叶子。
/// 参数：value - 待校验的 JSON 值。
/// 返回：全部节点均为对象或字符串返回 true，否则返回 false。
fn validate_plugin_catalog(value: &Value) -> bool {
    let mut stack = vec![value];
    while let Some(node) = stack.pop() {
        match node {
            Value::Object(map) => {
                for v in map.values() {
                    stack.push(v);
                }
            }
            Value::String(_) => {}
            _ => return false,
        }
    }
    true
}

/// 将插件语言包的 flat 键（如 "booster.name"）迭代展开为嵌套对象
/// （`{"booster": {"name": …}}`），并限制总嵌套深度不超过 `max_depth`。
/// 参数：value - 校验后的插件语言包 JSON 对象；max_depth - 允许的最大嵌套深度。
/// 返回：展开后的嵌套 JSON 对象；超过 `max_depth` 返回 Err(String)。
fn expand_dotted_keys_checked(value: &Value, max_depth: usize) -> Result<Value, String> {
    let Value::Object(root_map) = value else {
        return Ok(value.clone());
    };
    let mut out = serde_json::Map::new();
    let mut stack: Vec<(Vec<&str>, &str, &Value)> = Vec::new();
    for (k, v) in root_map.iter().rev() {
        stack.push((Vec::new(), k.as_str(), v));
    }

    while let Some((prefix, key, val)) = stack.pop() {
        let key_seg_count = key.bytes().filter(|&b| b == b'.').count() + 1;
        let total_depth = prefix.len().saturating_add(key_seg_count);
        if total_depth > max_depth {
            return Err(format!(
                "i18n 键 '{}' 层级深度 {} 超过最大限制 {}",
                key, total_depth, max_depth
            ));
        }
        let mut full_segs = Vec::with_capacity(total_depth);
        full_segs.extend_from_slice(&prefix);
        full_segs.extend(key.split('.'));
        match val {
            Value::Object(sub_map) if !sub_map.is_empty() => {
                for (sub_k, sub_v) in sub_map.iter().rev() {
                    stack.push((full_segs.clone(), sub_k.as_str(), sub_v));
                }
            }
            Value::Object(_) => {
                insert_expanded(
                    &mut out,
                    &full_segs,
                    Value::Object(serde_json::Map::new()),
                    max_depth,
                )?;
            }
            other => {
                insert_expanded(&mut out, &full_segs, other.clone(), max_depth)?;
            }
        }
    }

    Ok(Value::Object(out))
}

/// 将按 `.` 拆分后的键路径迭代插入嵌套对象中。
/// 已存在的叶子值（如先有 "a": "x" 后到 "a.b": "y"）不可无损升级为对象——
/// 保留旧叶子值并告警，丢弃新子树（避免覆盖丢键）。
/// 参数：map - 根目标对象；segments - 键路径段；value - 待插入叶子值；max_depth - 最大深度限制。
/// 返回：成功返回 Ok(())；路径为空或超过最大深度返回 Err(String)。
fn insert_expanded(
    map: &mut serde_json::Map<String, Value>,
    segments: &[&str],
    value: Value,
    max_depth: usize,
) -> Result<(), String> {
    if segments.is_empty() {
        return Ok(());
    }
    if segments.len() > max_depth {
        return Err(format!(
            "i18n 键层级深度 {} 超过最大限制 {}",
            segments.len(),
            max_depth
        ));
    }

    let mut current = map;
    for (idx, seg) in segments[..segments.len() - 1].iter().enumerate() {
        let entry = current
            .entry((*seg).to_string())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        match entry {
            Value::Object(inner) => current = inner,
            _ => {
                warn!(
                    "i18n 键冲突：键 '{}' 先以叶子值存在，忽略其子键 '{}'（保留旧值）",
                    seg,
                    segments[idx + 1..].join(".")
                );
                return Ok(());
            }
        }
    }

    let last = segments[segments.len() - 1];
    if matches!(current.get(last), Some(Value::Object(_))) && !value.is_object() {
        warn!(
            "i18n 键冲突：键 '{}' 先以对象存在，忽略其叶子值（保留子树）",
            last
        );
        return Ok(());
    }
    current.insert(last.to_string(), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造不读盘的管理器（测试直接注入插件目录）。
    fn test_manager() -> Arc<I18nManager> {
        Arc::new(I18nManager {
            builtin: HashMap::new(),
            plugins: RwLock::new(HashMap::new()),
            current: RwLock::new("zh-Hans".to_string()),
        })
    }

    /// 无 i18n/ 目录的插件静默跳过，不产生 catalog 条目。
    #[test]
    fn plugin_without_i18n_dir_is_skipped() {
        let mgr = test_manager();
        let dir = std::env::temp_dir().join(format!("hare-i18n-test-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        mgr.register_plugin_catalog("com.example.plain", &dir);
        assert!(mgr.plugins.read().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 插件缺请求语言的语言包时按 `lang → zh-Hans → en` 回落，
    /// 使 `t()` 拿到插件文案而非裸 key。
    #[test]
    fn plugin_catalog_falls_back_across_languages() {
        let mgr = test_manager();
        let dir = std::env::temp_dir().join(format!("hare-i18n-fallback-{}", std::process::id()));
        let plugin_dir = dir.join("com.example.fallback");
        std::fs::create_dir_all(plugin_dir.join("i18n")).unwrap();
        std::fs::write(
            plugin_dir.join("i18n/zh-Hans.json"),
            "{\"greeting\":\"简体\"}",
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("i18n/en.json"),
            "{\"greeting\":\"english\"}",
        )
        .unwrap();
        mgr.register_plugin_catalog("com.example.fallback", &plugin_dir);

        assert_eq!(
            mgr.t("zh-Hant", "plugin.com.example.fallback.greeting"),
            "简体"
        );
        assert_eq!(
            mgr.t("zh-Hans", "plugin.com.example.fallback.greeting"),
            "简体"
        );
        assert_eq!(
            mgr.t("en", "plugin.com.example.fallback.greeting"),
            "english"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 插件组件声明的 i18n key（`t_key("plugin.name")` → `plugin.<id>.plugin.name`）
    /// 经 `t()` 解析为插件语言包译文；未注册插件与缺失路径回退 key 原文。
    #[test]
    fn plugin_keys_resolve_through_t() {
        let mgr = test_manager();
        let dir = std::env::temp_dir().join(format!("hare-i18n-resolve-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("i18n")).unwrap();
        std::fs::write(
            dir.join("i18n/zh-Hans.json"),
            r#"{"plugin.name":"语义搜索","booster.weightLabel":"语义权重"}"#,
        )
        .unwrap();
        mgr.register_plugin_catalog("com.example.resolver", &dir);

        assert_eq!(
            mgr.t("zh-Hans", "plugin.com.example.resolver.plugin.name"),
            "语义搜索"
        );
        assert_eq!(
            mgr.t("zh-Hans", "plugin.com.example.resolver.booster.weightLabel"),
            "语义权重"
        );
        // 未注册插件 / 路径缺失 / 叶子是对象：都回退 key 原文
        assert_eq!(
            mgr.t("zh-Hans", "plugin.com.other.plugin.name"),
            "plugin.com.other.plugin.name"
        );
        assert_eq!(
            mgr.t("zh-Hans", "plugin.com.example.resolver.booster"),
            "plugin.com.example.resolver.booster"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// flat 键语言包（如 "booster.name"）落地前展开为嵌套树，
    /// 与 `t()` 按点拆分路径的查找语义一致；无点键不受影响。
    #[test]
    fn plugin_catalog_expands_dotted_keys() {
        let mgr = test_manager();
        let dir =
            std::env::temp_dir().join(format!("hare-i18n-test-dotted-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("i18n")).unwrap();
        std::fs::write(
            dir.join("i18n/zh-Hans.json"),
            r#"{"plugin.name":"AI 语义搜索","booster.name":"语义重排器","greeting":"你好"}"#,
        )
        .unwrap();
        mgr.register_plugin_catalog("com.test.demo", &dir);

        assert_eq!(
            mgr.t("zh-Hans", "plugin.com.test.demo.plugin.name"),
            "AI 语义搜索"
        );
        assert_eq!(
            mgr.t("zh-Hans", "plugin.com.test.demo.booster.name"),
            "语义重排器"
        );
        assert_eq!(mgr.t("zh-Hans", "plugin.com.test.demo.greeting"), "你好");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 校验三语内置语言包均包含第一候选项智能触发与设置页所需全部 key，且已彻底清除废弃检测面板键。
    #[test]
    fn smart_trigger_locale_keys_exist_across_all_languages() {
        let locales_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
        let mgr = I18nManager::load(locales_dir.clone());
        let obsolete_section = ["smart", "target"].join("-");

        let required_keys = [
            // 4 个旗舰内置插件的触发规则与动作文案（13 个 key）
            "components.url-detect.trigger.label",
            "components.url-detect.trigger.desc",
            "components.url-detect.trigger.open",
            "components.path-detect.trigger.label",
            "components.path-detect.trigger.desc",
            "components.path-detect.trigger.open",
            "components.path-detect.trigger.openFolder",
            "components.calculator.trigger.label",
            "components.calculator.trigger.desc",
            "components.calculator.trigger.copyResult",
            "components.calculator.trigger.openPanel",
            "components.translator.trigger.label",
            "components.translator.trigger.desc",
            // smart-trigger-config 组件元数据与字段文案
            "components.smart-trigger-config.name",
            "components.smart-trigger-config.description",
            "components.smart-trigger-config.groups.smartTrigger",
            "components.smart-trigger-config.fields.disabled_plugins.label",
            "components.smart-trigger-config.fields.disabled_plugins.desc",
            // 插件管理页智能触发列、规则摘要与状态提示文案
            "settings.thirdPartyPlugins.colSmartTrigger",
            "settings.thirdPartyPlugins.smartTriggerEnabled",
            "settings.thirdPartyPlugins.smartTriggerDisabled",
            "settings.thirdPartyPlugins.smartTriggerToggleFailed",
            "settings.thirdPartyPlugins.smartTriggerRulesPrefix",
        ];

        for lang in SUPPORTED_LANGUAGES {
            let catalog = mgr
                .builtin
                .get(*lang)
                .unwrap_or_else(|| panic!("缺少语言包 catalog: {lang}"));

            for key in required_keys {
                let value = catalog
                    .get(key)
                    .unwrap_or_else(|| panic!("语言包 {lang}.json 缺少键: {key}"));
                assert!(
                    !value.trim().is_empty(),
                    "语言包 {lang}.json 键 {key} 译文不得为空"
                );
            }

            let obsolete_keys: Vec<&String> = catalog
                .keys()
                .filter(|key| key.contains(&obsolete_section))
                .collect();
            assert!(
                obsolete_keys.is_empty(),
                "语言包 {lang}.json 不得再残留 {obsolete_section} 键: {obsolete_keys:?}"
            );

            let raw_text = std::fs::read_to_string(locales_dir.join(format!("{lang}.json")))
                .unwrap_or_else(|e| panic!("读取 {lang}.json 失败: {e}"));
            assert!(
                !raw_text.contains(&obsolete_section),
                "语言包 {lang}.json 原始内容不得残留 {obsolete_section}"
            );
        }
    }

    /// 校验三语内置语言包键集合完全一致、无空白译文，并核对桌面交互升级新增/迁移键与废弃键清理状态。
    #[test]
    fn desktop_ux_locale_parity_and_keys_are_complete() {
        let locales_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
        let mgr = I18nManager::load(locales_dir);

        let zh_hans = mgr
            .builtin
            .get("zh-Hans")
            .expect("缺少 zh-Hans.json catalog");
        let zh_hans_keys: std::collections::BTreeSet<&String> = zh_hans.keys().collect();

        for lang in SUPPORTED_LANGUAGES {
            let catalog = mgr
                .builtin
                .get(*lang)
                .unwrap_or_else(|| panic!("缺少语言包 catalog: {lang}"));
            let lang_keys: std::collections::BTreeSet<&String> = catalog.keys().collect();

            let missing: Vec<&&String> = zh_hans_keys.difference(&lang_keys).collect();
            let extra: Vec<&&String> = lang_keys.difference(&zh_hans_keys).collect();
            assert!(
                missing.is_empty() && extra.is_empty(),
                "语言包 {lang}.json 与 zh-Hans.json 键集合不一致: missing={missing:?}, extra={extra:?}"
            );

            for (key, value) in catalog {
                assert!(
                    !value.trim().is_empty(),
                    "语言包 {lang}.json 键 {key} 译文不得为空"
                );
            }
        }

        let required_keys = [
            // hotkey-config 分组与新增/迁入字段
            "components.hotkey-config.description",
            "components.hotkey-config.groups.navigationHotkeys",
            "components.hotkey-config.groups.actionHotkeys",
            "components.hotkey-config.fields.move_up_key.label",
            "components.hotkey-config.fields.move_up_key.desc",
            "components.hotkey-config.fields.move_down_key.label",
            "components.hotkey-config.fields.move_down_key.desc",
            "components.hotkey-config.fields.open_folder_key.label",
            "components.hotkey-config.fields.open_folder_key.desc",
            "components.hotkey-config.fields.open_folder_key.note",
            "components.hotkey-config.fields.activate_window_key.label",
            "components.hotkey-config.fields.activate_window_key.desc",
            "components.hotkey-config.fields.activate_window_key.note",
            "components.hotkey-config.fields.run_as_admin_key.label",
            "components.hotkey-config.fields.run_as_admin_key.desc",
            "components.hotkey-config.fields.run_as_admin_key.note",
            "components.hotkey-config.fields.copy_path_key.label",
            "components.hotkey-config.fields.copy_path_key.desc",
            "components.hotkey-config.fields.copy_path_key.note",
            // window-behavior-config Wayland 拖动说明
            "components.window-behavior-config.fields.is_enable_drag_window.note",
            // 设置页颜色校验与关闭确认弹窗
            "settings.colorInvalid",
            "settings.closeConfirm.title",
            "settings.closeConfirm.body",
            "settings.closeConfirm.cancel",
            "settings.closeConfirm.discard",
            // 问 AI 多会话历史与流式输出（28 个新增 key）
            "settings.assistant.newChat",
            "settings.assistant.searchPlaceholder",
            "settings.assistant.historyEmpty",
            "settings.assistant.searchNoMatches",
            "settings.assistant.rename",
            "settings.assistant.pin",
            "settings.assistant.unpin",
            "settings.assistant.delete",
            "settings.assistant.moreActions",
            "settings.assistant.clearAll",
            "settings.assistant.clearAllConfirmTitle",
            "settings.assistant.clearAllConfirmDesc",
            "settings.assistant.clearAllConfirmOk",
            "settings.assistant.collapseSidebar",
            "settings.assistant.expandSidebar",
            "settings.assistant.stop",
            "settings.assistant.stopping",
            "settings.assistant.stoppedNote",
            "settings.assistant.intermediatesToggle",
            "settings.assistant.historySaveFailed",
            "settings.assistant.toolRunningGetSettings",
            "settings.assistant.toolRunningReadWiki",
            "settings.assistant.toolRunningOpenIssue",
            "settings.assistant.timeJustNow",
            "settings.assistant.timeMinutesAgo",
            "settings.assistant.timeHoursAgo",
            "settings.assistant.timeYesterday",
            "settings.assistant.timeDate",
        ];

        let removed_keys = [
            "components.window-behavior-config.fields.move_up_key.label",
            "components.window-behavior-config.fields.move_up_key.desc",
            "components.window-behavior-config.fields.move_down_key.label",
            "components.window-behavior-config.fields.move_down_key.desc",
        ];

        for lang in SUPPORTED_LANGUAGES {
            let catalog = mgr
                .builtin
                .get(*lang)
                .unwrap_or_else(|| panic!("缺少语言包 catalog: {lang}"));
            for key in required_keys {
                assert!(
                    catalog.contains_key(key),
                    "语言包 {lang}.json 缺少桌面交互升级键: {key}"
                );
            }
            for key in removed_keys {
                assert!(
                    !catalog.contains_key(key),
                    "语言包 {lang}.json 不得再保留已迁出键: {key}"
                );
            }
        }
    }

    /// 校验纯模型池重构新增的全部三语 i18n 键存在、译文非空、占位符完整，且已清除全局默认等废弃旧键。
    #[test]
    fn model_redesign_locale_keys_exist_and_obsolete_removed() {
        let locales_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("locales");
        let mgr = I18nManager::load(locales_dir.clone());

        let mut required_keys: Vec<String> = Vec::new();
        for vendor in crate::core::model::builtin_vendors() {
            required_keys.push(vendor.name_key.to_string());
            for plan in vendor.plans {
                required_keys.push(plan.name_key.to_string());
                if !plan.badge_key.is_empty() {
                    required_keys.push(plan.badge_key.to_string());
                }
            }
        }
        required_keys.extend(
            [
                "settings.models.protocols.openaiCompatible",
                "settings.models.protocols.anthropic",
                "settings.models.protocols.ollama",
                "settings.models.anthropicAuth.label",
                "settings.models.anthropicAuth.xApiKey",
                "settings.models.anthropicAuth.bearer",
                "settings.models.picker.placeholder",
                "settings.models.picker.emptyPool",
                "settings.models.picker.unavailable",
                "settings.models.picker.goToModels",
                "settings.models.allModels.title",
                "settings.models.allModels.empty",
                "settings.models.empty.title",
                "settings.models.empty.moreCustom",
                "settings.models.providers.addButton",
                "settings.models.providers.enabledTag",
                "settings.models.providers.disabledTag",
                "settings.models.connection.test",
                "settings.models.connection.edit",
                "settings.models.connection.collapse",
                "settings.models.connection.testListingUnsupported",
                "settings.models.list.fetchButton",
                "settings.models.list.manualAddButton",
                "settings.models.dialogs.addProvider.title",
                "settings.models.dialogs.addProvider.createOnly",
                "settings.models.dialogs.addProvider.createAndFetch",
                "settings.models.dialogs.fetchModels.title",
                "settings.models.dialogs.fetchModels.listingUnsupportedTitle",
                "settings.models.dialogs.manualAdd.title",
                "settings.models.dialogs.editModel.title",
                "settings.models.dialogs.renameProvider.title",
                "settings.models.dialogs.deleteProvider.title",
                "settings.assistant.settingsTitle",
                "settings.assistant.modelLabel",
                "settings.assistant.reasoningEffortLabel",
                "settings.assistant.openModelManagement",
                "components.model-config.name",
                "components.model-config.description",
                "components.model-config.groups.providers",
                "components.model-config.fields.providers.label",
                "components.model-config.fields.providers.api_key.label",
                "components.model-config.fields.providers.anthropic_auth.label",
                "components.model-config.fields.providers.preset_id.label",
                "components.model-config.fields.providers.plan_id.label",
                "components.model-config.fields.models.name.label",
                "components.model-config.protocols.openai_compatible",
                "components.model-config.protocols.anthropic",
                "components.model-config.protocols.ollama",
                "components.model-config.anthropic_auth.x_api_key",
                "components.model-config.anthropic_auth.bearer",
                "components.model-config.kinds.chat",
                "components.model-config.kinds.embedding",
                "components.help-agent-config.fields.model_id.desc",
                "components.help-agent-config.fields.reasoning_effort.label",
                "components.help-agent-config.options.reasoning_effort.follow",
                "components.translator.fields.model_id.desc",
            ]
            .into_iter()
            .map(str::to_string),
        );

        let obsolete_prefixes = [
            "components.model-openai-config.",
            "components.model-ollama-config.",
            "components.model-entry.",
            "settings.models.defaults.",
            "components.model-config.fields.defaults.",
        ];
        let obsolete_exact = [
            "settings.models.followDefaultWithModel",
            "settings.models.followDefaultUnset",
            "settings.models.list.defaultChatTag",
            "settings.models.list.defaultEmbeddingTag",
            "settings.models.list.setDefaultChat",
            "settings.models.list.setDefaultEmbedding",
            "settings.models.dialogs.deleteProvider.bodyWithDefaults",
            "components.model-config.groups.defaults",
            "components.help-agent-config.actions.list_chat_models.label",
            "components.translator.actions.listModels.label",
        ];

        for lang in SUPPORTED_LANGUAGES {
            let catalog = mgr
                .builtin
                .get(*lang)
                .unwrap_or_else(|| panic!("缺少语言包 catalog: {lang}"));
            for key in &required_keys {
                let val = catalog
                    .get(key)
                    .unwrap_or_else(|| panic!("语言包 {lang}.json 缺少键: {key}"));
                assert!(!val.trim().is_empty(), "键 {key} 在 {lang}.json 中不得为空");
            }
            let unavail_tpl = catalog.get("settings.models.picker.unavailable").unwrap();
            assert!(
                unavail_tpl.contains("{id}"),
                "{lang}.json picker.unavailable 必须包含 {{id}} 占位符"
            );
            let unsup_tpl = catalog
                .get("settings.models.connection.testListingUnsupported")
                .unwrap();
            assert!(
                unsup_tpl.contains("{latency}"),
                "{lang}.json testListingUnsupported 必须包含 {{latency}} 占位符"
            );

            for key in catalog.keys() {
                for prefix in obsolete_prefixes {
                    assert!(
                        !key.starts_with(prefix),
                        "语言包 {lang}.json 不得再残留旧模型键: {key}"
                    );
                }
            }
            for key in obsolete_exact {
                assert!(
                    !catalog.contains_key(key),
                    "语言包 {lang}.json 不得再残留已移除键: {key}"
                );
            }
        }
    }

    #[test]
    fn plugin_catalog_rejects_deeply_nested_dotted_keys_without_stack_overflow() {
        let deep_key = "a.".repeat(10_000) + "leaf";
        let mut map = serde_json::Map::new();
        map.insert(deep_key, serde_json::Value::String("v".into()));
        assert!(expand_dotted_keys_checked(&serde_json::Value::Object(map), 16).is_err());

        // 边界验证：恰好 16 层通过，17 层拒绝，对象嵌套叠加点号超 16 层也拒绝
        let exact_16 = "a.".repeat(15) + "leaf";
        let mut ok_map = serde_json::Map::new();
        ok_map.insert(exact_16, serde_json::Value::String("ok".into()));
        assert!(expand_dotted_keys_checked(&serde_json::Value::Object(ok_map), 16).is_ok());

        let over_17 = "a.".repeat(16) + "leaf";
        let mut err_map = serde_json::Map::new();
        err_map.insert(over_17, serde_json::Value::String("bad".into()));
        assert!(expand_dotted_keys_checked(&serde_json::Value::Object(err_map), 16).is_err());

        // 17 层嵌套对象也必须迭代拒绝
        let mut nested = serde_json::Value::String("leaf".into());
        for _ in 0..17 {
            let mut m = serde_json::Map::new();
            m.insert("n".to_string(), nested);
            nested = serde_json::Value::Object(m);
        }
        assert!(expand_dotted_keys_checked(&nested, 16).is_err());

        // 端到端注册超深语言包时应被安全跳过，不写入 catalog
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = tmp.path().join("com.example.deep");
        std::fs::create_dir_all(plugin_dir.join("i18n")).unwrap();
        let over_json = format!("{{\"{}\":\"v\"}}", "a.".repeat(20) + "leaf");
        std::fs::write(plugin_dir.join("i18n/zh-Hans.json"), over_json).unwrap();
        let mgr = test_manager();
        mgr.register_plugin_catalog("com.example.deep", &plugin_dir);
        assert!(mgr.plugins.read().is_empty());
    }

    #[test]
    fn plugin_catalog_rejects_oversized_file_over_64kib() {
        let tmp = tempfile::tempdir().unwrap();
        let plugin_dir = tmp.path().join("com.example.oversize");
        std::fs::create_dir_all(plugin_dir.join("i18n")).unwrap();

        // 构造恰好 64 KiB + 1 字节的合法 JSON，验证超出上限即被拒绝
        let prefix = b"{\"k\":\"";
        let suffix = b"\"}";
        let over_fill = (PLUGIN_CATALOG_MAX_BYTES as usize) + 1 - prefix.len() - suffix.len();
        let mut over_bytes = Vec::with_capacity((PLUGIN_CATALOG_MAX_BYTES as usize) + 1);
        over_bytes.extend_from_slice(prefix);
        over_bytes.extend(std::iter::repeat_n(b'a', over_fill));
        over_bytes.extend_from_slice(suffix);
        assert_eq!(over_bytes.len() as u64, PLUGIN_CATALOG_MAX_BYTES + 1);
        std::fs::write(plugin_dir.join("i18n/zh-Hans.json"), &over_bytes).unwrap();

        let mgr = test_manager();
        mgr.register_plugin_catalog("com.example.oversize", &plugin_dir);
        assert!(mgr.plugins.read().is_empty());

        // 恰好 64 KiB 的合法语言包应当允许加载
        let exact_fill = (PLUGIN_CATALOG_MAX_BYTES as usize) - prefix.len() - suffix.len();
        let mut exact_bytes = Vec::with_capacity(PLUGIN_CATALOG_MAX_BYTES as usize);
        exact_bytes.extend_from_slice(prefix);
        exact_bytes.extend(std::iter::repeat_n(b'b', exact_fill));
        exact_bytes.extend_from_slice(suffix);
        assert_eq!(exact_bytes.len() as u64, PLUGIN_CATALOG_MAX_BYTES);
        std::fs::write(plugin_dir.join("i18n/en.json"), &exact_bytes).unwrap();

        mgr.register_plugin_catalog("com.example.oversize", &plugin_dir);
        assert_ne!(
            mgr.t("en", "plugin.com.example.oversize.k"),
            "plugin.com.example.oversize.k"
        );
    }

    #[test]
    fn plugin_catalog_rejects_plugin_dir_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let outside_dir = tmp.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("zh-Hans.json"), r#"{"secret":"escaped"}"#).unwrap();

        let plugin_dir = tmp.path().join("plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let escaped_i18n = plugin_dir.join("i18n");

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_dir, &escaped_i18n).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let status = std::process::Command::new("cmd")
                .creation_flags(0x08000000)
                .args(["/C", "mklink", "/J"])
                .arg(&escaped_i18n)
                .arg(&outside_dir)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("spawn mklink /J");
            assert!(status.success(), "mklink /J failed");
        }

        let mgr = test_manager();
        mgr.register_plugin_catalog("com.example.escape", &plugin_dir);
        assert!(
            mgr.plugins.read().is_empty(),
            "逃逸出插件目录的 i18n 软链/联接不得被加载"
        );
    }

    #[test]
    fn t_args_replaces_placeholders_in_single_pass_without_reexpanding_values() {
        let mut zh_hans = HashMap::new();
        zh_hans.insert(
            "demo.msg".to_string(),
            "卷 {volumes} · 项 {entries} · 未知 {unknown} · 字面 {a {entries}".to_string(),
        );
        let mut builtin = HashMap::new();
        builtin.insert("zh-Hans".to_string(), zh_hans);

        let mgr = I18nManager {
            builtin,
            plugins: RwLock::new(HashMap::new()),
            current: RwLock::new("zh-Hans".to_string()),
        };

        let rendered = mgr.t_args(
            "zh-Hans",
            "demo.msg",
            &[("volumes", "{entries}"), ("entries", "42")],
        );
        assert_eq!(
            rendered,
            "卷 {entries} · 项 42 · 未知 {unknown} · 字面 {a 42"
        );
        assert_eq!(
            mgr.t_args("en", "missing.key", &[("x", "1")]),
            "missing.key"
        );
    }
}
