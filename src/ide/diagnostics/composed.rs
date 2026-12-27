//! The `_target_` and argument rules on the `_target_` nodes of a composed config.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

use ruff_db::system::SystemPathBuf;
use saphyr::ScalarStyle;
use tower_lsp::lsp_types::{Diagnostic, Position, Range};

use super::argument_diagnostics;
use super::interpolations::interpolation_diagnostics;
use super::launch::{LaunchDiagnostic, rule_of};
use super::missing_values::missing_value_diagnostics;
use super::target::validate_target;
use crate::compose::{ComposedKind, ComposedMapping, ComposedNode, Composition, Source, compose};
use crate::context::Context;
use crate::python::call_check::check_calls;
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::{
    ARGS_KEY, ArgKind, CONVERT_KEY, ConfigScalar, ConfigValue, ConvertMode, HYDRA_KEYWORDS,
    HydraObject, HydraParameter, InstantiateDefaults, InstantiateOptions, MissingValue,
    PARTIAL_KEY, Parameter, PositionedValue, RECURSIVE_KEY, Setting, TARGET_KEY, YamlValue,
    inline_suppressions, is_interpolation, utf16_len,
};

/// Where a diagnostic of a launch is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    File {
        path: SystemPathBuf,
        range: Range,
    },
    /// What declares the launch: a `run` directive, or the project file.
    Launch,
}

/// The rules whose result the schema of a config file can change for the keys of that file: it
/// adds keys, and converts values.
const CHANGED_BY_SCHEMA: [DiagnosticRule; 3] = [
    DiagnosticRule::MissingArgument,
    DiagnosticRule::MissingValue,
    DiagnosticRule::InvalidArgumentType,
];

/// Whether the composed config of the launch can be checked: Hydra composes it and
/// hydrust knows all of it, except the values at some paths.
pub(crate) fn is_checked(composition: &Composition) -> bool {
    composition.is_composed() && composition.is_mostly_known() && composition.errors.is_empty()
}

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

#[salsa::interned(debug)]
struct LaunchKey<'db> {
    #[returns(ref)]
    context: Context,
    defaults: InstantiateDefaults,
    check_types: bool,
}

/// The `_target_`, argument and interpolation diagnostics of the composed config of `context`, each in the
/// file that supplied what it reports. Inline `ignore` comments are applied, the file headers not.
pub(crate) fn composed_diagnostics(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    context: &Context,
    defaults: InstantiateDefaults,
    check_types: bool,
) -> Arc<Vec<LaunchDiagnostic>> {
    let key = LaunchKey::new(db, context.clone(), defaults, check_types);
    launch_argument_diagnostics(db, python, key)
}

#[salsa::tracked(returns(clone), lru = 128)]
fn launch_argument_diagnostics<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: LaunchKey<'db>,
) -> Arc<Vec<LaunchDiagnostic>> {
    let composition = compose(db, python, key.context(db));
    let overrides = &key.context(db).overrides;
    let interpolations = interpolation_diagnostics(db, &composition, overrides).into_iter();
    if !is_checked(&composition) {
        // A resolver hint does not depend on the rest of the config.
        let hints = interpolations.filter(|found| !found.argument);
        return Arc::new(hints.collect());
    }
    let objects = ComposedObjects::of(db, &composition, &composition.known_root());
    let checks = key
        .check_types(db)
        .then(|| check_calls(db, python, *key.defaults(db), &objects.objects));
    let none = HashSet::new();
    let mut found = Vec::new();
    for (index, object) in objects.objects.iter().enumerate() {
        let (mut target_diagnostics, definition_info) = validate_target(db, object, &none, python);
        // hydrust does not resolve interpolations.
        if object.target.value.contains("${") {
            target_diagnostics.clear();
        }
        let diagnostics = argument_diagnostics(
            &objects.objects,
            index,
            definition_info.as_ref(),
            checks.as_ref(),
            &none,
        )
        .into_iter()
        .chain(missing_value_diagnostics(object, &none));
        let targets = target_diagnostics.into_iter().map(|found| (found, false));
        let arguments = diagnostics.map(|found| (found, true));
        let is_known = |(diagnostic, _): &(Diagnostic, bool)| {
            !composition.can_change || objects.is_final(object, diagnostic)
        };
        found.extend(
            targets
                .chain(arguments)
                .filter(is_known)
                .map(|(diagnostic, argument)| {
                    let (place, diagnostic) = objects.place(diagnostic);
                    LaunchDiagnostic {
                        place,
                        diagnostic,
                        argument,
                    }
                }),
        );
    }
    found.extend(interpolations);
    Arc::new(found)
}

/// The `_target_` nodes of a composed config, as the rules read the nodes of one file.
///
/// The rules report a position by line and column only. Each position they are given has a
/// made-up line: an index into `positions`, which holds what supplied it.
struct ComposedObjects<'a> {
    db: &'a dyn ty_python_semantic::Db,
    composition: &'a Composition,
    objects: Vec<HydraObject>,
    /// The path in the config of the node that is read.
    path: Vec<String>,
    positions: RefCell<Vec<(Source, Range)>>,
}

impl<'a> ComposedObjects<'a> {
    fn of(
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

    /// Where the diagnostic the rules gave at a range of [`Self::range`] is.
    fn place(&self, mut diagnostic: Diagnostic) -> (Place, Diagnostic) {
        let positions = self.positions.borrow();
        let Some(&(source, original)) = positions.get(diagnostic.range.start.line as usize) else {
            return (Place::Launch, diagnostic);
        };
        let Some((path, _)) = self.composition.location(source) else {
            return (Place::Launch, diagnostic);
        };
        let whole = diagnostic.range == made_up(diagnostic.range.start.line, original);
        diagnostic.range = if whole {
            original
        } else {
            let line = original.start.line;
            Range::new(
                Position::new(line, diagnostic.range.start.character),
                Position::new(line, diagnostic.range.end.character),
            )
        };
        let place = Place::File {
            path: path.to_path_buf(),
            range: diagnostic.range,
        };
        (place, diagnostic)
    }

    /// Whether no schema that a package stores can change `diagnostic` about `object`. The schema
    /// of a config replaces the values of the configs before it, so only the last one is safe.
    fn is_final(&self, object: &HydraObject, diagnostic: &Diagnostic) -> bool {
        let last = self.composition.merge_order.last();
        let positions = self.positions.borrow();
        let is_in_last = |line: u32| {
            let source = positions.get(line as usize).map(|(source, _)| *source);
            source.and_then(Source::config).as_ref() == last
        };
        is_in_last(object.target.line)
            && is_in_last(diagnostic.range.start.line)
            && !rule_of(diagnostic).is_some_and(|rule| CHANGED_BY_SCHEMA.contains(&rule))
    }

    /// The rules that an `ignore` comment on the line of `source` turns off.
    fn ignored(&self, source: Source) -> HashSet<DiagnosticRule> {
        let (Some(document), Some(range)) = (self.composition.document_of(source), source.range())
        else {
            return HashSet::new();
        };
        document
            .line(self.db, range.start.line)
            .map(|line| inline_suppressions(&line))
            .unwrap_or_default()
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

    fn object(
        &mut self,
        mapping: &ComposedMapping,
        target: &crate::compose::ComposedEntry,
        text: &crate::yaml::Scalar,
        options: InstantiateOptions,
    ) -> ConfigValue {
        let key = self.range(target.key_source);
        let value = self.range(target.value.source);
        let quoted = matches!(
            text.style,
            ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted
        );
        let value_start = value.start.character + u32::from(quoted);
        let index = self.objects.len();
        let partial = self.keyword(mapping, PARTIAL_KEY, bool_value, false);
        let partial_unknown = mapping
            .entry(PARTIAL_KEY)
            .is_some_and(|entry| is_interpolated(&entry.value));
        self.objects.push(HydraObject {
            target: HydraParameter {
                value: text.text.clone(),
                line: key.start.line,
                invalid: false,
                key_start: key.start.character,
                value_start,
                value_end: value_start + utf16_len(&text.text),
            },
            parameters: Vec::new(),
            suppressed_rules: self.ignored(target.key_source),
            partial,
            partial_unknown,
            recursive: self.keyword(mapping, RECURSIVE_KEY, bool_value, false),
            convert: self.keyword(
                mapping,
                CONVERT_KEY,
                |scalar| scalar.text.parse().ok(),
                ConvertMode::None,
            ),
            args: None,
            args_unknown: false,
            instantiate_options: options.or(self.file_options(target.key_source)),
        });

        let mut parameters = Vec::new();
        let mut positional = Vec::new();
        let mut entries = Vec::with_capacity(mapping.entries.len());
        for entry in &mapping.entries {
            let key = entry.key.as_str();
            if key == ARGS_KEY {
                let range = self.range(entry.key_source);
                let items = entry.value.items();
                let unknown = is_interpolated(&entry.value);
                self.objects[index].args_unknown = unknown;
                self.objects[index].args = Some(HydraParameter {
                    value: None,
                    line: range.start.line,
                    invalid: items.is_none() && !unknown,
                    key_start: range.start.character,
                    value_start: range.end.character,
                    value_end: range.end.character,
                });
                self.path.push(ARGS_KEY.to_string());
                for (position, item) in items.unwrap_or_default().iter().enumerate() {
                    let position = position.to_string();
                    let value_range = self.range(item.source);
                    positional.push(Parameter {
                        kind: ArgKind::Positional,
                        value: self.yaml_value(item),
                        config: self.child(&position, item, options),
                        line: value_range.start.line,
                        value_range,
                        suppressed_rules: self.ignored(item.source),
                        missing_values: self.missing_values(&position, item),
                    });
                }
                self.path.pop();
                let configs = positional.iter().map(|p: &Parameter| p.config.clone());
                entries.push((key.to_string(), ConfigValue::Sequence(configs.collect())));
                continue;
            }
            if HYDRA_KEYWORDS.contains(&key) {
                entries.push((key.to_string(), plain_value(&entry.value)));
                continue;
            }
            let config = self.child(key, &entry.value, options);
            entries.push((key.to_string(), config.clone()));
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
            parameters.push(Parameter {
                kind: ArgKind::Keyword {
                    key: key.to_string(),
                    key_start: key_range.start.character,
                },
                value: self.yaml_value(&entry.value),
                config,
                line: key_range.start.line,
                value_range,
                suppressed_rules: self.ignored(entry.key_source),
                missing_values: self.missing_values(key, &entry.value),
            });
        }
        parameters.extend(positional);
        self.objects[index].parameters = parameters;
        ConfigValue::Mapping {
            entries: entries.into(),
            node: Some(index),
            dataclass: mapping.class.clone(),
        }
    }

    fn keyword<T>(
        &self,
        mapping: &ComposedMapping,
        key: &str,
        parse: impl FnOnce(&crate::yaml::Scalar) -> Option<T>,
        fallback: T,
    ) -> Option<HydraParameter<T>> {
        let entry = mapping.entry(key)?;
        let key_range = self.range(entry.key_source);
        let value_range = self.range(entry.value.source);
        let value = entry.value.scalar().and_then(parse);
        Some(HydraParameter {
            invalid: value.is_none() && !is_interpolated(&entry.value),
            value: value.unwrap_or(fallback),
            line: key_range.start.line,
            key_start: key_range.start.character,
            value_start: value_range.start.character,
            value_end: value_range.end.character,
        })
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

/// `options`, with the valid `_convert_` and `_recursive_` keys of `mapping`.
fn with_keys_of(mapping: &ComposedMapping, options: InstantiateOptions) -> InstantiateOptions {
    let value = |key| mapping.entry(key).map(|entry| &entry.value);
    InstantiateOptions {
        convert: value(CONVERT_KEY)
            .and_then(|node| {
                let mode = node.scalar().and_then(|scalar| scalar.text.parse().ok());
                Setting::new(mode, is_interpolated(node))
            })
            .or(options.convert),
        recursive: value(RECURSIVE_KEY)
            .and_then(|node| {
                let recursive = node.scalar().and_then(bool_value);
                Setting::new(recursive, is_interpolated(node))
            })
            .or(options.recursive),
    }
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

fn bool_value(scalar: &crate::yaml::Scalar) -> Option<bool> {
    match scalar.config_value() {
        ConfigScalar::Bool(value) => Some(value),
        _ => None,
    }
}

/// `range` on the made-up line `line`, with its columns.
fn made_up(line: u32, range: Range) -> Range {
    Range::new(
        Position::new(line, range.start.character),
        Position::new(line, range.end.character),
    )
}
