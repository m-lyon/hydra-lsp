//! The data of a launch: its search path, its overrides, and the config tree.

mod context;
mod glob;
mod interpolation;
mod overrides;
mod path;
mod resolver;
pub(crate) mod schema;
mod search_path;
mod source;
mod tree;
mod value;
mod version_base;

pub use context::Context;
pub(crate) use context::{EntryCode, EntryPoint};
pub(crate) use glob::{
    has_wildcard, matches_absolute, matches_component, matches_path, matching_ancestors, normalize,
    relative_from, slashed,
};
pub(crate) use interpolation::Interpolation;
pub use overrides::{Override, OverrideError, OverrideKind};
pub(crate) use overrides::{expand_sweeps, is_group_key, is_hydra_key, option_list, unquote};
pub(crate) use path::{parent_group, path_key, same_path};
pub(crate) use resolver::{BUILT_IN_RESOLVERS, ResolverType, key_argument, resolver_type};
pub(crate) use schema::{
    Assignment, EnumClass, Mismatch, StructuredClass, TypeHint, ValueType, described, string,
};
pub use search_path::{ConfigSearchPath, SearchPathRoot};
pub(crate) use search_path::{search_path_root, searchpath_override};
pub use source::{ConfigDocument, NoOpenDocuments, OpenDocuments, OpenSet};
pub(crate) use source::{EditedOpen, EditorOpen, add_editor_document, create_editor_documents};
pub use tree::{ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, ConfigId, Source};
pub(crate) use tree::{config_node, select, select_mut};
pub(crate) use value::{
    as_override_value, equal_in_python, parse_value, split_top_level, sweep_function,
};
pub(crate) use version_base::{
    CONFIG_EXTENSION, VersionBase, YML_EXTENSION, config_name, strip_extension,
};
