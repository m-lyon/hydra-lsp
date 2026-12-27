//! Semantic tokens for a Hydra document. Each `_target_` is coloured from the
//! Python definition it resolves to.

use std::collections::BTreeSet;

use tower_lsp::lsp_types::{Position, Range};
use tracing::debug;

use crate::config::OpenSet;
use crate::database::HydraDatabase;
use crate::ide::composed_calls::DocumentCompositions;
use crate::python::definition::{TargetString, target_shape};
use crate::python::environment::PythonConfig;
use crate::python::model::{TargetShape, TargetSymbolKind};
use crate::yaml::document::{Document, is_hydra_file, parsed_yaml};
use crate::yaml::{
    ARGS_KEY, ArgKind, CONVERT_KEY, ConfigEntry, ConfigNode, ConfigScalar, DEFAULTS_KEY,
    HYDRA_KEYWORDS, HydraObject, HydraParameter, InterpolationKind, KeywordValue, ParsedContent,
    Scalar, TARGET_KEY, YamlValue, target_segments, utf16_len,
};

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
    Variable,  // Keys of a `${...}` interpolation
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
    5 => VARIABLE => Variable,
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

/// The tokens of `doc`, with those of the launches that load it. `None` when it is not a Hydra
/// file and no launch loads it.
pub(crate) fn lsp_tokens(
    db: &HydraDatabase,
    python_config: PythonConfig,
    open: &OpenSet,
    doc: Document,
) -> Option<Vec<tower_lsp::lsp_types::SemanticToken>> {
    let launches = DocumentCompositions::find(db, python_config, open, doc);
    let own = semantic_tokens(db, doc, python_config);
    let parsed = parsed_yaml(db, doc);
    match (launches, parsed.result()) {
        (Some(launches), Ok(content)) => {
            let tokens = with_composed_calls(own, content, &launches.call_mappings());
            Some(HydraSemanticToken::to_lsp_tokens(&tokens))
        }
        _ => is_hydra_file(db, doc).then(|| HydraSemanticToken::to_lsp_tokens(own)),
    }
}

/// Cached semantic-token list for a document.
#[salsa::tracked(lru = 256)]
pub fn semantic_tokens(
    db: &dyn ty_python_semantic::Db,
    doc: Document,
    config: PythonConfig,
) -> Vec<HydraSemanticToken> {
    debug!("semantic_tokens: executing (cache miss)");
    let parsed = parsed_yaml(db, doc);
    let Ok(content) = parsed.result() else {
        return Vec::new();
    };
    tokenize(content, |target| {
        target_shape(db, config, TargetString::new(db, target.to_string()))
    })
}

/// Generate semantic tokens for syntax highlighting from the already
/// parsed content. Returns tokens sorted by `(line, start_char)`.
///
/// `shape_of` gives the resolved shape of a `_target_` value, or `None`
/// to fall back to guessing it from the spelling.
fn tokenize(
    content: &ParsedContent,
    shape_of: impl Fn(&str) -> Option<TargetShape>,
) -> Vec<HydraSemanticToken> {
    let mut tokens = Vec::new();
    for hydra_obj in &content.hydra_objects {
        tokenize_hydra_keywords(hydra_obj, &shape_of, &mut tokens);
        tokenize_parameters(hydra_obj, &mut tokens);
    }
    with_interpolations(tokens, content)
}

/// The tokens of a document that a launch loads: `own`, those of the document alone, and
/// those of the mappings in `calls`, whose `_target_` is in another config.
fn with_composed_calls(
    own: &[HydraSemanticToken],
    content: &ParsedContent,
    calls: &BTreeSet<(Position, Position)>,
) -> Vec<HydraSemanticToken> {
    let mut tokens = own.to_vec();
    if let Some(tree) = &content.tree {
        tokenize_composed_calls(tree, true, calls, &mut tokens);
    }
    with_interpolations(tokens, content)
}

/// `tokens` in order, with the tokens of each interpolation in place of what is there. Two
/// tokens cannot overlap.
fn with_interpolations(
    mut tokens: Vec<HydraSemanticToken>,
    content: &ParsedContent,
) -> Vec<HydraSemanticToken> {
    let mut parts = Vec::new();
    // The end of the last interpolation that is not in another one.
    let mut end = Position::default();
    for found in &content.interpolations {
        let interpolation = &found.interpolation;
        let mut add = |range: Range, token_type| {
            parts.push(HydraSemanticToken {
                line: range.start.line,
                start_char: range.start.character,
                length: range.end.character - range.start.character,
                token_type,
            });
        };
        match &interpolation.kind {
            InterpolationKind::Key(path) => {
                for (_, range) in &path.keys {
                    add(*range, SemanticTokenType::Variable);
                }
            }
            InterpolationKind::Resolver { name } => add(*name, SemanticTokenType::Function),
            InterpolationKind::Invalid => continue,
        }
        if interpolation.span.start >= end {
            end = interpolation.span.end;
            cut_out(&mut tokens, interpolation.span);
        }
    }
    tokens.extend(parts);
    tokens.sort_by_key(|t| (t.line, t.start_char));
    tokens
}

/// Remove the part of each token that is in `range`, which is on one line.
fn cut_out(tokens: &mut Vec<HydraSemanticToken>, range: Range) {
    let (start, end) = (range.start.character, range.end.character);
    let is_cut = |token: &HydraSemanticToken| {
        let token_end = token.start_char + token.length;
        token.line == range.start.line && token.start_char < end && start < token_end
    };
    let cut: Vec<_> = tokens.extract_if(.., |token| is_cut(token)).collect();
    for token in cut {
        let token_end = token.start_char + token.length;
        let before = (token.start_char, start.saturating_sub(token.start_char));
        let after = (end, token_end.saturating_sub(end));
        for (start_char, length) in [before, after] {
            if length > 0 {
                tokens.push(HydraSemanticToken {
                    start_char,
                    length,
                    ..token
                });
            }
        }
    }
}

fn tokenize_composed_calls(
    node: &ConfigNode,
    is_root: bool,
    calls: &BTreeSet<(Position, Position)>,
    tokens: &mut Vec<HydraSemanticToken>,
) {
    for item in node.items_written_here() {
        tokenize_composed_calls(item, false, calls, tokens);
    }
    let has_own_tokens = node
        .get(TARGET_KEY)
        .and_then(ConfigNode::scalar)
        .is_some_and(|target| matches!(target.config_value(), ConfigScalar::Str(_)));
    let is_call = calls.contains(&(node.range.start, node.range.end)) && !has_own_tokens;
    for entry in node.entries_written_here() {
        let is_defaults_list = is_root && entry.key_text() == Some(DEFAULTS_KEY);
        if is_call && !is_defaults_list {
            tokenize_argument(entry, tokens);
        }
        tokenize_composed_calls(&entry.value, false, calls, tokens);
    }
}

fn tokenize_argument(entry: &ConfigEntry, tokens: &mut Vec<HydraSemanticToken>) {
    let Some(key) = entry.key_text() else {
        return;
    };
    let mut add = |range: Range, token_type| {
        let length = range.end.character.saturating_sub(range.start.character);
        if range.start.line == range.end.line && length > 0 {
            tokens.push(HydraSemanticToken {
                line: range.start.line,
                start_char: range.start.character,
                length,
                token_type,
            });
        }
    };
    if HYDRA_KEYWORDS.contains(&key) {
        add(entry.key.range, SemanticTokenType::Property);
        if key != ARGS_KEY && entry.value.scalar().is_some() {
            let token_type = match key {
                CONVERT_KEY => SemanticTokenType::String,
                _ => SemanticTokenType::Property,
            };
            add(entry.value.range, token_type);
        }
        return;
    }
    add(entry.key.range, SemanticTokenType::Parameter);
    let itself = std::iter::once(&entry.value);
    for value in itself.chain(entry.value.items_written_here()) {
        if let Some(scalar) = value.scalar()
            && value.range != entry.key.range
        {
            add(value.range, scalar_token_type(scalar));
        }
    }
}

fn scalar_token_type(scalar: &Scalar) -> SemanticTokenType {
    match scalar.config_value() {
        ConfigScalar::Int(_) | ConfigScalar::Float => SemanticTokenType::Number,
        ConfigScalar::Str(_) => SemanticTokenType::String,
        ConfigScalar::Bool(_) | ConfigScalar::Null => SemanticTokenType::Property,
    }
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
                None => symbol_token_type(segment.text),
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
                    YamlValue::Mapping | YamlValue::Sequence(_) => continue,
                };
                tokens.push(HydraSemanticToken {
                    line: elem.line,
                    start_char: elem.start,
                    length,
                    token_type,
                });
            }
        } else if !matches!(param.value, YamlValue::Mapping) {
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
    if hydra_object.has_missing_target() {
        tokens.push(HydraSemanticToken {
            line: target.line,
            start_char: target.value_start,
            length: utf16_len(&target.value),
            token_type: SemanticTokenType::String,
        });
    } else {
        tokenize_target_value(
            &target.value,
            target.line,
            target.value_start,
            shape_of(&target.value),
            tokens,
        );
    }

    for (keyword, hp) in hydra_object.keywords() {
        let Some(hp) = hp else { continue };
        let value_token_type = match keyword {
            CONVERT_KEY => Some(SemanticTokenType::String),
            // _args_ values are lists, individual elements handled as positional parameters
            ARGS_KEY => None,
            // _partial_ and _recursive_
            _ => Some(SemanticTokenType::Property),
        };
        emit_keyword_tokens(keyword, &hp, value_token_type, tokens);
    }
}

/// Emit key and optional value tokens for a hydra keyword.
fn emit_keyword_tokens(
    keyword: &str,
    hp: &HydraParameter<KeywordValue<()>>,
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
        && !hp.is_invalid()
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

impl From<TargetSymbolKind> for SemanticTokenType {
    fn from(kind: TargetSymbolKind) -> Self {
        match kind {
            TargetSymbolKind::Class => SemanticTokenType::Class,
            TargetSymbolKind::Function => SemanticTokenType::Function,
            TargetSymbolKind::Method => SemanticTokenType::Method,
        }
    }
}

#[cfg(test)]
mod tests {
    use salsa::Setter;

    use super::*;
    use crate::database::tests::TestDb;
    use crate::python::test_support::filesystem_root;
    use crate::yaml::parse;

    fn tokens_of(content: &str) -> Vec<HydraSemanticToken> {
        tokenize(&parse(content).unwrap(), |_| None)
    }

    fn hydra_yaml() -> &'static str {
        "# @hydra\nmodel:\n  _target_: my.Module\n  param: 42\n"
    }

    fn non_hydra_yaml() -> &'static str {
        "server:\n  host: localhost\n  port: 8080\n"
    }

    #[test]
    fn test_semantic_token_index_round_trips_through_the_legend() {
        for index in 0..SEMANTIC_TOKEN_LEGEND.len() as u32 {
            if let Some(token) = SemanticTokenType::from_index(index) {
                assert_eq!(token.to_index(), index);
            }
        }
        assert_eq!(
            SemanticTokenType::from_index(SEMANTIC_TOKEN_LEGEND.len() as u32),
            None
        );
    }

    /// A MISSING `_target_` is not a module path: it is coloured as an argument's `???` is,
    /// and never resolved.
    #[test]
    fn test_missing_target_is_a_string() {
        use SemanticTokenType::{Parameter, Property, String};

        let parsed = parse("m:\n  _target_: ???\n  a: ???\n").unwrap();
        let tokens: Vec<_> = tokenize(&parsed, |_| panic!("a MISSING target is not resolved"))
            .iter()
            .map(|t| (t.line, t.start_char, t.length, t.token_type))
            .collect();
        assert_eq!(
            tokens,
            [
                (1, 2, 8, Property),
                (1, 12, 3, String),
                (2, 2, 1, Parameter),
                (2, 5, 3, String),
            ]
        );
    }

    #[test]
    fn an_interpolation_has_its_own_tokens() {
        use SemanticTokenType::{Function, Number, Parameter, Property, String, Variable};

        let yaml = "m:\n  _target_: pkg.${x}\n  a: run-${b.c}-1\n  l: ['${.d}', 1]\n  e: ${f:${g},h}\nn: ${i}\n";
        let parsed = parse(yaml).unwrap();
        let calls = BTreeSet::from([(Position::new(1, 2), Position::new(4, 16))]);
        let own = tokenize(&parsed, |_| None);
        let found: Vec<_> = own
            .iter()
            .map(|t| (t.line, t.start_char, t.length, t.token_type))
            .collect();
        assert_eq!(
            found,
            [
                (1, 2, 8, Property),
                (1, 12, 3, SemanticTokenType::Namespace),
                (1, 18, 1, Variable),
                (2, 2, 1, Parameter),
                (2, 5, 4, String),
                (2, 11, 1, Variable),
                (2, 13, 1, Variable),
                (2, 15, 2, String),
                (3, 2, 1, Parameter),
                (3, 6, 1, String),
                (3, 10, 1, Variable),
                (3, 12, 1, String),
                (3, 15, 1, Number),
                (4, 2, 1, Parameter),
                (4, 7, 1, Function),
                (4, 11, 1, Variable),
                (5, 5, 1, Variable),
            ]
        );
        assert_eq!(with_composed_calls(&own, &parsed, &calls), own);
    }

    /// The `(start, length, type)` of each token `tokenize_target_value`
    /// emits for `value` at column 10.
    fn target_value_tokens(
        value: &str,
        shape: Option<TargetShape>,
    ) -> Vec<(u32, u32, SemanticTokenType)> {
        let mut tokens = Vec::new();
        tokenize_target_value(value, 0, 10, shape, &mut tokens);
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
        let tokens = tokens_of(content);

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
        let tokens = tokens_of(content);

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
        let tokens = tokens_of(content);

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
        let tokens = tokens_of(content);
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
        let tokens = tokens_of(content);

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
        let tokens = tokens_of(content);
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
        let mut tokens = tokens_of(content);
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
    fn test_utf16_semantic_token_lengths_count_utf16() {
        // "café" namespace = 4 UTF-16 units (5 bytes); "Modèle" class = 6
        // UTF-16 units (7 bytes).
        let content = "model:\n  _target_: café.Modèle\n";
        let tokens = tokens_of(content);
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

    /// A config whose workspace holds no Python, so no target resolves.
    fn empty_config(db: &TestDb) -> PythonConfig {
        PythonConfig::frozen(
            db,
            filesystem_root().join("empty-workspace"),
            Some("/nonexistent/python".into()),
        )
    }

    #[test]
    fn test_semantic_tokens_hydra_file() {
        let db = TestDb::new();
        let doc = Document::new(&db, hydra_yaml().to_string(), 1, None);
        let config = empty_config(&db);
        let tokens = semantic_tokens(&db, doc, config);
        // "my.Module" → at least a namespace token + a class token + a property token
        assert!(!tokens.is_empty(), "should produce tokens for a hydra file");
    }

    #[test]
    fn test_semantic_tokens_non_hydra_file() {
        let db = TestDb::new();
        let doc = Document::new(&db, non_hydra_yaml().to_string(), 1, None);
        let config = empty_config(&db);
        let tokens = semantic_tokens(&db, doc, config);
        // Non-hydra YAML has no targets → no tokens
        assert!(
            tokens.is_empty(),
            "should produce no tokens for a non-hydra file"
        );
    }

    #[test]
    fn test_semantic_tokens_cache_returns_same_slice() {
        let db = TestDb::new();
        let doc = Document::new(&db, hydra_yaml().to_string(), 1, None);
        let config = empty_config(&db);
        let t1 = semantic_tokens(&db, doc, config) as *const _;
        let t2 = semantic_tokens(&db, doc, config) as *const _;
        // Both calls return a reference to the same cached allocation.
        assert!(std::ptr::eq(t1, t2), "should be the same cached Vec");
    }

    #[test]
    fn test_semantic_tokens_invalidates_on_change() {
        let mut db = TestDb::new();
        let doc = Document::new(&db, hydra_yaml().to_string(), 1, None);
        let config = empty_config(&db);
        let count_before = semantic_tokens(&db, doc, config).len();

        // Change content to add a second target — token count should increase.
        doc.set_text(&mut db).to(
            "# @hydra\nmodel:\n  _target_: my.Module\n  param: 42\nother:\n  _target_: other.Class\n"
                .to_string(),
        );
        doc.set_version(&mut db).to(2);

        let count_after = semantic_tokens(&db, doc, config).len();
        assert!(
            count_after > count_before,
            "token count should increase after adding a second target"
        );
    }

    const MODELS_PY: &str = "\
class partial:
    pass

def MakeModel():
    pass

class Factory:
    @classmethod
    def from_config(cls, config):
        pass

    class Inner:
        pass

class Outer:
    factory = Factory

class Twice:
    outer = Outer
";

    /// A workspace with `pkg/models.py` holding `source`, and a config for it.
    fn models_workspace(db: &mut TestDb, source: &str) -> PythonConfig {
        use ruff_db::system::DbWithWritableSystem;

        let workspace = filesystem_root().join("workspace");
        db.write_file(workspace.join("pkg/__init__.py"), "")
            .expect("write __init__");
        db.write_file(workspace.join("pkg/models.py"), source)
            .expect("write models");
        let config = PythonConfig::frozen(db, workspace, Some("/nonexistent/python".into()));
        db.set_python_config(config);
        config
    }

    /// The `(text, type)` of each token on the `_target_` value of `target`.
    fn target_tokens(
        db: &TestDb,
        config: PythonConfig,
        target: &str,
    ) -> Vec<(String, SemanticTokenType)> {
        let line = format!("  _target_: {target}");
        let doc = Document::new(db, format!("# @hydra\nobj:\n{line}\n"), 1, None);
        semantic_tokens(db, doc, config)
            .iter()
            .filter(|t| t.line == 2 && t.token_type != SemanticTokenType::Property)
            .map(|t| {
                let start = t.start_char as usize;
                let text = line[start..start + t.length as usize].to_string();
                (text, t.token_type)
            })
            .collect()
    }

    fn tokens(expected: &[(&str, SemanticTokenType)]) -> Vec<(String, SemanticTokenType)> {
        expected
            .iter()
            .map(|(text, ty)| (text.to_string(), *ty))
            .collect()
    }

    #[test]
    fn test_semantic_tokens_use_resolved_kinds() {
        use SemanticTokenType::{Class, Function, Method, Namespace};

        let mut db = TestDb::new();
        let config = models_workspace(&mut db, MODELS_PY);

        assert_eq!(
            target_tokens(&db, config, "pkg.models.partial"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("partial", Class)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.MakeModel"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("MakeModel", Function)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.Factory.from_config"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("Factory", Class),
                ("from_config", Method)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.Factory.Inner"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("Factory", Class),
                ("Inner", Class)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.Outer.factory.from_config"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("Outer", Class),
                ("factory", Class),
                ("from_config", Method)
            ])
        );
        assert_eq!(
            target_tokens(&db, config, "pkg.models.Twice.outer.factory"),
            tokens(&[
                ("pkg", Namespace),
                ("models", Namespace),
                ("Twice", Class),
                ("outer", Class),
                ("factory", Class)
            ])
        );
    }

    #[test]
    fn test_semantic_tokens_fall_back_for_unresolved_targets() {
        use SemanticTokenType::{Class, Namespace};

        let mut db = TestDb::new();
        let config = models_workspace(&mut db, MODELS_PY);

        assert_eq!(
            target_tokens(&db, config, "missing.Outer.Inner"),
            tokens(&[
                ("missing", Namespace),
                ("Outer", Namespace),
                ("Inner", Class)
            ])
        );
    }

    /// A Python edit re-runs `semantic_tokens` only when it changes the shape
    /// of a target the document names.
    #[test]
    fn test_semantic_tokens_rerun_only_when_a_shape_changes() {
        use ruff_db::system::DbWithWritableSystem;

        let (mut db, log) = TestDb::with_execution_log();
        let config = models_workspace(&mut db, MODELS_PY);
        let models = filesystem_root().join("workspace/pkg/models.py");
        let doc = Document::new(
            &db,
            "# @hydra\nobj:\n  _target_: pkg.models.partial\n".to_string(),
            1,
            None,
        );
        let ran_tokens = |db: &TestDb| {
            semantic_tokens(db, doc, config);
            db.take_executed(&log)
                .iter()
                .any(|name| name == "semantic_tokens")
        };
        assert!(ran_tokens(&db), "the first request computes the tokens");

        db.write_file(&models, format!("{MODELS_PY}\nEXTRA = 1\n"))
            .expect("edit models");
        assert!(
            !ran_tokens(&db),
            "an edit that keeps every shape must not re-run semantic_tokens"
        );

        db.write_file(
            &models,
            MODELS_PY.replace("class partial:", "def partial():"),
        )
        .expect("edit models");
        assert!(
            ran_tokens(&db),
            "an edit that turns the class into a function must re-run semantic_tokens"
        );
        let tokens = semantic_tokens(&db, doc, config);
        assert_eq!(
            tokens.last().map(|t| t.token_type),
            Some(SemanticTokenType::Function)
        );
    }
}
