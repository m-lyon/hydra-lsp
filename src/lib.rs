//! A language server for Hydra YAML configs.

mod backend;
mod compose;
mod context;
mod database;
mod ide;
mod python;
mod rules;
mod yaml;

pub use backend::{HydraLspBackend, HydrustCapabilities, NegotiatedFeatures, serve};
pub use compose::{
    Cause, ComposeError, ComposeErrorKind, ComposedConfig, ComposedEntry, ComposedKind,
    ComposedMapping, ComposedNode, ComposedTarget, Composition, ConfigDocument, ConfigFile,
    ConfigId, ConfigLocation, ConfigSearchPath, Inclusion, NoOpenDocuments, NotComposed,
    OpenDocuments, OpenSet, OverrideFix, Resolution, ResolvedDefault, ResolvedSearchPath,
    SearchPathRoot, Source, Unknown, UnknownKind, compose,
};
pub use context::{
    Context, ContextBlock, ContextOrigin, DirectiveError, FileContexts, FileStatus, HydraMain,
    HydraMainError, Launch, LaunchError, Override, OverrideError, OverrideKind, ProjectFile,
    PythonCall, Reach, WildcardOptions, is_override_argument, load_project_file, long_flag, reach,
};
pub use database::HydraDatabase;
pub use ide::diagnostics::{
    DocumentContexts, DocumentLaunches, LaunchCheck, LaunchDiagnostic, Place, UnresolvedDefault,
    check_launch, document_file_contexts, label_disagreements, sort_and_deduplicate,
    validate_document, validate_document_in_contexts,
};
pub use ide::semantic_tokens::SemanticTokenType;
pub use python::call_check::DocumentCallChecks;
pub use python::definition::{DefinitionResult, TargetString, resolved_definition};
pub use python::environment::PythonConfig;
pub use python::format::format_params_brief;
pub use python::model::ResolvedDefinition;
pub use python::model::{
    ClassInfo, DefaultStyle, DefinitionInfo, FunctionSignature, MethodInfo, ParameterInfo,
    ParameterKind, ResolveError,
};
pub use rules::{DiagnosticRule, RuleLevel, RuleSeverities};
pub use yaml::document::{Document, ParsedYaml, parsed_yaml};
pub use yaml::{
    CompletionContext, ConfigDefault, ConfigEntry, ConfigNode, ContextDirectives, ConvertMode,
    DefaultKind, DefaultOptions, DefaultsEntry, DefaultsList, GroupDefault, HydraObject,
    InstantiateDefaults, InstantiateFlag, NodeKind, PackageHeader, PackageSegment, ParsedContent,
    RangedText, RunDirective, Scalar, is_hydra_text, is_yaml_path, parse as parse_yaml,
};
