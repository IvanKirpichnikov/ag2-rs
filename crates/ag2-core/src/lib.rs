//! Typed model, execution and persistence contracts for AG2.
#![forbid(unsafe_code)]
pub mod builtin;
mod compact;
pub use compact::*;
mod assembly;
mod sizing;
pub use assembly::*;
mod context;
pub use context::*;
mod event;
mod observation;
mod plugin;
pub use observation::*;
pub use plugin::*;
mod human;
pub use human::*;
mod files;
pub use files::*;
mod input;
mod model;
mod replay;
mod response;
pub use response::*;
mod spec;
pub use spec::*;
mod storage;
mod usage;
pub use event::*;
pub use froodi;
pub use input::*;
pub use model::*;
pub use replay::*;
pub use storage::*;
pub use tower;
pub use usage::*;

mod task;
pub use task::*;
mod tool;
pub use tool::*;
pub fn schema<T: schemars::JsonSchema>() -> serde_json::Value {
    schemars::schema_for!(T).to_value()
}
mod budget;
mod scope;
pub use budget::*;
use scope::*;
mod background;
pub use background::BackgroundTask;
mod agent;
pub use agent::*;
mod execution;
