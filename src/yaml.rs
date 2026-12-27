//! Hydra YAML: detecting a Hydra config, parsing it into objects and
//! parameters, and finding what the cursor is on.

mod comments;
mod completion;
mod defaults;
mod detect;
pub(crate) mod document;
mod interpolation;
mod keywords;
mod load;
mod lookup;
mod model;
mod package;
mod parse;
mod position;
mod scalar;
mod tree;

pub(crate) use comments::inline_suppressions;
pub use completion::{CompletionContext, completion_context_from_text};
pub(crate) use defaults::defaults_list;
pub use defaults::{
    ConfigDefault, DEFAULTS_KEY, DefaultKind, DefaultOptions, DefaultsEntry, DefaultsList,
    GroupDefault, RangedText, normalize_config_path,
};
pub use detect::{is_hydra_text, is_yaml_path};
pub use interpolation::{InterpolationKind, InterpolationPath, interpolations};
pub(crate) use interpolation::{is_interpolation, is_key_character, whole_interpolation};
pub use keywords::{
    ARGS_KEY, CONVERT_KEY, ConvertMode, InstantiateDefaults, InstantiateFlag, KeywordValue,
    RECURSIVE_KEY, TARGET_KEY,
};
pub(crate) use keywords::{HYDRA_KEYWORDS, InstantiateOptions, PARTIAL_KEY};
pub(crate) use lookup::EntryArgument;
pub use lookup::ResolvedParameterContext;
pub use model::{
    ArgKind, ConfigValue, ContextDirectives, HydraObject, HydraParameter, InstantiateDirectives,
    Parameter, ParsedContent, PositionedValue, RunDirective, YamlParseError, YamlValue,
};
pub(crate) use model::{InlineArgsText, MissingValue};
pub use package::{PackageHeader, PackageSegment};
pub use parse::parse;
pub(crate) use position::{line_range, target_segments, utf16_col_to_byte_offset, utf16_len};
pub use scalar::{ConfigScalar, MISSING, Scalar};
pub use tree::{ConfigEntry, ConfigNode, NodeKind};

/// Helpers shared by the yaml tests.
#[cfg(test)]
mod test_support {
    use tower_lsp::lsp_types::Position;

    use crate::yaml::lookup::ResolvedParameterContext;
    use crate::yaml::model::ParsedContent;

    pub(crate) fn positional(
        index: u32,
        num_args: u32,
        keyword_keys: &[&str],
    ) -> ResolvedParameterContext {
        ResolvedParameterContext::Positional {
            index,
            num_args,
            keyword_keys: keyword_keys.iter().map(|k| k.to_string()).collect(),
        }
    }

    /// The target and parameter context under the cursor.
    pub(crate) fn target_and_parameter(
        parsed: &ParsedContent,
        position: Position,
    ) -> Option<(String, ResolvedParameterContext)> {
        parsed
            .parameter_at(position)
            .map(|(object, context)| (object.target.value.clone(), context))
    }
}
