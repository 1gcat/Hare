//! 搜索主窗口：状态、异步路由与渲染。

mod drag;
mod exclude;
mod input;
mod metrics;
mod model;
mod render;
mod session;
mod translator;
mod view;

pub use metrics::Metrics;
pub use model::Mode;
pub(crate) use model::{FILE_SEARCH_SVG, decode_icon};
pub use view::SearchView;
