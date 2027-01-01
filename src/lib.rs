//! A language server for Hydra YAML configs.

mod backend;
mod compose;
mod config;
mod context;
mod database;
mod ide;
mod launch;
mod python;
mod rules;
mod structured_config;
mod yaml;

pub use crate::config::{NoOpenDocuments, SearchPathRoot};
pub use crate::context::{
    FileContext, FileContexts, Launch, ProjectFile, WildcardOptions, is_launch_flag,
    is_override_argument, load_project_file, long_flag,
};
pub use backend::{HydraLspBackend, HydrustCapabilities, NegotiatedFeatures, lsp_service, serve};
pub use database::HydraDatabase;
pub use ide::diagnostics::{
    DocumentContexts, DocumentLaunches, LaunchCheck, LaunchDiagnostic, Place, check_launch,
    label_disagreements, sort_and_deduplicate, validate_document_in_contexts, yaml_syntax_error,
};
pub use ide::launches::document_file_contexts;
pub use ide::semantic_tokens::SemanticTokenType;
pub use python::definition::{TargetString, resolved_definition};
pub use python::environment::PythonConfig;
pub use python::format::format_params_brief;
pub use python::model::{DefinitionInfo, ResolveError, ResolvedDefinition};
pub use rules::{DiagnosticRule, RuleLevel, RuleSeverities};
pub use yaml::document::{Document, parsed_yaml};
pub use yaml::{
    CompletionPlace, ConvertMode, HydraObject, InstantiateDefaults, KeywordValue, is_hydra_text,
    is_yaml_path, parse as parse_yaml,
};
