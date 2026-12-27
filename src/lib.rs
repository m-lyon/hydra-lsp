//! A language server for Hydra YAML configs.

mod backend;
mod compose;
mod config;
mod context;
mod database;
mod ide;
mod launch_code;
mod python;
mod python_location;
mod rules;
mod yaml;

pub use crate::compose::{
    Cause, ComposeError, ComposeErrorKind, ComposedConfig, ComposedTarget, Composition, ConfigFile,
    ConfigLocation, Inclusion, NotComposed, OverrideFix, Resolution, ResolvedDefault,
    ResolvedSearchPath, Unknown, UnknownKind, compose,
};
pub use crate::config::{
    ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, ConfigDocument, ConfigId,
    ConfigSearchPath, Context, NoOpenDocuments, OpenDocuments, OpenSet, Override, OverrideError,
    OverrideKind, SearchPathRoot, Source,
};
pub use crate::context::{
    ContextBlock, ContextOrigin, DirectiveError, FileContext, FileContexts, FileStatus, Launch,
    LaunchError, ProjectFile, Reach, WildcardOptions, is_override_argument, load_project_file,
    long_flag, reach,
};
pub use crate::launch_code::{HydraMain, HydraMainError, PythonCall};
pub use backend::{HydraLspBackend, HydrustCapabilities, NegotiatedFeatures, serve};
pub use database::HydraDatabase;
pub use ide::diagnostics::{
    DocumentContexts, DocumentLaunches, LaunchCheck, LaunchDiagnostic, Place, UnresolvedDefault,
    check_launch, label_disagreements, sort_and_deduplicate, validate_document,
    validate_document_in_contexts,
};
pub use ide::launches::document_file_contexts;
pub use ide::semantic_tokens::SemanticTokenType;
pub use python::call_check::DocumentCallChecks;
pub use python::definition::{DefinitionResult, TargetString, resolved_definition};
pub use python::environment::PythonConfig;
pub use python::format::format_params_brief;
pub use python::model::{
    ClassInfo, DefaultStyle, DefinitionInfo, FunctionSignature, MethodInfo, ParameterInfo,
    ParameterKind, ResolveError, ResolvedDefinition,
};
pub use rules::{DiagnosticRule, RuleLevel, RuleSeverities};
pub use yaml::document::{Document, ParsedYaml, parsed_yaml};
pub use yaml::{
    CompletionContext, ConfigDefault, ConfigEntry, ConfigNode, ContextDirectives, ConvertMode,
    DefaultKind, DefaultOptions, DefaultsEntry, DefaultsList, GroupDefault, HydraObject,
    InstantiateDefaults, InstantiateFlag, NodeKind, PackageHeader, PackageSegment, ParsedContent,
    RangedText, RunDirective, Scalar, is_hydra_text, is_yaml_path, parse as parse_yaml,
};
