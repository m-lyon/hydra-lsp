//! Parsing a Hydra YAML document into its objects and parameters.

use hashlink::LinkedHashMap;
use saphyr::{MarkedYamlOwned, YamlDataOwned};
use std::collections::{HashMap, HashSet};
use tower_lsp::lsp_types::Range;

use super::comments::{header_directives, inline_suppressions};
use super::defaults::{DEFAULTS_KEY, defaults_list};
use super::interpolation::config_interpolations;
use super::keywords::{
    ARGS_KEY, CONVERT_KEY, HYDRA_KEYWORDS, InstantiateFlag, InstantiateOptions, KeywordValue,
    PARTIAL_KEY, RECURSIVE_KEY, TARGET_KEY,
};
use super::load::{find_entry, is_interpolated, load_documents, scalar_of};
use super::model::{
    ArgKind, ConfigValue, EntryKind, HydraObject, HydraParameter, InlineArgsText, LineEntry,
    MissingValue, Parameter, ParsedContent, PositionedValue, YamlParseError, YamlValue,
};
use super::package::package_header;
use super::position::{
    EntrySpan, cp_to_utf16_col, entry_span, marker_to_line0, node_lsp_range, node_range,
    utf16_col_to_byte_offset, utf16_len,
};
use super::scalar::Scalar;
use super::tree::ConfigNode;
use crate::rules::DiagnosticRule;

/// Parse YAML content and extract all `_target_` references with their parameters.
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

    let header = header_directives(content);
    let parsed = ParsedContent {
        file_suppressions: header.suppressions,
        instantiate_directives: header.instantiate,
        context_directives: header.context,
        package: package_header(content),
        ..ParsedContent::default()
    };
    let Some(document) = docs.first() else {
        return Ok(parsed);
    };

    let lines: Vec<&str> = content.lines().collect();

    let source = SourceText {
        lines: &lines,
        scalars: &scalars,
    };
    let mut hydra_objects = Extractor::extract(source, document);

    let file_options = parsed.instantiate_directives.options();
    for hydra_object in &mut hydra_objects {
        hydra_object.instantiate_options = hydra_object.instantiate_options.or(file_options);
    }

    let line_entries = line_entries(&hydra_objects);
    attach_suppressions(content, &mut hydra_objects);

    let tree = ConfigNode::of(document, &lines, &scalars, Range::default());
    let defaults = defaults_list(&tree);
    let mut interpolations = config_interpolations(&tree, &lines);
    if defaults.is_some() {
        interpolations.retain(|found| found.path.first().is_none_or(|key| key != DEFAULTS_KEY));
    }

    Ok(ParsedContent {
        hydra_objects,
        line_entries,
        tree: Some(tree),
        defaults,
        interpolations,
        ..parsed
    })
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
            let missing_lines = object
                .parameters
                .iter()
                .flat_map(|p| p.missing_values.iter().map(|m| m.range.start.line));
            std::iter::once(object.target.line)
                .chain(object.parameters.iter().map(|p| p.line))
                .chain(missing_lines)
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
            for missing in &mut param.missing_values {
                missing.suppressed = rules_by_line
                    .get(&missing.range.start.line)
                    .is_some_and(|rules| rules.contains(&DiagnosticRule::MissingValue));
            }
        }
    }
}

/// The targets and parameters of `hydra_objects` that start on each line, sorted by `start`.
fn line_entries(hydra_objects: &[HydraObject]) -> HashMap<u32, Vec<LineEntry>> {
    let mut line_entries: HashMap<u32, Vec<LineEntry>> = HashMap::new();
    for (index, hydra_obj) in hydra_objects.iter().enumerate() {
        add_line_entries(hydra_obj, index, &mut line_entries);
    }
    for entries in line_entries.values_mut() {
        entries.sort_by_key(|entry| (entry.start, entry.object_index));
    }
    line_entries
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
        && let KeywordValue::Known(Some(inline)) = &hp.value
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
fn value_bracket_byte(line_text: &str, key: usize) -> Option<usize> {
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

/// The lines of a document, and its scalars as they are written.
#[derive(Clone, Copy)]
struct SourceText<'a> {
    lines: &'a [&'a str],
    /// Each untagged scalar, by the codepoint index it starts at.
    scalars: &'a HashMap<usize, Scalar>,
}

impl SourceText<'_> {
    /// `node` as a `YamlValue`.
    ///
    /// `enclosing_line` is the 0-based line to attribute nested values to when
    /// saphyr gives them no position of their own — see [`marker_to_line0`].
    fn yaml_value(self, node: &MarkedYamlOwned, enclosing_line: u32) -> YamlValue {
        if let Some(scalar) = scalar_of(node, self.scalars) {
            return YamlValue::of(&scalar);
        }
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
                        let (line, start, end) = node_range(item, self.lines, enclosing_line);
                        PositionedValue {
                            value: self.yaml_value(item, line),
                            line,
                            start,
                            end,
                        }
                    })
                    .collect(),
            )
        } else if data.is_mapping() {
            YamlValue::Mapping
        } else {
            YamlValue::Null
        }
    }

    /// The Hydra keyword `keyword` of `map`, with the value that `read` gives.
    fn keyword<T>(
        self,
        map: &LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
        keyword: &str,
        read: impl FnOnce(&MarkedYamlOwned) -> KeywordValue<T>,
    ) -> Option<HydraParameter<KeywordValue<T>>> {
        let (key_node, val_node) = find_entry(map, keyword)?;
        let span = entry_span(key_node, val_node, self.lines);
        Some(HydraParameter::new(read(val_node), span))
    }

    fn target(
        self,
        key_node: &MarkedYamlOwned,
        value_node: &MarkedYamlOwned,
        target: &str,
    ) -> HydraParameter<String> {
        let mut span = entry_span(key_node, value_node, self.lines);
        // The target's value range is its text, inside any quotes.
        span.value_start = self.target_start(value_node, span.line);
        span.value_end = span.value_start + utf16_len(target);
        HydraParameter::new(target.to_string(), span)
    }

    /// The UTF-16 column where the text of a target starts, after any opening quote.
    ///
    /// The column is measured on the value's own line; `key_line` only stands
    /// in if the value has no position (a scalar always has one).
    fn target_start(self, value_node: &MarkedYamlOwned, key_line: u32) -> u32 {
        let line0 = marker_to_line0(value_node.span.start.line(), key_line);
        let cp_col = value_node.span.start.col() as u32;
        let utf16_col = cp_to_utf16_col(self.lines, line0, cp_col);

        // Check whether the value begins with a quote. saphyr's `index()` is a
        // codepoint offset, not a byte offset, so read the character by
        // codepoint position on the value's own line instead of indexing bytes.
        if matches!(
            self.line(line0).chars().nth(cp_col as usize),
            Some('"' | '\'')
        ) {
            return utf16_col + 1;
        }
        utf16_col
    }

    fn line(&self, line: u32) -> &str {
        self.lines.get(line as usize).copied().unwrap_or("")
    }

    /// The text of the inline flow sequence that starts at `span`, or `None` for a block
    /// sequence.
    fn inline_args(self, span: &EntrySpan) -> Option<InlineArgsText> {
        let line_text = self.line(span.line);
        let key = utf16_col_to_byte_offset(line_text, span.key_start as usize);
        let bracket_byte = value_bracket_byte(line_text, key)?;
        Some(InlineArgsText {
            bracket_col: utf16_len(&line_text[..bracket_byte]),
            text_after_bracket: line_text[bracket_byte + 1..].to_string(),
        })
    }

    /// The OmegaConf MISSING values (`???`) in `node`
    fn missing_values(self, node: &MarkedYamlOwned, enclosing_line: u32) -> Vec<MissingValue> {
        let mut found = Vec::new();
        self.collect_missing_values(node, enclosing_line, String::new(), &mut found);
        found
    }

    fn collect_missing_values(
        self,
        node: &MarkedYamlOwned,
        enclosing_line: u32,
        path: String,
        found: &mut Vec<MissingValue>,
    ) {
        match &node.data {
            YamlDataOwned::Sequence(items) => {
                for (index, item) in items.iter().enumerate() {
                    let path = format!("{path}[{index}]");
                    self.collect_missing_values(item, enclosing_line, path, found);
                }
            }
            YamlDataOwned::Mapping(map) if !node.data.contains_mapping_key(TARGET_KEY) => {
                for (key, value) in map {
                    let Some(name) = key.data.as_str() else {
                        continue;
                    };
                    let path = format!("{path}.{name}");
                    self.collect_missing_values(value, enclosing_line, path, found);
                }
            }
            _ => {
                if scalar_of(node, self.scalars).is_some_and(|scalar| scalar.is_missing()) {
                    found.push(MissingValue {
                        path,
                        named_by: None,
                        range: node_lsp_range(node, self.lines, enclosing_line),
                        suppressed: false,
                    });
                }
            }
        }
    }
}

/// Collects the `_target_` nodes of a document, in the order they appear. A node comes ahead
/// of the nodes nested in it.
///
/// The `options` of each method are the `_convert_` and `_recursive_` that its node inherits
/// from its ancestors.
struct Extractor<'a> {
    source: SourceText<'a>,
    hydra_objects: Vec<HydraObject>,
}

impl<'a> Extractor<'a> {
    fn extract(source: SourceText<'a>, document: &MarkedYamlOwned) -> Vec<HydraObject> {
        let mut extractor = Extractor {
            source,
            hydra_objects: Vec::new(),
        };
        extractor.value(document, InstantiateOptions::default());
        extractor.hydra_objects
    }

    /// `node` as a [`ConfigValue`] linked to the nodes extracted from it.
    fn value(&mut self, node: &MarkedYamlOwned, options: InstantiateOptions) -> ConfigValue {
        match &node.data {
            YamlDataOwned::Mapping(map) => {
                let options = options.with_keys_of(map, self.source.scalars);
                match find_entry(map, TARGET_KEY) {
                    Some((key_node, value_node)) => match value_node.data.as_str() {
                        Some(target) => {
                            let target = self.source.target(key_node, value_node, target);
                            self.object(map, target, options)
                        }
                        None => ConfigValue::of(node, self.source.scalars),
                    },
                    None => self.mapping(map, options),
                }
            }
            YamlDataOwned::Sequence(items) => {
                ConfigValue::Sequence(items.iter().map(|item| self.value(item, options)).collect())
            }
            _ => ConfigValue::of(node, self.source.scalars),
        }
    }

    /// A mapping with no `_target_`.
    fn mapping(
        &mut self,
        map: &LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
        options: InstantiateOptions,
    ) -> ConfigValue {
        let entries = map
            .iter()
            .filter_map(|(key, value)| {
                let value = self.value(value, options);
                Some((key.data.as_str()?.to_string(), value))
            })
            .collect();
        ConfigValue::Mapping {
            entries,
            node: None,
            dataclass: None,
        }
    }

    /// The mapping `map`, which has the `_target_` key `target`.
    fn object(
        &mut self,
        map: &LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
        target: HydraParameter<String>,
        options: InstantiateOptions,
    ) -> ConfigValue {
        let source = self.source;
        let read_bool = |node: &MarkedYamlOwned| KeywordValue::bool_of(node, source.scalars);
        let index = self.hydra_objects.len();
        self.hydra_objects.push(HydraObject {
            target,
            parameters: Vec::new(),
            suppressed_rules: HashSet::new(),
            partial: source.keyword(map, PARTIAL_KEY, read_bool),
            recursive: source.keyword(map, RECURSIVE_KEY, read_bool),
            convert: source.keyword(map, CONVERT_KEY, KeywordValue::convert_of),
            args: None,
            instantiate_options: options,
        });

        let mut parameters = Vec::new();
        let mut positional = Vec::new();
        let mut entries = Vec::with_capacity(map.len());
        for (key_node, val_node) in map {
            let Some(key) = key_node.data.as_str() else {
                continue;
            };
            let config = if key == ARGS_KEY {
                let span = entry_span(key_node, val_node, source.lines);
                let items = val_node.data.as_sequence();
                let list = items.map(|_| source.inline_args(&span));
                positional = items
                    .into_iter()
                    .flatten()
                    .map(|item| self.positional_argument(item, span.line, options))
                    .collect();
                let args = KeywordValue::new(list, is_interpolated(val_node));
                self.hydra_objects[index].args = Some(HydraParameter::new(args, span));
                if items.is_some() {
                    let configs = positional
                        .iter()
                        .map(|param: &Parameter| param.config.clone());
                    ConfigValue::Sequence(configs.collect())
                } else {
                    ConfigValue::of(val_node, source.scalars)
                }
            } else if HYDRA_KEYWORDS.contains(&key) {
                ConfigValue::of(val_node, source.scalars)
            } else {
                let span = entry_span(key_node, val_node, source.lines);
                let parameter = self.keyword_argument(key, &span, val_node, options);
                let config = parameter.config.clone();
                parameters.push(parameter);
                config
            };
            entries.push((key.to_string(), config));
        }
        parameters.extend(positional);
        self.hydra_objects[index].parameters = parameters;
        ConfigValue::Mapping {
            entries: entries.into(),
            node: Some(index),
            dataclass: None,
        }
    }

    fn keyword_argument(
        &mut self,
        key: &str,
        span: &EntrySpan,
        node: &MarkedYamlOwned,
        options: InstantiateOptions,
    ) -> Parameter {
        Parameter {
            kind: ArgKind::Keyword {
                key: key.to_string(),
                key_start: span.key_start,
            },
            value: self.source.yaml_value(node, span.line),
            config: self.value(node, options),
            line: span.line,
            value_range: node_lsp_range(node, self.source.lines, span.line),
            suppressed_rules: HashSet::new(),
            missing_values: self.source.missing_values(node, span.line),
        }
    }

    /// An item of the `_args_` list on `args_line`.
    fn positional_argument(
        &mut self,
        item: &MarkedYamlOwned,
        args_line: u32,
        options: InstantiateOptions,
    ) -> Parameter {
        let value_range = node_lsp_range(item, self.source.lines, args_line);
        Parameter {
            kind: ArgKind::Positional,
            value: self.source.yaml_value(item, value_range.start.line),
            config: self.value(item, options),
            line: value_range.start.line,
            value_range,
            suppressed_rules: HashSet::new(),
            missing_values: self.source.missing_values(item, args_line),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use saphyr::ScalarStyle;
    use std::collections::HashMap;
    use tower_lsp::lsp_types::{Position, Range};

    use crate::rules::DiagnosticRule;
    use crate::yaml::detect::is_hydra_text;
    use crate::yaml::keywords::{ConvertMode, InstantiateDefaults, Setting};
    use crate::yaml::scalar::Scalar;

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

    /// `(target, convert, recursive)` for each node of `content`.
    fn instantiate_options(content: &str) -> Vec<(String, Option<ConvertMode>, Option<bool>)> {
        parse(content)
            .unwrap()
            .hydra_objects
            .into_iter()
            .map(|object| {
                (
                    object.target.value,
                    object.instantiate_options.convert.and_then(Setting::known),
                    object
                        .instantiate_options
                        .recursive
                        .and_then(Setting::known),
                )
            })
            .collect()
    }

    /// The parameters of the first node, by key or `_args_` index.
    fn first_parameters(content: &str) -> Vec<Parameter> {
        parse(content).unwrap().hydra_objects[0].parameters.clone()
    }

    #[test]
    fn test_parse_simple_config() {
        let content = r#"
model:
  _target_: myproject.Model
  hidden_size: 256
  num_layers: 12
"#;
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
    fn test_invalid_quote_opening_only() {
        // Test that YAML parser rejects "_target_: (opening quote but no closing quote)
        let content = r#"
model:
  "_target_: myproject.Model
  hidden_size: 256
"#;
        let result = parse(content);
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
        let parsed_content = parse(content).unwrap();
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
        let result = parse(content);
        assert!(
            result.is_err(),
            "Should fail to parse YAML with mismatched quotes"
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = parsed_content.hydra_objects.first().unwrap();
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 2);
        assert_eq!(hydra_object.target.key_start, 2); // Position of opening quote of key
        // value_start should point to after the opening quote of the value
        assert_eq!(hydra_object.target.value_start, 15); // Position after opening quote of value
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
        assert!(is_hydra_text(yaml));

        // Parse and verify all targets are found
        let result = parse(yaml);
        assert!(result.is_ok());
        let parsed_content = result.unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 3); // config._target_, items[0]._target_, items[1]._target_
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
        assert!(is_hydra_text(yaml));

        let result = parse(yaml);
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
        assert!(is_hydra_text(yaml));

        let result = parse(yaml);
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
        assert!(is_hydra_text(yaml));

        let result = parse(yaml);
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
        let parsed_content = parse(content).unwrap();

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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = &parsed_content.hydra_objects[0];
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert!(
            hydra_object
                .partial
                .as_ref()
                .is_some_and(|p| p.value == KeywordValue::Known(true)),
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
        let parsed_content = parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = &parsed_content.hydra_objects[0];
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert_eq!(hydra_object.target.line, 3, "_target_ should be on line 3");
        assert!(
            hydra_object
                .partial
                .as_ref()
                .is_some_and(|p| p.value == KeywordValue::Known(true)),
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
        let parsed_missing = parse(content_missing).unwrap();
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
        let parsed_false = parse(content_false).unwrap();
        assert_eq!(parsed_false.hydra_objects.len(), 1);
        assert!(
            parsed_false.hydra_objects[0]
                .partial
                .as_ref()
                .is_some_and(|p| p.value == KeywordValue::Known(false)),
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
        let parsed_content = parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 1);

        let hydra_object = &parsed_content.hydra_objects[0];
        assert_eq!(hydra_object.target.value, "myproject.Model");
        assert!(
            hydra_object
                .partial
                .as_ref()
                .is_some_and(|p| p.is_invalid()),
            "Expected an invalid partial when _partial_ is a string"
        );
    }

    #[test]
    fn test_partial_does_not_create_target_without_target_key() {
        let content = r#"
model:
  _partial_: true
  hidden_size: 256
"#;
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
                .is_some_and(|p| p.value == KeywordValue::Known(true))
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
                .is_some_and(|p| p.value == KeywordValue::Known(true))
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
        let parsed_content = parse(content).unwrap();
        assert_eq!(parsed_content.hydra_objects.len(), 2);

        let outer = &parsed_content.hydra_objects[0];
        assert_eq!(outer.target.value, "pkg.Outer");
        assert!(
            outer
                .partial
                .as_ref()
                .is_some_and(|p| p.value == KeywordValue::Known(true))
        );

        let inner = &parsed_content.hydra_objects[1];
        assert_eq!(inner.target.value, "pkg.Inner");
        assert!(
            inner
                .partial
                .as_ref()
                .is_some_and(|p| p.value == KeywordValue::Known(false))
        );
    }

    #[test]
    fn test_file_suppression_in_header() {
        let content = "\
# hydrust: ignore[missing-argument, unknown-argument]
# @hydra
db:
  _target_: my_module.DB
  host: localhost
";
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
        let parsed_content = parse(content).unwrap();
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
    fn test_recursive_true_parsed() {
        let content = r#"
model:
  _target_: myproject.Model
  _recursive_: true
  param: 1
"#;
        let parsed = parse(content).unwrap();
        assert_eq!(parsed.hydra_objects.len(), 1);
        let hydra_object = &parsed.hydra_objects[0];
        let rec = hydra_object
            .recursive
            .as_ref()
            .expect("recursive should be present");
        assert_eq!(rec.value, KeywordValue::Known(true));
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
        let parsed = parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let rec = hydra_object
            .recursive
            .as_ref()
            .expect("recursive should be present");
        assert_eq!(rec.value, KeywordValue::Known(false));
    }

    #[test]
    fn test_recursive_invalid_value() {
        let content = r#"
model:
  _target_: myproject.Model
  _recursive_: "yes"
"#;
        let parsed = parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let rec = hydra_object
            .recursive
            .as_ref()
            .expect("recursive should be present");
        assert!(rec.is_invalid());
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
            let parsed = parse(&content).unwrap();
            let object = &parsed.hydra_objects[0];
            for (keyword, hp) in [
                ("_partial_", &object.partial),
                ("_recursive_", &object.recursive),
            ] {
                let hp = hp.as_ref().unwrap();
                assert_eq!(hp.value.known().copied(), expected, "{keyword}: {text}");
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
        for mode_str in ConvertMode::NAMES {
            let content = format!(
                "\nmodel:\n  _target_: myproject.Model\n  _convert_: {}\n",
                mode_str
            );
            let parsed = parse(&content).unwrap();
            let hydra_object = &parsed.hydra_objects[0];
            let conv = hydra_object
                .convert
                .as_ref()
                .unwrap_or_else(|| panic!("Should parse _convert_: {}", mode_str));
            assert!(conv.value.known().is_some());
        }
    }

    #[test]
    fn test_convert_invalid_value() {
        let content = r#"
model:
  _target_: myproject.Model
  _convert_: invalid
"#;
        let parsed = parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let conv = hydra_object
            .convert
            .as_ref()
            .expect("convert should be present");
        assert!(conv.is_invalid());
    }

    #[test]
    fn test_args_valid_list() {
        let content = r#"
model:
  _target_: myproject.Model
  _args_: [1, 2, 3]
"#;
        let parsed = parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let args = hydra_object.args.as_ref().expect("args should be present");
        // Inline flow sequence should have InlineArgsText
        let inline = args
            .value
            .known()
            .and_then(Option::as_ref)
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

    #[test]
    fn test_partial_interpolation() {
        for (value, unknown) in [("${a}", true), ("x-${a}", false), ("1", false)] {
            let parsed = parse(&format!("_target_: pkg.f\n_partial_: {value}\n")).unwrap();
            let object = &parsed.hydra_objects[0];
            assert_eq!(object.partial_is_unknown(), unknown, "{value}");
            assert_eq!(
                object.partial.as_ref().unwrap().is_invalid(),
                !unknown,
                "{value}"
            );
        }
    }

    #[test]
    fn test_convert_and_recursive_interpolation() {
        let content = "\
_target_: pkg.A
_convert_: ${c}
_recursive_: ${f}
inherits: {_target_: pkg.B}
sets: {_target_: pkg.C, _convert_: all, _recursive_: false}
invalid: {_target_: pkg.D, _convert_: 'x-${c}', _recursive_: 'x-${f}'}
";
        let modes: Vec<_> = parse(content)
            .unwrap()
            .hydra_objects
            .iter()
            .map(|object| {
                let defaults = InstantiateDefaults::default();
                (
                    object.convert_mode(defaults),
                    object.is_recursive(defaults),
                    object
                        .convert
                        .as_ref()
                        .is_some_and(HydraParameter::is_invalid),
                    object
                        .recursive
                        .as_ref()
                        .is_some_and(HydraParameter::is_invalid),
                )
            })
            .collect();
        assert_eq!(
            modes,
            [
                (None, None, false, false),
                (None, None, false, false),
                (Some(ConvertMode::All), Some(false), false, false),
                (None, None, true, true),
            ]
        );
    }

    #[test]
    fn test_args_interpolation() {
        for (value, unknown) in [
            ("${a}", true),
            ("'${a}'", true),
            ("x-${a}", false),
            ("1", false),
        ] {
            let parsed = parse(&format!("_target_: pkg.f\n_args_: {value}\n")).unwrap();
            let object = &parsed.hydra_objects[0];
            assert_eq!(object.args_are_unknown(), unknown, "{value}");
            assert_eq!(
                object.args.as_ref().unwrap().is_invalid(),
                !unknown,
                "{value}"
            );
        }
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
        let parsed = parse(content).unwrap();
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
        let parsed = parse(content).unwrap();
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
        let parsed = parse(content).unwrap();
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
        let parsed = parse(content).unwrap();
        let args = parsed.hydra_objects[0]
            .args
            .as_ref()
            .expect("args should be present");
        assert!(
            args.value == KeywordValue::Known(None),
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
        let parsed = parse(content).unwrap();
        let args = parsed.hydra_objects[0]
            .args
            .as_ref()
            .expect("args should be present");
        let inline = args
            .value
            .known()
            .and_then(Option::as_ref)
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
            let parsed = parse(content).unwrap();
            let args = parsed.hydra_objects[0]
                .args
                .as_ref()
                .expect("args should be present");
            let inline = args
                .value
                .known()
                .and_then(Option::as_ref)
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
        let parsed = parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        let args = hydra_object.args.as_ref().expect("args should be present");
        assert!(args.is_invalid());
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
        let parsed = parse(content).unwrap();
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
        let parsed = parse(content).unwrap();
        let hydra_object = &parsed.hydra_objects[0];
        assert!(hydra_object.recursive.is_none());
        assert!(hydra_object.convert.is_none());
        assert!(hydra_object.args.is_none());
    }

    #[test]
    fn test_utf16_param_columns_with_astral_key() {
        // Key contains an astral-plane char (😀 = 2 UTF-16 units). Columns after
        // it must be reported in UTF-16, not codepoints.
        //   line 2: "  😀x: 256"
        //   cols:    0 1 23 4 5 67...  ('😀' spans UTF-16 cols 2-3)
        let content = "model:\n  _target_: pkg.M\n  😀x: 256\n";
        let parsed = parse(content).unwrap();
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
        let parsed = parse(content).unwrap();
        let obj = &parsed.hydra_objects[0];
        assert_eq!(obj.target.value_start, 12, "value_start (UTF-16)");
        assert_eq!(
            obj.target_value_end() - obj.target.value_start,
            11,
            "value span must be the UTF-16 length, not the byte length"
        );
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
        // An untagged scalar has the value that OmegaConf gives it.
        assert_eq!(parameters[0].value, YamlValue::Integer(15));
        assert_eq!(parameters[5].value, YamlValue::String("12".to_string()));
        assert_eq!(parameters[8].value, YamlValue::String("0o17".to_string()));
    }

    #[test]
    fn test_tagged_collection_is_kept() {
        let parameters = first_parameters("m:\n  _target_: pkg.f\n  xs: !custom [1, 2]\n");
        assert_eq!(parameters.len(), 1);
        assert_eq!(parameters[0].scalar(), None);
    }

    #[test]
    fn test_parameter_links_nested_target() {
        let parsed = parse(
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

    /// A `_target_` mapping's value keeps every entry in source order, and links the targets
    /// nested in it.
    #[test]
    fn test_target_value_keeps_its_entries() {
        let parsed = parse(
            "\
m:
  _target_: pkg.Outer
  inner:
    a: 1
    _args_:
      - _target_: pkg.Arg
    _target_: pkg.Inner
    _partial_: true
    deep:
      _target_: pkg.Deep
",
        )
        .unwrap();
        let ConfigValue::Mapping { entries, node, .. } =
            &parsed.hydra_objects[0].parameters[0].config
        else {
            panic!("expected a mapping");
        };
        assert_eq!(*node, Some(1));
        let keys: Vec<_> = entries.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["a", "_args_", "_target_", "_partial_", "deep"]);
        let ConfigValue::Sequence(args) = &entries[1].1 else {
            panic!("expected a sequence");
        };
        assert!(matches!(
            args[..],
            [ConfigValue::Mapping { node: Some(2), .. }]
        ));
        assert!(matches!(
            entries[4].1,
            ConfigValue::Mapping { node: Some(3), .. }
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
        let parsed = parse(content).unwrap();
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
        let parsed = parse(content).unwrap();
        let convert = parsed.instantiate_directives.convert.as_ref().unwrap();
        assert_eq!(
            (convert.value, convert.line),
            (KeywordValue::Known(ConvertMode::Object), 1)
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
        let parsed = parse(content).unwrap();
        let directives = &parsed.instantiate_directives;
        let convert = directives.convert.as_ref().unwrap();
        assert!(convert.is_invalid());
        assert_eq!(
            (convert.line, convert.value_start, convert.value_end),
            (0, 19, 29)
        );
        assert!(directives.recursive.as_ref().unwrap().is_invalid());
        // Invalid directives, and one below the header, set nothing.
        assert_eq!(
            parsed.hydra_objects[0].instantiate_options,
            InstantiateOptions::default()
        );
    }

    #[test]
    fn test_effective_modes_fall_back_to_defaults() {
        let parsed = parse("a:\n  _target_: pkg.A\n").unwrap();
        let object = &parsed.hydra_objects[0];
        assert_eq!(
            object.convert_mode(InstantiateDefaults::default()),
            Some(ConvertMode::None)
        );
        assert_eq!(
            object.is_recursive(InstantiateDefaults::default()),
            Some(true)
        );
        let defaults = InstantiateDefaults {
            convert: ConvertMode::All,
            recursive: false,
        };
        assert_eq!(object.convert_mode(defaults), Some(ConvertMode::All));
        assert_eq!(object.is_recursive(defaults), Some(false));
    }

    #[test]
    fn test_inline_suppression_applies_to_every_parameter_on_the_line() {
        let content =
            "model: {_target_: m.Model,\n  lr: 1, wd: 2}  # hydrust: ignore[unknown-argument]\n";
        let parsed = parse(content).unwrap();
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
        let parsed = parse(content).unwrap();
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

    #[test]
    fn test_parse_comment_only_file() {
        let parsed = parse("# @hydra\n").expect("a comment-only file parses");
        assert!(parsed.hydra_objects.is_empty());
    }

    #[test]
    fn a_file_with_only_comments_keeps_its_directives() {
        let parsed = parse(
            "# hydrust: ignore[missing-value]\n# hydrust: convert[all]\n# hydrust: run[--main app:main]\n",
        )
        .unwrap();
        assert!(
            parsed
                .file_suppressions
                .contains(&DiagnosticRule::MissingValue)
        );
        assert!(parsed.instantiate_directives.convert.is_some());
        assert_eq!(parsed.context_directives.runs.len(), 1);
    }
}
