//! The `_target_` nodes of a composed config, as the rules read the nodes of one file.

use std::cell::RefCell;
use std::collections::HashSet;

use ruff_db::system::SystemPath;
use saphyr::ScalarStyle;
use tower_lsp::lsp_types::Range;

use crate::compose::Composition;
use crate::config::{ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, Source};
use crate::rules::DiagnosticRule;
use crate::yaml::{
    ARGS_KEY, ArgKind, CONVERT_KEY, ConfigScalar, ConfigValue, ConvertMode, HYDRA_KEYWORDS,
    HydraObject, HydraParameter, InlineArgsText, InstantiateOptions, KeywordValue, MissingValue,
    PARTIAL_KEY, Parameter, PositionedValue, RECURSIVE_KEY, Scalar, TARGET_KEY, YamlValue,
    is_interpolation, line_range, utf16_len,
};

/// The call that `node`, a node of `composition`, describes. Its positions are made up.
pub(crate) fn composed_object(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    node: &ComposedNode,
) -> Option<HydraObject> {
    node.mapping()?.target()?;
    let objects = ComposedObjects::of(db, composition, node).objects;
    objects.into_iter().next()
}

/// The `_target_` nodes of a composed config, as the rules read the nodes of one file.
///
/// The rules report a position by line and column only. Each position they are given has a
/// made-up line: an index into `positions`, which holds what supplied it.
pub(crate) struct ComposedObjects<'a> {
    db: &'a dyn ty_python_semantic::Db,
    composition: &'a Composition,
    pub(super) objects: Vec<HydraObject>,
    /// The path in the config of the node that is read.
    path: Vec<String>,
    positions: RefCell<Vec<(Source, Range)>>,
}

impl<'a> ComposedObjects<'a> {
    pub(super) fn of(
        db: &'a dyn ty_python_semantic::Db,
        composition: &'a Composition,
        node: &ComposedNode,
    ) -> Self {
        let mut objects = Self {
            db,
            composition,
            objects: Vec::new(),
            path: Vec::new(),
            positions: RefCell::default(),
        };
        objects.value(node, InstantiateOptions::default());
        objects
    }

    fn range(&self, source: Source) -> Range {
        let range = source.range().unwrap_or_default();
        let mut positions = self.positions.borrow_mut();
        let line = positions.len() as u32;
        positions.push((source, range));
        made_up(line, range)
    }

    /// The file and the range that supplied `made_up_range`, a range of [`Self::range`] or
    /// a part of it. `None` for an override.
    pub(crate) fn location(&self, made_up_range: Range) -> Option<(&'a SystemPath, Range)> {
        let line = made_up_range.start.line;
        let &(source, original) = self.positions.borrow().get(line as usize)?;
        let (path, _) = self.composition.location(source)?;
        let range = if made_up_range == made_up(line, original) {
            original
        } else {
            made_up(original.start.line, made_up_range)
        };
        Some((path, range))
    }

    /// Whether the last config that the launch merges supplied the made-up line `line`.
    pub(crate) fn is_in_last_config(&self, line: u32) -> bool {
        let last = self.composition.merge_order.last();
        let positions = self.positions.borrow();
        let source = positions.get(line as usize).map(|(source, _)| *source);
        source.and_then(Source::config).as_ref() == last
    }

    /// The rules that an `ignore` comment on the line of `source` turns off.
    fn ignored(&self, source: Source) -> HashSet<DiagnosticRule> {
        let (Some(document), Some(range)) = (self.composition.document_of(source), source.range())
        else {
            return HashSet::new();
        };
        document.ignored_rules(self.db, range.start.line)
    }

    /// The options of the `# hydrust: convert[...]` and `recursive[...]` directives of the
    /// file of `source`.
    fn file_options(&self, source: Source) -> InstantiateOptions {
        let Some(config) = source.config() else {
            return InstantiateOptions::default();
        };
        let parsed = self.composition.config(config).document.parsed(self.db);
        parsed
            .result()
            .map(|parsed| parsed.instantiate_directives.options())
            .unwrap_or_default()
    }

    fn value(&mut self, node: &ComposedNode, options: InstantiateOptions) -> ConfigValue {
        match &node.kind {
            ComposedKind::Mapping(mapping) => {
                let options = with_keys_of(mapping, options);
                if let Some((target, text)) = mapping.target() {
                    let text = text.clone();
                    return self.object(mapping, target, &text, options);
                }
                let entries = mapping
                    .entries
                    .iter()
                    .map(|entry| {
                        let value = self.child(&entry.key, &entry.value, options);
                        (entry.key.clone(), value)
                    })
                    .collect();
                ConfigValue::Mapping {
                    entries,
                    node: None,
                    dataclass: mapping.class.clone(),
                }
            }
            ComposedKind::Sequence(items) => {
                let items = items.iter().enumerate();
                let items =
                    items.map(|(index, item)| self.child(&index.to_string(), item, options));
                ConfigValue::Sequence(items.collect())
            }
            // OmegaConf converts what an interpolation gives to the type of the field.
            ComposedKind::Scalar(scalar) if node.hint.is_some() && scalar.text.contains("${") => {
                ConfigValue::Other
            }
            ComposedKind::Scalar(scalar) => ConfigValue::Scalar(scalar.clone()),
            ComposedKind::Other => ConfigValue::Other,
        }
    }

    /// The value of `node`, which is at `key` of the node that is read.
    fn child(
        &mut self,
        key: &str,
        node: &ComposedNode,
        options: InstantiateOptions,
    ) -> ConfigValue {
        self.path.push(key.to_string());
        let value = self.value(node, options);
        self.path.pop();
        value
    }

    /// The mapping `mapping`, which has the `_target_` entry `target`.
    fn object(
        &mut self,
        mapping: &ComposedMapping,
        target: &ComposedEntry,
        text: &Scalar,
        options: InstantiateOptions,
    ) -> ConfigValue {
        let index = self.objects.len();
        let object = HydraObject {
            target: self.target(target, text),
            parameters: Vec::new(),
            suppressed_rules: self.ignored(target.key_source),
            partial: self.keyword(mapping, PARTIAL_KEY, bool_value),
            recursive: self.keyword(mapping, RECURSIVE_KEY, bool_value),
            convert: self.keyword(mapping, CONVERT_KEY, convert_value),
            args: None,
            instantiate_options: options.or(self.file_options(target.key_source)),
        };
        self.objects.push(object);

        let mut parameters = Vec::new();
        let mut positional = Vec::new();
        let mut entries = Vec::with_capacity(mapping.entries.len());
        for entry in &mapping.entries {
            let key = entry.key.as_str();
            let config = if key == ARGS_KEY {
                self.objects[index].args = Some(self.args(entry));
                positional = self.positional_arguments(entry, options);
                let configs = positional.iter().map(|p: &Parameter| p.config.clone());
                ConfigValue::Sequence(configs.collect())
            } else if HYDRA_KEYWORDS.contains(&key) {
                plain_value(&entry.value)
            } else {
                let parameter = self.keyword_argument(entry, options);
                let config = parameter.config.clone();
                parameters.push(parameter);
                config
            };
            entries.push((key.to_string(), config));
        }
        parameters.extend(positional);
        self.objects[index].parameters = parameters;
        ConfigValue::Mapping {
            entries: entries.into(),
            node: Some(index),
            dataclass: mapping.class.clone(),
        }
    }

    fn target(&self, target: &ComposedEntry, text: &Scalar) -> HydraParameter<String> {
        let key = self.range(target.key_source);
        let value = self.range(target.value.source);
        let quoted = matches!(
            text.style,
            ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted
        );
        let value_start = value.start.character + u32::from(quoted);
        HydraParameter {
            value: text.text.clone(),
            line: key.start.line,
            key_start: key.start.character,
            value_start,
            value_end: value_start + utf16_len(&text.text),
        }
    }

    fn keyword<T>(
        &self,
        mapping: &ComposedMapping,
        key: &str,
        parse: impl FnOnce(&Scalar) -> Option<T>,
    ) -> Option<HydraParameter<KeywordValue<T>>> {
        let entry = mapping.entry(key)?;
        let key_range = self.range(entry.key_source);
        let value_range = self.range(entry.value.source);
        Some(HydraParameter {
            value: keyword_value(&entry.value, parse),
            line: key_range.start.line,
            key_start: key_range.start.character,
            value_start: value_range.start.character,
            value_end: value_range.end.character,
        })
    }

    /// The `_args_` keyword of `entry`.
    fn args(&self, entry: &ComposedEntry) -> HydraParameter<KeywordValue<Option<InlineArgsText>>> {
        let range = self.range(entry.key_source);
        let list = entry.value.items().map(|_| None);
        HydraParameter {
            value: KeywordValue::new(list, is_interpolated(&entry.value)),
            line: range.start.line,
            key_start: range.start.character,
            value_start: range.end.character,
            value_end: range.end.character,
        }
    }

    /// The items of the `_args_` list of `entry`.
    fn positional_arguments(
        &mut self,
        entry: &ComposedEntry,
        options: InstantiateOptions,
    ) -> Vec<Parameter> {
        self.path.push(ARGS_KEY.to_string());
        let items = entry.value.items().unwrap_or_default().iter().enumerate();
        let parameters = items
            .map(|(position, item)| {
                let position = position.to_string();
                let value_range = self.range(item.source);
                Parameter {
                    kind: ArgKind::Positional,
                    value: self.yaml_value(item),
                    config: self.child(&position, item, options),
                    line: value_range.start.line,
                    value_range,
                    suppressed_rules: self.ignored(item.source),
                    missing_values: self.missing_values(&position, item),
                }
            })
            .collect();
        self.path.pop();
        parameters
    }

    fn keyword_argument(
        &mut self,
        entry: &ComposedEntry,
        options: InstantiateOptions,
    ) -> Parameter {
        let config = self.child(&entry.key, &entry.value, options);
        let key_range = self.range(entry.key_source);
        // The source of the value of a dataclass field can be the class of the value.
        let is_class = matches!(entry.value.source, Source::Python { .. })
            && entry
                .value
                .mapping()
                .is_some_and(|value| value.class.is_some());
        let value_range = if !is_class && entry.value.source.is_in_file_of(entry.key_source) {
            self.range(entry.value.source)
        } else {
            key_range
        };
        Parameter {
            kind: ArgKind::Keyword {
                key: entry.key.clone(),
                key_start: key_range.start.character,
            },
            value: self.yaml_value(&entry.value),
            config,
            line: key_range.start.line,
            value_range,
            suppressed_rules: self.ignored(entry.key_source),
            missing_values: self.missing_values(&entry.key, &entry.value),
        }
    }

    fn yaml_value(&self, node: &ComposedNode) -> YamlValue {
        match &node.kind {
            ComposedKind::Scalar(scalar) => match scalar.config_value() {
                ConfigScalar::Null => YamlValue::Null,
                ConfigScalar::Bool(value) => YamlValue::Bool(value),
                ConfigScalar::Int(Some(value)) => YamlValue::Integer(value),
                ConfigScalar::Int(None) | ConfigScalar::Float => {
                    YamlValue::Float(scalar.text.replace('_', "").parse().unwrap_or_default())
                }
                ConfigScalar::Str(text) => YamlValue::String(text.to_string()),
            },
            ComposedKind::Sequence(items) => YamlValue::Sequence(
                items
                    .iter()
                    .map(|item| {
                        let range = self.range(item.source);
                        PositionedValue {
                            value: self.yaml_value(item),
                            line: range.start.line,
                            start: range.start.character,
                            end: range.end.character,
                        }
                    })
                    .collect(),
            ),
            ComposedKind::Mapping(_) => YamlValue::Mapping,
            ComposedKind::Other => YamlValue::Null,
        }
    }

    /// The `???` values in `node`, which is at `key` of the node that is read.
    fn missing_values(&self, key: &str, node: &ComposedNode) -> Vec<MissingValue> {
        let mut path = self.path.clone();
        path.push(key.to_string());
        let mut found = Vec::new();
        self.collect_missing(node, &mut path, String::new(), &mut found);
        found
    }

    /// `below` is where `node`, at `path` of the config, is in the argument.
    fn collect_missing(
        &self,
        node: &ComposedNode,
        path: &mut Vec<String>,
        below: String,
        found: &mut Vec<MissingValue>,
    ) {
        let mut add = |below, named_by| {
            found.push(MissingValue {
                path: below,
                named_by,
                range: self.range(node.source),
                suppressed: self
                    .ignored(node.source)
                    .contains(&DiagnosticRule::MissingValue),
            });
        };
        match &node.kind {
            ComposedKind::Sequence(items) => {
                for (index, item) in items.iter().enumerate() {
                    path.push(index.to_string());
                    self.collect_missing(item, path, format!("{below}[{index}]"), found);
                    path.pop();
                }
            }
            ComposedKind::Mapping(mapping) if mapping.entry(TARGET_KEY).is_none() => {
                for entry in &mapping.entries {
                    path.push(entry.key.clone());
                    self.collect_missing(
                        &entry.value,
                        path,
                        format!("{below}.{}", entry.key),
                        found,
                    );
                    path.pop();
                }
            }
            ComposedKind::Scalar(scalar) if scalar.is_missing() => add(below, None),
            ComposedKind::Scalar(scalar) => {
                for missing in self.composition.view().missing_values(path, &scalar.text) {
                    let named_by = (missing.interpolation, missing.key.join("."));
                    add(format!("{below}{}", missing.below), Some(named_by));
                }
            }
            _ => {}
        }
    }
}

fn is_interpolated(node: &ComposedNode) -> bool {
    node.scalar()
        .is_some_and(|scalar| is_interpolation(&scalar.text))
}

/// The value of the Hydra keyword that `node` is the value of, as `parse` reads it.
fn keyword_value<T>(
    node: &ComposedNode,
    parse: impl FnOnce(&Scalar) -> Option<T>,
) -> KeywordValue<T> {
    KeywordValue::new(node.scalar().and_then(parse), is_interpolated(node))
}

fn convert_value(scalar: &Scalar) -> Option<ConvertMode> {
    scalar.text.parse().ok()
}

/// `options`, with the valid `_convert_` and `_recursive_` keys of `mapping`.
fn with_keys_of(mapping: &ComposedMapping, options: InstantiateOptions) -> InstantiateOptions {
    let value = |key| mapping.entry(key).map(|entry| &entry.value);
    options.overridden_by(
        value(CONVERT_KEY).map(|node| keyword_value(node, convert_value)),
        value(RECURSIVE_KEY).map(|node| keyword_value(node, bool_value)),
    )
}

/// `node` with no `_target_` node linked.
fn plain_value(node: &ComposedNode) -> ConfigValue {
    match &node.kind {
        ComposedKind::Mapping(mapping) => ConfigValue::Mapping {
            entries: mapping
                .entries
                .iter()
                .map(|entry| (entry.key.clone(), plain_value(&entry.value)))
                .collect(),
            node: None,
            dataclass: mapping.class.clone(),
        },
        ComposedKind::Sequence(items) => {
            ConfigValue::Sequence(items.iter().map(plain_value).collect())
        }
        ComposedKind::Scalar(scalar) => ConfigValue::Scalar(scalar.clone()),
        ComposedKind::Other => ConfigValue::Other,
    }
}

fn bool_value(scalar: &Scalar) -> Option<bool> {
    match scalar.config_value() {
        ConfigScalar::Bool(value) => Some(value),
        _ => None,
    }
}

/// The columns of `range` on the line `line`.
fn made_up(line: u32, range: Range) -> Range {
    line_range(line, range.start.character, range.end.character)
}
