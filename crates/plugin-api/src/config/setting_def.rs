use crate::config::{DetailActionDef, FieldAction};
use crate::services::model::{ChatCapability, EmbeddingCapability};
use parking_lot::Mutex;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

/// 正则编译缓存最大条目数，达到上限时清空防止无界内存增长。
const REGEX_CACHE_CAP: usize = 256;
/// 正则编译状态机最大字节数上限（1 MiB），防止恶意复杂模式触发编译期资源爆炸。
const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// 编译后的正则表达式缓存，按 pattern 字符串共享（上限 256 条）。
/// `validate_node` 中持短锁克隆 `Regex` 句柄后立即释放锁，再执行匹配，避免长锁竞争与无界增长。
static REGEX_CACHE: LazyLock<Mutex<HashMap<String, Regex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 使用受限状态机规模编译配置校验正则表达式。
///
/// 参数：`pattern` - 配置 Schema 声明的正则表达式字符串。
/// 返回：编译后的 `Regex`；语法非法或超出 1 MiB 编译规模上限时返回可读错误。
fn compile_schema_regex(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|_| "pattern is not a valid regular expression".to_string())
}

/// 从有界缓存获取或编译正则表达式；调用方拿到克隆的 `Regex` 时锁已释放，可直接无锁匹配。
///
/// 参数：`pattern` - 配置 Schema 声明的正则表达式字符串。
/// 返回：编译后的 `Regex`；语法非法或超出编译规模上限时返回错误。
fn get_or_compile_cached_regex(pattern: &str) -> Result<Regex, String> {
    if let Some(cached) = REGEX_CACHE.lock().get(pattern).cloned() {
        return Ok(cached);
    }
    let compiled = compile_schema_regex(pattern)?;
    let mut cache = REGEX_CACHE.lock();
    if cache.len() >= REGEX_CACHE_CAP && !cache.contains_key(pattern) {
        cache.clear();
    }
    cache.insert(pattern.to_string(), compiled.clone());
    Ok(compiled)
}
/// Settings schema 版本号，用于向前兼容判断。
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;
/// Schema 树最大嵌套深度（允许 0..=6 共 7 层，支持 providers->Provider->models->Model->caps->String）。
pub const MAX_SCHEMA_NESTING_DEPTH: usize = 6;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum CommitPolicy {
    /// 用户必须点击"保存"按钮才提交。
    #[default]
    #[serde(rename = "staged")]
    Staged,
    /// 值变更时立即提交，跳过暂存。
    #[serde(rename = "immediateAllowed")]
    ImmediateAllowed,
}

/// 路径选择模式。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum PathMode {
    /// 文件选择。
    #[serde(rename = "file")]
    File,
    /// 目录选择。
    #[serde(rename = "directory")]
    Directory,
}

/// 模型选择器过滤条件 — 声明某个配置字段从宿主模型池中挑选哪一类模型。
///
/// 与 `WidgetHint::Model` 配合使用，使内置组件与第三方插件无需手写动态下拉 action
/// 即可复用原生模型池选择器；能力过滤列表采用前向兼容枚举。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind")]
pub enum ModelPickerFilter {
    /// 不限模型类型（列出模型池中全部已启用模型）。
    #[default]
    #[serde(rename = "any")]
    Any,
    /// 仅筛选对话（chat）模型，并可要求具备指定能力集合。
    #[serde(rename = "chat")]
    Chat {
        /// 要求具备的对话能力列表；空列表表示不限能力。
        #[serde(rename = "requiredCapabilities", default)]
        required_capabilities: Vec<ChatCapability>,
    },
    /// 仅筛选向量（embedding）模型，并可要求具备指定能力集合。
    #[serde(rename = "embedding")]
    Embedding {
        /// 要求具备的向量能力列表；空列表表示不限能力。
        #[serde(rename = "requiredCapabilities", default)]
        required_capabilities: Vec<EmbeddingCapability>,
    },
}

impl ModelPickerFilter {
    /// 构造不限能力的对话模型过滤器。
    pub fn chat() -> Self {
        Self::Chat {
            required_capabilities: Vec::new(),
        }
    }

    /// 构造要求指定能力集合的对话模型过滤器。
    /// 参数：`required_capabilities` - 候选 chat 模型必须声明的能力集合。
    /// 返回：对话模型过滤条件。
    pub fn chat_with(required_capabilities: Vec<ChatCapability>) -> Self {
        Self::Chat {
            required_capabilities,
        }
    }

    /// 构造不限能力的向量模型过滤器。
    pub fn embedding() -> Self {
        Self::Embedding {
            required_capabilities: Vec::new(),
        }
    }

    /// 构造要求指定能力集合的向量模型过滤器。
    /// 参数：`required_capabilities` - 候选 embedding 模型必须声明的能力集合。
    /// 返回：向量模型过滤条件。
    pub fn embedding_with(required_capabilities: Vec<EmbeddingCapability>) -> Self {
        Self::Embedding {
            required_capabilities,
        }
    }
}

/// UI 控件提示 — 告诉前端这个字段应该用什么控件渲染。
///
/// 与 `SchemaKind` 正交：SchemaKind 描述数据形状，WidgetHint 描述呈现方式。
/// 同一份数据（如 string）可以透过多样的 WidgetHint 渲染为不同控件。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind")]
pub enum WidgetHint {
    /// 单行文本输入框。
    #[serde(rename = "text")]
    Text,
    /// 多行文本域。
    #[serde(rename = "textarea")]
    Textarea,
    /// 数字输入框（步进器）。
    #[serde(rename = "number")]
    Number,
    /// 切换开关（用于 boolean 字段）。
    #[serde(rename = "toggle")]
    Toggle,
    /// 下拉选择器。
    #[serde(rename = "select")]
    Select,
    /// 多选复选框组（固定选项多选，值为字符串数组）。
    #[serde(rename = "multiselect")]
    MultiSelect,
    /// 路径选择器（文件/目录）。
    #[serde(rename = "path")]
    Path {
        /// 选择模式：文件或目录。
        #[serde(rename = "mode")]
        mode: PathMode,
    },
    /// 颜色选择器。
    #[serde(rename = "color")]
    Color,
    /// 图片选择器。
    #[serde(rename = "image")]
    Image {
        /// 允许的文件扩展名列表。
        #[serde(rename = "accept")]
        accept: Vec<String>,
        /// 最大文件大小（字节）。
        #[serde(rename = "maxSize")]
        #[serde(default)]
        max_size: Option<u64>,
    },
    /// 字体选择器 — 通过组件 config action 列出系统字体供用户直接选择。
    #[serde(rename = "font")]
    Font {
        /// 列出系统字体的 config action 名称（如 `list_fonts`）。
        #[serde(rename = "action")]
        action: String,
        /// 提供该 action 的组件 id；None 表示字段所属组件自身。
        #[serde(rename = "component", default)]
        component: Option<String>,
    },
    /// 快捷键录制器 — 聚焦后按下组合键进行录制，值格式为修饰键 + 主键（如 "Alt+Space"）。
    #[serde(rename = "hotkey")]
    Hotkey {
        /// 是否强制包含至少一个修饰键。全局快捷键为 true：
        /// 无修饰键的按键注册为系统级热键会劫持全系统该键输入。
        #[serde(rename = "requireModifier", default)]
        require_modifier: bool,
    },
    /// 普通列表编辑器（默认的数组 UI）。
    #[serde(rename = "list")]
    List,
    /// 标签式编辑器。
    #[serde(rename = "tags")]
    Tags,
    /// 表格编辑器。
    #[serde(rename = "table")]
    Table,
    /// 卡片式编辑器。
    #[serde(rename = "cards")]
    Cards,
    /// 主从详情面板 — 左侧列表选择，右侧编辑详情。
    #[serde(rename = "masterDetail")]
    MasterDetail,
    /// 搜索弹窗表格 — 通过 action 搜索并添加行。
    #[serde(rename = "searchTable")]
    SearchTable,
    /// 模型选择器 — 直接从宿主模型池按过滤条件选择 `{provider}/{model}` 模型 ID。
    #[serde(rename = "model")]
    Model {
        /// 模型池过滤条件（不限 / chat + 能力 / embedding + 能力）。
        #[serde(rename = "filter", default)]
        filter: ModelPickerFilter,
    },
}

/// Schema 类型节点 — 描述数据的形状和校验规则。
///
/// 采用 tagged union 格式，通过 `type` 字段区分。
/// 设计灵感来自 JSON Schema，但简化为只包含本项目需要的约束。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SchemaKind {
    /// 字符串类型。
    #[serde(rename = "string")]
    String {
        /// 枚举值列表，非空时限定输入只能从这些值中选择。
        #[serde(rename = "enum", default)]
        enum_values: Vec<String>,
        /// 枚举值对应的可选展示标签，与 enum_values 等长。
        /// 前端优先使用标签展示，缺失时回退到 enum_values 本身。
        #[serde(rename = "enumLabels", default)]
        enum_labels: Vec<String>,
        /// 最小长度。
        #[serde(rename = "minLength", default)]
        min_length: Option<usize>,
        /// 最大长度。
        #[serde(rename = "maxLength", default)]
        max_length: Option<usize>,
        /// 正则表达式约束。
        #[serde(rename = "pattern", default)]
        pattern: Option<String>,
    },
    /// 浮点数类型。
    #[serde(rename = "number")]
    Number {
        /// 最小值（含）。
        #[serde(rename = "minimum", default)]
        minimum: Option<f64>,
        /// 最大值（含）。
        #[serde(rename = "maximum", default)]
        maximum: Option<f64>,
        /// 步长约束（值必须是 multiple_of 的整数倍）。
        #[serde(rename = "multipleOf", default)]
        multiple_of: Option<f64>,
    },
    /// 整数类型。
    #[serde(rename = "integer")]
    Integer {
        /// 最小值（含）。
        #[serde(rename = "minimum", default)]
        minimum: Option<i64>,
        /// 最大值（含）。
        #[serde(rename = "maximum", default)]
        maximum: Option<i64>,
        /// 步长约束。
        #[serde(rename = "multipleOf", default)]
        multiple_of: Option<i64>,
    },
    /// 布尔类型。
    #[serde(rename = "boolean")]
    Boolean,
    /// 数组类型。
    #[serde(rename = "array")]
    Array {
        /// 元素的 schema。
        #[serde(rename = "items")]
        items: Box<SchemaNode>,
        /// 数组元素的 UI 提示，用于恢复 Path/Color 等 item-level 控件。
        #[serde(rename = "itemWidget", default)]
        item_widget: Option<WidgetHint>,
        /// 最小元素数量。
        #[serde(rename = "minItems", default)]
        min_items: Option<usize>,
        /// 最大元素数量。
        #[serde(rename = "maxItems", default)]
        max_items: Option<usize>,
    },
    /// 对象类型。
    #[serde(rename = "object")]
    Object {
        /// 对象属性定义。
        #[serde(rename = "properties")]
        properties: BTreeMap<String, SchemaNode>,
        /// 嵌套字段的 UI 元数据，与 properties 一一对应。
        #[serde(rename = "ui", default)]
        ui: Vec<FieldUiMetadata>,
        /// 必需属性的 key 集合。
        #[serde(rename = "required", default)]
        required: BTreeSet<String>,
    },
}

/// Schema 节点 — 包含类型定义、默认值与可空标记。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaNode {
    /// 类型定义（flatten 到父级 JSON 中）。
    #[serde(flatten)]
    pub kind: SchemaKind,
    /// 默认值。未设置时为 None。
    #[serde(rename = "default", default)]
    pub default: Option<Value>,
    /// 是否允许 `null` 值（如可空数值或可空字符串）；默认 `false`。
    #[serde(rename = "nullable", default)]
    pub nullable: bool,
}

impl SchemaNode {
    /// 创建一个无约束的字符串 schema 节点。
    pub fn string() -> Self {
        Self {
            kind: SchemaKind::String {
                enum_values: Vec::new(),
                enum_labels: Vec::new(),
                min_length: None,
                max_length: None,
                pattern: None,
            },
            default: None,
            nullable: false,
        }
    }

    /// 创建一个无约束的浮点数 schema 节点。
    pub fn number() -> Self {
        Self {
            kind: SchemaKind::Number {
                minimum: None,
                maximum: None,
                multiple_of: None,
            },
            default: None,
            nullable: false,
        }
    }

    /// 创建一个无约束的整数 schema 节点。
    pub fn integer() -> Self {
        Self {
            kind: SchemaKind::Integer {
                minimum: None,
                maximum: None,
                multiple_of: None,
            },
            default: None,
            nullable: false,
        }
    }

    /// 创建一个布尔 schema 节点。
    pub fn boolean() -> Self {
        Self {
            kind: SchemaKind::Boolean,
            default: None,
            nullable: false,
        }
    }
}

/// 字段可见性条件 — 参照同级字段值动态显隐一个字段。
///
/// 语义：同一作用域（组件顶层，或对象条目内）中，字段 `field` 的当前值
/// 与 `value` 全等时该字段可见。仅影响展示层渲染，不参与值校验与持久化。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VisibleWhen {
    /// 同级字段的 key（snake_case，与属性 key 一致）。
    #[serde(rename = "field")]
    pub field: String,
    /// 目标值（与目标字段的 JSON 值全等比较）。
    #[serde(rename = "value")]
    pub value: Value,
}

/// 拖放投放声明 — 描述外部拖入的路径应写入本字段的哪个位置。
///
/// 仅由 `FieldUiMetadata::drop` 携带，经 `config_get_schema` 下发设置页，
/// 由前端 `useFileDrop` 注册表消费；标量 `Path` 字段无需声明（按 widget 的 mode 推断）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DropSpec {
    /// 接收路径的条目子字段名（数组元素须为 object）。
    /// 拖入目录时写入该子字段；拖入文件时写入其父目录。
    #[serde(rename = "pathField", default)]
    pub path_field: String,
    /// 接收文件模式的条目子字段名，写入形如 `*.exe` 的字符串。
    /// None 表示文件投放只记录父目录、不合并模式。
    #[serde(rename = "patternField", default)]
    pub pattern_field: Option<String>,
}

/// 字段 UI 元数据 — 描述前端如何渲染和展示一个配置字段。
///
/// 通过 `pointer`（JSON Pointer 格式）关联到 `SettingsContribution.properties` 中的 schema 节点。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FieldUiMetadata {
    /// 指向 schema 属性的 JSON Pointer（如 `"/theme"`）。
    #[serde(rename = "pointer")]
    pub pointer: String,
    /// 字段显示标签。
    #[serde(rename = "label")]
    pub label: String,
    /// 字段描述文本。
    #[serde(rename = "description", default)]
    pub description: String,
    /// 字段补充说明（i18n key）：阐述字段的作用范围、生效时机或特殊限制。
    /// 界面以次要说明展示，并进入 AI 助手说明书；None 表示无需补充。
    #[serde(rename = "note", default)]
    pub note: Option<String>,
    /// 分组名称，相同 group 的字段在前端渲染在同一区域。
    #[serde(rename = "group", default)]
    pub group: Option<String>,
    /// 组内排序序号，越小越靠前。
    #[serde(rename = "order", default)]
    pub order: u32,
    /// 是否可见。
    #[serde(rename = "visible", default = "default_true")]
    pub visible: bool,
    /// 是否只读。
    #[serde(rename = "readOnly", default)]
    pub read_only: bool,
    /// 是否为敏感字段（如 API Key）。敏感字段的值不进入 AI 助手上下文，
    /// 读取时按占位符遮蔽；仅声明方（组件 schema）可标记。
    #[serde(rename = "sensitive", default)]
    pub sensitive: bool,
    /// 可见性条件：Some 时仅当同级字段值匹配时可见；与 visible 叠加（两者都满足才可见）。
    #[serde(rename = "visibleWhen", default)]
    pub visible_when: Option<VisibleWhen>,
    /// UI 控件提示。None 时前端根据 SchemaKind 选择默认控件。
    #[serde(rename = "widget", default)]
    pub widget: Option<WidgetHint>,
    /// 运行时数据注入绑定。Some 时前端渲染搜索/检测按钮。
    #[serde(rename = "action", default)]
    pub action: Option<FieldAction>,
    /// MasterDetail 详情面板联动动作定义。
    /// 仅当 widget 为 MasterDetail 时有效。选中列表项时，
    /// 前端调用指定的 config_action 获取预览数据，
    /// 用户编辑结果写入 `targetField` 指定的兄弟设置字段。
    #[serde(rename = "detailAction", default)]
    pub detail_action: Option<DetailActionDef>,
    /// 拖放投放声明。None 表示本字段不接受拖放。
    #[serde(rename = "drop", default)]
    pub drop: Option<DropSpec>,
}

fn default_true() -> bool {
    true
}

/// 配置项定义 — 组件 `setting_schema()` 返回的单个配置字段描述。
///
/// 包含三部分：标识键、数据 schema、UI 元数据。
/// 经 `SettingsContribution::from_entries()` 处理后拆分为 properties map + ui 数组。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingDefinition {
    /// 配置项键名（snake_case），作为 settings JSON 中的 key。
    #[serde(rename = "key")]
    pub key: String,
    /// 数据 schema 和校验规则。
    #[serde(rename = "schema")]
    pub schema: SchemaNode,
    /// UI 呈现元数据。
    #[serde(rename = "ui")]
    pub ui: FieldUiMetadata,
}

/// 配置贡献 — 组件对外暴露的完整 schema 描述。
///
/// 包含 schema 版本号、属性定义（键 → schema）、UI 元数据列表、提交策略。
/// 前端接收此结构后按需渲染表单、校验输入。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsContribution {
    /// Schema 版本号，用于向前兼容。
    #[serde(rename = "schemaVersion")]
    pub schema_version: u32,
    /// 属性定义：字段 key → schema 节点。
    #[serde(rename = "properties")]
    pub properties: BTreeMap<String, SchemaNode>,
    /// UI 元数据列表（每个字段一条）。
    #[serde(rename = "ui")]
    pub ui: Vec<FieldUiMetadata>,
    /// 提交策略。
    #[serde(rename = "commitPolicy", default)]
    pub commit_policy: CommitPolicy,
}

impl SettingsContribution {
    /// 从 `SettingDefinition` 列表构建 `SettingsContribution`。
    ///
    /// 校验 schema 合法性后，将 key+schema 拆入 properties map，ui 保留为数组。
    pub fn from_entries(entries: Vec<SettingDefinition>) -> Result<Self, String> {
        validate_setting_definitions(&entries)?;
        let mut properties = BTreeMap::new();
        let mut ui = Vec::with_capacity(entries.len());
        for entry in entries {
            properties.insert(entry.key, entry.schema);
            ui.push(entry.ui);
        }
        ui.sort_by_key(|field| field.order);
        Ok(Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            properties,
            ui,
            commit_policy: CommitPolicy::Staged,
        })
    }

    /// 创建一个空的 SettingsContribution。
    pub fn empty() -> Self {
        Self {
            schema_version: SETTINGS_SCHEMA_VERSION,
            properties: BTreeMap::new(),
            ui: Vec::new(),
            commit_policy: CommitPolicy::Staged,
        }
    }

    /// 覆盖配置提交策略。
    ///
    /// 参数：`policy` - 目标提交策略（`Staged` 或 `ImmediateAllowed`）。
    /// 返回：更新 `commit_policy` 后的 `SettingsContribution`。
    pub fn with_commit_policy(mut self, policy: CommitPolicy) -> Self {
        self.commit_policy = policy;
        self
    }

    /// 从 schema 中收集所有默认值。
    pub fn default_settings(&self) -> Value {
        let values = self
            .properties
            .iter()
            .filter_map(|(key, node)| {
                let value = node.default.as_ref()?;
                if value.is_null() {
                    None
                } else {
                    Some((key.clone(), value.clone()))
                }
            })
            .collect();
        Value::Object(values)
    }

    /// 校验一个 settings JSON 值是否符合本 schema。
    pub fn validate_values(&self, value: &Value) -> Result<(), String> {
        let object = value
            .as_object()
            .ok_or_else(|| "settings root must be an object".to_string())?;
        for key in object.keys() {
            if !self.properties.contains_key(key) {
                return Err(format!("unknown setting key: {}", key));
            }
        }
        for (key, node) in &self.properties {
            if let Some(value) = object.get(key) {
                validate_node(node, value, &format!("/{}", escape_pointer(key)), 0)?;
            }
        }
        Ok(())
    }

    /// 递归剔除 schema 中标记为 `transient` 的动作参数字段，防止临时值被持久化。
    ///
    /// 先移除当前作用域 `ui` 中 `FieldAction::Effect(binding)` 且 `binding.transient == true` 的字段，
    /// 再按 `properties` 递归清理仍在对象中的嵌套 `Object` 与 `Array` 元素（即使父属性不在外层 `ui` 中）。
    /// 参数：`value` - 待清理的 settings JSON 值（非对象类型原样返回）。
    /// 返回：剔除全部 transient 字段后的 JSON 值。
    pub fn strip_transient(&self, value: Value) -> Value {
        strip_transient_object(&self.properties, &self.ui, value)
    }
}

/// 从 JSON Pointer 中提取末级属性键名，并反转义 `~1`/`~0`。
///
/// 参数：`pointer` - 指向对象属性的 JSON Pointer（如 `"/custom_icon_path"`）。
/// 返回：对应的属性键名。
fn pointer_leaf_key(pointer: &str) -> Cow<'_, str> {
    let segment = pointer.rsplit('/').next().unwrap_or(pointer);
    if segment.contains('~') {
        Cow::Owned(segment.replace("~1", "/").replace("~0", "~"))
    } else {
        Cow::Borrowed(segment)
    }
}

/// 递归清理对象作用域中标记为 `transient` 的字段。
///
/// 参数：`properties` - 对象属性 schema 映射；`ui` - 同作用域 UI 元数据；`value` - 当前对象 JSON 值。
/// 返回：清理后的 JSON 值（非对象输入原样返回）。
fn strip_transient_object(
    properties: &BTreeMap<String, SchemaNode>,
    ui: &[FieldUiMetadata],
    value: Value,
) -> Value {
    let Value::Object(mut map) = value else {
        return value;
    };
    for meta in ui {
        let is_transient = meta.action.as_ref().is_some_and(
            |action| matches!(action, FieldAction::Effect(binding) if binding.transient),
        );
        if is_transient {
            let key = pointer_leaf_key(&meta.pointer);
            map.remove(key.as_ref());
        }
    }
    for (key, node) in properties {
        if let Some(child_value) = map.get_mut(key) {
            strip_transient_node(node, child_value);
        }
    }
    Value::Object(map)
}

/// 按 schema 节点类型递归清理嵌套对象或数组元素中的 `transient` 字段。
///
/// 参数：`node` - 当前节点 schema；`value` - 原地待修改的 JSON 值。
/// 返回：无。
fn strip_transient_node(node: &SchemaNode, value: &mut Value) {
    match &node.kind {
        SchemaKind::Object { properties, ui, .. } => {
            let taken = std::mem::take(value);
            *value = strip_transient_object(properties, ui, taken);
        }
        SchemaKind::Array { items, .. } => {
            if let Value::Array(entries) = value {
                for entry in entries {
                    strip_transient_node(items, entry);
                }
            }
        }
        _ => {}
    }
}

// ── 校验函数 ──

/// 校验一组 `SettingDefinition` 的合法性。
pub fn validate_setting_definitions(entries: &[SettingDefinition]) -> Result<(), String> {
    if entries.len() > 128 {
        return Err("too many top-level settings (max 128)".to_string());
    }
    let mut keys = HashSet::new();
    let top_keys: HashSet<&str> = entries.iter().map(|e| e.key.as_str()).collect();
    for entry in entries {
        if entry.key.is_empty() || entry.key.len() > 128 {
            return Err("setting key length is invalid".to_string());
        }
        if !entry
            .key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err(format!("invalid setting key: {}", entry.key));
        }
        if !keys.insert(entry.key.clone()) {
            return Err(format!("duplicate setting key: {}", entry.key));
        }
        let expected_pointer = format!("/{}", escape_pointer(&entry.key));
        if entry.ui.pointer != expected_pointer {
            return Err(format!(
                "UI pointer '{}' does not match key '{}'",
                entry.ui.pointer, entry.key
            ));
        }
        validate_ui(&entry.ui)?;
        check_visible_when(&entry.ui, &top_keys)?;
        let mut node_count = 0usize;
        validate_schema_node(&entry.schema, 0, &mut node_count)?;
        if let Some(default) = &entry.schema.default {
            validate_node(&entry.schema, default, &expected_pointer, 0)?;
        }
    }
    Ok(())
}

/// 递归校验 schema 节点的结构、约束和嵌套深度。
fn validate_schema_node(
    node: &SchemaNode,
    depth: usize,
    node_count: &mut usize,
) -> Result<(), String> {
    if depth > MAX_SCHEMA_NESTING_DEPTH {
        return Err(format!(
            "schema nesting exceeds limit (max {MAX_SCHEMA_NESTING_DEPTH})"
        ));
    }
    *node_count += 1;
    if *node_count > 512 {
        return Err("schema node count exceeds limit".to_string());
    }
    match &node.kind {
        SchemaKind::String {
            enum_values,
            min_length,
            max_length,
            pattern,
            ..
        } => {
            if enum_values.len() > 256 || enum_values.iter().any(|v| v.len() > 4096) {
                return Err("string enum exceeds limit".to_string());
            }
            if let (Some(min), Some(max)) = (min_length, max_length)
                && min > max
            {
                return Err("minLength cannot exceed maxLength".to_string());
            }
            if pattern.as_ref().is_some_and(|p| p.len() > 512) {
                return Err("pattern exceeds limit".to_string());
            }
            if let Some(pattern) = pattern {
                compile_schema_regex(pattern)?;
            }
        }
        SchemaKind::Number {
            minimum,
            maximum,
            multiple_of,
        } => {
            if let (Some(min), Some(max)) = (minimum, maximum)
                && min > max
            {
                return Err("minimum cannot exceed maximum".to_string());
            }
            if multiple_of.is_some_and(|v| v <= 0.0 || !v.is_finite()) {
                return Err("multipleOf must be finite and positive".to_string());
            }
        }
        SchemaKind::Integer {
            minimum,
            maximum,
            multiple_of,
        } => {
            if let (Some(min), Some(max)) = (minimum, maximum)
                && min > max
            {
                return Err("minimum cannot exceed maximum".to_string());
            }
            if multiple_of.is_some_and(|v| v <= 0) {
                return Err("multipleOf must be positive".to_string());
            }
        }
        // item_widget 是 UI 渲染提示，不影响 schema 结构校验，此处无需关注。
        SchemaKind::Array {
            items,
            min_items,
            max_items,
            ..
        } => {
            if max_items.unwrap_or(1024) > 1024 {
                return Err("maxItems exceeds limit".to_string());
            }
            if let (Some(min), Some(max)) = (min_items, max_items)
                && min > max
            {
                return Err("minItems cannot exceed maxItems".to_string());
            }
            validate_schema_node(items, depth + 1, node_count)?;
        }
        SchemaKind::Object {
            properties,
            ui,
            required,
        } => {
            validate_object_ui(properties, ui)?;
            if properties.len() > 128 {
                return Err("object property count exceeds limit".to_string());
            }
            for key in required {
                if !properties.contains_key(key) {
                    return Err(format!("required property does not exist: {}", key));
                }
            }
            for (key, child) in properties {
                if key.is_empty() || key.len() > 128 {
                    return Err("invalid property key".to_string());
                }
                validate_schema_node(child, depth + 1, node_count)?;
            }
        }
        SchemaKind::Boolean => {}
    }
    Ok(())
}
fn validate_node(
    node: &SchemaNode,
    value: &Value,
    pointer: &str,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_SCHEMA_NESTING_DEPTH {
        return Err(format!("{} exceeds nesting limit", pointer));
    }
    if node.nullable && value.is_null() {
        return Ok(());
    }
    match &node.kind {
        SchemaKind::String {
            enum_values,
            min_length,
            max_length,
            pattern,
            ..
        } => {
            let text = value
                .as_str()
                .ok_or_else(|| format!("{} must be a string", pointer))?;
            let len = text.chars().count();
            if let Some(min) = min_length
                && len < *min
            {
                return Err(format!("{} is too short (min {})", pointer, min));
            }
            if let Some(max) = max_length
                && len > *max
            {
                return Err(format!("{} is too long (max {})", pointer, max));
            }
            if !enum_values.is_empty() && !enum_values.iter().any(|v| v == text) {
                return Err(format!("{} is not an allowed value", pointer));
            }
            if let Some(pattern) = pattern {
                let regex = get_or_compile_cached_regex(pattern)
                    .map_err(|e| format!("{} has invalid pattern: {}", pointer, e))?;
                if !regex.is_match(text) {
                    return Err(format!("{} does not match pattern", pointer));
                }
            }
        }
        SchemaKind::Number {
            minimum,
            maximum,
            multiple_of,
        } => {
            let number = value
                .as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| format!("{} must be a finite number", pointer))?;
            if let Some(min) = minimum
                && number < *min
            {
                return Err(format!("{} is below minimum {}", pointer, min));
            }
            if let Some(max) = maximum
                && number > *max
            {
                return Err(format!("{} is above maximum {}", pointer, max));
            }
            if let Some(step) = multiple_of {
                let quotient = number / step;
                // JSON 浮点值经 f32 往返后存在舍入误差，按 schema 精度容忍误差。
                if (quotient - quotient.round()).abs() > 1e-6 {
                    return Err(format!("{} is not a multiple of {}", pointer, step));
                }
            }
        }
        SchemaKind::Integer {
            minimum,
            maximum,
            multiple_of,
        } => {
            let number = value
                .as_f64()
                .filter(|v| v.is_finite() && v.fract() == 0.0)
                .filter(|v| *v >= i64::MIN as f64 && *v <= i64::MAX as f64)
                .map(|v| v as i64)
                .ok_or_else(|| format!("{} must be an integer", pointer))?;
            if let Some(min) = minimum
                && number < *min
            {
                return Err(format!("{} is below minimum {}", pointer, min));
            }
            if let Some(max) = maximum
                && number > *max
            {
                return Err(format!("{} is above maximum {}", pointer, max));
            }
            if let Some(step) = multiple_of
                && number % step != 0
            {
                return Err(format!("{} is not a multiple of {}", pointer, step));
            }
        }
        SchemaKind::Boolean => {
            if !value.is_boolean() {
                return Err(format!("{} must be a boolean", pointer));
            }
        }
        // item_widget 是 UI 渲染提示，不影响值校验，此处无需关注。
        SchemaKind::Array {
            items,
            min_items,
            max_items,
            ..
        } => {
            let array = value
                .as_array()
                .ok_or_else(|| format!("{} must be an array", pointer))?;
            if let Some(min) = min_items
                && array.len() < *min
            {
                return Err(format!("{} has too few items (min {})", pointer, min));
            }
            if let Some(max) = max_items
                && array.len() > *max
            {
                return Err(format!("{} has too many items (max {})", pointer, max));
            }
            for (index, item) in array.iter().enumerate() {
                validate_node(items, item, &format!("{}/{}", pointer, index), depth + 1)?;
            }
        }
        SchemaKind::Object {
            properties,
            required,
            ..
        } => {
            let object = value
                .as_object()
                .ok_or_else(|| format!("{} must be an object", pointer))?;
            for key in required {
                if !object.contains_key(key) {
                    return Err(format!("{}/{} is required", pointer, escape_pointer(key)));
                }
            }
            for key in object.keys() {
                if !properties.contains_key(key) {
                    return Err(format!(
                        "unknown property: {}/{}",
                        pointer,
                        escape_pointer(key)
                    ));
                }
            }
            for (key, child) in properties {
                if let Some(child_value) = object.get(key) {
                    validate_node(
                        child,
                        child_value,
                        &format!("{}/{}", pointer, escape_pointer(key)),
                        depth + 1,
                    )?;
                }
            }
        }
    }
    Ok(())
}
fn validate_ui(ui: &FieldUiMetadata) -> Result<(), String> {
    if ui.label.is_empty() || ui.label.len() > 512 || ui.description.len() > 4096 {
        return Err(format!("invalid UI metadata at {}", ui.pointer));
    }
    if ui.group.as_ref().is_some_and(|g| g.len() > 512) {
        return Err(format!("UI group exceeds limit at {}", ui.pointer));
    }
    // 补充说明声明了就必须有内容：空串会让界面渲染出一个空气泡、说明书多一段空的「补充」。
    if ui
        .note
        .as_ref()
        .is_some_and(|note| note.is_empty() || note.len() > 4096)
    {
        return Err(format!("invalid UI note at {}", ui.pointer));
    }
    Ok(())
}

/// 校验 visible_when 引用的字段存在于同一作用域（同级字段集合）。
fn check_visible_when(ui: &FieldUiMetadata, sibling_keys: &HashSet<&str>) -> Result<(), String> {
    if let Some(cond) = &ui.visible_when {
        if cond.field.is_empty() || cond.field.len() > 128 {
            return Err(format!("invalid visibleWhen field at {}", ui.pointer));
        }
        if !sibling_keys.contains(cond.field.as_str()) {
            return Err(format!(
                "visibleWhen field '{}' does not exist in the same scope (pointer {})",
                cond.field, ui.pointer
            ));
        }
    }
    Ok(())
}
/// 校验嵌套 object 的 UI 元数据是否与 properties 完整对应。
fn validate_object_ui(
    properties: &BTreeMap<String, SchemaNode>,
    ui: &[FieldUiMetadata],
) -> Result<(), String> {
    if ui.len() != properties.len() {
        return Err("object UI metadata must match properties".to_string());
    }
    let mut seen = HashSet::new();
    let sibling_keys: HashSet<&str> = properties.keys().map(|k| k.as_str()).collect();
    for metadata in ui {
        validate_ui(metadata)?;
        check_visible_when(metadata, &sibling_keys)?;
        if !seen.insert(metadata.pointer.clone()) {
            return Err(format!("duplicate object UI pointer: {}", metadata.pointer));
        }
        let matches_property = properties
            .keys()
            .any(|key| format!("/{}", escape_pointer(key)) == metadata.pointer);
        if !matches_property {
            return Err(format!(
                "object UI pointer does not match properties: {}",
                metadata.pointer
            ));
        }
    }
    Ok(())
}

fn escape_pointer(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

/// 原始类型枚举，用于 builder 的 `primitive_item()` 方法，
/// 快速指定数组元素的数据类型。
///
/// 不参与 JSON 序列化，调用后立即展开为 `SchemaNode`。
/// ——调用方只需说"我要 text/number/integer/boolean 类型的数组元素"，
///
/// 覆盖所有合理的数组元素类型：
/// - 字符串（Text / Path / Color / Select）
/// - 数值（Number / Integer）
/// - 布尔（Boolean）
#[derive(Debug, Clone)]
pub enum PrimitiveType {
    /// 字符串。
    Text,
    /// 浮点数，附带可选的范围/步长约束。
    Number {
        /// 最小值。
        min: Option<f64>,
        /// 最大值。
        max: Option<f64>,
        /// 步长。
        step: Option<f64>,
    },
    /// 整数，附带可选的范围/步长约束。
    Integer {
        /// 最小值。
        min: Option<i64>,
        /// 最大值。
        max: Option<i64>,
        /// 步长。
        step: Option<i64>,
    },
    /// 布尔值。
    Boolean,
    /// 单选下拉，附带可选值列表。
    Select {
        /// 可选值列表。
        options: Vec<String>,
    },
    /// 路径选择。
    Path {
        /// 选择模式。
        mode: PathMode,
    },
    /// 颜色。
    Color,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_settings() {
        let contribution = SettingsContribution::from_entries(vec![SettingDefinition {
            key: "enabled".into(),
            schema: SchemaNode {
                kind: SchemaKind::Boolean,
                default: Some(Value::Bool(true)),
                nullable: false,
            },
            ui: FieldUiMetadata {
                pointer: "/enabled".into(),
                label: "Enabled".into(),
                description: String::new(),
                note: None,
                group: None,
                order: 0,
                visible: true,
                read_only: false,
                sensitive: false,
                visible_when: None,
                widget: None,
                action: None,
                detail_action: None,
                drop: None,
            },
        }])
        .unwrap();
        assert!(
            contribution
                .validate_values(&serde_json::json!({"other": true}))
                .is_err()
        );
    }

    #[test]
    fn rejects_mismatched_ui_pointer() {
        let result = SettingsContribution::from_entries(vec![SettingDefinition {
            key: "enabled".into(),
            schema: SchemaNode::boolean(),
            ui: FieldUiMetadata {
                pointer: "/other".into(),
                label: "Enabled".into(),
                description: String::new(),
                note: None,
                group: None,
                order: 0,
                visible: true,
                read_only: false,
                sensitive: false,
                visible_when: None,
                widget: None,
                action: None,
                detail_action: None,
                drop: None,
            },
        }]);
        assert!(result.is_err());
    }

    #[test]
    fn collects_defaults() {
        let contribution = SettingsContribution::from_entries(vec![SettingDefinition {
            key: "theme".into(),
            schema: SchemaNode {
                kind: SchemaKind::String {
                    enum_values: vec!["light".into(), "dark".into()],
                    enum_labels: Vec::new(),
                    min_length: None,
                    max_length: None,
                    pattern: None,
                },
                default: Some(Value::String("light".into())),
                nullable: false,
            },
            ui: FieldUiMetadata {
                pointer: "/theme".into(),
                label: "Theme".into(),
                description: String::new(),
                note: None,
                group: None,
                order: 0,
                visible: true,
                read_only: false,
                sensitive: false,
                visible_when: None,
                widget: None,
                action: None,
                detail_action: None,
                drop: None,
            },
        }])
        .unwrap();
        let defaults = contribution.default_settings();
        assert_eq!(defaults, serde_json::json!({"theme": "light"}));
    }
    /// 构造测试用的最小字段 UI 元数据。
    fn test_ui(pointer: &str) -> FieldUiMetadata {
        FieldUiMetadata {
            pointer: pointer.into(),
            label: pointer.trim_start_matches('/').into(),
            description: String::new(),
            note: None,
            group: None,
            order: 0,
            visible: true,
            read_only: false,
            sensitive: false,
            visible_when: None,
            widget: None,
            action: None,
            detail_action: None,
            drop: None,
        }
    }

    /// 验证嵌套 object 按完整 schema 递归校验并接受合法默认值。
    #[test]
    fn validates_visible_when_sibling_scope() {
        let kind = SettingDefinition {
            key: "kind".into(),
            schema: SchemaNode::string(),
            ui: test_ui("/kind"),
        };
        let mut temp = SettingDefinition {
            key: "temp".into(),
            schema: SchemaNode::number(),
            ui: test_ui("/temp"),
        };
        temp.ui.visible_when = Some(VisibleWhen {
            field: "kind".into(),
            value: Value::String("chat".into()),
        });
        assert!(SettingsContribution::from_entries(vec![kind.clone(), temp.clone()]).is_ok());

        temp.ui.visible_when = Some(VisibleWhen {
            field: "missing".into(),
            value: Value::String("chat".into()),
        });
        assert!(SettingsContribution::from_entries(vec![kind, temp]).is_err());
    }

    #[test]
    fn validates_nested_object_schema() {
        let mut properties = BTreeMap::new();
        properties.insert("name".into(), SchemaNode::string());
        let schema = SchemaNode {
            kind: SchemaKind::Object {
                properties,
                ui: vec![test_ui("/name")],
                required: BTreeSet::from(["name".into()]),
            },
            default: Some(serde_json::json!({"name": "default"})),
            nullable: false,
        };
        let contribution = SettingsContribution::from_entries(vec![SettingDefinition {
            key: "profile".into(),
            schema,
            ui: test_ui("/profile"),
        }])
        .unwrap();
        assert!(
            contribution
                .validate_values(&serde_json::json!({
                    "profile": {"name": "value"}
                }))
                .is_ok()
        );
    }

    /// 验证嵌套 object 缺失 UI metadata 时被拒绝而不是静默降级。
    #[test]
    fn rejects_nested_object_without_ui_metadata() {
        let mut properties = BTreeMap::new();
        properties.insert("name".into(), SchemaNode::string());
        let result = SettingsContribution::from_entries(vec![SettingDefinition {
            key: "profile".into(),
            schema: SchemaNode {
                kind: SchemaKind::Object {
                    properties,
                    ui: Vec::new(),
                    required: BTreeSet::new(),
                },
                default: None,
                nullable: false,
            },
            ui: test_ui("/profile"),
        }]);
        assert!(result.is_err());
    }

    /// 验证 strip_transient 对顶层、无外层 UI 项的嵌套 Object 以及 Array<Object> 均能递归剔除 transient 字段。
    #[test]
    fn strip_transient_recurses_nested_objects_and_arrays_without_ui_entry() {
        use crate::config::{DataActionBinding, EffectActionBinding};

        let mut top_transient_ui = test_ui("/top_action_input");
        top_transient_ui.action = Some(FieldAction::Effect(EffectActionBinding {
            action: "run_action".into(),
            component: None,
            field_mapping: vec![],
            transient: true,
        }));

        let mut top_kept_effect_ui = test_ui("/top_kept_effect");
        top_kept_effect_ui.action = Some(FieldAction::Effect(EffectActionBinding {
            action: "test_conn".into(),
            component: None,
            field_mapping: vec![],
            transient: false,
        }));

        // 嵌套 Object：父属性 `nested_group` 刻意不放入外层 `ui`，仅保留在 `properties` 中。
        let mut nested_props = BTreeMap::new();
        nested_props.insert("nested_keep".into(), SchemaNode::string());
        nested_props.insert("nested_temp".into(), SchemaNode::string());
        let mut nested_temp_ui = test_ui("/nested_temp");
        nested_temp_ui.action = Some(FieldAction::Effect(EffectActionBinding {
            action: "nested_effect".into(),
            component: None,
            field_mapping: vec![],
            transient: true,
        }));
        let nested_object_schema = SchemaNode {
            kind: SchemaKind::Object {
                properties: nested_props,
                ui: vec![test_ui("/nested_keep"), nested_temp_ui],
                required: BTreeSet::new(),
            },
            default: None,
            nullable: false,
        };

        // Array<Object>：模拟 `entries[].custom_icon_path`（含 transient: true）与持久字段。
        let mut entry_props = BTreeMap::new();
        entry_props.insert("target".into(), SchemaNode::string());
        entry_props.insert("custom_icon_path".into(), SchemaNode::string());
        let mut custom_icon_ui = test_ui("/custom_icon_path");
        custom_icon_ui.action = Some(FieldAction::Effect(EffectActionBinding {
            action: "apply_override".into(),
            component: None,
            field_mapping: vec![("custom_icon_path".into(), "custom_icon_path".into())],
            transient: true,
        }));
        let entries_schema = SchemaNode {
            kind: SchemaKind::Array {
                items: Box::new(SchemaNode {
                    kind: SchemaKind::Object {
                        properties: entry_props,
                        ui: vec![test_ui("/target"), custom_icon_ui],
                        required: BTreeSet::new(),
                    },
                    default: None,
                    nullable: false,
                }),
                item_widget: None,
                min_items: None,
                max_items: None,
            },
            default: None,
            nullable: false,
        };
        let mut entries_ui = test_ui("/entries");
        entries_ui.action = Some(FieldAction::Data(DataActionBinding {
            action: "search_candidates".into(),
            component: None,
            label_field: "name".into(),
            label_field_label: "Name".into(),
            value_field: "target".into(),
            merge_key: None,
            field_mapping: vec![],
        }));

        let mut properties = BTreeMap::new();
        properties.insert("top_action_input".into(), SchemaNode::string());
        properties.insert("top_kept_effect".into(), SchemaNode::string());
        properties.insert("top_normal".into(), SchemaNode::boolean());
        properties.insert("nested_group".into(), nested_object_schema);
        properties.insert("entries".into(), entries_schema);

        // 注意：外层 ui 刻意省略 `nested_group`，验证按 properties 递归而非仅按 ui 递归。
        let contribution = SettingsContribution {
            schema_version: SETTINGS_SCHEMA_VERSION,
            properties,
            ui: vec![
                top_transient_ui,
                top_kept_effect_ui,
                test_ui("/top_normal"),
                entries_ui,
            ],
            commit_policy: CommitPolicy::Staged,
        };

        let input = serde_json::json!({
            "top_action_input": "ephemeral",
            "top_kept_effect": "persisted-endpoint",
            "top_normal": true,
            "nested_group": {
                "nested_keep": "stay",
                "nested_temp": "drop-me"
            },
            "entries": [
                {
                    "target": "C:\\app\\a.exe",
                    "custom_icon_path": "C:\\icons\\a.png"
                },
                {
                    "target": "C:\\app\\b.exe",
                    "custom_icon_path": "C:\\icons\\b.png"
                }
            ]
        });

        let stripped = contribution.strip_transient(input);
        assert_eq!(
            stripped,
            serde_json::json!({
                "top_kept_effect": "persisted-endpoint",
                "top_normal": true,
                "nested_group": {
                    "nested_keep": "stay"
                },
                "entries": [
                    { "target": "C:\\app\\a.exe" },
                    { "target": "C:\\app\\b.exe" }
                ]
            })
        );
    }

    /// nullable 为 true 时接受 null 及合法数值并拒绝越界值；nullable 为 false 时拒绝 null。
    #[test]
    fn nullable_number_accepts_null_and_rejects_when_false() {
        let nullable_node = SchemaNode {
            kind: SchemaKind::Number {
                minimum: Some(0.0),
                maximum: Some(2.0),
                multiple_of: None,
            },
            default: Some(Value::Null),
            nullable: true,
        };
        assert!(validate_node(&nullable_node, &Value::Null, "/temperature", 0).is_ok());
        assert!(validate_node(&nullable_node, &serde_json::json!(0.7), "/temperature", 0).is_ok());
        assert!(validate_node(&nullable_node, &serde_json::json!(3.0), "/temperature", 0).is_err());

        let strict_node = SchemaNode {
            nullable: false,
            ..nullable_node
        };
        assert!(validate_node(&strict_node, &Value::Null, "/temperature", 0).is_err());

        // 线协议兼容：缺失 nullable 时默认 false，显式设置则保留并在序列化时输出
        let legacy: SchemaNode = serde_json::from_str(r#"{"type":"number"}"#).unwrap();
        assert!(!legacy.nullable);
        let serialized_strict = serde_json::to_value(&strict_node).unwrap();
        assert_eq!(serialized_strict["nullable"], false);
        let serialized_nullable = serde_json::to_value(&SchemaNode {
            nullable: true,
            ..strict_node
        })
        .unwrap();
        assert_eq!(serialized_nullable["nullable"], true);
    }

    /// 验证 schema 嵌套深度上限为 6（允许 providers->Provider->models->Model->caps->String 及 depth 6，拒绝 depth 7）。
    #[test]
    fn schema_nesting_allows_depth_6_and_rejects_depth_7() {
        // 1. 真实多层结构：providers(0) -> Provider(1) -> models(2) -> Model(3) -> caps(4) -> String(5)
        let caps_schema = SchemaNode {
            kind: SchemaKind::Array {
                items: Box::new(SchemaNode::string()),
                item_widget: None,
                min_items: None,
                max_items: None,
            },
            default: None,
            nullable: false,
        };
        let model_schema = SchemaNode {
            kind: SchemaKind::Object {
                properties: BTreeMap::from([("caps".into(), caps_schema)]),
                ui: vec![test_ui("/caps")],
                required: BTreeSet::new(),
            },
            default: None,
            nullable: false,
        };
        let models_schema = SchemaNode {
            kind: SchemaKind::Array {
                items: Box::new(model_schema),
                item_widget: None,
                min_items: None,
                max_items: None,
            },
            default: None,
            nullable: false,
        };
        let provider_schema = SchemaNode {
            kind: SchemaKind::Object {
                properties: BTreeMap::from([("models".into(), models_schema)]),
                ui: vec![test_ui("/models")],
                required: BTreeSet::new(),
            },
            default: None,
            nullable: false,
        };
        let providers_schema = SchemaNode {
            kind: SchemaKind::Array {
                items: Box::new(provider_schema),
                item_widget: None,
                min_items: None,
                max_items: None,
            },
            default: None,
            nullable: false,
        };
        let providers_value = serde_json::json!([
            { "models": [ { "caps": ["reasoning"] } ] }
        ]);
        let mut node_count = 0usize;
        assert!(validate_schema_node(&providers_schema, 0, &mut node_count).is_ok());
        assert!(validate_node(&providers_schema, &providers_value, "/providers", 0).is_ok());

        // 2. 边界 depth 6 允许，depth 7 拒绝（构造交替 Array/Object 嵌套链）
        fn wrap_chain(depth: usize) -> (SchemaNode, Value) {
            let mut node = SchemaNode::string();
            let mut value = serde_json::json!("leaf");
            for level in (0..depth).rev() {
                if level % 2 == 0 {
                    node = SchemaNode {
                        kind: SchemaKind::Array {
                            items: Box::new(node),
                            item_widget: None,
                            min_items: None,
                            max_items: None,
                        },
                        default: None,
                        nullable: false,
                    };
                    value = serde_json::json!([value]);
                } else {
                    node = SchemaNode {
                        kind: SchemaKind::Object {
                            properties: BTreeMap::from([("child".into(), node)]),
                            ui: vec![test_ui("/child")],
                            required: BTreeSet::new(),
                        },
                        default: None,
                        nullable: false,
                    };
                    value = serde_json::json!({ "child": value });
                }
            }
            (node, value)
        }

        let (depth_6_schema, depth_6_val) = wrap_chain(6);
        let mut count_6 = 0usize;
        assert!(validate_schema_node(&depth_6_schema, 0, &mut count_6).is_ok());
        assert!(validate_node(&depth_6_schema, &depth_6_val, "/root", 0).is_ok());

        let (depth_7_schema, depth_7_val) = wrap_chain(7);
        let mut count_7 = 0usize;
        let schema_err = validate_schema_node(&depth_7_schema, 0, &mut count_7).unwrap_err();
        assert!(
            schema_err.contains("nesting exceeds limit"),
            "unexpected schema error: {schema_err}"
        );
        let value_err = validate_node(&depth_7_schema, &depth_7_val, "/root", 0).unwrap_err();
        assert!(
            value_err.contains("exceeds nesting limit"),
            "unexpected value error: {value_err}"
        );
    }

    /// `WidgetHint::Model` 序列化往返保持 `filter` 与 `requiredCapabilities` 键名与枚举前向兼容。
    #[test]
    fn widget_hint_model_roundtrip_preserves_filter_and_capabilities() {
        use crate::services::model::ChatCapability;
        let widget = WidgetHint::Model {
            filter: ModelPickerFilter::Chat {
                required_capabilities: vec![ChatCapability::Tools],
            },
        };
        let val = serde_json::to_value(&widget).unwrap();
        assert_eq!(
            val,
            serde_json::json!({
                "kind": "model",
                "filter": { "kind": "chat", "requiredCapabilities": ["tools"] }
            })
        );
        let back: WidgetHint = serde_json::from_value(val).unwrap();
        assert_eq!(back, widget);
    }

    /// 非法正则或超 1 MiB 编译规模上限的正则在 `validate_schema_node` 与 `validate_node` 中均必须返回 `Err` 而非 panic。
    #[test]
    fn regex_validation_rejects_invalid_and_oversized_patterns_without_panicking() {
        let invalid_schema = SchemaNode {
            kind: SchemaKind::String {
                enum_values: Vec::new(),
                enum_labels: Vec::new(),
                min_length: None,
                max_length: None,
                pattern: Some("[unclosed".to_string()),
            },
            default: None,
            nullable: false,
        };
        let mut count = 0;
        assert!(validate_schema_node(&invalid_schema, 0, &mut count).is_err());
        // 直接调用 validate_node（绕过 schema 校验）不得 panic 或毒化缓存锁
        let val_err = validate_node(&invalid_schema, &serde_json::json!("abc"), "/bad", 0)
            .expect_err("非法正则应返回校验错误而非 panic");
        assert!(val_err.contains("invalid pattern"), "实际错误: {val_err}");

        // 超出 1 MiB 编译规模上限的正则应被双端拒绝
        let huge_pattern = "a{1000}{1000}";
        let huge_schema = SchemaNode {
            kind: SchemaKind::String {
                enum_values: Vec::new(),
                enum_labels: Vec::new(),
                min_length: None,
                max_length: None,
                pattern: Some(huge_pattern.to_string()),
            },
            default: None,
            nullable: false,
        };
        let mut count2 = 0;
        assert!(validate_schema_node(&huge_schema, 0, &mut count2).is_err());
        assert!(validate_node(&huge_schema, &serde_json::json!("a"), "/huge", 0).is_err());
    }

    /// 正则缓存容量不得超过 `REGEX_CACHE_CAP` 上限。
    #[test]
    fn regex_cache_stays_bounded_at_cap() {
        for i in 0..(REGEX_CACHE_CAP + 40) {
            let pat = format!("^cap_test_{i}_[0-9]+$");
            let re = get_or_compile_cached_regex(&pat).expect("合法正则应编译成功");
            assert!(re.is_match(&format!("cap_test_{i}_42")));
        }
        assert!(
            REGEX_CACHE.lock().len() <= REGEX_CACHE_CAP,
            "REGEX_CACHE 条目数不应超过上限 {REGEX_CACHE_CAP}"
        );
    }

    /// `SettingsContribution::from_entries` 默认使用 `CommitPolicy::Staged`，且可通过 `with_commit_policy` 覆盖。
    #[test]
    fn settings_contribution_with_commit_policy_overrides_staged_default() {
        let default_contribution = SettingsContribution::from_entries(vec![]).unwrap();
        assert_eq!(default_contribution.commit_policy, CommitPolicy::Staged);

        let immediate = default_contribution.with_commit_policy(CommitPolicy::ImmediateAllowed);
        assert_eq!(immediate.commit_policy, CommitPolicy::ImmediateAllowed);
    }
}
