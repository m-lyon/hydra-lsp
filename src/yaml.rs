use hashlink::LinkedHashMap;
use saphyr::{MarkedYamlOwned, YamlDataOwned, YamlLoader};
use saphyr_parser::{Event, Marker, Parser, Span, SpannedEventReceiver};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use tower_lsp::lsp_types::{Position, Range};

use crate::python::model::{TargetShape, TargetSymbolKind};
use crate::rules::DiagnosticRule;

mod comments;
mod scalar;

pub use comments::InstantiateDirectives;
use comments::{HeaderDirectives, header_directives, inline_suppressions};
pub use scalar::{ConfigScalar, Scalar};

/// Represents a semantic token in the document (internal representation)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydraSemanticToken {
    pub line: u32,
    pub start_char: u32,
    pub length: u32,
    pub token_type: SemanticTokenType,
}

/// Token types for semantic highlighting
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticTokenType {
    Namespace, // Module path parts (e.g., "myproject" in "myproject.models")
    Class,     // Class name in _target_
    Function,  // Function name in _target_
    Parameter, // Parameter key names
    Property,  // YAML property keys
    String,    // String values
    Number,    // Numeric values
    Method,    // Method name in _target_
}

/// Declares the semantic-token legend once and derives from it a legend.
macro_rules! semantic_token_legend {
    ($($index:literal => $lsp:ident $(=> $variant:ident)?),* $(,)?) => {
        /// The semantic-token legend, in the order clients index it by.
        pub const SEMANTIC_TOKEN_LEGEND: &[tower_lsp::lsp_types::SemanticTokenType] =
            &[$(tower_lsp::lsp_types::SemanticTokenType::$lsp),*];

        const _: () = {
            let indexes: &[u32] = &[$($index),*];
            let mut i = 0;
            while i < indexes.len() {
                assert!(indexes[i] as usize == i, "legend indexes must run 0, 1, 2… in order");
                i += 1;
            }
        };

        impl SemanticTokenType {
            /// Convert to LSP token type index (its position in the legend)
            pub fn to_index(self) -> u32 {
                match self {
                    $($(SemanticTokenType::$variant => $index,)?)*
                }
            }

            /// Convert from LSP token type index to SemanticTokenType
            pub fn from_index(index: u32) -> Option<Self> {
                match index {
                    $($($index => Some(SemanticTokenType::$variant),)?)*
                    _ => None,
                }
            }
        }
    };
}

semantic_token_legend! {
    0 => NAMESPACE => Namespace,
    1 => CLASS => Class,
    2 => FUNCTION => Function,
    3 => PARAMETER => Parameter,
    4 => PROPERTY => Property,
    5 => VARIABLE,
    6 => STRING => String,
    7 => NUMBER => Number,
    8 => METHOD => Method,
}

impl HydraSemanticToken {
    /// Convert a list of semantic tokens to LSP SemanticToken format (delta-encoded)
    /// LSP uses relative positioning: [deltaLine, deltaStartChar, length, tokenType, tokenModifiers]
    pub fn to_lsp_tokens(
        tokens: &[HydraSemanticToken],
    ) -> Vec<tower_lsp::lsp_types::SemanticToken> {
        let mut lsp_tokens = Vec::new();
        let mut prev_line = 0;
        let mut prev_start = 0;

        for token in tokens {
            let delta_line = token.line - prev_line;
            let delta_start = if delta_line == 0 {
                token.start_char - prev_start
            } else {
                token.start_char
            };

            lsp_tokens.push(tower_lsp::lsp_types::SemanticToken {
                delta_line,
                delta_start,
                length: token.length,
                token_type: token.token_type.to_index(),
                token_modifiers_bitset: 0, // No modifiers for now
            });

            prev_line = token.line;
            prev_start = token.start_char;
        }

        lsp_tokens
    }
}

pub const TARGET_KEY: &str = "_target_";
pub const PARTIAL_KEY: &str = "_partial_";
pub const ARGS_KEY: &str = "_args_";
pub const RECURSIVE_KEY: &str = "_recursive_";
pub const CONVERT_KEY: &str = "_convert_";
pub const HYDRA_KEYWORDS: &[&str] = &[
    TARGET_KEY,
    PARTIAL_KEY,
    ARGS_KEY,
    RECURSIVE_KEY,
    CONVERT_KEY,
];

/// A Hydra keyword that sets how a node is instantiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstantiateFlag {
    Partial,
    Recursive,
    Convert,
}

impl InstantiateFlag {
    pub const ALL: [Self; 3] = [Self::Partial, Self::Recursive, Self::Convert];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Partial => PARTIAL_KEY,
            Self::Recursive => RECURSIVE_KEY,
            Self::Convert => CONVERT_KEY,
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|flag| flag.key() == key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConvertMode {
    None,
    Partial,
    All,
    Object,
}

impl fmt::Display for ConvertMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConvertMode::None => write!(f, "none"),
            ConvertMode::Partial => write!(f, "partial"),
            ConvertMode::All => write!(f, "all"),
            ConvertMode::Object => write!(f, "object"),
        }
    }
}

impl ConvertMode {
    pub fn variants() -> &'static [&'static str] {
        &["none", "partial", "all", "object"]
    }
}

impl std::str::FromStr for ConvertMode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(ConvertMode::None),
            "partial" => Ok(ConvertMode::Partial),
            "all" => Ok(ConvertMode::All),
            "object" => Ok(ConvertMode::Object),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InstantiateOptions {
    pub convert: Option<ConvertMode>,
    pub recursive: Option<bool>,
}

impl InstantiateOptions {
    /// These options, overridden by the valid `_convert_` and `_recursive_` keys of `map`.
    fn with_keys_of(
        self,
        map: &LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
        scalars: &HashMap<usize, Scalar>,
    ) -> Self {
        let value = |key| find_entry(map, key).map(|(_, value)| value);
        InstantiateOptions {
            convert: value(CONVERT_KEY).and_then(convert_value).or(self.convert),
            recursive: value(RECURSIVE_KEY)
                .and_then(|value| bool_of(value, scalars))
                .or(self.recursive),
        }
    }

    /// Each option that is unset here, taken from `fallback`.
    fn or(self, fallback: InstantiateOptions) -> Self {
        InstantiateOptions {
            convert: self.convert.or(fallback.convert),
            recursive: self.recursive.or(fallback.recursive),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InstantiateDefaults {
    pub convert: ConvertMode,
    pub recursive: bool,
}

impl Default for InstantiateDefaults {
    fn default() -> Self {
        InstantiateDefaults {
            convert: ConvertMode::None,
            recursive: true,
        }
    }
}

/// A `_convert_` value, or `None` if it is not one Hydra accepts.
fn convert_value(node: &MarkedYamlOwned) -> Option<ConvertMode> {
    node.data.as_str()?.parse().ok()
}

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
    Mapping(LinkedHashMap<String, YamlValue>),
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
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigValue {
    Scalar(Scalar),
    Sequence(Vec<ConfigValue>),
    Mapping {
        /// The entries with a string key. hydrust does not type other keys.
        entries: Vec<(String, ConfigValue)>,
        /// For a mapping with a string `_target_`, the index of its node in
        /// `ParsedContent::hydra_objects`.
        node: Option<usize>,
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
    fn of(node: &MarkedYamlOwned, scalars: &HashMap<usize, Scalar>) -> Self {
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
    fn new(value: T, invalid: bool, span: EntrySpan) -> Self {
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
    /// The `_recursive_` keyword (if present)
    pub recursive: Option<HydraParameter<bool>>,
    /// The `_convert_` keyword (if present)
    pub convert: Option<HydraParameter<ConvertMode>>,
    /// The `_args_` keyword (if present).
    /// The value is `Some(InlineArgsText)` for inline flow sequences,
    /// `None` for block sequences or invalid values.
    pub args: Option<HydraParameter<Option<InlineArgsText>>>,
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

    /// Whether `rule` is off.
    pub(crate) fn rule_suppressed(
        &self,
        rule: DiagnosticRule,
        suppressions: &HashSet<DiagnosticRule>,
    ) -> bool {
        suppressions.contains(&rule) || self.suppressed_rules.contains(&rule)
    }

    pub fn convert_mode(&self, defaults: InstantiateDefaults) -> ConvertMode {
        self.instantiate_options.convert.unwrap_or(defaults.convert)
    }

    pub fn is_recursive(&self, defaults: InstantiateDefaults) -> bool {
        self.instantiate_options
            .recursive
            .unwrap_or(defaults.recursive)
    }

    /// Check if this HydraObject is marked as partial
    pub fn is_partial(&self) -> bool {
        self.partial.as_ref().is_some_and(|p| !p.invalid && p.value)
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
}

/// Convert an LSP column (`Position::character`, UTF-16 units) into a UTF-8 byte offset
/// within `line`, clamped to the end of the line and always landing on a
/// `char` boundary.
///
/// The server defaults to receiving UTF-16 units from the client. Indexing a Rust
/// `str` requires a byte offset, so passing `Position::character` straight
/// into a slice produces wrong results whenever a multi-byte character precedes
/// the cursor. This walks the line accumulating each character's UTF-16 length until
/// it reaches `utf16_col`, returning the byte index at that point.
pub(crate) fn utf16_col_to_byte_offset(line: &str, utf16_col: usize) -> usize {
    let mut utf16_seen = 0usize;
    for (byte_idx, ch) in line.char_indices() {
        if utf16_seen >= utf16_col {
            return byte_idx;
        }
        utf16_seen += ch.len_utf16();
    }
    line.len()
}

/// UTF-16 code-unit length of `s`.
///
/// The server defaults to UTF-16 units. Rust's `str::len()` is bytes, which diverges for
/// any non-ASCII content, so column/length math must go through this instead.
pub(crate) fn utf16_len(s: &str) -> u32 {
    s.encode_utf16().count() as u32
}

/// Convert a saphyr column (a Unicode scalar / codepoint (cp) count) on 0-indexed line
/// `line0` into a UTF-16 column.
///
/// saphyr reports both `Marker::col()` and `Marker::index()` in codepoints,
/// but the default server encoding is UTF-16, where astral-plane characters
/// (codepoints >= U+10000) count as two units. Columns past the end of the
/// line are extended 1:1 (there is no text there to measure).
///
/// `lines` is the document pre-split with `str::lines()` (built once per parse),
/// so each call is O(`cp_col`) rather than rescanning the document from the top.
pub(crate) fn cp_to_utf16_col(lines: &[&str], line0: u32, cp_col: u32) -> u32 {
    let line = lines.get(line0 as usize).copied().unwrap_or("");
    let mut chars = line.chars();
    let mut utf16 = 0u32;
    for _ in 0..cp_col {
        match chars.next() {
            Some(c) => utf16 += c.len_utf16() as u32,
            None => utf16 += 1,
        }
    }
    utf16
}

/// The byte offset of the `:` that ends the mapping key at the start of
/// `text`, or `None` while the key is still being written.
fn key_colon(text: &str) -> Option<usize> {
    let mut chars = text.char_indices().peekable();
    if let Some(&(_, quote @ ('"' | '\''))) = chars.peek() {
        chars.next();
        let mut escaped = false;
        loop {
            let (_, ch) = chars.next()?;
            if escaped {
                escaped = false;
            } else if ch == '\\' && quote == '"' {
                escaped = true;
            } else if ch == quote {
                // `''` is an escaped quote inside a single-quoted key.
                if quote == '\'' && chars.next_if(|&(_, next)| next == '\'').is_some() {
                    continue;
                }
                break;
            }
        }
        return chars.find(|&(_, ch)| ch == ':').map(|(i, _)| i);
    }
    while let Some((i, ch)) = chars.next() {
        if ch == ':'
            && chars
                .peek()
                .is_none_or(|&(_, next)| next.is_whitespace() || ",[]{}".contains(next))
        {
            return Some(i);
        }
    }
    None
}

impl ParsedContent {
    /// The entry under the cursor position.
    fn entry_at(&self, position: Position) -> Option<&LineEntry> {
        let entries = self.line_entries.get(&position.line)?;
        entries
            .iter()
            .rev()
            .find(|entry| entry.start <= position.character)
            .or(entries.first())
    }

    /// Look up the [`HydraObject`] whose `_target_` value contains the cursor
    /// position. Returns `None` when the cursor is on any other entry, or
    /// outside the value range.
    pub fn target_at_position(&self, position: Position) -> Option<&HydraObject> {
        let entry = self.entry_at(position)?;
        if !matches!(entry.kind, EntryKind::Target) {
            return None;
        }
        let hydra_object = &self.hydra_objects[entry.object_index];
        (position.character > hydra_object.target.value_start
            && position.character < hydra_object.target_value_end())
        .then_some(hydra_object)
    }

    /// Look up the parameter under the cursor, with the Hydra object it
    /// belongs to. Returns `None` on a `_target_` entry, an instantiate flag,
    /// or an unrelated line.
    pub fn parameter_at(
        &self,
        position: Position,
    ) -> Option<(&HydraObject, ResolvedParameterContext)> {
        let entry = self.entry_at(position)?;
        let hydra_object = &self.hydra_objects[entry.object_index];
        let positional = |index| {
            let (num_args, keyword_keys) = YamlParser::count_param_kinds(&hydra_object.parameters);
            ResolvedParameterContext::Positional {
                index,
                num_args,
                keyword_keys,
            }
        };
        let resolved = match &entry.kind {
            // Instantiate flags support completion, not Python signature help.
            EntryKind::Target | EntryKind::InstantiateFlag(_) => return None,
            EntryKind::Keyword(key) => ResolvedParameterContext::Keyword(key.clone()),
            EntryKind::Positional(index) => positional(*index),
            EntryKind::InlineArgs(InlineArgsText {
                bracket_col,
                text_after_bracket,
            }) => {
                // `position.character` and `bracket_col` are both UTF-16
                // columns, so their difference is the cursor's UTF-16 offset
                // into `text_after_bracket`. Convert that to a byte offset
                // before slicing/counting commas.
                let cursor_utf16 =
                    (position.character as usize).saturating_sub(*bracket_col as usize + 1);
                let end = utf16_col_to_byte_offset(text_after_bracket, cursor_utf16);
                positional(YamlParser::count_flow_commas(text_after_bracket, 0, end))
            }
        };
        Some((hydra_object, resolved))
    }

    /// Determine completion context from the entry under the cursor.
    ///
    /// Returns `None` when the cursor line holds no entry, such as a parent
    /// mapping key, a blank line or a comment. Callers should fall back to
    /// `YamlParser::get_completion_context` in that case.
    ///
    /// `line_text` is only the current line (not the full document), truncated
    /// at `position.character` by the caller or sliced here. Providing only
    /// the single line avoids the full-document `String` clone on the hot path.
    pub fn completion_context_at(
        &self,
        position: Position,
        line_text: &str,
    ) -> Option<CompletionContext> {
        let entry = self.entry_at(position)?;
        let hydra_object = &self.hydra_objects[entry.object_index];
        let cursor_col = utf16_col_to_byte_offset(line_text, position.character as usize);
        let start_col = utf16_col_to_byte_offset(line_text, entry.start as usize).min(cursor_col);
        let entry_text = &line_text[start_col..cursor_col];
        let value_partial =
            key_colon(entry_text).map(|colon| entry_text[colon + 1..].trim().to_string());

        Some(match (&entry.kind, value_partial) {
            (EntryKind::Target, _) => {
                // `value_start` is a UTF-16 column; convert it to a byte offset so it
                // can slice `line_text` alongside the (already byte-based) cursor.
                let value_start =
                    utf16_col_to_byte_offset(line_text, hydra_object.target.value_start as usize)
                        .min(cursor_col);
                let partial = line_text[value_start..cursor_col].trim().to_string();
                CompletionContext::TargetValue { partial }
            }
            (EntryKind::Keyword(_) | EntryKind::InstantiateFlag(_), None) => {
                CompletionContext::ParameterKey {
                    target: hydra_object.target.value.clone(),
                    partial: entry_text.trim().to_string(),
                }
            }
            (EntryKind::Keyword(key), Some(partial)) => CompletionContext::ParameterValue {
                target: hydra_object.target.value.clone(),
                parameter: key.clone(),
                partial,
            },
            (EntryKind::InstantiateFlag(flag), Some(partial)) => {
                CompletionContext::InstantiateFlagValue {
                    flag: *flag,
                    partial,
                }
            }
            (EntryKind::Positional(_) | EntryKind::InlineArgs(_), _) => CompletionContext::Unknown,
        })
    }

    /// Generate semantic tokens for syntax highlighting from the already
    /// parsed content. Returns tokens sorted by `(line, start_char)`.
    ///
    /// `shape_of` gives the resolved shape of a `_target_` value, or `None`
    /// to fall back to guessing it from the spelling.
    pub fn extract_semantic_tokens(
        &self,
        shape_of: impl Fn(&str) -> Option<TargetShape>,
    ) -> Vec<HydraSemanticToken> {
        let mut tokens = Vec::new();
        for hydra_obj in &self.hydra_objects {
            YamlParser::tokenize_hydra_keywords(hydra_obj, &shape_of, &mut tokens);
            YamlParser::tokenize_parameters(hydra_obj, &mut tokens);
        }
        tokens.sort_by_key(|t| (t.line, t.start_char));
        tokens
    }
}

/// Convert saphyr's 1-based marker line to the 0-based line the LSP wants.
///
/// A node saphyr gives no position, such as a bad value, reports line 0.
/// Subtracting one from it would underflow, so it falls back to `enclosing`,
/// the line of the nearest node that does carry a position.
pub(crate) fn marker_to_line0(marker_line: usize, enclosing: u32) -> u32 {
    match marker_line.checked_sub(1) {
        Some(line) => line as u32,
        None => enclosing,
    }
}

/// One dotted segment of a `_target_` value. `start` and `len` are UTF-16
/// offsets within the value; `byte_end` is the byte offset where it ends.
struct TargetSegment<'a> {
    text: &'a str,
    start: u32,
    len: u32,
    byte_end: usize,
}

/// The dotted segments of a `_target_` value, empty ones included.
fn target_segments(value: &str) -> impl Iterator<Item = TargetSegment<'_>> {
    let mut start = 0u32;
    let mut byte_end = 0usize;
    value.split('.').map(move |text| {
        let len = utf16_len(text);
        let segment = TargetSegment {
            text,
            start,
            len,
            byte_end: byte_end + text.len(),
        };
        start += len + 1;
        byte_end += text.len() + 1;
        segment
    })
}

impl From<TargetSymbolKind> for SemanticTokenType {
    fn from(kind: TargetSymbolKind) -> Self {
        match kind {
            TargetSymbolKind::Class => SemanticTokenType::Class,
            TargetSymbolKind::Function => SemanticTokenType::Function,
            TargetSymbolKind::Method => SemanticTokenType::Method,
        }
    }
}

/// The position of a `key: value` mapping entry: the key's 0-based line and
/// UTF-16 columns on that line for the key's start and the value's extent.
#[derive(Debug, Clone, Copy)]
struct EntrySpan {
    line: u32,
    key_start: u32,
    value_start: u32,
    value_end: u32,
}

/// Where a `key: value` mapping entry sits. A value that is not wholly on the
/// key's line, such as a block collection, gets `0..0`.
///
/// Every caller passes a scalar key, which saphyr always positions; the
/// fallback to line 0 only keeps an unpositioned key from underflowing.
fn entry_span(key: &MarkedYamlOwned, value: &MarkedYamlOwned, lines: &[&str]) -> EntrySpan {
    let line = marker_to_line0(key.span.start.line(), 0);
    let value_range = node_lsp_range(value, lines, line);
    let (value_start, value_end) = if value_range.start.line == line && value_range.end.line == line
    {
        (value_range.start.character, value_range.end.character)
    } else {
        (0, 0)
    };
    EntrySpan {
        line,
        key_start: cp_to_utf16_col(lines, line, key.span.start.col() as u32),
        value_start,
        value_end,
    }
}

/// The entry of `map` whose key is the string `key`.
fn find_entry<'a>(
    map: &'a LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
    key: &str,
) -> Option<(&'a MarkedYamlOwned, &'a MarkedYamlOwned)> {
    map.iter().find(|(k, _)| k.data.as_str() == Some(key))
}

/// The source range of `node` as `(0-based line, UTF-16 start col, UTF-16 end col)`, for a
/// node on one line. A node that spans lines gets an empty range at its start.
fn node_range(node: &MarkedYamlOwned, lines: &[&str], enclosing: u32) -> (u32, u32, u32) {
    let range = node_lsp_range(node, lines, enclosing);
    let start = range.start.character;
    let end = if range.end.line == range.start.line {
        range.end.character
    } else {
        start
    };
    (range.start.line, start, end)
}

/// The source range of `node`, with UTF-16 columns.
fn node_lsp_range(node: &MarkedYamlOwned, lines: &[&str], enclosing: u32) -> Range {
    let position = |marker: Marker| {
        let line = marker_to_line0(marker.line(), enclosing);
        Position::new(line, cp_to_utf16_col(lines, line, marker.col() as u32))
    };
    Range::new(position(node.span.start), position(node.span.end))
}

/// Convert a saphyr `MarkedYamlOwned` node to `YamlValue`
///
/// `lines` is the source document pre-split with `str::lines()`, needed to
/// convert saphyr's codepoint columns into the UTF-16 columns the LSP expects.
/// `enclosing_line` is the 0-based line to attribute nested values to when
/// saphyr gives them no position of their own — see [`marker_to_line0`].
fn node_to_yaml_value(node: &MarkedYamlOwned, lines: &[&str], enclosing_line: u32) -> YamlValue {
    let data = &node.data;
    if data.is_null() {
        YamlValue::Null
    } else if let Some(b) = data.as_bool() {
        YamlValue::Bool(b)
    } else if let Some(i) = data.as_integer() {
        YamlValue::Integer(i)
    } else if let Some(f) = data.as_floating_point() {
        YamlValue::Float(f)
    } else if let Some(s) = data.as_str() {
        YamlValue::String(s.to_string())
    } else if let Some(seq) = data.as_sequence() {
        YamlValue::Sequence(
            seq.iter()
                .map(|item| {
                    let (line, start, end) = node_range(item, lines, enclosing_line);
                    PositionedValue {
                        value: node_to_yaml_value(item, lines, line),
                        line,
                        start,
                        end,
                    }
                })
                .collect(),
        )
    } else if let Some(map) = data.as_mapping() {
        let entries = map
            .iter()
            .filter_map(|(k, v)| {
                let key_str = k.data.as_str()?.to_string();
                let key_line = marker_to_line0(k.span.start.line(), enclosing_line);
                Some((key_str, node_to_yaml_value(v, lines, key_line)))
            })
            .collect();
        YamlValue::Mapping(entries)
    } else {
        YamlValue::Null
    }
}

/// Load the documents in `content`, as `MarkedYamlOwned::load_from_str` does, along with
/// each untagged scalar as it is written, by the codepoint index it starts at.
///
/// Unlike `load_from_str`, each collection node gets a span: `MarkedYamlOwned` drops the
/// positions saphyr's events give collections.
fn load_documents(
    content: &str,
) -> Result<(Vec<MarkedYamlOwned>, HashMap<usize, Scalar>), saphyr::ScanError> {
    let mut loader = SpannedLoader::default();
    loader.loader.early_parse(false);
    Parser::new_from_iter(content.chars()).load(&mut loader, true)?;
    let mut docs: Vec<MarkedYamlOwned> = loader.loader.into_documents();
    // A duplicate key drops the earlier value, and its collections with it, which would pair
    // every later collection with the wrong span.
    let loaded: usize = docs.iter().map(count_collections).sum();
    let spans: &[CollectionSpan] = if loaded == loader.collections.len() {
        &loader.collections
    } else {
        &[]
    };
    let mut collections = spans.iter();
    let mut scalars = HashMap::new();
    for doc in &mut docs {
        resolve_nodes(doc, &mut scalars, &mut collections);
    }
    Ok((docs, scalars))
}

/// Where a collection starts, and where it ends if it is a flow collection. A block
/// collection's end event is wherever the next token is, so its end is taken from its last
/// entry instead.
struct CollectionSpan {
    start: Marker,
    flow_end: Option<Marker>,
}

/// A `YamlLoader` that also records each collection's span from its events, in the order the
/// collections start.
#[derive(Default)]
struct SpannedLoader<'input> {
    loader: YamlLoader<'input, MarkedYamlOwned>,
    collections: Vec<CollectionSpan>,
    /// The collections that have started and not ended: their index, and whether they are flow
    /// collections.
    open: Vec<(usize, bool)>,
}

impl<'input> SpannedEventReceiver<'input> for SpannedLoader<'input> {
    fn on_event(&mut self, event: Event<'input>, span: Span) {
        match event {
            Event::SequenceStart(..) | Event::MappingStart(..) => {
                // A block collection's start event is empty, at its first `-` or key; a flow
                // collection's covers its opening bracket.
                let flow = span.end.index() > span.start.index();
                self.open.push((self.collections.len(), flow));
                self.collections.push(CollectionSpan {
                    start: span.start,
                    flow_end: None,
                });
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some((index, true)) = self.open.pop() {
                    self.collections[index].flow_end = Some(span.end);
                }
            }
            _ => {}
        }
        self.loader.on_event(event, span);
    }
}

/// Resolve each scalar below `node` into its YAML 1.2 value, recording its text and style in
/// `scalars` first, and give each collection its span from `collections`.
///
/// saphyr's own `parse_representation_recursive` drops a tagged node, so this walks the
/// tree itself. The walk visits collections in the order they start in the source, as their
/// events did.
fn resolve_nodes<'a>(
    node: &mut MarkedYamlOwned,
    scalars: &mut HashMap<usize, Scalar>,
    collections: &mut std::slice::Iter<'a, CollectionSpan>,
) {
    let collection = matches!(
        node.data,
        YamlDataOwned::Sequence(_) | YamlDataOwned::Mapping(_) | YamlDataOwned::Tagged(..)
    );
    if collection && node.span.start.line() != 0 {
        // An alias's copy of its anchor's collection, which only the alias itself positions.
        // Its collections had no events of their own.
        resolve_children(node, scalars, &mut [].iter());
        return;
    }
    let span = match node.data {
        YamlDataOwned::Sequence(_) | YamlDataOwned::Mapping(_) => collections.next(),
        _ => None,
    };
    resolve_children(node, scalars, collections);
    if let Some(span) = span {
        let end = span.flow_end.unwrap_or_else(|| {
            last_child_end(&node.data).map_or(span.start, |end| max_marker(span.start, end))
        });
        node.span = Span::new(span.start, end);
    } else if let YamlDataOwned::Tagged(_, inner) = &node.data {
        node.span = inner.span;
    }
}

fn resolve_children<'a>(
    node: &mut MarkedYamlOwned,
    scalars: &mut HashMap<usize, Scalar>,
    collections: &mut std::slice::Iter<'a, CollectionSpan>,
) {
    match &mut node.data {
        YamlDataOwned::Representation(text, style, tag) => {
            if tag.is_none() {
                scalars
                    .entry(node.span.start.index())
                    .or_insert_with(|| Scalar {
                        text: text.clone(),
                        style: *style,
                    });
            }
            node.data.parse_representation();
        }
        YamlDataOwned::Sequence(items) => {
            for item in items {
                resolve_nodes(item, scalars, collections);
            }
        }
        YamlDataOwned::Mapping(map) => {
            *map = std::mem::take(map)
                .into_iter()
                .map(|(mut key, mut value)| {
                    resolve_nodes(&mut key, scalars, collections);
                    resolve_nodes(&mut value, scalars, collections);
                    (key, value)
                })
                .collect();
        }
        YamlDataOwned::Tagged(_, inner) => resolve_nodes(inner, scalars, collections),
        YamlDataOwned::Value(_) | YamlDataOwned::Alias(_) | YamlDataOwned::BadValue => {}
    }
}

/// The collections at or below `node` that had events of their own: not an alias's copy.
fn count_collections(node: &MarkedYamlOwned) -> usize {
    if node.span.start.line() != 0 {
        return 0;
    }
    match &node.data {
        YamlDataOwned::Sequence(items) => 1 + items.iter().map(count_collections).sum::<usize>(),
        YamlDataOwned::Mapping(map) => {
            1 + map
                .iter()
                .map(|(key, value)| count_collections(key) + count_collections(value))
                .sum::<usize>()
        }
        YamlDataOwned::Tagged(_, inner) => count_collections(inner),
        _ => 0,
    }
}

/// Where the last entry of a block collection ends.
fn last_child_end(data: &YamlDataOwned<MarkedYamlOwned>) -> Option<Marker> {
    match data {
        YamlDataOwned::Sequence(items) => items.last().map(|item| item.span.end),
        // An empty value, as in `key:`, can end before its key does.
        YamlDataOwned::Mapping(map) => map
            .back()
            .map(|(key, value)| max_marker(key.span.end, value.span.end)),
        _ => None,
    }
}

fn max_marker(a: Marker, b: Marker) -> Marker {
    if b.index() > a.index() { b } else { a }
}

/// The scalar `node` as it is written, or `None` for a collection or a tagged scalar.
fn scalar_of(node: &MarkedYamlOwned, scalars: &HashMap<usize, Scalar>) -> Option<Scalar> {
    // A collection has no position of its own, so its index would name another node.
    let YamlDataOwned::Value(_) = node.data else {
        return None;
    };
    scalars.get(&node.span.start.index()).cloned()
}

/// The bool OmegaConf loads for `node`, which follows YAML 1.1: plain `yes` and `off` are bools.
fn bool_of(node: &MarkedYamlOwned, scalars: &HashMap<usize, Scalar>) -> Option<bool> {
    match scalar_of(node, scalars)?.config_value() {
        ConfigScalar::Bool(value) => Some(value),
        _ => None,
    }
}

#[derive(Debug)]
pub struct YamlParser;

impl YamlParser {
    /// Parse YAML content and extract all `_target_` references with their parameters
    /// Returns a vector of `TargetInfo` and a line-to-index lookup map
    pub fn parse(content: &str) -> Result<ParsedContent, YamlParseError> {
        let (docs, scalars) = load_documents(content)?;
        if content.trim().is_empty() {
            return Ok(ParsedContent::default());
        }

        if docs.len() > 1 {
            return Err(YamlParseError::MiscError(
                "Multiple YAML documents are not supported".to_string(),
            ));
        }

        let lines: Vec<&str> = content.lines().collect();

        let mut hydra_objects = Vec::new();
        Self::extract_hydra_objects(
            &docs[0],
            &lines,
            &scalars,
            InstantiateOptions::default(),
            &mut hydra_objects,
        );

        let HeaderDirectives {
            suppressions: file_suppressions,
            instantiate: instantiate_directives,
        } = header_directives(content);
        let file_options = instantiate_directives.options();
        for hydra_object in &mut hydra_objects {
            hydra_object.instantiate_options = hydra_object.instantiate_options.or(file_options);
        }

        let mut line_entries: HashMap<u32, Vec<LineEntry>> = HashMap::new();
        for (target_idx, hydra_obj) in hydra_objects.iter().enumerate() {
            Self::add_line_entries(hydra_obj, target_idx, &mut line_entries);
        }
        for entries in line_entries.values_mut() {
            entries.sort_by_key(|entry| (entry.start, entry.object_index));
        }

        Self::attach_suppressions(content, &mut hydra_objects);

        Ok(ParsedContent {
            hydra_objects,
            line_entries,
            file_suppressions,
            instantiate_directives,
        })
    }

    /// Check if a YAML file is a Hydra configuration file
    pub fn is_hydra_file(content: &str) -> bool {
        Self::has_hydra_comment(content) || Self::has_target_keyword(content)
    }

    /// Check for Hydra comment markers (# @hydra, # @package, # hydra:)
    fn has_hydra_comment(content: &str) -> bool {
        content
            .lines()
            .take(10) // Check first 10 lines
            .any(|line| {
                let trimmed = line.trim();
                trimmed.starts_with("# @hydra")
                    || trimmed.starts_with("# @package")
                    || trimmed.starts_with("# hydra:")
            })
    }

    /// Check if content contains `_target_` keyword
    fn has_target_keyword(content: &str) -> bool {
        content
            .lines()
            .any(|line| Self::find_valid_target_key(line).is_some())
    }

    /// Find `_target_` (optionally surrounded by quotes) followed by optional whitespace and ":"
    /// in a single line. Returns the position of the opening quote or `_target_` if found,
    /// and the offset to `_target_`. Valid only if preceded by whitespace or "- " (single dash
    /// with space for YAML lists)
    fn find_valid_target_key(line: &str) -> Option<(usize, usize)> {
        // Find _target_ in the line
        let target_pos = line.find(TARGET_KEY)?;

        // Check if there's a quote immediately before _target_
        let (key_start, quote_offset) = if target_pos > 0 {
            let prev_char = line[..target_pos].chars().next_back()?;
            if prev_char == '"' || prev_char == '\'' {
                (target_pos - 1, 1)
            } else {
                (target_pos, 0)
            }
        } else {
            (target_pos, 0)
        };

        // Validate prefix (everything before the quote or _target_)
        let prefix = &line[..key_start];

        // Check if prefix matches: optional whitespace, optionally "- " followed by whitespace
        let is_valid_prefix = if let Some(dash_pos) = prefix.rfind('-') {
            // Has a dash - validate: whitespace + "-" + " " + whitespace
            let before_dash = &prefix[..dash_pos];
            let after_dash = &prefix[dash_pos + 1..];

            before_dash.chars().all(|c| c.is_whitespace())
                && after_dash.starts_with(' ')
                && after_dash[1..].chars().all(|c| c.is_whitespace())
        } else {
            // No dash - just whitespace
            prefix.chars().all(|c| c.is_whitespace())
        };

        if !is_valid_prefix {
            return None;
        }

        // Check what comes after _target_
        let after_target = &line[target_pos + TARGET_KEY.len()..];

        // If we have a quote, we need the matching closing quote
        if quote_offset > 0 {
            let quote_char = line[..target_pos].chars().next_back()?;
            let mut chars = after_target.chars();

            // First char must be the closing quote
            if chars.next() != Some(quote_char) {
                return None;
            }

            // Then optional whitespace followed by colon
            for ch in chars {
                if ch == ':' {
                    return Some((key_start, quote_offset));
                } else if !ch.is_whitespace() {
                    return None;
                }
            }
            None
        } else {
            // No quotes - just optional whitespace then colon
            for ch in after_target.chars() {
                if ch == ':' {
                    return Some((key_start, quote_offset));
                } else if !ch.is_whitespace() {
                    return None;
                }
            }
            None
        }
    }

    /// Attach suppression comments from raw content to the parsed targets and parameters.
    /// This is necessary because saphyr's MarkedYamlOwned does not preserve comments, so we need to
    /// map line numbers back to the original content to find any inline suppression comments.
    ///
    /// A comment applies to every target and parameter that starts on its line, so one
    /// comment after a flow mapping such as `{_target_: pkg.A, lr: 1}` covers all of
    /// its entries.
    fn attach_suppressions(content: &str, hydra_objects: &mut [HydraObject]) {
        let entry_lines: HashSet<u32> = hydra_objects
            .iter()
            .flat_map(|object| {
                std::iter::once(object.target.line).chain(object.parameters.iter().map(|p| p.line))
            })
            .collect();
        let rules_by_line: HashMap<u32, HashSet<DiagnosticRule>> = content
            .lines()
            .enumerate()
            .map(|(line_num, line)| (line_num as u32, line))
            .filter(|(line_num, _)| entry_lines.contains(line_num))
            .filter_map(|(line_num, line)| {
                let rules = inline_suppressions(line);
                (!rules.is_empty()).then_some((line_num, rules))
            })
            .collect();
        if rules_by_line.is_empty() {
            return;
        }
        for object in hydra_objects {
            if let Some(rules) = rules_by_line.get(&object.target.line) {
                object.suppressed_rules.extend(rules);
            }
            for param in &mut object.parameters {
                if let Some(rules) = rules_by_line.get(&param.line) {
                    param.suppressed_rules.extend(rules);
                }
            }
        }
    }

    /// Extract the Hydra keyword `keyword` from a mapping, or `None` if absent.
    ///
    /// `parse` reads the value; when it returns `None` the keyword is marked
    /// invalid and carries `fallback` instead.
    fn extract_keyword<T>(
        map: &LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
        keyword: &str,
        lines: &[&str],
        parse: impl FnOnce(&MarkedYamlOwned) -> Option<T>,
        fallback: T,
    ) -> Option<HydraParameter<T>> {
        let (key_node, val_node) = find_entry(map, keyword)?;
        let span = entry_span(key_node, val_node, lines);
        Some(match parse(val_node) {
            Some(value) => HydraParameter::new(value, false, span),
            None => HydraParameter::new(fallback, true, span),
        })
    }

    /// Add the line entries of a single `HydraObject`: its `_target_`, its
    /// keyword arguments, its instantiate flags, and its `_args_`.
    ///
    /// Positional arguments on lines of their own get `Positional(index)`. An
    /// inline `_args_` sequence gets one `InlineArgs` entry for all its items,
    /// using the [`InlineArgsText`] captured during parsing.
    fn add_line_entries(
        hydra_obj: &HydraObject,
        object_index: usize,
        line_entries: &mut HashMap<u32, Vec<LineEntry>>,
    ) {
        let mut add = |line: u32, start: u32, kind: EntryKind| {
            line_entries.entry(line).or_default().push(LineEntry {
                object_index,
                start,
                kind,
            });
        };
        let target = &hydra_obj.target;
        add(target.line, target.key_start, EntryKind::Target);

        let args_hp = hydra_obj.args.as_ref();
        let args_line = args_hp.map(|hp| hp.line);
        let mut param_index = 0u32;

        for param in &hydra_obj.parameters {
            match &param.kind {
                ArgKind::Keyword { key, key_start } => {
                    add(param.line, *key_start, EntryKind::Keyword(key.clone()))
                }
                ArgKind::Positional => {
                    if Some(param.line) != args_line {
                        add(
                            param.line,
                            param.value_range.start.character,
                            EntryKind::Positional(param_index),
                        );
                    }
                    param_index += 1;
                }
            }
        }

        for flag in InstantiateFlag::ALL {
            if let Some(hp) = hydra_obj.instantiate_flag(flag) {
                add(hp.line, hp.key_start, EntryKind::InstantiateFlag(flag));
            }
        }

        // Only an inline `_args_` sequence gets an entry on the key's line.
        // The InlineArgsText is only present for valid flow sequences.
        if let Some(hp) = args_hp
            && let Some(inline) = &hp.value
        {
            add(hp.line, hp.key_start, EntryKind::InlineArgs(inline.clone()));
        }
    }

    /// The byte offset of the `[` that opens an inline `_args_` flow sequence on
    /// `line_text`, or `None` when the value is not written inline.
    ///
    /// Only the text after the `_args_:` colon is considered, so
    /// `_args_: # see [docs]` is correctly read as a block sequence with a
    /// comment rather than as a flow sequence starting inside the comment.
    ///
    /// An anchor or a tag may sit between the colon and the bracket
    /// (`_args_: &defaults [1, 2]`); neither is part of the sequence, so both
    /// are stepped over.
    fn value_bracket_byte(line_text: &str) -> Option<usize> {
        let key = line_text.find(ARGS_KEY)?;
        let colon = key + line_text[key..].find(':')?;
        let mut value = line_text[colon + 1..]
            .find(|c: char| !c.is_whitespace())
            .map(|offset| colon + 1 + offset)?;

        // Each pass consumes at least the leading `&` or `!`, so `value` always
        // advances and the loop terminates.
        while line_text[value..].starts_with(['&', '!']) {
            let token_end = line_text[value..]
                .find(|c: char| c.is_whitespace() || matches!(c, '[' | ']' | '{' | '}' | ','))
                .map(|offset| value + offset)?;
            value = line_text[token_end..]
                .find(|c: char| !c.is_whitespace())
                .map(|offset| token_end + offset)?;
        }

        line_text[value..].starts_with('[').then_some(value)
    }

    /// Extract the `_args_` Hydra keyword, with a positional parameter for each entry. A
    /// `_target_` mapping among them is extracted as a node of its own.
    ///
    /// For inline flow sequences (`[a, b]`), the HydraParameter value carries
    /// an [`InlineArgsText`] with the bracket column and trailing text.
    fn extract_args_keyword(
        key_node: &MarkedYamlOwned,
        val_node: &MarkedYamlOwned,
        lines: &[&str],
        scalars: &HashMap<usize, Scalar>,
        options: InstantiateOptions,
        hydra_objects: &mut Vec<HydraObject>,
    ) -> (HydraParameter<Option<InlineArgsText>>, Vec<Parameter>) {
        let span = entry_span(key_node, val_node, lines);
        let line = span.line;
        let Some(seq) = val_node.data.as_sequence() else {
            return (HydraParameter::new(None, true, span), Vec::new());
        };
        let positional_params: Vec<Parameter> = seq
            .iter()
            .map(|item| {
                let config =
                    Self::extract_hydra_objects(item, lines, scalars, options, hydra_objects);
                let value_range = node_lsp_range(item, lines, line);
                Parameter {
                    kind: ArgKind::Positional,
                    value: node_to_yaml_value(item, lines, value_range.start.line),
                    config,
                    line: value_range.start.line,
                    value_range,
                    suppressed_rules: HashSet::new(),
                }
            })
            .collect();

        let line_text = lines.get(line as usize).copied().unwrap_or("");
        let inline_info = Self::value_bracket_byte(line_text).map(|bracket_byte| InlineArgsText {
            bracket_col: utf16_len(&line_text[..bracket_byte]),
            text_after_bracket: line_text[bracket_byte + 1..].to_string(),
        });

        (
            HydraParameter::new(inline_info, false, span),
            positional_params,
        )
    }

    /// Recursively extract all `_target_` references and their parameters
    /// from a marked YAML node, and return the node as a [`ConfigValue`] linked
    /// to the nodes extracted from it.
    ///
    /// A `_target_` mapping is pushed ahead of the nodes nested in it.
    /// `options` are the `_convert_` and `_recursive_` that `node` inherits from its ancestors.
    fn extract_hydra_objects(
        node: &MarkedYamlOwned,
        lines: &[&str],
        scalars: &HashMap<usize, Scalar>,
        options: InstantiateOptions,
        hydra_objects: &mut Vec<HydraObject>,
    ) -> ConfigValue {
        if node.data.contains_mapping_key(TARGET_KEY) {
            let map = node.data.as_mapping().expect("Expected a mapping node");
            let options = options.with_keys_of(map, scalars);
            let (key_node, value_node) =
                find_entry(map, TARGET_KEY).expect("Expected _target_ key");
            let Some(target_str) = value_node.data.as_str() else {
                return ConfigValue::of(node, scalars);
            };

            let bool_value = |node: &MarkedYamlOwned| bool_of(node, scalars);
            let partial = Self::extract_keyword(map, PARTIAL_KEY, lines, bool_value, false);
            let recursive = Self::extract_keyword(map, RECURSIVE_KEY, lines, bool_value, false);
            let convert = Self::extract_keyword(
                map,
                CONVERT_KEY,
                lines,
                |node| node.data.as_str()?.parse::<ConvertMode>().ok(),
                ConvertMode::None,
            );
            let span = entry_span(key_node, value_node, lines);

            // The target's value range is its text, inside any quotes.
            let value_start = Self::compute_value_start(value_node, lines, span.line);
            let target = HydraParameter {
                value: target_str.to_string(),
                line: span.line,
                invalid: false,
                key_start: span.key_start,
                value_start,
                value_end: value_start + utf16_len(target_str),
            };

            // Create the target immediately to preserve order
            let obj_index = hydra_objects.len();
            hydra_objects.push(HydraObject {
                target,
                parameters: Vec::new(),
                suppressed_rules: HashSet::new(),
                partial,
                recursive,
                convert,
                args: None,
                instantiate_options: options,
            });
            let (parameters, args) =
                Self::extract_parameters(map, lines, scalars, options, hydra_objects);
            hydra_objects[obj_index].parameters = parameters;
            hydra_objects[obj_index].args = args;

            match ConfigValue::of(node, scalars) {
                ConfigValue::Mapping { entries, .. } => ConfigValue::Mapping {
                    entries,
                    node: Some(obj_index),
                },
                other => other,
            }
        } else if let Some(map) = node.data.as_mapping() {
            let options = options.with_keys_of(map, scalars);
            let entries = map
                .iter()
                .filter_map(|(key, value)| {
                    let value =
                        Self::extract_hydra_objects(value, lines, scalars, options, hydra_objects);
                    Some((key.data.as_str()?.to_string(), value))
                })
                .collect();
            ConfigValue::Mapping {
                entries,
                node: None,
            }
        } else if let Some(seq) = node.data.as_sequence() {
            ConfigValue::Sequence(
                seq.iter()
                    .map(|item| {
                        Self::extract_hydra_objects(item, lines, scalars, options, hydra_objects)
                    })
                    .collect(),
            )
        } else {
            ConfigValue::of(node, scalars)
        }
    }

    /// Compute the UTF-16 value_start column for a target value node.
    /// If the value is quoted, skip the opening quote character.
    ///
    /// The column is measured on the value's own line; `key_line` only stands
    /// in if the value has no position (a scalar always has one).
    fn compute_value_start(value_node: &MarkedYamlOwned, lines: &[&str], key_line: u32) -> u32 {
        let line0 = marker_to_line0(value_node.span.start.line(), key_line);
        let cp_col = value_node.span.start.col() as u32;
        let utf16_col = cp_to_utf16_col(lines, line0, cp_col);

        // Check whether the value begins with a quote. saphyr's `index()` is a
        // codepoint offset, not a byte offset, so read the character by
        // codepoint position on the value's own line instead of indexing bytes.
        let line = lines.get(line0 as usize).copied().unwrap_or("");
        if matches!(line.chars().nth(cp_col as usize), Some('"') | Some('\'')) {
            return utf16_col + 1;
        }
        utf16_col
    }

    /// Extract the parameters of a mapping that contains a `_target_` key, keyword arguments
    /// first, and its `_args_` keyword. Nested `_target_` mappings are extracted as nodes, in
    /// the order they appear.
    fn extract_parameters(
        map_entries: &LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
        lines: &[&str],
        scalars: &HashMap<usize, Scalar>,
        options: InstantiateOptions,
        hydra_objects: &mut Vec<HydraObject>,
    ) -> (
        Vec<Parameter>,
        Option<HydraParameter<Option<InlineArgsText>>>,
    ) {
        let mut parameters = Vec::new();
        let mut positional = Vec::new();
        let mut args = None;

        for (key_node, val_node) in map_entries {
            let Some(key_str) = key_node.data.as_str() else {
                continue;
            };
            if key_str == ARGS_KEY {
                let (hp, params) = Self::extract_args_keyword(
                    key_node,
                    val_node,
                    lines,
                    scalars,
                    options,
                    hydra_objects,
                );
                args = Some(hp);
                positional = params;
                continue;
            }
            if HYDRA_KEYWORDS.contains(&key_str) {
                continue;
            }
            let config =
                Self::extract_hydra_objects(val_node, lines, scalars, options, hydra_objects);
            let span = entry_span(key_node, val_node, lines);
            parameters.push(Parameter {
                kind: ArgKind::Keyword {
                    key: key_str.to_string(),
                    key_start: span.key_start,
                },
                value: node_to_yaml_value(val_node, lines, span.line),
                config,
                line: span.line,
                value_range: node_lsp_range(val_node, lines, span.line),
                suppressed_rules: HashSet::new(),
            });
        }

        parameters.extend(positional);
        (parameters, args)
    }

    /// Count positional args and collect keyword keys from a parameter list.
    fn count_param_kinds(parameters: &[Parameter]) -> (u32, Vec<String>) {
        let mut num_args = 0u32;
        let mut kw_keys = Vec::new();
        for p in parameters {
            match &p.kind {
                ArgKind::Positional => num_args += 1,
                ArgKind::Keyword { key, .. } => kw_keys.push(key.clone()),
            }
        }
        (num_args, kw_keys)
    }

    /// Count top-level commas in a slice of a YAML flow sequence.
    ///
    /// Tracks `[]` / `{}` nesting depth and quoted strings so commas inside
    /// nested structures or string literals are not counted.
    fn count_flow_commas(line: &str, start: usize, end: usize) -> u32 {
        let mut depth = 0u32;
        let mut count = 0u32;
        let mut in_quote: Option<char> = None;
        let mut escaped = false;
        for ch in line[start..end].chars() {
            if let Some(q) = in_quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    in_quote = None;
                }
                continue;
            }
            match ch {
                '"' | '\'' => in_quote = Some(ch),
                '[' | '{' => depth += 1,
                ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => count += 1,
                _ => {}
            }
        }
        count
    }

    /// Get completion context at a position by scanning the raw text.
    ///
    /// This is line-based: it reads the key before the line's first `:`, so on
    /// a flow mapping with several entries on one line it can name the wrong
    /// one. It only runs when [`ParsedContent::completion_context_at`] finds no
    /// entry, such as in a document that does not parse.
    pub fn get_completion_context(
        content: &str,
        position: Position,
    ) -> Result<CompletionContext, YamlParseError> {
        let lines: Vec<&str> = content.lines().collect();
        if position.line as usize >= lines.len() {
            return Ok(CompletionContext::Unknown);
        }

        let line = lines[position.line as usize];
        let char_pos = utf16_col_to_byte_offset(line, position.character as usize);
        let prefix = &line[..char_pos];

        // Check if we're completing a _target_ value
        if let Some((target_pos, quote_offset)) = Self::find_valid_target_key(prefix) {
            // Find the colon position after potential whitespace
            let after_target = target_pos + quote_offset + TARGET_KEY.len();
            if let Some(colon_offset) = prefix[after_target..].find(':') {
                let value_start = after_target + colon_offset + 1;
                let partial = prefix[value_start..].trim();
                return Ok(CompletionContext::TargetValue {
                    partial: partial.to_string(),
                });
            }
        }

        // Check if we're completing a parameter key
        // Look for _target_ in previous lines to get context
        if let Ok(Some(target_value)) = Self::find_target_in_scope(content, position) {
            // We're in a scope with a _target_, so we might be completing parameters
            let trimmed = prefix.trim();
            if !trimmed.is_empty() {
                if trimmed.contains(':') {
                    // Likely completing a parameter value
                    let parts: Vec<&str> = trimmed.splitn(2, ':').collect();
                    let param_key = parts[0].trim();
                    let partial_value = parts[1].trim();
                    if let Some(flag) = InstantiateFlag::from_key(param_key) {
                        return Ok(CompletionContext::InstantiateFlagValue {
                            flag,
                            partial: partial_value.to_string(),
                        });
                    }
                    return Ok(CompletionContext::ParameterValue {
                        target: target_value.to_string(),
                        parameter: param_key.to_string(),
                        partial: partial_value.to_string(),
                    });
                } else {
                    // Completing a parameter key
                    return Ok(CompletionContext::ParameterKey {
                        target: target_value.to_string(),
                        partial: trimmed.to_string(),
                    });
                }
            }
        }

        Ok(CompletionContext::Unknown)
    }

    /// Find the `_target_` value in the current scope (same indentation level)
    fn find_target_in_scope(
        content: &str,
        position: Position,
    ) -> Result<Option<&str>, YamlParseError> {
        let lines: Vec<&str> = content.lines().collect();
        if position.line as usize >= lines.len() {
            return Ok(None);
        }

        // Get current indentation level
        let current_line = lines[position.line as usize];
        let current_indent = current_line.len() - current_line.trim_start().len();

        // Search backwards for _target_ at same indentation
        for i in (0..=position.line as usize).rev() {
            let line = lines[i];
            let line_indent = line.len() - line.trim_start().len();

            // If we hit a line with less indentation, we've left the scope
            if line_indent < current_indent && !line.trim().is_empty() {
                break;
            }

            // Check if this line has _target_
            if let Some((target_pos, quote_offset)) = Self::find_valid_target_key(line)
                && line_indent == current_indent
            {
                // Find the colon and extract the value
                let after_target = target_pos + quote_offset + TARGET_KEY.len();
                if let Some(colon_offset) = line[after_target..].find(':') {
                    let after_colon = after_target + colon_offset + 1;
                    let value = line[after_colon..].trim();
                    return Ok(Some(value.trim_matches('"').trim_matches('\'')));
                }
            }
        }

        Ok(None)
    }

    /// Tokenize a _target_ value. With a resolved `shape`, the module
    /// segments are namespaces, the last segment takes the resolved kind, and
    /// the segments between them (a method's owner, or an outer class) are
    /// classes. Without one, everything before the last dot is a namespace and
    /// the last segment's kind is guessed from its spelling.
    fn tokenize_target_value(
        value: &str,
        line: u32,
        start: u32,
        shape: Option<TargetShape>,
        tokens: &mut Vec<HydraSemanticToken>,
    ) {
        let last = value.split('.').count() - 1;
        let module_segments = shape.map_or(last, |s| s.module_segments);
        for (i, segment) in target_segments(value).enumerate() {
            if segment.text.is_empty() {
                continue;
            }
            let token_type = if i == last {
                match shape {
                    Some(shape) => shape.kind.into(),
                    None => Self::symbol_token_type(segment.text),
                }
            } else if i < module_segments {
                SemanticTokenType::Namespace
            } else {
                SemanticTokenType::Class
            };
            tokens.push(HydraSemanticToken {
                line,
                start_char: start + segment.start,
                length: segment.len,
                token_type,
            });
        }
    }

    /// Get token type from name
    /// Heuristic: CamelCase = Class, snake_case = Function
    fn symbol_token_type(name: &str) -> SemanticTokenType {
        if name.chars().next().is_some_and(char::is_uppercase) {
            SemanticTokenType::Class
        } else {
            SemanticTokenType::Function
        }
    }

    /// Tokenize parameter keys and values using stored position data
    fn tokenize_parameters(hydra_object: &HydraObject, tokens: &mut Vec<HydraSemanticToken>) {
        for param in &hydra_object.parameters {
            let ArgKind::Keyword { key, key_start } = &param.kind else {
                continue;
            };

            // Token for parameter key
            tokens.push(HydraSemanticToken {
                line: param.line,
                start_char: *key_start,
                length: utf16_len(key),
                token_type: SemanticTokenType::Parameter,
            });

            // Token(s) for parameter value
            if let YamlValue::Sequence(elements) = &param.value {
                for elem in elements {
                    let length = elem.end.saturating_sub(elem.start);
                    if length == 0 {
                        continue;
                    }
                    let token_type = match &elem.value {
                        YamlValue::Integer(_) | YamlValue::Float(_) => SemanticTokenType::Number,
                        YamlValue::String(_) => SemanticTokenType::String,
                        YamlValue::Bool(_) | YamlValue::Null => SemanticTokenType::Property,
                        YamlValue::Mapping(_) | YamlValue::Sequence(_) => continue,
                    };
                    tokens.push(HydraSemanticToken {
                        line: elem.line,
                        start_char: elem.start,
                        length,
                        token_type,
                    });
                }
            } else if !matches!(param.value, YamlValue::Mapping(_)) {
                let range = param.value_range;
                let length = range.end.character.saturating_sub(range.start.character);
                if range.start.line != range.end.line || length == 0 {
                    continue;
                }
                let token_type = match &param.value {
                    YamlValue::Integer(_) | YamlValue::Float(_) => SemanticTokenType::Number,
                    YamlValue::String(_) => SemanticTokenType::String,
                    YamlValue::Bool(_) => SemanticTokenType::Property,
                    _ => SemanticTokenType::Property,
                };
                tokens.push(HydraSemanticToken {
                    line: range.start.line,
                    start_char: range.start.character,
                    length,
                    token_type,
                });
            }
        }
    }

    /// Tokenize all hydra keyword keys and their values, including `_target_`
    fn tokenize_hydra_keywords(
        hydra_object: &HydraObject,
        shape_of: impl Fn(&str) -> Option<TargetShape>,
        tokens: &mut Vec<HydraSemanticToken>,
    ) {
        // Tokenize _target_ key and value
        let target = &hydra_object.target;
        tokens.push(HydraSemanticToken {
            line: target.line,
            start_char: target.key_start,
            length: utf16_len(TARGET_KEY),
            token_type: SemanticTokenType::Property,
        });
        Self::tokenize_target_value(
            &target.value,
            target.line,
            target.value_start,
            shape_of(&target.value),
            tokens,
        );

        for (keyword, hp) in hydra_object.keywords() {
            let Some(hp) = hp else { continue };
            let value_token_type = match keyword {
                CONVERT_KEY => Some(SemanticTokenType::String),
                // _args_ values are lists, individual elements handled as positional parameters
                ARGS_KEY => None,
                // _partial_ and _recursive_
                _ => Some(SemanticTokenType::Property),
            };
            Self::emit_keyword_tokens(keyword, &hp, value_token_type, tokens);
        }
    }

    /// Emit key and optional value tokens for a hydra keyword.
    fn emit_keyword_tokens<T>(
        keyword: &str,
        hp: &HydraParameter<T>,
        value_token_type: Option<SemanticTokenType>,
        tokens: &mut Vec<HydraSemanticToken>,
    ) {
        // Key token
        tokens.push(HydraSemanticToken {
            line: hp.line,
            start_char: hp.key_start,
            length: utf16_len(keyword),
            token_type: SemanticTokenType::Property,
        });
        // Value token (if applicable and valid)
        if let Some(tt) = value_token_type
            && !hp.invalid
        {
            let length = hp.value_end.saturating_sub(hp.value_start);
            if length > 0 {
                tokens.push(HydraSemanticToken {
                    line: hp.line,
                    start_char: hp.value_start,
                    length,
                    token_type: tt,
                });
            }
        }
    }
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

/// Resolved parameter context returned by [`ParsedContent::parameter_at`].
///
/// Inline `_args_` sequences are resolved to a concrete `Positional` index
/// using the cursor column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedParameterContext {
    Keyword(String),
    /// Positional parameter context from `_args_`.
    Positional {
        index: u32,
        num_args: u32,
        keyword_keys: Vec<String>,
    },
}

/// Represents the context for code completion in a YAML file. The context can be
/// either completing a target value, a parameter key for a specific target, or unknown.
#[derive(Debug, PartialEq, Eq)]
pub enum CompletionContext {
    TargetValue {
        partial: String,
    },
    ParameterKey {
        target: String,
        partial: String,
    },
    ParameterValue {
        target: String,
        parameter: String,
        partial: String,
    },
    /// The value of `_partial_`, `_recursive_` or `_convert_`.
    InstantiateFlagValue {
        flag: InstantiateFlag,
        partial: String,
    },
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::ScalarStyle;

    /// The line of each `_target_` entry, with its object's index.
    fn target_lines(parsed: &ParsedContent) -> HashMap<u32, usize> {
        parsed
            .line_entries
            .iter()
            .flat_map(|(&line, entries)| {
                entries
                    .iter()
                    .filter(|entry| matches!(entry.kind, EntryKind::Target))
                    .map(move |entry| (line, entry.object_index))
            })
            .collect()
    }

    /// The target and parameter context under the cursor.
    fn target_and_parameter(
        parsed: &ParsedContent,
        position: Position,
    ) -> Option<(String, ResolvedParameterContext)> {
        parsed
            .parameter_at(position)
            .map(|(object, context)| (object.target.value.clone(), context))
    }

    fn positional(index: u32, num_args: u32, keyword_keys: &[&str]) -> ResolvedParameterContext {
        ResolvedParameterContext::Positional {
            index,
            num_args,
            keyword_keys: keyword_keys.iter().map(|k| k.to_string()).collect(),
        }
    }

    #[test]
    fn test_semantic_token_index_round_trips_through_the_legend() {
        for index in 0..SEMANTIC_TOKEN_LEGEND.len() as u32 {
            if let Some(token) = SemanticTokenType::from_index(index) {
                assert_eq!(token.to_index(), index);
            }
        }
        // `VARIABLE` is advertised at index 5 but no token type maps to it.
        assert_eq!(
            SEMANTIC_TOKEN_LEGEND[5],
            tower_lsp::lsp_types::SemanticTokenType::VARIABLE
        );
        assert_eq!(SemanticTokenType::from_index(5), None);
        assert_eq!(
            SemanticTokenType::from_index(SEMANTIC_TOKEN_LEGEND.len() as u32),
            None
        );
    }

    #[test]
    fn test_is_hydra_file_with_comment() {
        let content = "# @hydra\nmodel:\n  value: my.Model";
        assert!(YamlParser::is_hydra_file(content));
    }

    #[test]
    fn test_is_hydra_file_with_target() {
        let content = "model:\n  _target_: my.Model\n  param: 123";
        assert!(YamlParser::is_hydra_file(content));
    }

    #[test]
    fn test_parse_simple_config() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        assert_eq!(target_lines(&parsed_content).len(), 1);
        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.parameters.len(), 2);
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(target_lines(&parsed_content).get(&2).unwrap(), &0);
        assert_eq!(hydra_object.target.key_start, 2);
    }

    #[test]
    fn test_parse_nested_config() {
        let content = r#"
model:
  _target_: myproject.Model
  encoder:
    _target_: myproject.Encoder
    layers: 6
  decoder:
    _target_: myproject.Decoder
    layers: 6
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            3,
            "Should have 3 targets total"
        );
        assert_eq!(
            target_lines(&parsed_content).len(),
            3,
            "Line map should have 3 entries"
        );

        let model = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(model.parameters.len(), 2);
        assert_eq!(model.target.line, 2);
        assert_eq!(target_lines(&parsed_content).get(&2).unwrap(), &0);

        let encoder = parsed_content.hydra_objects.get(1).unwrap();
        assert_eq!(encoder.parameters.len(), 1);
        assert_eq!(encoder.target.line, 4);
        assert_eq!(target_lines(&parsed_content).get(&4).unwrap(), &1);

        let decoder = parsed_content.hydra_objects.get(2).unwrap();
        assert_eq!(decoder.parameters.len(), 1);
        assert_eq!(decoder.target.line, 7);
        assert_eq!(target_lines(&parsed_content).get(&7).unwrap(), &2);
    }

    #[test]
    fn test_find_target_at_position_positive() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(2, 15);
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = parsed.target_at_position(position).unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2);
    }

    #[test]
    fn test_find_target_at_position_negative_line() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(1, 2); // Line without _target_
        let parsed = YamlParser::parse(content).unwrap();
        assert!(parsed.target_at_position(position).is_none());
    }

    #[test]
    fn test_find_target_at_position_negative_col_before() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(2, 11); // Column before _target_ value
        let parsed = YamlParser::parse(content).unwrap();
        assert!(parsed.target_at_position(position).is_none());
    }

    #[test]
    fn test_find_target_at_position_negative_col_after() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(2, 27); // Column after _target_
        let parsed = YamlParser::parse(content).unwrap();
        assert!(parsed.target_at_position(position).is_none());
    }

    #[test]
    fn test_get_completion_context_target_value() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(2, 15); // After _target_:
        let context = YamlParser::get_completion_context(content, position).unwrap();
        match context {
            CompletionContext::TargetValue { partial } => {
                assert_eq!(partial, "myp");
            }
            _ => panic!("Expected TargetValue context"),
        }
    }

    #[test]
    fn test_get_completion_context_parameter_key() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(3, 6); // On hidden_size key
        let context = YamlParser::get_completion_context(content, position).unwrap();
        match context {
            CompletionContext::ParameterKey { target, partial } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(partial, "hidd");
            }
            _ => panic!("Expected ParameterKey context"),
        }
    }
    #[test]
    fn test_get_completion_context_parameter_value() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(3, 17);
        let context = YamlParser::get_completion_context(content, position).unwrap();
        match context {
            CompletionContext::ParameterValue {
                target,
                parameter,
                partial,
            } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(parameter, "hidden_size");
                assert_eq!(partial, "25");
            }
            _ => panic!("Expected ParameterValue context"),
        }
    }

    #[test]
    fn test_duplicate_target_values_same_order() {
        // When parameter keys are alphabetically ordered the same as text order
        let content = r#"
config:
  a_model:
    _target_: myproject.Model
    size: 128
  b_model:
    _target_: myproject.Model
    size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            2,
            "Should have 2 targets"
        );
        assert_eq!(
            target_lines(&parsed_content).len(),
            2,
            "Line map should have 2 entries"
        );

        // First occurrence (line 3)
        let first_model = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(first_model.target.value, "myproject.Model");
        assert_eq!(first_model.target.line, 3);
        assert_eq!(target_lines(&parsed_content).get(&3).unwrap(), &0);
        assert_eq!(first_model.target.key_start, 4);
        assert_eq!(first_model.parameters.len(), 1);

        // Check the size value
        if let YamlValue::Integer(val) = &first_model.parameters.first().unwrap().value {
            assert_eq!(*val, 128);
        } else {
            panic!("Expected Integer value");
        }

        // Second occurrence (line 6)
        let second_model = parsed_content.hydra_objects.get(1).unwrap();
        assert_eq!(second_model.target.value, "myproject.Model");
        assert_eq!(second_model.target.line, 6);
        assert_eq!(target_lines(&parsed_content).get(&6).unwrap(), &1);
        assert_eq!(second_model.target.key_start, 4);
        assert_eq!(second_model.parameters.len(), 1);

        // Check the size value
        if let YamlValue::Integer(val) = &second_model.parameters.first().unwrap().value {
            assert_eq!(*val, 256);
        } else {
            panic!("Expected Integer value");
        }
    }

    #[test]
    fn test_duplicate_target_values_reverse_order() {
        // When parameter keys are alphabetically opposite to text order
        let content = r#"
config:
  z_model:
    _target_: myproject.Model
    size: 128
  a_model:
    _target_: myproject.Model
    size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            2,
            "Should have 2 targets"
        );
        assert_eq!(
            target_lines(&parsed_content).len(),
            2,
            "Line map should have 2 entries"
        );
        assert_eq!(target_lines(&parsed_content).get(&3).unwrap(), &0);
        assert_eq!(target_lines(&parsed_content).get(&6).unwrap(), &1);

        let target_at_line_3 = parsed_content.hydra_objects.first().unwrap();
        let target_at_line_6 = parsed_content.hydra_objects.get(1).unwrap();

        // Verify both targets are correct
        if let YamlValue::Integer(val) = &target_at_line_3.parameters.first().unwrap().value {
            assert_eq!(val, &128, "Line 3's target should have size: 128");
        }

        if let YamlValue::Integer(val) = &target_at_line_6.parameters.first().unwrap().value {
            assert_eq!(val, &256, "Line 6's target should have size: 256");
        }
    }

    #[test]
    fn test_target_with_whitespace_before_colon() {
        // Test that we can handle whitespace between _target_ and :
        let content = r#"
model:
  _target_   : myproject.Model
  hidden_size: 256
another:
  _target_	: another.Model
  param: value
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            2,
            "Should have 2 targets"
        );
        assert_eq!(
            target_lines(&parsed_content).len(),
            2,
            "Line map should have 2 entries"
        );

        // First target with spaces before colon
        let first = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(first.target.value, "myproject.Model");
        assert_eq!(first.target.line, 2);
        assert_eq!(first.target.key_start, 2);
        assert_eq!(first.parameters.len(), 1);

        // Second target with tab before colon
        let second = parsed_content.hydra_objects.get(1).unwrap();
        assert_eq!(second.target.value, "another.Model");
        assert_eq!(second.target.line, 5);
        assert_eq!(second.target.key_start, 2);
        assert_eq!(second.parameters.len(), 1);
    }

    #[test]
    fn test_target_with_double_quotes() {
        // Test that we can handle "_target_": syntax
        let content = r#"
model:
  "_target_": myproject.Model
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            1,
            "Should have 1 target"
        );
        assert_eq!(
            target_lines(&parsed_content).len(),
            1,
            "Line map should have 1 entry"
        );

        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2); // Position of opening quote
        assert_eq!(hydra_object.parameters.len(), 1);
    }

    #[test]
    fn test_target_with_single_quotes() {
        // Test that we can handle '_target_': syntax
        let content = r#"
model:
  '_target_': myproject.Model
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            1,
            "Should have 1 target"
        );
        assert_eq!(
            target_lines(&parsed_content).len(),
            1,
            "Line map should have 1 entry"
        );

        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2); // Position of opening quote
        assert_eq!(hydra_object.parameters.len(), 1);
    }

    #[test]
    fn test_target_with_quotes_and_whitespace() {
        // Test that we can handle "_target_" : syntax (quotes + whitespace)
        let content = r#"
model:
  "_target_"  : myproject.Model
  hidden_size: 256
another:
  '_target_'	: another.Model
  param: value
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            2,
            "Should have 2 targets"
        );
        assert_eq!(
            target_lines(&parsed_content).len(),
            2,
            "Line map should have 2 entries"
        );

        let first = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(first.target.value, "myproject.Model");
        assert_eq!(first.target.line, 2);
        assert_eq!(first.target.key_start, 2);

        let second = parsed_content.hydra_objects.get(1).unwrap();
        assert_eq!(second.target.value, "another.Model");
        assert_eq!(second.target.line, 5);
        assert_eq!(second.target.key_start, 2);
    }

    #[test]
    fn test_target_with_comments() {
        // Test that we can handle a commented out _target_
        let content = r#"
training:
  trainer:
    logger:
      # - _target_: package.loggers.Logger
      - _target_: package.debug.Logger
        project_name: my_project
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            1,
            "Should have 1 target"
        );
        assert_eq!(
            target_lines(&parsed_content).len(),
            1,
            "Line map should have 1 entry"
        );

        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "package.debug.Logger");
        assert_eq!(hydra_object.target.line, 5);
        assert_eq!(hydra_object.target.key_start, 8);
    }

    #[test]
    fn test_empty_target_value() {
        // Test that we can handle _target_: with empty value
        let content = r#"
model:
  _target_:
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            0,
            "Should have 0 targets"
        );
    }

    #[test]
    fn test_empty_target_value_with_one_valid() {
        // Test that we can handle _target_: with empty value among valid targets
        let content = r#"
model:
  _target_:
  hidden_size: 256
another:
  _target_: myproject.Model
  param: value
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            1,
            "Should have 1 target"
        );
        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 5);
        assert_eq!(hydra_object.target.key_start, 2);
    }

    #[test]
    fn test_commented_out_target_value() {
        // Test that we can handle _target_: with commented value
        let content = r#"
model:
  _target_: # comment
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            0,
            "Should have 0 targets"
        );
    }

    #[test]
    fn test_commented_out_target_value_with_one_valid() {
        // Test that we can handle _target_: with commented value among valid targets
        let content = r#"
model:
  _target_: # comment
  hidden_size: 256
another:
  _target_: myproject.Model
  param: value
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            1,
            "Should have 1 target"
        );
        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 5);
        assert_eq!(hydra_object.target.key_start, 2);
    }

    #[test]
    fn test_is_hydra_file_with_quoted_target() {
        let content = "model:\n  \"_target_\": my.Model\n  param: 123";
        assert!(YamlParser::is_hydra_file(content));

        let content2 = "model:\n  '_target_': my.Model\n  param: 123";
        assert!(YamlParser::is_hydra_file(content2));
    }

    #[test]
    fn test_find_target_at_position_with_quotes() {
        let content = r#"
model:
  "_target_": myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(2, 20); // In the value part
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = parsed.target_at_position(position).unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2); // Position of opening quote
    }

    #[test]
    fn test_find_valid_target_key_after_multibyte_whitespace() {
        // U+00A0 is two bytes long.
        assert_eq!(
            YamlParser::find_valid_target_key("\u{a0}'_target_': x"),
            Some((2, 1))
        );
    }

    #[test]
    fn test_is_hydra_file_with_whitespace_in_target() {
        let content = "model:\n  _target_  : my.Model\n  param: 123";
        assert!(YamlParser::is_hydra_file(content));
    }

    #[test]
    fn test_find_target_at_position_with_whitespace() {
        let content = r#"
model:
  _target_   : myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(2, 20); // In the value part
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = parsed.target_at_position(position).unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2);
    }

    #[test]
    fn test_invalid_quote_opening_only() {
        // Test that YAML parser rejects "_target_: (opening quote but no closing quote)
        let content = r#"
model:
  "_target_: myproject.Model
  hidden_size: 256
"#;
        let result = YamlParser::parse(content);
        assert!(
            result.is_err(),
            "Should fail to parse YAML with unclosed quote"
        );
    }

    #[test]
    fn test_invalid_quote_closing_only() {
        // Test that we reject _target_": (closing quote but no opening quote)
        let content = r#"
model:
  _target_": myproject.Model
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        // Should not find the target because there's an unexpected quote
        assert_eq!(
            parsed_content.hydra_objects.len(),
            0,
            "Should not find target with invalid closing quote"
        );
    }

    #[test]
    fn test_mismatched_quotes() {
        // Test that YAML parser rejects "_target_': (mismatched quotes)
        let content = r#"
model:
  "_target_': myproject.Model
  hidden_size: 256
"#;
        let result = YamlParser::parse(content);
        assert!(
            result.is_err(),
            "Should fail to parse YAML with mismatched quotes"
        );
    }

    #[test]
    fn test_is_hydra_file_with_invalid_quotes() {
        // Opening quote only - this is invalid YAML but we should still not detect it as valid _target_
        let content1 = "model:\n  \"_target_: my.Model\n  param: 123";
        assert!(
            !YamlParser::is_hydra_file(content1),
            "Should not detect opening quote only"
        );

        // Closing quote only - this should not match our pattern
        let content2 = "model:\n  _target_\": my.Model\n  param: 123";
        assert!(
            !YamlParser::is_hydra_file(content2),
            "Should not detect closing quote only"
        );
    }

    #[test]
    fn test_target_value_with_double_quotes() {
        // Test that we handle quoted values: _target_: "myproject.Model"
        let content = r#"
model:
  _target_: "myproject.Model"
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        // value_start should point to the first character of the actual value (after the quote)
        assert_eq!(hydra_object.target.value_start, 13); // Position after opening quote
    }

    #[test]
    fn test_target_value_with_single_quotes() {
        // Test that we handle quoted values: _target_: 'myproject.Model'
        let content = r#"
model:
  _target_: 'myproject.Model'
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        // value_start should point to the first character of the actual value (after the quote)
        assert_eq!(hydra_object.target.value_start, 13); // Position after opening quote
    }

    #[test]
    fn test_quoted_key_and_quoted_value() {
        // Test both key and value quoted: "_target_": "myproject.Model"
        let content = r#"
model:
  "_target_": "myproject.Model"
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2); // Position of opening quote of key
        // value_start should point to after the opening quote of the value
        assert_eq!(hydra_object.target.value_start, 15); // Position after opening quote of value
    }

    #[test]
    fn test_find_target_at_position_with_quoted_value() {
        let content = r#"
model:
  _target_: "myproject.Model"
  hidden_size: 256
"#;
        // Position in the middle of the value (inside quotes)
        let position = Position::new(2, 20);
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = parsed.target_at_position(position).unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
    }

    /// The `(start, length, type)` of each token `tokenize_target_value`
    /// emits for `value` at column 10.
    fn target_value_tokens(
        value: &str,
        shape: Option<TargetShape>,
    ) -> Vec<(u32, u32, SemanticTokenType)> {
        let mut tokens = Vec::new();
        YamlParser::tokenize_target_value(value, 0, 10, shape, &mut tokens);
        tokens
            .iter()
            .map(|t| (t.start_char, t.length, t.token_type))
            .collect()
    }

    fn shape(module_segments: usize, kind: TargetSymbolKind) -> Option<TargetShape> {
        Some(TargetShape {
            module_segments,
            kind,
        })
    }

    #[test]
    fn test_tokenize_target_value_with_resolved_shapes() {
        use SemanticTokenType::{Class, Function, Method, Namespace};

        assert_eq!(
            target_value_tokens("functools.partial", shape(1, TargetSymbolKind::Class)),
            [(10, 9, Namespace), (20, 7, Class)]
        );
        assert_eq!(
            target_value_tokens("pkg.MakeModel", shape(1, TargetSymbolKind::Function)),
            [(10, 3, Namespace), (14, 9, Function)]
        );
        assert_eq!(
            target_value_tokens(
                "transformers.AutoModel.from_pretrained",
                shape(1, TargetSymbolKind::Method)
            ),
            [(10, 12, Namespace), (23, 9, Class), (33, 15, Method)]
        );
        assert_eq!(
            target_value_tokens("pkg.mod.Outer.Inner", shape(2, TargetSymbolKind::Class)),
            [
                (10, 3, Namespace),
                (14, 3, Namespace),
                (18, 5, Class),
                (24, 5, Class)
            ]
        );
    }

    #[test]
    fn test_tokenize_target_value_falls_back_to_spelling() {
        use SemanticTokenType::{Class, Function, Namespace};

        assert_eq!(
            target_value_tokens("functools.partial", None),
            [(10, 9, Namespace), (20, 7, Function)]
        );
        assert_eq!(
            target_value_tokens("pkg.Outer.Inner", None),
            [(10, 3, Namespace), (14, 5, Namespace), (20, 5, Class)]
        );
        assert_eq!(target_value_tokens("Model", None), [(10, 5, Class)]);
        assert_eq!(
            target_value_tokens("pkg.", None),
            [(10, 3, Namespace)],
            "an empty segment gets no token"
        );
    }

    #[test]
    fn test_semantic_tokens_simple_target() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let tokens = YamlParser::parse(content)
            .unwrap()
            .extract_semantic_tokens(|_| None);

        // Should have tokens for: "myproject" (namespace), "Model" (class),
        // "hidden_size" (parameter), "256" (number)
        assert!(tokens.len() >= 4, "Should have at least 4 tokens");

        // Check module namespace token
        let namespace_token = tokens
            .iter()
            .find(|t| t.line == 2 && t.token_type == SemanticTokenType::Namespace)
            .expect("Should have namespace token");
        assert_eq!(namespace_token.length, "myproject".len() as u32);

        // Check class name token
        let class_token = tokens
            .iter()
            .find(|t| t.line == 2 && t.token_type == SemanticTokenType::Class)
            .expect("Should have class token");
        assert_eq!(class_token.length, "Model".len() as u32);

        // Check parameter key token
        let param_token = tokens
            .iter()
            .find(|t| t.line == 3 && t.token_type == SemanticTokenType::Parameter)
            .expect("Should have parameter token");
        assert_eq!(param_token.length, "hidden_size".len() as u32);

        // Check number value token
        let number_token = tokens
            .iter()
            .find(|t| t.line == 3 && t.token_type == SemanticTokenType::Number)
            .expect("Should have number token");
        assert_eq!(number_token.length, "256".len() as u32);
    }

    #[test]
    fn test_semantic_tokens_nested_module() {
        let content = r#"
model:
  _target_: my.project.models.Transformer
  layers: 12
"#;
        let tokens = YamlParser::parse(content)
            .unwrap()
            .extract_semantic_tokens(|_| None);

        // Should have 3 namespace tokens (my, project, models) and 1 class token (Transformer)
        let namespace_tokens: Vec<_> = tokens
            .iter()
            .filter(|t| t.line == 2 && t.token_type == SemanticTokenType::Namespace)
            .collect();
        assert_eq!(namespace_tokens.len(), 3, "Should have 3 namespace tokens");

        let class_tokens: Vec<_> = tokens
            .iter()
            .filter(|t| t.line == 2 && t.token_type == SemanticTokenType::Class)
            .collect();
        assert_eq!(class_tokens.len(), 1, "Should have 1 class token");
    }

    #[test]
    fn test_semantic_tokens_function_target() {
        let content = r#"
func:
  _target_: my.module.create_model
  config: test
"#;
        let tokens = YamlParser::parse(content)
            .unwrap()
            .extract_semantic_tokens(|_| None);

        // Function name (lowercase) should be tokenized as Function
        let function_tokens: Vec<_> = tokens
            .iter()
            .filter(|t| t.line == 2 && t.token_type == SemanticTokenType::Function)
            .collect();
        assert_eq!(function_tokens.len(), 1, "Should have 1 function token");
        assert_eq!(function_tokens[0].length, "create_model".len() as u32);
    }

    #[test]
    fn test_semantic_tokens_lsp_encoding() {
        let content = r#"
model:
  _target_: myproject.Model
  size: 100
"#;
        let tokens = YamlParser::parse(content)
            .unwrap()
            .extract_semantic_tokens(|_| None);
        let lsp_tokens = HydraSemanticToken::to_lsp_tokens(&tokens);

        // Should have tokens in LSP format
        assert!(!lsp_tokens.is_empty(), "Should have LSP tokens");

        // First token should have delta_line relative to start (0)
        assert_eq!(
            lsp_tokens[0].delta_line, 2,
            "First token should be on line 2"
        );

        // Tokens on same line should have delta_line = 0
        if lsp_tokens.len() > 1 {
            // Find two consecutive tokens on the same line
            for i in 1..lsp_tokens.len() {
                let prev_line = lsp_tokens[..i].iter().fold(0, |acc, t| acc + t.delta_line);
                let curr_line = lsp_tokens[..=i].iter().fold(0, |acc, t| acc + t.delta_line);

                if prev_line == curr_line {
                    assert_eq!(
                        lsp_tokens[i].delta_line, 0,
                        "Token on same line should have delta_line = 0"
                    );
                    break;
                }
            }
        }
    }

    #[test]
    fn test_semantic_tokens_string_values() {
        let content = r#"
model:
  _target_: myproject.Model
  name: "test_model"
  path: '/tmp/model'
"#;
        let tokens = YamlParser::parse(content)
            .unwrap()
            .extract_semantic_tokens(|_| None);

        // Should have string tokens for both quoted strings
        let string_tokens: Vec<_> = tokens
            .iter()
            .filter(|t| t.token_type == SemanticTokenType::String)
            .collect();
        assert!(
            string_tokens.len() >= 2,
            "Should have at least 2 string tokens"
        );
    }

    /// A flow mapping value gets no token of its own, so it does not overlap the tokens of
    /// a node nested in it.
    #[test]
    fn test_semantic_tokens_skip_mapping_values() {
        let content = "m:\n  _target_: pkg.f\n  model: {_target_: pkg.A, x: 1}\n";
        let tokens = YamlParser::parse(content)
            .unwrap()
            .extract_semantic_tokens(|_| None);
        assert!(
            !tokens.iter().any(|t| t.line == 2 && t.start_char == 9),
            "{tokens:?}"
        );
    }

    /// A Hydra object inside a list parameter emits its own tokens, so the list
    /// element gets none that would overlap them.
    #[test]
    fn test_semantic_tokens_do_not_overlap_for_list_targets() {
        let content = "outer:\n  _target_: pkg.Outer\n  items:\n    - _target_: pkg.ItemA\n    - _target_: pkg.ItemB\n      size: 3\n    - 4\n";
        let mut tokens = YamlParser::parse(content)
            .unwrap()
            .extract_semantic_tokens(|_| None);
        tokens.sort_by_key(|t| (t.line, t.start_char));
        for pair in tokens.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            assert!(
                a.line != b.line || a.start_char + a.length <= b.start_char,
                "overlapping tokens {a:?} and {b:?} in {tokens:?}"
            );
        }
        for line in [3, 4] {
            assert!(
                tokens.iter().any(|t| t.line == line
                    && t.start_char == 20
                    && t.token_type == SemanticTokenType::Class),
                "{tokens:?}"
            );
        }
        assert!(
            tokens.iter().any(|t| t.line == 6
                && t.start_char == 6
                && t.token_type == SemanticTokenType::Number),
            "{tokens:?}"
        );
    }

    #[test]
    fn test_find_valid_target_with_whitespace_prefix() {
        // Valid: whitespace before _target_
        let yaml = "  _target_: some.module.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        let yaml = "    _target_: another.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        let yaml = "\t_target_: tab.Class";
        assert!(YamlParser::is_hydra_file(yaml));
    }

    #[test]
    fn test_find_valid_target_with_list_item() {
        // Valid: dash with space before _target_
        let yaml = "- _target_: some.module.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        let yaml = "  - _target_: another.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        let yaml = "    - _target_: nested.Class";
        assert!(YamlParser::is_hydra_file(yaml));
    }

    #[test]
    fn test_find_valid_target_with_quotes() {
        // Valid: quoted _target_ with whitespace prefix
        let yaml = "  \"_target_\": some.module.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        let yaml = "  '_target_': another.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        // Valid: quoted _target_ with list item
        let yaml = "- \"_target_\": some.module.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        let yaml = "  - '_target_': another.Class";
        assert!(YamlParser::is_hydra_file(yaml));
    }

    #[test]
    fn test_invalid_target_with_invalid_prefix() {
        // Invalid: non-whitespace before _target_
        let yaml = "key_target_: some.module.Class";
        assert!(!YamlParser::is_hydra_file(yaml));

        let yaml = "my_target_: another.Class";
        assert!(!YamlParser::is_hydra_file(yaml));

        let yaml = "some_prefix_target_: test.Class";
        assert!(!YamlParser::is_hydra_file(yaml));
    }

    #[test]
    fn test_invalid_target_with_double_dash() {
        // Invalid: double dash (not valid YAML list marker)
        let yaml = "-- _target_: some.module.Class";
        assert!(!YamlParser::is_hydra_file(yaml));

        let yaml = "  -- _target_: another.Class";
        assert!(!YamlParser::is_hydra_file(yaml));
    }

    #[test]
    fn test_invalid_target_with_dash_no_space() {
        // Invalid: dash without space after it
        let yaml = "-_target_: some.module.Class";
        assert!(!YamlParser::is_hydra_file(yaml));

        let yaml = "  -_target_: another.Class";
        assert!(!YamlParser::is_hydra_file(yaml));
    }

    #[test]
    fn test_invalid_target_with_dash_multiple_spaces() {
        // Note: multiple spaces after dash should still be valid (just whitespace)
        let yaml = "-  _target_: some.module.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        let yaml = "  -   _target_: another.Class";
        assert!(YamlParser::is_hydra_file(yaml));
    }

    #[test]
    fn test_valid_target_commented_out() {
        // Invalid: commented out _target_
        let yaml = "  # _target_: some.module.Class";
        assert!(!YamlParser::is_hydra_file(yaml));

        let yaml = "# - _target_: another.Class";
        assert!(!YamlParser::is_hydra_file(yaml));
    }

    #[test]
    fn test_multiline_yaml_with_valid_targets() {
        let yaml = r#"
config:
  _target_: some.module.Class
  param1: value1

items:
  - _target_: first.Item
    value: 1
  - _target_: second.Item
    value: 2
"#;
        assert!(YamlParser::is_hydra_file(yaml));

        // Parse and verify all targets are found
        let result = YamlParser::parse(yaml);
        assert!(result.is_ok());
        let parsed_content = result.unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 3); // config._target_, items[0]._target_, items[1]._target_
    }

    #[test]
    fn test_multiline_yaml_with_invalid_targets() {
        let yaml = r#"
config:
  prefix_target_: some.module.Class
  param1: value1

items:
  key_target_: not.a.valid.Target
"#;
        assert!(!YamlParser::is_hydra_file(yaml));
    }

    #[test]
    fn test_mixed_valid_and_invalid_targets() {
        // This has one valid target and one invalid (as part of a key name)
        let yaml = r#"
valid:
  _target_: some.module.Class

invalid_target_key: this is not a target
"#;
        // Should detect as hydra file because of the valid _target_
        assert!(YamlParser::is_hydra_file(yaml));

        let result = YamlParser::parse(yaml);
        assert!(result.is_ok());
        let parsed_content = result.unwrap();
        // Should only find the one valid target
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        assert_eq!(
            parsed_content.hydra_objects[0].target.value,
            "some.module.Class"
        );
    }

    #[test]
    fn test_edge_case_target_at_start_of_file() {
        // Valid: _target_ at very start of file (no indentation)
        let yaml = "_target_: some.module.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        let result = YamlParser::parse(yaml);
        assert!(result.is_ok());
        let parsed_content = result.unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        assert_eq!(
            parsed_content.hydra_objects[0].target.value,
            "some.module.Class"
        );
    }

    #[test]
    fn test_edge_case_list_at_start_of_file() {
        // Valid: list item with _target_ at start of file
        let yaml = "- _target_: some.module.Class";
        assert!(YamlParser::is_hydra_file(yaml));

        let result = YamlParser::parse(yaml);
        assert!(result.is_ok());
        let parsed_content = result.unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        assert_eq!(
            parsed_content.hydra_objects[0].target.value,
            "some.module.Class"
        );
    }

    #[test]
    fn test_parse_nested_sibling_targets() {
        let content = r#"
training:
  lightning_module:
    _target_: made.up.Module

    metrics:
      accuracy:
        _target_: DataLoader
        batch_size: 2

    partial_optimizer:
      _target_: made.up.mod
"#;
        let parsed_content = YamlParser::parse(content).unwrap();

        assert_eq!(
            parsed_content.hydra_objects.len(),
            3,
            "Should have 3 targets total"
        );

        // Expected order based on document line order
        assert_eq!(
            parsed_content.hydra_objects[0].target.value, "made.up.Module",
            "First target should be made.up.Module"
        );
        assert_eq!(
            parsed_content.hydra_objects[0].target.line, 3,
            "First target should be on line 3"
        );

        assert_eq!(
            parsed_content.hydra_objects[1].target.value, "DataLoader",
            "Second target should be DataLoader"
        );
        assert_eq!(
            parsed_content.hydra_objects[1].target.line, 7,
            "Second target should be on line 7"
        );

        assert_eq!(
            parsed_content.hydra_objects[2].target.value, "made.up.mod",
            "Third target should be made.up.mod"
        );
        assert_eq!(
            parsed_content.hydra_objects[2].target.line, 11,
            "Third target should be on line 11"
        );
    }

    #[test]
    fn test_params_before_target_get_correct_lines() {
        let content = r#"
my_module:
  bap: false
  # comment
  boop: true
  _target_: myproject.Model
  beep: 42
  # comment
  another: 123
  # comment
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        let hydra_object = &parsed_content.hydra_objects[0];
        assert_eq!(hydra_object.target.line, 5);

        // Verify each parameter has the correct line
        let find_param = |key: &str| {
            hydra_object
                .parameters
                .iter()
                .find(|p| p.key() == Some(key))
                .unwrap()
        };
        assert_eq!(find_param("bap").line, 2, "bap should be on line 2");
        assert_eq!(find_param("boop").line, 4, "boop should be on line 4");
        assert_eq!(find_param("beep").line, 6, "beep should be on line 6");
        assert_eq!(find_param("another").line, 8, "another should be on line 8");
    }

    #[test]
    fn test_params_only_before_target() {
        let content = r#"
my_module:
  shuffle: true
  batch_size: 32
  _target_: myproject.Model
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        let hydra_object = &parsed_content.hydra_objects[0];

        let find_param = |key: &str| {
            hydra_object
                .parameters
                .iter()
                .find(|p| p.key() == Some(key))
                .unwrap()
        };
        assert_eq!(find_param("shuffle").line, 2, "shuffle should be on line 2");
        assert_eq!(
            find_param("batch_size").line,
            3,
            "batch_size should be on line 3"
        );
    }

    // ==================== parsing _partial_ tests ====================
    #[test]
    fn test_partial_true_sets_is_partial_and_excludes_parameter() {
        let content = r#"
model:
  _target_: myproject.Model
  _partial_: true
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = &parsed_content.hydra_objects[0];
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert!(
            hydra_object
                .partial
                .as_ref()
                .is_some_and(|p| !p.invalid && p.value),
            "Expected partial=true when _partial_: true"
        );
        assert!(
            hydra_object
                .parameters
                .iter()
                .all(|p| p.key() != Some(PARTIAL_KEY)),
            "_partial_ should not be included in parameters"
        );

        let hidden = hydra_object
            .parameters
            .iter()
            .find(|p| p.key() == Some("hidden_size"))
            .expect("Expected hidden_size parameter");
        assert_eq!(hidden.line, 4);
        match &hidden.value {
            YamlValue::Integer(v) => assert_eq!(*v, 256),
            _ => panic!("Expected Integer value for hidden_size"),
        }
    }

    #[test]
    fn test_partial_before_target_still_applies() {
        let content = r#"
model:
  _partial_: true
  _target_: myproject.Model
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = &parsed_content.hydra_objects[0];
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 3, "_target_ should be on line 3");
        assert!(
            hydra_object
                .partial
                .as_ref()
                .is_some_and(|p| !p.invalid && p.value),
            "Expected partial=true when _partial_ precedes _target_"
        );
        assert!(
            hydra_object
                .parameters
                .iter()
                .all(|p| p.key() != Some(PARTIAL_KEY)),
            "_partial_ should not be included in parameters"
        );
    }

    #[test]
    fn test_partial_false_or_missing_defaults_to_false() {
        // Missing _partial_
        let content_missing = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let parsed_missing = YamlParser::parse(content_missing).unwrap();
        assert_eq!(parsed_missing.hydra_objects.len(), 1);
        assert!(
            parsed_missing.hydra_objects[0].partial.is_none(),
            "Expected partial=None when _partial_ is absent"
        );

        // Explicit _partial_: false
        let content_false = r#"
model:
  _target_: myproject.Model
  _partial_: false
  hidden_size: 256
"#;
        let parsed_false = YamlParser::parse(content_false).unwrap();
        assert_eq!(parsed_false.hydra_objects.len(), 1);
        assert!(
            parsed_false.hydra_objects[0]
                .partial
                .as_ref()
                .is_some_and(|p| !p.value),
            "Expected partial.value=false when _partial_: false"
        );
    }

    #[test]
    fn test_partial_non_bool_value_is_treated_as_false() {
        // Quoted "true" is a string, not a YAML bool.
        let content = r#"
model:
  _target_: myproject.Model
  _partial_: "true"
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = &parsed_content.hydra_objects[0];
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert!(
            hydra_object.partial.as_ref().is_some_and(|p| p.invalid),
            "Expected partial.invalid=true when _partial_ is a string"
        );
    }

    #[test]
    fn test_partial_does_not_create_target_without_target_key() {
        let content = r#"
model:
  _partial_: true
  hidden_size: 256
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            0,
            "Should not create a target when _target_ is missing"
        );
    }

    #[test]
    fn test_partial_in_list_items() {
        let content = r#"
items:
  - _target_: a.b.C
    _partial_: true
  - _partial_: true
    _target_: a.b.D
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(
            parsed_content.hydra_objects.len(),
            2,
            "Should find two list item targets"
        );

        let first = &parsed_content.hydra_objects[0];
        assert_eq!(first.target.value, "a.b.C");
        assert_eq!(first.target.line, 2);
        assert_eq!(first.target.key_start, 4, "Key should start after `  - `");
        assert!(
            first
                .partial
                .as_ref()
                .is_some_and(|p| !p.invalid && p.value)
        );

        let second = &parsed_content.hydra_objects[1];
        assert_eq!(second.target.value, "a.b.D");
        assert_eq!(second.target.line, 5);
        assert_eq!(
            second.target.key_start, 4,
            "Key should start after indentation for list item mapping"
        );
        assert!(
            second
                .partial
                .as_ref()
                .is_some_and(|p| !p.invalid && p.value)
        );
    }

    #[test]
    fn test_partial_nested_targets_independent_flags() {
        let content = r#"
outer:
  _target_: pkg.Outer
  _partial_: true
  inner:
    _target_: pkg.Inner
    _partial_: false
"#;
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 2);

        let outer = &parsed_content.hydra_objects[0];
        assert_eq!(outer.target.value, "pkg.Outer");
        assert!(
            outer
                .partial
                .as_ref()
                .is_some_and(|p| !p.invalid && p.value)
        );

        let inner = &parsed_content.hydra_objects[1];
        assert_eq!(inner.target.value, "pkg.Inner");
        assert!(inner.partial.as_ref().is_some_and(|p| !p.value));
    }

    // ==================== suppression comment tests ====================

    #[test]
    fn test_file_suppression_in_header() {
        let content = "\
# hydrust: ignore[missing-argument, unknown-argument]
# @hydra
db:
  _target_: my_module.DB
  host: localhost
";
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        assert!(
            parsed_content
                .file_suppressions
                .contains(&DiagnosticRule::MissingArgument)
        );
        assert!(
            parsed_content
                .file_suppressions
                .contains(&DiagnosticRule::UnknownArgument)
        );
        assert!(parsed_content.hydra_objects[0].suppressed_rules.is_empty());
    }

    #[test]
    fn test_file_suppression_with_blanks_in_header() {
        let content = "\
# hydrust: ignore[unresolved-import]

# @hydra

db:
  _target_: my_module.DB
";
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        assert!(
            parsed_content
                .file_suppressions
                .contains(&DiagnosticRule::UnresolvedImport)
        );
    }

    #[test]
    fn test_inline_suppression_on_target_line() {
        let content = "\
db:
  _target_: my_module.DB # hydrust: ignore[invalid-hydra-parameter]
  host: localhost
";
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        assert!(
            parsed_content.hydra_objects[0]
                .suppressed_rules
                .contains(&DiagnosticRule::InvalidHydraParameter)
        );
        assert!(parsed_content.file_suppressions.is_empty());
    }

    #[test]
    fn test_inline_suppression_on_parameter_line() {
        let content = "\
db:
  _target_: my_module.DB
  host: localhost # hydrust: ignore[unknown-argument]
";
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        let param = parsed_content.hydra_objects[0]
            .parameters
            .iter()
            .find(|p| p.key() == Some("host"))
            .unwrap();
        assert!(
            param
                .suppressed_rules
                .contains(&DiagnosticRule::UnknownArgument)
        );
    }

    #[test]
    fn test_suppression_comment_after_content_not_file_wide() {
        // A suppression comment that appears after YAML content starts
        // should NOT be treated as file-wide.
        let content = "\
db:
  _target_: my_module.DB
# hydrust: ignore[missing-argument]
  host: localhost
";
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        assert!(parsed_content.file_suppressions.is_empty());
    }

    #[test]
    fn test_invalid_suppression_rule_ignored() {
        let content = "\
# hydrust: ignore[fake-rule]
db:
  _target_: my_module.DB
";
        let parsed_content = YamlParser::parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);
        assert!(parsed_content.file_suppressions.is_empty());
    }
    #[test]
    fn test_file_suppression_multiple_header_comment_lines() {
        let content = "\
# hydrust: ignore[missing-argument]
  # hydrust: ignore[unknown-argument]
# @hydra

db:
  _target_: my_module.DB
  host: localhost
";
        let parsed_content = YamlParser::parse(content).unwrap();
        assert!(
            parsed_content
                .file_suppressions
                .contains(&DiagnosticRule::MissingArgument)
        );
        assert!(
            parsed_content
                .file_suppressions
                .contains(&DiagnosticRule::UnknownArgument)
        );
    }

    #[test]
    fn test_parameter_at_on_param() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let position = Position::new(3, 5); // on hidden_size line
        let parsed = YamlParser::parse(content).unwrap();
        let (target_value, param_ctx) = target_and_parameter(&parsed, position).unwrap();
        assert_eq!(target_value, "myproject.Model");
        assert_eq!(
            param_ctx,
            ResolvedParameterContext::Keyword("hidden_size".to_string())
        );
    }

    #[test]
    fn test_parameter_at_on_target() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(2, 10); // on _target_ line
        let parsed = YamlParser::parse(content).unwrap();
        assert!(target_and_parameter(&parsed, position).is_none());
    }

    #[test]
    fn test_parameter_at_second_target() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
optimizer:
  _target_: myproject.Optimizer
  lr: 0.001
"#;
        // Cursor on lr line (parameter of second target)
        let parsed = YamlParser::parse(content).unwrap();
        let (target_value, param_ctx) = target_and_parameter(&parsed, Position::new(6, 5)).unwrap();
        assert_eq!(target_value, "myproject.Optimizer");
        assert_eq!(
            param_ctx,
            ResolvedParameterContext::Keyword("lr".to_string())
        );
    }

    #[test]
    fn test_parameter_at_unrelated() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
"#;
        let position = Position::new(1, 2); // on "model:" line
        let parsed = YamlParser::parse(content).unwrap();
        assert!(target_and_parameter(&parsed, position).is_none());
    }

    #[test]
    fn test_parameter_at_positional_arg() {
        let content = r#"
model:
  _target_: myproject.Model
  _args_:
    - 10
    - 20
    - 30
  param: value
"#;
        let parsed = YamlParser::parse(content).unwrap();
        // Cursor on first positional arg (line 4: "    - 10")
        let (target_value, param_ctx) = target_and_parameter(&parsed, Position::new(4, 5)).unwrap();
        assert_eq!(target_value, "myproject.Model");
        assert_eq!(param_ctx, positional(0, 3, &["param"]));

        // Cursor on second positional arg (line 5: "    - 20")
        let (_, param_ctx) = target_and_parameter(&parsed, Position::new(5, 5)).unwrap();
        assert_eq!(param_ctx, positional(1, 3, &["param"]));

        // Cursor on third positional arg (line 6: "    - 30")
        let (_, param_ctx) = target_and_parameter(&parsed, Position::new(6, 5)).unwrap();
        assert_eq!(param_ctx, positional(2, 3, &["param"]));

        // Cursor on keyword param (line 7: "  param: value")
        let (_, param_ctx) = target_and_parameter(&parsed, Position::new(7, 5)).unwrap();
        assert_eq!(
            param_ctx,
            ResolvedParameterContext::Keyword("param".to_string())
        );
    }

    // ==================== Hydra Keyword Tests ====================

    #[test]
    fn test_recursive_true_parsed() {
        let content = r#"
model:
  _target_: myproject.Model
  _recursive_: true
  param: 1
"#;
        let parsed = YamlParser::parse(content).unwrap();
        assert_eq!(parsed.hydra_objects.len(), 1);
        let hydra_object = &parsed.hydra_objects[0];
        let rec = hydra_object
            .recursive
            .as_ref()
            .expect("recursive should be present");
        assert!(rec.value);
        assert!(!rec.invalid);
        // _recursive_ should not appear as a parameter
        assert!(
            hydra_object
                .parameters
                .iter()
                .all(|p| p.key() != Some("_recursive_"))
        );
        assert_eq!(hydra_object.parameters.len(), 1);
    }

    #[test]
    fn test_recursive_false_parsed() {
        let content = r#"
model:
  _target_: myproject.Model
  _recursive_: false
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let rec = hydra_object
            .recursive
            .as_ref()
            .expect("recursive should be present");
        assert!(!rec.value);
        assert!(!rec.invalid);
    }

    #[test]
    fn test_recursive_invalid_value() {
        let content = r#"
model:
  _target_: myproject.Model
  _recursive_: "yes"
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let rec = hydra_object
            .recursive
            .as_ref()
            .expect("recursive should be present");
        assert!(rec.invalid);
    }

    #[test]
    fn test_partial_and_recursive_read_yaml_1_1_bools() {
        for (text, expected) in [
            ("yes", Some(true)),
            ("On", Some(true)),
            ("no", Some(false)),
            ("OFF", Some(false)),
            ("\"yes\"", None),
            ("'off'", None),
            ("y", None),
        ] {
            let content = format!(
                "model:\n  _target_: myproject.Model\n  _partial_: {text}\n  _recursive_: {text}\n"
            );
            let parsed = YamlParser::parse(&content).unwrap();
            let object = &parsed.hydra_objects[0];
            for (keyword, hp) in [
                ("_partial_", &object.partial),
                ("_recursive_", &object.recursive),
            ] {
                let hp = hp.as_ref().unwrap();
                let read = (!hp.invalid).then_some(hp.value);
                assert_eq!(read, expected, "{keyword}: {text}");
            }
        }
    }

    #[test]
    fn test_yaml_1_1_recursive_is_inherited() {
        let content = "\
root:
  _target_: pkg.A
  _recursive_: off
  b:
    _target_: pkg.B
  c:
    _recursive_: yes
    d:
      _target_: pkg.D
";
        let entry = |target: &str, recursive| (target.to_string(), None, recursive);
        assert_eq!(
            instantiate_options(content),
            [
                entry("pkg.A", Some(false)),
                entry("pkg.B", Some(false)),
                entry("pkg.D", Some(true)),
            ]
        );
    }

    #[test]
    fn test_convert_valid_values() {
        for mode_str in ConvertMode::variants() {
            let content = format!(
                "\nmodel:\n  _target_: myproject.Model\n  _convert_: {}\n",
                mode_str
            );
            let parsed = YamlParser::parse(&content).unwrap();
            let hydra_object = &parsed.hydra_objects[0];
            let conv = hydra_object
                .convert
                .as_ref()
                .unwrap_or_else(|| panic!("Should parse _convert_: {}", mode_str));
            assert!(!conv.invalid);
        }
    }

    #[test]
    fn test_convert_invalid_value() {
        let content = r#"
model:
  _target_: myproject.Model
  _convert_: invalid
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let conv = hydra_object
            .convert
            .as_ref()
            .expect("convert should be present");
        assert!(conv.invalid);
    }

    #[test]
    fn test_args_valid_list() {
        let content = r#"
model:
  _target_: myproject.Model
  _args_: [1, 2, 3]
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let args = hydra_object.args.as_ref().expect("args should be present");
        assert!(!args.invalid);
        // Inline flow sequence should have InlineArgsText
        let inline = args
            .value
            .as_ref()
            .expect("should have InlineArgsText for flow sequence");
        assert_eq!(inline.text_after_bracket, "1, 2, 3]");
        // _args_ should not appear as a parameter key
        assert!(
            hydra_object
                .parameters
                .iter()
                .all(|p| p.key() != Some("_args_"))
        );
    }

    /// A list nested inside `_args_` is positioned bracket to bracket. Passing a
    /// list as a single positional argument is exactly what
    /// `_target_: builtins.len` with `_args_: [[1, 2, 3]]` needs.
    #[test]
    fn test_args_with_nested_collections() {
        let content = r#"
model:
  _target_: builtins.len
  _args_: [[1, 2, 3], {a: 1}]
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];

        let positional: Vec<_> = hydra_object
            .parameters
            .iter()
            .filter(|p| p.is_positional())
            .collect();
        assert_eq!(positional.len(), 2);
        // Both are on the `_args_` line (index 3, counting the leading blank line).
        assert!(positional.iter().all(|p| p.line == 3));
        let ranges: Vec<_> = positional
            .iter()
            .map(|p| (p.value_range.start.character, p.value_range.end.character))
            .collect();
        assert_eq!(ranges, [(11, 20), (22, 28)]);
    }

    /// A block-style `_args_` whose entries are themselves lists.
    #[test]
    fn test_args_block_style_with_nested_collections() {
        let content = r#"
model:
  _target_: builtins.max
  _args_:
    - [1, 2]
    - [3, 4]
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let positional: Vec<_> = hydra_object
            .parameters
            .iter()
            .filter(|p| p.is_positional())
            .collect();
        assert_eq!(positional.len(), 2);
        // Each entry keeps its own line, so signature help can find it.
        assert_eq!(positional[0].line, 4);
        assert_eq!(positional[1].line, 5);

        // ...which is what puts them in the parameter line map.
        assert!(parsed.line_entries.contains_key(&4));
        assert!(parsed.line_entries.contains_key(&5));
    }

    /// An empty collection keeps its own line too, and is still counted as an
    /// argument.
    #[test]
    fn test_args_with_empty_nested_collections() {
        let content = r#"
model:
  _target_: builtins.max
  _args_:
    - []
    - [3, 4]
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let positional: Vec<_> = hydra_object
            .parameters
            .iter()
            .filter(|p| p.is_positional())
            .collect();

        assert_eq!(positional.len(), 2, "both entries are still arguments");
        assert_eq!(positional[0].line, 4);
        assert_eq!(positional[1].line, 5);
        assert!(parsed.line_entries.contains_key(&4));
        assert!(parsed.line_entries.contains_key(&5));
    }

    /// A block sequence must be read as block style even when a comment after
    /// `_args_:` holds a bracket, which would otherwise be mistaken for the
    /// sequence's opening one.
    #[test]
    fn test_block_args_with_a_bracket_in_a_comment_is_not_inline() {
        let content = r#"
model:
  _target_: builtins.max
  _args_: # see [docs]
    - []
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let args = parsed.hydra_objects[0]
            .args
            .as_ref()
            .expect("args should be present");
        assert!(
            args.value.is_none(),
            "a comment's bracket is not a flow sequence, got: {:?}",
            args.value
        );
    }

    #[test]
    fn test_inline_args_detected_from_the_value_not_the_entries() {
        let content = r#"
model:
  _target_: builtins.max
  _args_: [[1, 2], []] # trailing [comment]
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let args = parsed.hydra_objects[0]
            .args
            .as_ref()
            .expect("args should be present");
        let inline = args
            .value
            .as_ref()
            .expect("a genuine flow sequence, even with an empty entry");
        assert!(inline.text_after_bracket.starts_with("[1, 2], []]"));
    }

    /// An anchor or a tag between the colon and the bracket does not make the
    /// sequence block style. Signature help is driven by `bracket_col`, so
    /// missing the bracket silently switches it off for the line.
    #[test]
    fn test_inline_args_with_an_anchor_or_tag_is_still_inline() {
        for (content, expected_after) in [
            (
                "model:\n  _target_: builtins.max\n  _args_: &defaults [1, 2]\n",
                "1, 2]",
            ),
            (
                "model:\n  _target_: builtins.max\n  _args_: !!seq [3, 4]\n",
                "3, 4]",
            ),
        ] {
            let parsed = YamlParser::parse(content).unwrap();
            let args = parsed.hydra_objects[0]
                .args
                .as_ref()
                .expect("args should be present");
            let inline = args
                .value
                .as_ref()
                .unwrap_or_else(|| panic!("an anchored flow sequence is inline, in:\n{content}"));
            assert_eq!(inline.text_after_bracket, expected_after);
            let line = args.line;
            assert!(
                parsed.line_entries.contains_key(&line),
                "the _args_ line should still get signature help, in:\n{content}"
            );
        }
    }

    #[test]
    fn test_args_invalid_not_list() {
        let content = r#"
model:
  _target_: myproject.Model
  _args_: "not a list"
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let args = hydra_object.args.as_ref().expect("args should be present");
        assert!(args.invalid);
    }

    #[test]
    fn test_all_hydra_keywords_excluded_from_parameters() {
        let content = r#"
model:
  _target_: myproject.Model
  _partial_: true
  _recursive_: false
  _convert_: all
  _args_: [1]
  real_param: 42
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        // 1 positional arg from _args_ + 1 real_param
        assert_eq!(hydra_object.parameters.len(), 2);
        assert!(
            hydra_object
                .parameters
                .iter()
                .any(|p| p.key() == Some("real_param"))
        );
        assert!(hydra_object.parameters.iter().any(|p| p.is_positional()));
        // No hydra keyword keys in parameters
        for kw in HYDRA_KEYWORDS {
            assert!(hydra_object.parameters.iter().all(|p| p.key() != Some(*kw)));
        }
    }

    #[test]
    fn test_hydra_keywords_not_present_defaults() {
        let content = r#"
model:
  _target_: myproject.Model
  param: 1
"#;
        let parsed = YamlParser::parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        assert!(hydra_object.recursive.is_none());
        assert!(hydra_object.convert.is_none());
        assert!(hydra_object.args.is_none());
    }

    #[test]
    fn test_completion_context_recursive_value() {
        let content = r#"
model:
  _target_: myproject.Model
  _recursive_: t
"#;
        let position = Position::new(3, 16);
        assert_eq!(
            YamlParser::get_completion_context(content, position).unwrap(),
            CompletionContext::InstantiateFlagValue {
                flag: InstantiateFlag::Recursive,
                partial: "t".to_string(),
            }
        );
    }

    #[test]
    fn test_completion_context_convert_value() {
        let content = r#"
model:
  _target_: myproject.Model
  _convert_: par
"#;
        let position = Position::new(3, 17);
        assert_eq!(
            YamlParser::get_completion_context(content, position).unwrap(),
            CompletionContext::InstantiateFlagValue {
                flag: InstantiateFlag::Convert,
                partial: "par".to_string(),
            }
        );
    }

    #[test]
    fn test_count_flow_commas_ignores_commas_in_quotes() {
        // "a,b" contains a comma but it should not be counted
        let line = r#""a,b", "c", d"#;
        assert_eq!(YamlParser::count_flow_commas(line, 0, line.len()), 2);
    }

    #[test]
    fn test_count_flow_commas_single_quotes() {
        let line = "'a,b', c";
        assert_eq!(YamlParser::count_flow_commas(line, 0, line.len()), 1);
    }

    #[test]
    fn test_count_flow_commas_nested_brackets_with_quotes() {
        let line = r#"["a,b", [1,2]], c"#;
        assert_eq!(YamlParser::count_flow_commas(line, 0, line.len()), 1);
    }

    #[test]
    fn test_count_flow_commas_escaped_quotes() {
        // Escaped quote should not end the quoted state
        let line = r#""a\"b,c", d"#;
        assert_eq!(YamlParser::count_flow_commas(line, 0, line.len()), 1);
    }

    #[test]
    fn test_parameter_at_empty_args() {
        let content = r#"
model:
  _target_: myproject.Model
  _args_: []
  param: value
"#;
        let parsed = YamlParser::parse(content).unwrap();
        // Cursor on _args_ line (line 3), inside the empty brackets
        let (target, param_ctx) = target_and_parameter(&parsed, Position::new(3, 11)).unwrap();
        assert_eq!(target, "myproject.Model");
        assert_eq!(param_ctx, positional(0, 0, &["param"]));

        // Cursor on keyword param (line 4: "  param: value")
        let (_, param_ctx) = target_and_parameter(&parsed, Position::new(4, 5)).unwrap();
        assert_eq!(
            param_ctx,
            ResolvedParameterContext::Keyword("param".to_string())
        );
    }

    // ==================== completion_context_at tests ====================

    #[test]
    fn test_completion_context_at_target_value_partial() {
        // Cursor mid-way through the target value on a fully-parsed line.
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        // Line 2: "  _target_: myproject.Model"
        //          0123456789012345678
        // value_start for "myproject.Model" is 12 (after "_target_: ").
        let parsed = YamlParser::parse(content).unwrap();
        // cursor at col 15 → "myp" typed so far
        let ctx = parsed
            .completion_context_at(Position::new(2, 15), "  _target_: myproject.Model")
            .unwrap();
        match ctx {
            CompletionContext::TargetValue { partial } => assert_eq!(partial, "myp"),
            _ => panic!("expected TargetValue"),
        }
    }

    #[test]
    fn test_completion_context_at_target_value_full() {
        // Cursor past the end of the value — partial is the full value.
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        let parsed = YamlParser::parse(content).unwrap();
        let line = "  _target_: myproject.Model";
        let ctx = parsed
            .completion_context_at(Position::new(2, line.len() as u32), line)
            .unwrap();
        match ctx {
            CompletionContext::TargetValue { partial } => {
                assert_eq!(partial, "myproject.Model")
            }
            _ => panic!("expected TargetValue"),
        }
    }

    #[test]
    fn test_completion_context_at_parameter_key() {
        // Cursor on a parameter line, before the colon → ParameterKey.
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        let parsed = YamlParser::parse(content).unwrap();
        // Line 3: "  hidden_size: 256", cursor at col 6 → "hidd"
        let ctx = parsed
            .completion_context_at(Position::new(3, 6), "  hidden_size: 256")
            .unwrap();
        match ctx {
            CompletionContext::ParameterKey { target, partial } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(partial, "hidd");
            }
            _ => panic!("expected ParameterKey, got {:?}", ctx),
        }
    }

    #[test]
    fn test_completion_context_at_parameter_value() {
        // Cursor after the colon → ParameterValue.
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        let parsed = YamlParser::parse(content).unwrap();
        // Line 3: "  hidden_size: 256", cursor at col 17 → "25"
        let ctx = parsed
            .completion_context_at(Position::new(3, 17), "  hidden_size: 256")
            .unwrap();
        match ctx {
            CompletionContext::ParameterValue {
                target,
                parameter,
                partial,
            } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(parameter, "hidden_size");
                assert_eq!(partial, "25");
            }
            _ => panic!("expected ParameterValue, got {:?}", ctx),
        }
    }

    #[test]
    fn test_completion_context_at_instantiate_flag_values() {
        for (flag, value, partial) in [
            (InstantiateFlag::Partial, "true", "t"),
            (InstantiateFlag::Recursive, "false", "f"),
            (InstantiateFlag::Convert, "partial", "par"),
            (InstantiateFlag::Partial, "t", "t"),
            (InstantiateFlag::Convert, "", ""),
        ] {
            let key = flag.key();
            let line = format!("  {key}: {value}");
            let content = format!("model:\n  _target_: myproject.Model\n{line}\n");
            let parsed = YamlParser::parse(&content).unwrap();
            assert!(target_and_parameter(&parsed, Position::new(2, 5)).is_none());
            assert_eq!(
                parsed.completion_context_at(Position::new(2, 5), &line),
                Some(CompletionContext::ParameterKey {
                    target: "myproject.Model".to_string(),
                    partial: key[..3].to_string(),
                })
            );
            let column = 2 + key.len() + 2 + partial.len();
            assert_eq!(
                parsed.completion_context_at(Position::new(2, column as u32), &line),
                Some(CompletionContext::InstantiateFlagValue {
                    flag,
                    partial: partial.to_string(),
                }),
                "on {line:?}"
            );
        }
    }

    #[test]
    fn test_completion_context_at_nested_instantiate_flags() {
        let content = "model:\n  _target_: myproject.Outer\n  _partial_: true\n  child:\n    _target_: myproject.Inner\n    _recursive_: false\n    _convert_: all\n";
        let parsed = YamlParser::parse(content).unwrap();
        for (line_number, target, flag, value) in [
            (2, "myproject.Outer", InstantiateFlag::Partial, "true"),
            (5, "myproject.Inner", InstantiateFlag::Recursive, "false"),
            (6, "myproject.Inner", InstantiateFlag::Convert, "all"),
        ] {
            let line = content.lines().nth(line_number).unwrap();
            let on_value = Position::new(line_number as u32, line.len() as u32);
            assert_eq!(
                parsed.completion_context_at(on_value, line),
                Some(CompletionContext::InstantiateFlagValue {
                    flag,
                    partial: value.to_string(),
                })
            );
            assert!(parsed.parameter_at(on_value).is_none());
            let key_column = line.find('_').unwrap() + 3;
            assert_eq!(
                parsed.completion_context_at(
                    Position::new(line_number as u32, key_column as u32),
                    line
                ),
                Some(CompletionContext::ParameterKey {
                    target: target.to_string(),
                    partial: flag.key()[..3].to_string(),
                })
            );
        }
    }

    #[test]
    fn test_completion_context_at_unrecognized_line_returns_none() {
        // Cursor on a line with no entry
        // (e.g. a parent mapping key line).
        let content = "\nmodel:\n  _target_: myproject.Model\n  hidden_size: 256\n";
        let parsed = YamlParser::parse(content).unwrap();
        // Line 1: "model:" — not a target or parameter line.
        let ctx = parsed.completion_context_at(Position::new(1, 3), "model:");
        assert!(ctx.is_none(), "expected None for non-target/param line");
    }

    #[test]
    fn test_completion_context_at_positional_args_unknown() {
        // Cursor on an _args_ positional line → Unknown (no key completion).
        let content = "\nmodel:\n  _target_: myproject.Model\n  _args_:\n    - val\n";
        let parsed = YamlParser::parse(content).unwrap();
        // Line 4: "    - val" — a Positional parameter line.
        let ctx = parsed
            .completion_context_at(Position::new(4, 5), "    - val")
            .unwrap();
        assert!(
            matches!(ctx, CompletionContext::Unknown),
            "expected Unknown for positional args"
        );
    }

    #[test]
    fn test_utf16_col_to_byte_offset() {
        // Pure ASCII: UTF-16 column == byte offset.
        assert_eq!(utf16_col_to_byte_offset("hidden", 3), 3);
        // `é` is one UTF-16 unit but two UTF-8 bytes, so columns past it map
        // to a larger byte offset.
        let line = "  café: 256";
        assert_eq!(utf16_col_to_byte_offset(line, 6), 7); // the ':' byte
        // Past the end clamps to the byte length (and stays on a boundary).
        assert_eq!(utf16_col_to_byte_offset(line, 999), line.len());
        // Emoji (non-BMP): two UTF-16 units, four UTF-8 bytes.
        let emoji = "ab😀cd";
        assert_eq!(utf16_col_to_byte_offset(emoji, 2), 2); // before the emoji
        assert_eq!(utf16_col_to_byte_offset(emoji, 4), 6); // after the emoji ('c')
    }

    #[test]
    fn test_completion_context_at_non_ascii_param_key() {
        // Regression: a multi-byte character before the cursor must not cause a
        // mid-`char` byte slice panic. UTF-16 column 6 lands inside the `é`'s
        // UTF-8 byte sequence when treated as a byte index.
        let content = "\nmodel:\n  _target_: myproject.Model\n  café: 256\n";
        let parsed = YamlParser::parse(content).unwrap();
        let ctx = parsed
            .completion_context_at(Position::new(3, 6), "  café: 256")
            .expect("expected a completion context, not a panic");
        match ctx {
            CompletionContext::ParameterKey { target, partial } => {
                assert_eq!(target, "myproject.Model");
                assert_eq!(partial, "café");
            }
            _ => panic!("expected ParameterKey, got {:?}", ctx),
        }
    }

    #[test]
    fn test_completion_context_at_non_ascii_target_value() {
        // Regression: non-ASCII inside a `_target_` value must not panic the
        // value slice.
        let content = "\nmodel:\n  _target_: café.Model\n";
        let parsed = YamlParser::parse(content).unwrap();
        let line = "  _target_: café.Model";
        // UTF-16 column 16 is just after `é` (1 unit) but byte 16 is mid-`é`.
        let ctx = parsed
            .completion_context_at(Position::new(2, 16), line)
            .expect("expected a completion context, not a panic");
        match ctx {
            CompletionContext::TargetValue { partial } => assert_eq!(partial, "café"),
            _ => panic!("expected TargetValue, got {:?}", ctx),
        }
    }

    // ==================== UTF-16 column encoding tests ====================

    #[test]
    fn test_utf16_param_columns_with_astral_key() {
        // Key contains an astral-plane char (😀 = 2 UTF-16 units). Columns after
        // it must be reported in UTF-16, not codepoints.
        //   line 2: "  😀x: 256"
        //   cols:    0 1 23 4 5 67...  ('😀' spans UTF-16 cols 2-3)
        let content = "model:\n  _target_: pkg.M\n  😀x: 256\n";
        let parsed = YamlParser::parse(content).unwrap();
        let obj = &parsed.hydra_objects[0];
        let param = obj
            .parameters
            .iter()
            .find_map(|p| match &p.kind {
                ArgKind::Keyword { key, key_start } if key == "😀x" => {
                    Some((*key_start, p.value_range.start.character))
                }
                _ => None,
            })
            .expect("expected the 😀x keyword parameter");
        assert_eq!(param.0, 2, "key_start should be UTF-16 column 2");
        assert_eq!(param.1, 7, "value_start should be UTF-16 column 7");
    }

    #[test]
    fn test_utf16_target_value_end_counts_utf16() {
        // Value "café.Modèle": 11 UTF-16 units but 13 UTF-8 bytes.
        let content = "model:\n  _target_: café.Modèle\n";
        let parsed = YamlParser::parse(content).unwrap();
        let obj = &parsed.hydra_objects[0];
        assert_eq!(obj.target.value_start, 12, "value_start (UTF-16)");
        assert_eq!(
            obj.target_value_end() - obj.target.value_start,
            11,
            "value span must be the UTF-16 length, not the byte length"
        );
    }

    #[test]
    fn test_utf16_target_at_position_uses_utf16_bounds() {
        let content = "model:\n  _target_: café.Modèle\n";
        let parsed = YamlParser::parse(content).unwrap();
        // value occupies UTF-16 cols 12..23 on line 1.
        assert!(
            parsed.target_at_position(Position::new(1, 15)).is_some(),
            "cursor inside the value (UTF-16) should resolve the target"
        );
        assert!(
            parsed.target_at_position(Position::new(1, 24)).is_none(),
            "cursor past the UTF-16 end should not resolve"
        );
    }

    #[test]
    fn test_utf16_semantic_token_lengths_count_utf16() {
        // "café" namespace = 4 UTF-16 units (5 bytes); "Modèle" class = 6
        // UTF-16 units (7 bytes).
        let content = "model:\n  _target_: café.Modèle\n";
        let tokens = YamlParser::parse(content)
            .unwrap()
            .extract_semantic_tokens(|_| None);
        let ns = tokens
            .iter()
            .find(|t| t.token_type == SemanticTokenType::Namespace)
            .expect("namespace token");
        let class = tokens
            .iter()
            .find(|t| t.token_type == SemanticTokenType::Class)
            .expect("class token");
        assert_eq!(ns.length, 4, "café is 4 UTF-16 units");
        assert_eq!(ns.start_char, 12, "café starts at UTF-16 col 12");
        assert_eq!(class.length, 6, "Modèle is 6 UTF-16 units");
        // class starts after "café." -> 12 + 4 + 1 = 17
        assert_eq!(class.start_char, 17, "Modèle starts at UTF-16 col 17");
    }

    #[test]
    fn test_utf16_inline_positional_with_astral_arg() {
        // Regression for the InlinePositional arithmetic: an astral arg before
        // the cursor must not shift the resolved positional index.
        //   line 2: "  _args_: [😀, x]"
        //   '[' at UTF-16 col 10; 😀 at 11-12; ',' at 13.
        let content = "model:\n  _target_: pkg.M\n  _args_: [😀, x]\n";
        let parsed = YamlParser::parse(content).unwrap();
        // Cursor at UTF-16 col 13 (just after 😀, before the comma) => arg 0.
        let (_target, resolved) = target_and_parameter(&parsed, Position::new(2, 13))
            .expect("expected an inline positional context");
        assert_eq!(
            resolved,
            positional(0, 2, &[]),
            "cursor before the first comma is positional arg 0 of 2"
        );
    }

    /// The parameters of the first node, by key or `_args_` index.
    fn first_parameters(content: &str) -> Vec<Parameter> {
        YamlParser::parse(content).unwrap().hydra_objects[0]
            .parameters
            .clone()
    }

    #[test]
    fn test_parameters_keep_scalars_as_written() {
        let parameters = first_parameters(
            "\
anchors:
  a: &n 017
m:
  _target_: pkg.f
  plain: 017
  double: \"yes\"
  single: 'on'
  block: |-
    yes
  alias: *n
  tagged: !!str 12
  empty:
  list: [1]
  _args_: [0o17, 'x']
",
        );
        let scalar = |text: &str, style| {
            Some(Scalar {
                text: text.to_string(),
                style,
            })
        };
        let scalars: Vec<_> = parameters.iter().map(|p| p.scalar().cloned()).collect();
        assert_eq!(
            scalars,
            [
                scalar("017", ScalarStyle::Plain),
                scalar("yes", ScalarStyle::DoubleQuoted),
                scalar("on", ScalarStyle::SingleQuoted),
                scalar("yes", ScalarStyle::Literal),
                scalar("017", ScalarStyle::Plain),
                None,
                scalar("~", ScalarStyle::Plain),
                None,
                scalar("0o17", ScalarStyle::Plain),
                scalar("x", ScalarStyle::SingleQuoted),
            ]
        );
        // The values the existing rules read are still typed by YAML 1.2.
        assert_eq!(parameters[0].value, YamlValue::Integer(17));
        assert_eq!(parameters[5].value, YamlValue::String("12".to_string()));
        assert_eq!(parameters[8].value, YamlValue::Integer(15));
    }

    #[test]
    fn test_tagged_collection_is_kept() {
        let parameters = first_parameters("m:\n  _target_: pkg.f\n  xs: !custom [1, 2]\n");
        assert_eq!(parameters.len(), 1);
        assert_eq!(parameters[0].scalar(), None);
    }

    #[test]
    fn test_parameter_links_nested_target() {
        let parsed = YamlParser::parse(
            "\
m:
  _target_: pkg.Outer
  inner:
    _target_: pkg.Inner
    deep:
      _target_: pkg.Deep
  plain:
    a: 1
  listed:
    - _target_: pkg.Listed
  bad:
    _target_: 3
",
        )
        .unwrap();
        let targets: Vec<_> = parsed
            .hydra_objects
            .iter()
            .map(|object| object.target.value.as_str())
            .collect();
        assert_eq!(
            targets,
            ["pkg.Outer", "pkg.Inner", "pkg.Deep", "pkg.Listed"]
        );
        let children: Vec<_> = parsed.hydra_objects[0]
            .parameters
            .iter()
            .map(|p| p.child())
            .collect();
        assert_eq!(children, [Some(1), None, None, None]);
        assert_eq!(parsed.hydra_objects[1].parameters[0].child(), Some(2));
        // A `_target_` mapping in a list is linked from the list's entry.
        let ConfigValue::Sequence(listed) = &parsed.hydra_objects[0].parameters[2].config else {
            panic!("expected a sequence");
        };
        assert!(matches!(
            listed[..],
            [ConfigValue::Mapping { node: Some(3), .. }]
        ));
    }

    /// A duplicate key drops the earlier value's collections, so no collection is given a
    /// position rather than a wrong one.
    #[test]
    fn test_duplicate_key_does_not_misplace_collections() {
        let content = "\
m:
  _target_: pkg.f
  a: [1]
  b: [2]
  a: [3]
";
        let ranges: Vec<_> = first_parameters(content)
            .iter()
            .map(|p| (p.key().map(str::to_string), p.value_range))
            .collect();
        assert!(
            ranges.iter().all(|(key, range)| key.as_deref() != Some("b")
                || *range != Range::new(Position::new(2, 5), Position::new(2, 8))),
            "{ranges:?}"
        );
    }

    #[test]
    fn test_targets_in_args_are_nodes() {
        let content = "\
m:
  _target_: pkg.Outer
  _args_:
    - _target_: pkg.Block
      width: 1
    - 2
  flow:
    _target_: pkg.Flow
    _args_: [{_target_: pkg.Inline, x: 1}, [{_target_: pkg.Deep}]]
  key: 3
";
        let parsed = YamlParser::parse(content).unwrap();
        let summary: Vec<_> = parsed
            .hydra_objects
            .iter()
            .map(|object| (object.target.value.as_str(), object.target.line))
            .collect();
        // In the order they appear, each ahead of the nodes nested in it.
        assert_eq!(
            summary,
            [
                ("pkg.Outer", 1),
                ("pkg.Block", 3),
                ("pkg.Flow", 7),
                ("pkg.Inline", 8),
                ("pkg.Deep", 8),
            ]
        );
        let block = &parsed.hydra_objects[1];
        assert_eq!(block.target.value_start, 16);
        assert_eq!(block.parameters[0].line, 4);

        let parameters = |index: usize| -> Vec<_> {
            parsed.hydra_objects[index]
                .parameters
                .iter()
                .map(|p| (p.key().map(str::to_string), p.child(), p.line))
                .collect()
        };
        assert_eq!(
            parameters(0),
            [
                (Some("flow".to_string()), Some(2), 6),
                (Some("key".to_string()), None, 9),
                (None, Some(1), 3),
                (None, None, 5),
            ]
        );
        assert_eq!(parameters(2), [(None, Some(3), 8), (None, None, 8)]);

        let inline = &parsed.hydra_objects[3];
        assert_eq!((inline.target.line, inline.target.value_start), (8, 24));
        let ranges: Vec<_> = parsed.hydra_objects[2]
            .parameters
            .iter()
            .map(|p| p.value_range)
            .collect();
        assert_eq!(
            ranges,
            [
                Range::new(Position::new(8, 13), Position::new(8, 41)),
                Range::new(Position::new(8, 43), Position::new(8, 65)),
            ]
        );
    }

    /// `(target, convert, recursive)` for each node of `content`.
    fn instantiate_options(content: &str) -> Vec<(String, Option<ConvertMode>, Option<bool>)> {
        YamlParser::parse(content)
            .unwrap()
            .hydra_objects
            .into_iter()
            .map(|object| {
                (
                    object.target.value,
                    object.instantiate_options.convert,
                    object.instantiate_options.recursive,
                )
            })
            .collect()
    }

    #[test]
    fn test_modes_are_inherited_from_the_nearest_ancestor() {
        let content = "\
root:
  _convert_: all
  a:
    _target_: pkg.A
    _recursive_: false
    b:
      _target_: pkg.B
      _convert_: partial
      c:
        _target_: pkg.C
    d:
      - _target_: pkg.D
        _convert_: bogus
other:
  _target_: pkg.E
";
        let entry = |target: &str, convert, recursive| (target.to_string(), convert, recursive);
        assert_eq!(
            instantiate_options(content),
            [
                entry("pkg.A", Some(ConvertMode::All), Some(false)),
                entry("pkg.B", Some(ConvertMode::Partial), Some(false)),
                entry("pkg.C", Some(ConvertMode::Partial), Some(false)),
                // An invalid `_convert_` is reported on its own; the node inherits.
                entry("pkg.D", Some(ConvertMode::All), Some(false)),
                entry("pkg.E", None, None),
            ]
        );
    }

    #[test]
    fn test_instantiate_directives_apply_below_the_yaml() {
        let content = "\
# @package _global_
# hydrust: convert[object]
# hydrust: recursive[false]
a:
  _target_: pkg.A
b:
  _target_: pkg.B
  _convert_: none
  _recursive_: true
";
        let parsed = YamlParser::parse(content).unwrap();
        let convert = parsed.instantiate_directives.convert.as_ref().unwrap();
        assert_eq!(
            (convert.value, convert.invalid, convert.line),
            (ConvertMode::Object, false, 1)
        );
        assert_eq!(
            (convert.key_start, convert.value_start, convert.value_end),
            (11, 19, 25)
        );
        let entry = |target: &str, convert, recursive| (target.to_string(), convert, recursive);
        assert_eq!(
            instantiate_options(content),
            [
                entry("pkg.A", Some(ConvertMode::Object), Some(false)),
                entry("pkg.B", Some(ConvertMode::None), Some(true)),
            ]
        );
    }

    #[test]
    fn test_invalid_instantiate_directives() {
        let content = "\
# hydrust: convert[everything]
# hydrust: recursive[yes]
a:
  _target_: pkg.A
# hydrust: convert[all]
";
        let parsed = YamlParser::parse(content).unwrap();
        let directives = &parsed.instantiate_directives;
        let convert = directives.convert.as_ref().unwrap();
        assert!(convert.invalid);
        assert_eq!(
            (convert.line, convert.value_start, convert.value_end),
            (0, 19, 29)
        );
        assert!(directives.recursive.as_ref().unwrap().invalid);
        // Invalid directives, and one below the header, set nothing.
        assert_eq!(
            parsed.hydra_objects[0].instantiate_options,
            InstantiateOptions::default()
        );
    }

    #[test]
    fn test_effective_modes_fall_back_to_defaults() {
        let parsed = YamlParser::parse("a:\n  _target_: pkg.A\n").unwrap();
        let object = &parsed.hydra_objects[0];
        assert_eq!(
            object.convert_mode(InstantiateDefaults::default()),
            ConvertMode::None
        );
        assert!(object.is_recursive(InstantiateDefaults::default()));
        let defaults = InstantiateDefaults {
            convert: ConvertMode::All,
            recursive: false,
        };
        assert_eq!(object.convert_mode(defaults), ConvertMode::All);
        assert!(!object.is_recursive(defaults));
    }

    // ==================== flow mappings: several entries on one line ====================

    /// The position on `line` just after the first `needle`.
    fn after(content: &str, line: u32, needle: &str) -> Position {
        let text = content.lines().nth(line as usize).unwrap();
        let col = text
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {text:?}"));
        Position::new(line, (col + needle.len()) as u32)
    }

    fn completion(parsed: &ParsedContent, content: &str, position: Position) -> CompletionContext {
        let line = content.lines().nth(position.line as usize).unwrap();
        parsed.completion_context_at(position, line).unwrap()
    }

    fn keyword(key: &str) -> ResolvedParameterContext {
        ResolvedParameterContext::Keyword(key.to_string())
    }

    fn parameter_value(target: &str, parameter: &str, partial: &str) -> CompletionContext {
        CompletionContext::ParameterValue {
            target: target.to_string(),
            parameter: parameter.to_string(),
            partial: partial.to_string(),
        }
    }

    #[test]
    fn test_key_colon() {
        assert_eq!(key_colon("lr: 1"), Some(2));
        assert_eq!(key_colon("lr:"), Some(2));
        assert_eq!(key_colon("lr"), None);
        assert_eq!(key_colon("a:b: 1"), Some(3));
        assert_eq!(key_colon("lr:1, wd: 2"), Some(8));
        assert_eq!(key_colon("\"a: b\": 1"), Some(6));
        assert_eq!(key_colon("\"a\\\": b\":1"), Some(8));
        assert_eq!(key_colon("'it''s: x' : 1"), Some(11));
        assert_eq!(key_colon("\"unclosed: 1"), None);
    }

    #[test]
    fn test_flow_mapping_each_key_and_value() {
        let content = "model: {_target_: m.Model, lr: 1, wd: 22}\n";
        let parsed = YamlParser::parse(content).unwrap();

        let target = parsed
            .target_at_position(after(content, 0, "m.Mo"))
            .unwrap();
        assert_eq!(target.target.value, "m.Model");
        assert_eq!(
            completion(&parsed, content, after(content, 0, "m.Mo")),
            CompletionContext::TargetValue {
                partial: "m.Mo".to_string()
            }
        );

        for (key, value) in [("lr", "1"), ("wd", "22")] {
            let on_key = after(content, 0, &format!(", {}", &key[..1]));
            let on_value = after(content, 0, &format!("{key}: {}", &value[..1]));
            for position in [on_key, on_value] {
                assert_eq!(
                    target_and_parameter(&parsed, position),
                    Some(("m.Model".to_string(), keyword(key)))
                );
                assert!(parsed.target_at_position(position).is_none());
            }
            assert_eq!(
                completion(&parsed, content, on_key),
                CompletionContext::ParameterKey {
                    target: "m.Model".to_string(),
                    partial: key[..1].to_string(),
                }
            );
            assert_eq!(
                completion(&parsed, content, on_value),
                parameter_value("m.Model", key, &value[..1])
            );
        }

        assert_eq!(
            completion(&parsed, content, after(content, 0, "lr: ")),
            parameter_value("m.Model", "lr", "")
        );
    }

    #[test]
    fn test_flow_mapping_nested_targets_on_one_line() {
        let content = "model: {_target_: m.Outer, child: {_target_: m.Inner}}\n";
        let parsed = YamlParser::parse(content).unwrap();

        let outer = parsed
            .target_at_position(after(content, 0, "m.Ou"))
            .unwrap();
        assert_eq!(outer.target.value, "m.Outer");
        assert_eq!(
            outer.target_prefix_at(after(content, 0, "_target_: m").character),
            Some("m")
        );
        let inner = parsed
            .target_at_position(after(content, 0, "m.In"))
            .unwrap();
        assert_eq!(inner.target.value, "m.Inner");

        assert_eq!(
            target_and_parameter(&parsed, after(content, 0, "chi")),
            Some(("m.Outer".to_string(), keyword("child")))
        );
    }

    #[test]
    fn test_multi_line_flow_mapping_shared_parameter_line() {
        let content = "model: {_target_: m.Model,\n  lr: 1, wd: 2}\n";
        let parsed = YamlParser::parse(content).unwrap();
        assert_eq!(
            target_and_parameter(&parsed, after(content, 1, "lr:")),
            Some(("m.Model".to_string(), keyword("lr")))
        );
        assert_eq!(
            target_and_parameter(&parsed, after(content, 1, "wd:")),
            Some(("m.Model".to_string(), keyword("wd")))
        );
    }

    #[test]
    fn test_multi_line_flow_mapping_inline_args_then_keyword() {
        let content = "model: {_target_: m.Model,\n  _args_: [1, 2], lr: 3}\n";
        let parsed = YamlParser::parse(content).unwrap();
        assert_eq!(
            target_and_parameter(&parsed, after(content, 1, "lr: 3")),
            Some(("m.Model".to_string(), keyword("lr")))
        );
        assert_eq!(
            completion(&parsed, content, after(content, 1, "lr: 3")),
            parameter_value("m.Model", "lr", "3")
        );
        assert_eq!(
            target_and_parameter(&parsed, after(content, 1, "[1, ")),
            Some(("m.Model".to_string(), positional(1, 2, &["lr"])))
        );
    }

    /// `_partial_` on a line with a regular parameter must not hide it from
    /// signature help.
    #[test]
    fn test_flow_mapping_instantiate_flag_shares_line_with_parameter() {
        let content = "model: {_target_: m.Model, _partial_: true, lr: 1}\n";
        let parsed = YamlParser::parse(content).unwrap();
        assert_eq!(
            target_and_parameter(&parsed, after(content, 0, "lr: ")),
            Some(("m.Model".to_string(), keyword("lr")))
        );
        let on_partial = after(content, 0, "_partial_: t");
        assert!(target_and_parameter(&parsed, on_partial).is_none());
        assert_eq!(
            completion(&parsed, content, on_partial),
            CompletionContext::InstantiateFlagValue {
                flag: InstantiateFlag::Partial,
                partial: "t".to_string(),
            }
        );
    }

    #[test]
    fn test_inline_suppression_applies_to_every_parameter_on_the_line() {
        let content =
            "model: {_target_: m.Model,\n  lr: 1, wd: 2}  # hydrust: ignore[unknown-argument]\n";
        let parsed = YamlParser::parse(content).unwrap();
        let object = &parsed.hydra_objects[0];
        assert_eq!(object.parameters.len(), 2);
        for param in &object.parameters {
            assert!(
                param
                    .suppressed_rules
                    .contains(&DiagnosticRule::UnknownArgument),
                "{:?} should be suppressed",
                param.key()
            );
        }
        assert!(object.suppressed_rules.is_empty());
    }

    #[test]
    fn test_inline_suppression_applies_to_every_target_on_the_line() {
        let content = "model: {_target_: m.Outer, child: {_target_: m.Inner}}  # hydrust: ignore[unresolved-import]\n";
        let parsed = YamlParser::parse(content).unwrap();
        assert_eq!(parsed.hydra_objects.len(), 2);
        for object in &parsed.hydra_objects {
            assert!(
                object
                    .suppressed_rules
                    .contains(&DiagnosticRule::UnresolvedImport),
                "{} should be suppressed",
                object.target.value
            );
        }
    }
}
