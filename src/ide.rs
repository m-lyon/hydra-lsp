//! What each LSP request answers, computed from the database and the parsed
//! YAML. Nothing here reads server state; `backend` gates, schedules and
//! reports each request.

mod argument_parameter;
pub(crate) mod call_check;
pub(crate) mod completion;
pub(crate) mod composed_calls;
pub(crate) mod composed_config;
pub(crate) mod composed_objects;
pub(crate) mod diagnostics;
pub(crate) mod file_rename;
pub(crate) mod goto_definition;
pub(crate) mod hover;
mod hydra_names;
pub(crate) mod interpolations;
pub(crate) mod launches;
pub(crate) mod occurrences;
pub(crate) mod overloads;
pub(crate) mod quick_fixes;
pub(crate) mod references;
pub(crate) mod rename;
mod replaced;
pub(crate) mod semantic_tokens;
pub(crate) mod signature_help;
pub(crate) mod target_definition;
mod value_type;
