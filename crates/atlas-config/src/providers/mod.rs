//! 内置配置格式 Provider 与自定义 Provider 接口。

pub mod json;
pub mod properties;
pub mod toml;
pub mod yaml;

pub use crate::provider::CustomProvider;
