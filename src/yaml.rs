//! Hydra YAML: detecting a Hydra config, parsing it into objects and
//! parameters, and finding what the cursor is on.

mod comment_place;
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

pub(crate) use comment_place::{CommentPlace, RunText};
pub(crate) use comments::inline_suppressions;
pub use completion::{CompletedText, CompletionPlace, DefaultPlace, LineEdit};
pub use defaults::{
    DefaultKind, DefaultOptions, DefaultsEntry, DefaultsList, GroupDefault, RangedText,
    normalize_config_path,
};
pub(crate) use defaults::{defaults_list, resolve_config_path};
pub use detect::{is_hydra_text, is_yaml_path};
pub use interpolation::{InterpolationKind, InterpolationPath, interpolations};
pub(crate) use interpolation::{is_interpolation, is_key_character, whole_interpolation};
pub use keywords::{
    ARGS_KEY, CONVERT_KEY, ConvertMode, DEFAULTS_KEY, InstantiateDefaults, InstantiateFlag,
    KeywordValue, RECURSIVE_KEY, TARGET_KEY,
};
pub(crate) use keywords::{
    GLOBAL_PACKAGE, GROUP_PACKAGE, HERE_PACKAGE, HYDRA_KEY, HYDRA_KEYWORDS, InstantiateOptions,
    NAME_PACKAGE, PARTIAL_KEY, SELF_ENTRY, is_hydra_name,
};
pub(crate) use load::MAX_DEPTH;
pub use lookup::ResolvedParameterContext;
pub(crate) use lookup::{ArgumentAtCursor, EntryArgument};
pub use model::{
    ArgKind, ConfigValue, ContextDirectives, HydraObject, HydraParameter, InstantiateDirectives,
    Parameter, ParsedContent, PositionedValue, YamlParseError, YamlValue,
};
pub(crate) use model::{InlineArgsText, MissingValue, RunDirective};
pub(crate) use package::PACKAGE_DIRECTIVE;
pub use package::PackageHeader;
pub use parse::parse;
pub(crate) use position::{
    contains, line_range, target_segments, utf16_col_to_byte_offset, utf16_len,
};
pub use scalar::{ConfigScalar, MISSING, Scalar};
pub use tree::{ConfigEntry, ConfigNode, NodeKind};

/// Helpers for the tests that use YAML.
#[cfg(test)]
pub(crate) mod test_support {
    use tower_lsp::lsp_types::{Position, Range};

    use crate::yaml::lookup::ResolvedParameterContext;
    use crate::yaml::model::ParsedContent;

    pub(crate) fn range(line: u32, start: u32, end: u32) -> Range {
        Range::new(Position::new(line, start), Position::new(line, end))
    }

    pub(crate) fn keyword(key: &str) -> ResolvedParameterContext {
        ResolvedParameterContext::Keyword(key.to_string())
    }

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
