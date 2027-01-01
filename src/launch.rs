//! The Python code that starts launches, and the configs that it stores in `ConfigStore`.

mod calls;
mod entry;
mod execution;
mod installed;
mod main_decorator;
mod python_files;
mod python_names;
mod scope;
mod search;
mod steps;
mod store;
mod store_object;

pub use calls::PythonCall;
pub(crate) use calls::{Problem, PythonLaunch, launch_texts, workspace_launches};
pub(crate) use entry::{EntryError, NamedCode, compose_functions, main_functions, workspace_mains};
pub(crate) use execution::launch_store;
pub(crate) use main_decorator::main_config_class;
pub(crate) use python_files::{python_files as workspace_python_files, stub_files, yaml_files};
pub(crate) use scope::is_within;
pub(crate) use search::search_python_files;
pub(crate) use steps::{StoreTexts, store_texts};
pub(crate) use store::{ConfigStore, StoreCall, Stored, StoredConfig};
