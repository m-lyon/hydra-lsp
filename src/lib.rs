//! A language server for Hydra YAML configs.

mod backend;
mod database;
mod ide;
mod python;
mod rules;
mod yaml;

pub use backend::{HydraLspBackend, HydrustCapabilities, NegotiatedFeatures, serve};
pub use database::HydraDatabase;
pub use ide::diagnostics::validate_document;
pub use ide::semantic_tokens::SemanticTokenType;
pub use python::call_check::{DocumentCallChecks, call_checks};
pub use python::definition::{DefinitionResult, TargetString, resolved_definition};
pub use python::environment::PythonConfig;
pub use python::format::render_params;
pub use python::model::ResolvedDefinition;
pub use python::model::{
    ClassInfo, DefaultStyle, DefinitionInfo, FunctionSignature, MethodInfo, ParameterInfo,
    ParameterKind, ResolveError,
};
pub use rules::{DiagnosticRule, RuleLevel, RuleSeverities};
pub use yaml::document::{DocumentInput, parsed_yaml};
pub use yaml::{
    CompletionContext, ConvertMode, HydraObject, InstantiateDefaults, InstantiateFlag,
    is_hydra_text, parse as parse_yaml,
};
