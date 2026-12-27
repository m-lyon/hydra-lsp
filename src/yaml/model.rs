//! What a parsed Hydra document holds: its objects, their parameters and values.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use saphyr::{MarkedYamlOwned, YamlDataOwned};
use tower_lsp::lsp_types::{Position, Range};

use super::defaults::DefaultsList;
use super::interpolation::ConfigInterpolation;
use super::keywords::{
    ARGS_KEY, ConvertMode, InstantiateDefaults, InstantiateFlag, InstantiateOptions, Setting,
    TARGET_KEY,
};
use super::load::scalar_of;
use super::package::PackageHeader;
use super::position::{EntrySpan, target_segments, utf16_len};
use super::scalar::{MISSING, Scalar};
use super::tree::ConfigNode;
use crate::python::location::ClassRef;
use crate::rules::DiagnosticRule;

/// A YAML value paired with its source position, used for sequence elements.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionedValue {
    pub value: YamlValue,
    pub line: u32,
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum YamlValue {
    Null,
    Bool(bool),
    Integer(i64),
    Float(f64),
    String(String),
    Sequence(Vec<PositionedValue>),
    Mapping,
}

/// Error type for YAML parsing
#[derive(Debug)]
pub enum YamlParseError {
    ScanError(saphyr::ScanError),
    MiscError(String),
}

impl fmt::Display for YamlParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            YamlParseError::ScanError(e) => write!(f, "{}", e),
            YamlParseError::MiscError(msg) => write!(f, "{}", msg),
        }
    }
}

impl Error for YamlParseError {}

impl From<saphyr::ScanError> for YamlParseError {
    fn from(err: saphyr::ScanError) -> Self {
        YamlParseError::ScanError(err)
    }
}

/// How a [`Parameter`] is passed to its target: under its own key in the
/// mapping, or as an entry of `_args_`.
///
/// Not to be confused with [`crate::python::model::ParameterKind`], which
/// describes how a Python parameter accepts arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgKind {
    Keyword { key: String, key_start: u32 },
    Positional,
}

/// Represents a parameter in a YAML configuration with position information.
/// Can be either a keyword argument (with a key) or a positional argument (from `_args_`).
#[derive(Debug, Clone)]
pub struct Parameter {
    pub kind: ArgKind,
    pub value: YamlValue,
    pub config: ConfigValue,
    pub line: u32,
    pub value_range: Range,
    pub suppressed_rules: HashSet<DiagnosticRule>,
    pub missing_values: Vec<MissingValue>,
}

/// An OmegaConf MISSING value (`???`) in a [`Parameter`]'s value.
#[derive(Debug, Clone, PartialEq)]
pub struct MissingValue {
    /// Where it sits in the value, such as `[1]` or `.k`. Empty for the value itself.
    pub path: String,
    /// The interpolation that leads to it, and the key of the `???` in the composed config. `None`
    /// for a `???` in the value itself.
    pub named_by: Option<(String, String)>,
    pub range: Range,
    pub suppressed: bool,
}

impl Parameter {
    /// The key of a keyword argument, or `None` for a positional one.
    pub fn key(&self) -> Option<&str> {
        match &self.kind {
            ArgKind::Keyword { key, .. } => Some(key),
            ArgKind::Positional => None,
        }
    }

    /// Whether this is a positional argument from `_args_`.
    pub fn is_positional(&self) -> bool {
        self.kind == ArgKind::Positional
    }

    /// The value as it is written, if it is an untagged scalar.
    pub fn scalar(&self) -> Option<&Scalar> {
        match &self.config {
            ConfigValue::Scalar(scalar) => Some(scalar),
            _ => None,
        }
    }

    /// Whether the value is OmegaConf's MISSING marker.
    pub fn is_missing(&self) -> bool {
        self.scalar().is_some_and(Scalar::is_missing)
    }

    /// When the value is a `_target_` mapping, the index of its node in
    /// `ParsedContent::hydra_objects`.
    pub fn child(&self) -> Option<usize> {
        match self.config {
            ConfigValue::Mapping { node, .. } => node,
            _ => None,
        }
    }
}

/// A value as it is written in the yaml config.
///
/// Mapping values with a `_target_` key are linked to their `HydraObject` by index.
///
/// Collections are shared, because a nested `_target_` mapping is part of the value of every
/// object around it.
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigValue {
    Scalar(Scalar),
    Sequence(Arc<[ConfigValue]>),
    Mapping {
        /// The entries with a string key. hydrust does not type other keys.
        entries: Arc<[(String, ConfigValue)]>,
        /// For a mapping with a string `_target_`, the index of its node in
        /// `ParsedContent::hydra_objects`.
        node: Option<usize>,
        /// The dataclass of a structured config.
        dataclass: Option<Arc<ClassRef>>,
    },
    /// A tagged value, or one saphyr could not read.
    Other,
}

impl ConfigValue {
    /// Whether this is a mapping with a `_target_` key.
    pub fn has_target(&self) -> bool {
        match self {
            ConfigValue::Mapping { entries, .. } => {
                entries.iter().any(|(key, _)| key == TARGET_KEY)
            }
            _ => false,
        }
    }

    /// `node` as it is written, with no `_target_` node linked.
    pub(super) fn of(node: &MarkedYamlOwned, scalars: &HashMap<usize, Scalar>) -> Self {
        match &node.data {
            YamlDataOwned::Value(_) => scalar_of(node, scalars).map_or(Self::Other, Self::Scalar),
            YamlDataOwned::Sequence(items) => {
                Self::Sequence(items.iter().map(|item| Self::of(item, scalars)).collect())
            }
            YamlDataOwned::Mapping(map) => Self::Mapping {
                entries: map
                    .iter()
                    .filter_map(|(key, value)| {
                        Some((key.data.as_str()?.to_string(), Self::of(value, scalars)))
                    })
                    .collect(),
                node: None,
                dataclass: None,
            },
            _ => Self::Other,
        }
    }
}

/// A Hydra keyword parameter with its parsed value and position information.
#[derive(Debug, Clone, PartialEq)]
pub struct HydraParameter<T> {
    pub value: T,
    pub line: u32,
    pub invalid: bool,
    pub key_start: u32,
    pub value_start: u32,
    pub value_end: u32,
}

impl<T> HydraParameter<T> {
    pub(super) fn new(value: T, invalid: bool, span: EntrySpan) -> Self {
        HydraParameter {
            value,
            line: span.line,
            invalid,
            key_start: span.key_start,
            value_start: span.value_start,
            value_end: span.value_end,
        }
    }

    /// The same keyword with its value dropped, for code that only needs its
    /// position and validity.
    pub fn without_value(&self) -> HydraParameter<()> {
        HydraParameter {
            value: (),
            line: self.line,
            invalid: self.invalid,
            key_start: self.key_start,
            value_start: self.value_start,
            value_end: self.value_end,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HydraObject {
    /// The `_target_` keyword
    pub target: HydraParameter<String>,
    /// Parameters for the target (keyword arguments + positional from `_args_`)
    pub parameters: Vec<Parameter>,
    /// Diagnostic rules suppressed by an inline comment on the `_target_` line.
    pub suppressed_rules: HashSet<DiagnosticRule>,
    /// The `_partial_` keyword (if present)
    pub partial: Option<HydraParameter<bool>>,
    /// Whether `_partial_` is an interpolation, so its value is not known.
    pub partial_unknown: bool,
    /// The `_recursive_` keyword (if present)
    pub recursive: Option<HydraParameter<bool>>,
    /// The `_convert_` keyword (if present)
    pub convert: Option<HydraParameter<ConvertMode>>,
    /// The `_args_` keyword (if present).
    /// The value is `Some(InlineArgsText)` for inline flow sequences,
    /// `None` for block sequences or invalid values.
    pub args: Option<HydraParameter<Option<InlineArgsText>>>,
    /// Whether `_args_` is an interpolation, so its positional arguments are not known.
    pub args_unknown: bool,
    /// The `_convert_` and `_recursive_` Hydra applies to this node's arguments
    pub instantiate_options: InstantiateOptions,
}

impl HydraObject {
    /// Get the end position (UTF-16 column) of the target value
    pub fn target_value_end(&self) -> u32 {
        self.target.value_start + utf16_len(&self.target.value)
    }

    /// The range of the target value.
    pub(crate) fn target_range(&self) -> Range {
        Range::new(
            Position::new(self.target.line, self.target.value_start),
            Position::new(self.target.line, self.target_value_end()),
        )
    }

    /// The dotted prefix of the target value ending at the segment under the
    /// UTF-16 column `character`: `package.module` for a cursor on `module` in
    /// `package.module.Class`. A cursor right before a '.' belongs to the
    /// segment on its left. `None` on the last segment, which is the whole
    /// target, or outside the value.
    pub fn target_prefix_at(&self, character: u32) -> Option<&str> {
        let value = &self.target.value;
        let offset = character.checked_sub(self.target.value_start)?;
        let segment = target_segments(value).find(|seg| offset <= seg.start + seg.len)?;
        (segment.byte_end < value.len()).then(|| &value[..segment.byte_end])
    }

    /// Whether the `_target_` is OmegaConf's MISSING marker, which an override must replace.
    pub fn has_missing_target(&self) -> bool {
        self.target.value == MISSING
    }

    /// Whether the `_target_` has an interpolation, which hydrust does not resolve.
    pub(crate) fn has_interpolated_target(&self) -> bool {
        self.target.value.contains("${")
    }

    /// Whether `rule` is off.
    pub(crate) fn rule_suppressed(
        &self,
        rule: DiagnosticRule,
        suppressions: &HashSet<DiagnosticRule>,
    ) -> bool {
        suppressions.contains(&rule) || self.suppressed_rules.contains(&rule)
    }

    /// The `_convert_` of this node, or `None` if it is not known.
    pub fn convert_mode(&self, defaults: InstantiateDefaults) -> Option<ConvertMode> {
        self.instantiate_options
            .convert
            .map_or(Some(defaults.convert), Setting::known)
    }

    /// The `_recursive_` of this node, or `None` if it is not known.
    pub fn is_recursive(&self, defaults: InstantiateDefaults) -> Option<bool> {
        self.instantiate_options
            .recursive
            .map_or(Some(defaults.recursive), Setting::known)
    }

    /// Check if this HydraObject is marked as partial
    pub fn is_partial(&self) -> bool {
        self.partial.as_ref().is_some_and(|p| !p.invalid && p.value)
    }

    pub(crate) fn may_be_partial(&self) -> bool {
        self.partial_unknown || self.is_partial()
    }

    /// The optional Hydra keywords (`_partial_`, `_recursive_`, `_convert_`,
    /// `_args_`) with their key names, each `Some` when present on this node.
    /// Their values are dropped so the four share one type.
    pub fn keywords(&self) -> [(&'static str, Option<HydraParameter<()>>); 4] {
        let [partial, recursive, convert] =
            InstantiateFlag::ALL.map(|flag| (flag.key(), self.instantiate_flag(flag)));
        [
            partial,
            recursive,
            convert,
            (
                ARGS_KEY,
                self.args.as_ref().map(HydraParameter::without_value),
            ),
        ]
    }

    /// The given instantiate flag when present on this node, with its value dropped.
    pub fn instantiate_flag(&self, flag: InstantiateFlag) -> Option<HydraParameter<()>> {
        match flag {
            InstantiateFlag::Partial => self.partial.as_ref().map(HydraParameter::without_value),
            InstantiateFlag::Recursive => {
                self.recursive.as_ref().map(HydraParameter::without_value)
            }
            InstantiateFlag::Convert => self.convert.as_ref().map(HydraParameter::without_value),
        }
    }
}

/// The file-wide `# hydrust: convert[...]` and `# hydrust: recursive[...]` directives in the
/// header comments. The key range of each is the directive's name, the value range the text
/// between its brackets.
#[derive(Debug, Clone, Default)]
pub struct InstantiateDirectives {
    pub convert: Option<HydraParameter<ConvertMode>>,
    pub recursive: Option<HydraParameter<bool>>,
}

impl InstantiateDirectives {
    pub const CONVERT: &str = "convert";
    pub const RECURSIVE: &str = "recursive";

    /// The options the valid directives set.
    pub(crate) fn options(&self) -> InstantiateOptions {
        InstantiateOptions {
            convert: self
                .convert
                .as_ref()
                .filter(|hp| !hp.invalid)
                .map(|hp| Setting::Known(hp.value)),
            recursive: self
                .recursive
                .as_ref()
                .filter(|hp| !hp.invalid)
                .map(|hp| Setting::Known(hp.value)),
        }
    }
}

#[derive(Clone, Default)]
pub struct ParsedContent {
    /// All hydra objects found in the document, in the order they appear
    pub hydra_objects: Vec<HydraObject>,
    /// The targets and parameters that start on each line, sorted by `start`.
    /// A flow mapping can put several on one line.
    pub(crate) line_entries: HashMap<u32, Vec<LineEntry>>,
    /// File-wide diagnostic suppressions from header comments
    pub file_suppressions: HashSet<DiagnosticRule>,
    /// File-wide `_convert_` and `_recursive_` directives from header comments
    pub instantiate_directives: InstantiateDirectives,
    pub context_directives: ContextDirectives,
    /// The whole document as a tree. `None` for an empty document.
    pub tree: Option<ConfigNode>,
    /// The top-level `defaults` list
    pub defaults: Option<DefaultsList>,
    /// The `# @package` header
    pub package: Option<PackageHeader>,
    /// The interpolations in the values, in order. The `defaults` list is left out.
    pub interpolations: Vec<ConfigInterpolation>,
}

/// The header directives that say how a file takes part in launches
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextDirectives {
    /// The `# hydrust: run[...]` directives, in order
    pub runs: Vec<RunDirective>,
    /// The range of the first `# hydrust: fragment` directive
    pub fragment: Option<Range>,
}

/// One `# hydrust: run[...]` header directive
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunDirective {
    /// The text in the brackets: the launch, with no program name.
    pub text: String,
    /// The range of the directive, from `run` to the closing bracket.
    pub range: Range,
}

/// Pre-extracted text from an inline `_args_: [...]` flow sequence.
/// Captured during parsing so that signature-help resolution can count
/// commas without re-reading source content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineArgsText {
    pub bracket_col: u32,
    pub text_after_bracket: String,
}

/// A target or parameter of a Hydra object, by where it starts on its line.
#[derive(Debug, Clone)]
pub(crate) struct LineEntry {
    /// The index of its object in `ParsedContent::hydra_objects`.
    pub(crate) object_index: usize,
    /// The UTF-16 column of its key, or of its value for a positional argument.
    pub(crate) start: u32,
    pub(crate) kind: EntryKind,
}

#[derive(Debug, Clone)]
pub(crate) enum EntryKind {
    Target,
    /// A keyword argument with the given key name.
    Keyword(String),
    /// A positional argument at the given index within `_args_`, on a line of
    /// its own.
    Positional(u32),
    InstantiateFlag(InstantiateFlag),
    /// An inline `_args_` sequence (e.g. `_args_: [a, b, c]`). The cursor
    /// column is resolved to a positional index by counting commas.
    InlineArgs(InlineArgsText),
}
