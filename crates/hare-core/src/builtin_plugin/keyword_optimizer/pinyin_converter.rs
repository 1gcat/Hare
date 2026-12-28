use crate::core::config::setting_builders::SchemaBuilder;
use async_trait::async_trait;
use hare_plugin_api::config::{
    ComponentCore, ComponentType, ConfigError, Configurable, SettingDefinition,
};
use hare_plugin_api::{KeywordInputSource, KeywordOptimizer};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;

use super::input_source::{
    SOURCE_NORMALIZED_BASE, SOURCE_OPTIMIZER_OUTPUT, SOURCE_ORIGINAL_NAME, SOURCE_REFINED,
    resolve_input_source,
};

#[derive(Serialize, Deserialize, Debug)]
struct PinyinItem {
    pinyin: String,
    word: String,
}

/// 进程级只读汉字到拼音映射表（惰性加载一次并永久共享，避免配置读写时克隆 2 万条映射）。
static PINYIN_TABLE: OnceLock<HashMap<char, String>> = OnceLock::new();

/// 获取全局只读汉字→拼音映射表引用（首次调用解析内嵌 `pinyin.json` 并缓存）。
///
/// 返回：进程生命周期内稳定的汉字拼音表引用。
fn pinyin_table() -> &'static HashMap<char, String> {
    PINYIN_TABLE.get_or_init(|| {
        const PINYIN_DATA: &str = include_str!("./pinyin.json");
        let items: Vec<PinyinItem> =
            serde_json::from_str(PINYIN_DATA).expect("Failed to parse pinyin data");
        let mut char_to_pinyin = HashMap::with_capacity(items.len());
        for item in items {
            if let Some(ch) = item.word.chars().next() {
                char_to_pinyin.insert(ch, item.pinyin);
            }
        }
        char_to_pinyin
    })
}

/// 将输入字符串中的汉字转换为拼音；连续汉字以空格分隔，非汉字原样保留。
///
/// 参数：`input` - 待转换关键词文本。
/// 返回：转换后的拼音字符串（已去除尾部多余空格）。
fn convert_to_pinyin(input: &str) -> String {
    let table = pinyin_table();
    let mut result = String::new();
    let mut prev_is_han = false;

    for c in input.chars() {
        if let Some(pinyin) = table.get(&c) {
            if !prev_is_han && !result.is_empty() {
                result.push(' ');
            }
            result.push_str(pinyin);
            result.push(' ');
            prev_is_han = true;
        } else {
            result.push(c);
            prev_is_han = false;
        }
    }

    result.trim_end().to_string()
}

/// 拼音转换器的可持久化配置
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PinyinConverterSettings {
    /// 优化器执行优先级。
    #[serde(rename = "priority", default = "default_priority_25")]
    priority: u32,
    /// 输入来源（KeywordInputSource 的扁平 snake_case 值，见 input_source 模块常量）。
    /// 决定本优化器消费哪一层关键词产物。
    #[serde(rename = "input_source", default = "default_input_source")]
    input_source: String,
    /// 被引用生产者优化器的 component_id；仅当 input_source = optimizer_output 时生效。
    #[serde(rename = "producer_id", default)]
    producer_id: String,
}

fn default_input_source() -> String {
    SOURCE_NORMALIZED_BASE.to_string()
}

fn default_priority_25() -> u32 {
    25
}

impl Default for PinyinConverterSettings {
    fn default() -> Self {
        Self::new()
    }
}

impl PinyinConverterSettings {
    fn new() -> Self {
        Self {
            priority: default_priority_25(),
            input_source: default_input_source(),
            producer_id: String::new(),
        }
    }
}

pub struct PinyinConverter {
    core: ComponentCore,
    inner: RwLock<PinyinConverterSettings>,
}

impl Default for PinyinConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl PinyinConverter {
    pub fn new() -> Self {
        PinyinConverter {
            core: ComponentCore::new(
                "pinyin-converter".to_string(),
                t_key!("pinyin-converter", "name").to_string(),
                t_key!("pinyin-converter", "description").to_string(),
                ComponentType::KeywordOptimizer,
                50,
            ),
            inner: RwLock::new(PinyinConverterSettings::new()),
        }
    }
}

#[async_trait]
impl Configurable for PinyinConverter {
    fn core(&self) -> &ComponentCore {
        &self.core
    }

    fn setting_schema(&self) -> Vec<SettingDefinition> {
        vec![
            SchemaBuilder::number(
                "priority",
                t_key!("pinyin-converter", "fields.priority.label"),
                t_key!("pinyin-converter", "fields.priority.desc"),
            )
            .note(t_key!("pinyin-converter", "fields.priority.note"))
            .order(0)
            .default(25.0)
            .min(1.0)
            .max(100.0)
            .step(1.0)
            .build(),
            SchemaBuilder::select(
                "input_source",
                t_key!("pinyin-converter", "fields.input_source.label"),
                t_key!("pinyin-converter", "fields.input_source.desc"),
            )
            .note(t_key!("pinyin-converter", "fields.input_source.note"))
            .options_with_labels(&[
                (
                    SOURCE_ORIGINAL_NAME,
                    t_key!("pinyin-converter", "options.input_source.original_name"),
                ),
                (
                    SOURCE_NORMALIZED_BASE,
                    t_key!("pinyin-converter", "options.input_source.normalized_base"),
                ),
                (
                    SOURCE_REFINED,
                    t_key!("pinyin-converter", "options.input_source.refined"),
                ),
                (
                    SOURCE_OPTIMIZER_OUTPUT,
                    t_key!("pinyin-converter", "options.input_source.optimizer_output"),
                ),
            ])
            .default(SOURCE_NORMALIZED_BASE)
            .order(1)
            .build(),
            SchemaBuilder::text(
                "producer_id",
                t_key!("pinyin-converter", "fields.producer_id.label"),
                t_key!("pinyin-converter", "fields.producer_id.desc"),
            )
            .note(t_key!("pinyin-converter", "fields.producer_id.note"))
            .default("")
            .order(2)
            .visible_when("input_source", SOURCE_OPTIMIZER_OUTPUT)
            .build(),
        ]
    }

    fn get_settings(&self) -> serde_json::Value {
        serde_json::to_value(&*self.inner.read()).unwrap_or_default()
    }

    async fn apply_settings(&self, settings: serde_json::Value) -> Result<(), ConfigError> {
        let parsed: PinyinConverterSettings = serde_json::from_value(settings).unwrap_or_default();
        *self.inner.write() = parsed;
        Ok(())
    }
}

#[async_trait]
impl KeywordOptimizer for PinyinConverter {
    async fn optimize(&self, keyword: &str) -> Vec<String> {
        vec![convert_to_pinyin(keyword)]
    }

    fn input_source(&self) -> KeywordInputSource {
        let settings = self.inner.read();
        resolve_input_source(&settings.input_source, &settings.producer_id)
    }

    fn get_priority(&self) -> u32 {
        self.inner.read().priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_convert_chinese_only() {
        let converter = PinyinConverter::new();
        let result = converter.optimize("微信").await;
        assert_eq!(result, vec!["wei xin"]);
    }

    #[tokio::test]
    async fn test_convert_mixed() {
        let converter = PinyinConverter::new();
        let result = converter.optimize("微信WeChat").await;
        assert_eq!(result, vec!["wei xin WeChat"]);
    }

    #[tokio::test]
    async fn test_convert_ascii_only() {
        let converter = PinyinConverter::new();
        let result = converter.optimize("chrome").await;
        assert_eq!(result, vec!["chrome"]);
    }

    #[tokio::test]
    async fn settings_round_trip_uses_shared_static_table_without_losing_conversion() {
        let converter = PinyinConverter::new();
        converter
            .apply_settings(serde_json::json!({
                "priority": 40,
                "input_source": SOURCE_REFINED,
                "producer_id": ""
            }))
            .await
            .expect("apply settings");
        let got = converter.get_settings();
        assert_eq!(got["priority"], 40);
        assert_eq!(got["input_source"], SOURCE_REFINED);
        assert_eq!(converter.optimize("微信").await, vec!["wei xin"]);
    }
}

use crate::plugin_framework::builtin_registry::KeywordOptimizerEntry;
use std::sync::Arc;

pub(crate) fn build_pinyin_converter() -> (Arc<dyn Configurable>, Arc<dyn KeywordOptimizer>) {
    let opt: Arc<dyn KeywordOptimizer> = Arc::new(PinyinConverter::new());
    let configurable: Arc<dyn Configurable> = opt.clone();
    (configurable, opt)
}

::inventory::submit! {
    KeywordOptimizerEntry {
        component_id: "pinyin-converter",
        priority: 50,
        factory: build_pinyin_converter,
    }
}
