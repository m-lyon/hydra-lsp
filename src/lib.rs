//! A language server for Hydra YAML configs.

mod backend;
mod compose;
mod database;
mod ide;
mod python;
mod rules;
mod yaml;

pub use backend::{HydraLspBackend, HydrustCapabilities, NegotiatedFeatures, serve};
pub use compose::{
    ConfigDocument, ConfigFile, ConfigLocation, ConfigSearchPath, NoOpenDocuments, OpenDocuments,
    Resolution, ResolvedDefault, ResolvedSearchPath, SearchPathRoot, hydra_searchpath,
    resolve_default,
};
pub use database::HydraDatabase;
pub use ide::diagnostics::{UnresolvedDefault, unresolved_defaults, validate_document};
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
pub use yaml::document::{DocumentInput, ParsedYaml, parsed_yaml, parsed_yaml_file};
pub use yaml::{
    CompletionContext, ConfigDefault, ConfigEntry, ConfigNode, ConvertMode, DEFAULTS_KEY,
    DefaultKind, DefaultOptions, DefaultsEntry, DefaultsList, GroupDefault, HydraObject,
    InstantiateDefaults, InstantiateFlag, NodeKind, PackageHeader, PackageSegment, ParsedContent,
    RangedText, Scalar, is_hydra_text, normalize_config_path, package_segments,
    parse as parse_yaml,
};
