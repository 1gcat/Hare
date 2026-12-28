mod plugin;
mod provider;
mod providers;
mod query_parser;

pub use plugin::{TRANSLATOR_PLUGIN_ID, TranslatorPlugin};
pub use provider::{LanguageSupport, TranslateRequest, TranslationProvider, TranslationResult};
pub use query_parser::{LangCatalog, LanguageCode, ParseError, ParsedQuery, parse_search_term};
