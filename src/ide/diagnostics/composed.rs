//! The argument rules on the `_target_` nodes of a composed config.

use std::collections::HashSet;
use std::sync::Arc;

use ruff_db::system::SystemPathBuf;
use saphyr::ScalarStyle;
use tower_lsp::lsp_types::{Diagnostic, Position, Range};

use super::argument_diagnostics;
use super::missing_values::missing_value_diagnostics;
use super::target::validate_target;
use crate::compose::{
    ComposedKind, ComposedMapping, ComposedNode, Composition, OpenSet, Source, compose,
};
use crate::context::Context;
use crate::python::call_check::check_calls;
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::{
    ARGS_KEY, ArgKind, CONVERT_KEY, ConfigScalar, ConfigValue, ConvertMode, HYDRA_KEYWORDS,
    HydraObject, HydraParameter, InstantiateDefaults, InstantiateOptions, MissingValue,
    PARTIAL_KEY, Parameter, PositionedValue, RECURSIVE_KEY, TARGET_KEY, YamlValue,
    inline_suppressions, utf16_len,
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

/// Whether the composed config of the launch can be checked: Hydra composes it and
/// hydrust knows every config that goes into it.
pub(crate) fn is_checked(composition: &Composition) -> bool {
    composition.is_composed() && composition.complete && composition.errors.is_empty()
}

#[salsa::interned(debug)]
struct LaunchKey<'db> {
    #[returns(ref)]
    context: Context,
    #[returns(ref)]
    open: OpenSet,
    defaults: InstantiateDefaults,
    check_types: bool,
}

/// The argument diagnostics of the composed config of `context`, each in the file that
/// supplied what it reports. Inline `ignore` comments are applied, the file headers not.
pub(crate) fn composed_diagnostics(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &OpenSet,
    context: &Context,
    defaults: InstantiateDefaults,
    check_types: bool,
) -> Arc<Vec<(Place, Diagnostic)>> {
    let key = LaunchKey::new(db, context.clone(), open.clone(), defaults, check_types);
    launch_argument_diagnostics(db, python, key)
}

#[salsa::tracked(returns(clone), lru = 128)]
fn launch_argument_diagnostics<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: LaunchKey<'db>,
) -> Arc<Vec<(Place, Diagnostic)>> {
    let composition = compose(db, python, key.open(db), key.context(db));
    if !is_checked(&composition) {
        return Arc::default();
    }
    let Some(objects) = ComposedObjects::new(db, &composition, key.context(db).overrides.len())
    else {
        return Arc::default();
    };
    let checks = key
        .check_types(db)
        .then(|| check_calls(db, python, *key.defaults(db), &objects.objects));
    let none = HashSet::new();
    let mut found = Vec::new();
    for (index, object) in objects.objects.iter().enumerate() {
        let (_, definition_info) = validate_target(db, object, &none, python);
        let diagnostics = argument_diagnostics(
            &objects.objects,
            index,
            definition_info.as_ref(),
            checks.as_ref(),
            &none,
        )
        .into_iter()
        .chain(missing_value_diagnostics(object, &none));
        found.extend(diagnostics.map(|diagnostic| objects.place(&composition, diagnostic)));
    }
    Arc::new(found)
}

/// Lines per config file. The rules report a position by line and column only, so each
/// config gets its own block of lines, and each override the block after the configs.
const LINES_PER_CONFIG: u32 = 1 << 20;

/// The `_target_` nodes of a composed config, as the rules read the nodes of one file.
struct ComposedObjects<'a> {
    db: &'a dyn ty_python_semantic::Db,
    composition: &'a Composition,
    objects: Vec<HydraObject>,
}

impl<'a> ComposedObjects<'a> {
    fn new(
        db: &'a dyn ty_python_semantic::Db,
        composition: &'a Composition,
        overrides: usize,
    ) -> Option<Self> {
        let blocks = composition.configs.len() + overrides;
        if blocks as u64 * LINES_PER_CONFIG as u64 > u32::MAX as u64 {
            return None;
        }
        let mut objects = Self {
            db,
            composition,
            objects: Vec::new(),
        };
        objects.value(&composition.root, InstantiateOptions::default());
        Some(objects)
    }

    fn block(&self, source: Source) -> u32 {
        let block = match source {
            Source::File { config, .. } => config.index(),
            Source::Override(index) => self.composition.configs.len() + index,
        };
        block as u32 * LINES_PER_CONFIG
    }

    fn range(&self, source: Source) -> Range {
        let base = self.block(source);
        let range = source.range().unwrap_or_default();
        let shift = |position: Position| Position::new(position.line + base, position.character);
        Range::new(shift(range.start), shift(range.end))
    }

    /// Where the diagnostic the rules gave at a range of [`Self::range`] is.
    fn place(&self, composition: &Composition, mut diagnostic: Diagnostic) -> (Place, Diagnostic) {
        let block = (diagnostic.range.start.line / LINES_PER_CONFIG) as usize;
        let Some(config) = composition.configs.get(block) else {
            return (Place::Launch, diagnostic);
        };
        let base = block as u32 * LINES_PER_CONFIG;
        diagnostic.range.start.line -= base;
        diagnostic.range.end.line = diagnostic.range.end.line.saturating_sub(base);
        let place = Place::File {
            path: config.path.clone(),
            range: diagnostic.range,
        };
        (place, diagnostic)
    }

    /// The rules that an `ignore` comment on the line of `source` turns off.
    fn ignored(&self, source: Source) -> HashSet<DiagnosticRule> {
        let (Some(config), Some(range)) = (source.config(), source.range()) else {
            return HashSet::new();
        };
        self.composition
            .config(config)
            .document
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
                if let Some(target) = mapping.entry(TARGET_KEY)
                    && let Some(text) = target.value.scalar().and_then(|scalar| {
                        matches!(scalar.config_value(), ConfigScalar::Str(_)).then_some(scalar)
                    })
                {
                    let text = text.clone();
                    return self.object(mapping, target, &text, options);
                }
                let entries = mapping
                    .entries
                    .iter()
                    .map(|entry| (entry.key.clone(), self.value(&entry.value, options)))
                    .collect();
                ConfigValue::Mapping {
                    entries,
                    node: None,
                }
            }
            ComposedKind::Sequence(items) => {
                ConfigValue::Sequence(items.iter().map(|item| self.value(item, options)).collect())
            }
            ComposedKind::Scalar(scalar) => ConfigValue::Scalar(scalar.clone()),
            ComposedKind::Other => ConfigValue::Other,
        }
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
            partial: self.keyword(mapping, PARTIAL_KEY, bool_value, false),
            recursive: self.keyword(mapping, RECURSIVE_KEY, bool_value, false),
            convert: self.keyword(
                mapping,
                CONVERT_KEY,
                |scalar| scalar.text.parse().ok(),
                ConvertMode::None,
            ),
            args: None,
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
                self.objects[index].args = Some(HydraParameter {
                    value: None,
                    line: range.start.line,
                    invalid: items.is_none(),
                    key_start: range.start.character,
                    value_start: range.end.character,
                    value_end: range.end.character,
                });
                for item in items.unwrap_or_default() {
                    let value_range = self.range(item.source);
                    positional.push(Parameter {
                        kind: ArgKind::Positional,
                        value: self.yaml_value(item),
                        config: self.value(item, options),
                        line: value_range.start.line,
                        value_range,
                        suppressed_rules: self.ignored(item.source),
                        missing_values: self.missing_values(item),
                    });
                }
                let configs = positional.iter().map(|p: &Parameter| p.config.clone());
                entries.push((key.to_string(), ConfigValue::Sequence(configs.collect())));
                continue;
            }
            if HYDRA_KEYWORDS.contains(&key) {
                entries.push((key.to_string(), plain_value(&entry.value)));
                continue;
            }
            let config = self.value(&entry.value, options);
            entries.push((key.to_string(), config.clone()));
            let key_range = self.range(entry.key_source);
            let value_range = if entry.value.source.config() == entry.key_source.config() {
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
                missing_values: self.missing_values(&entry.value),
            });
        }
        parameters.extend(positional);
        self.objects[index].parameters = parameters;
        ConfigValue::Mapping {
            entries: entries.into(),
            node: Some(index),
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
            invalid: value.is_none(),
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

    fn missing_values(&self, node: &ComposedNode) -> Vec<MissingValue> {
        let mut found = Vec::new();
        self.collect_missing(node, String::new(), &mut found);
        found
    }

    fn collect_missing(&self, node: &ComposedNode, path: String, found: &mut Vec<MissingValue>) {
        match &node.kind {
            ComposedKind::Sequence(items) => {
                for (index, item) in items.iter().enumerate() {
                    self.collect_missing(item, format!("{path}[{index}]"), found);
                }
            }
            ComposedKind::Mapping(mapping) if mapping.entry(TARGET_KEY).is_none() => {
                for entry in &mapping.entries {
                    self.collect_missing(&entry.value, format!("{path}.{}", entry.key), found);
                }
            }
            ComposedKind::Scalar(scalar) if scalar.is_missing() => found.push(MissingValue {
                path,
                range: self.range(node.source),
                suppressed: self
                    .ignored(node.source)
                    .contains(&DiagnosticRule::MissingValue),
            }),
            _ => {}
        }
    }
}

/// `options`, with the valid `_convert_` and `_recursive_` keys of `mapping`.
fn with_keys_of(mapping: &ComposedMapping, options: InstantiateOptions) -> InstantiateOptions {
    let scalar = |key| mapping.entry(key).and_then(|entry| entry.value.scalar());
    InstantiateOptions {
        convert: scalar(CONVERT_KEY)
            .and_then(|scalar| scalar.text.parse::<ConvertMode>().ok())
            .or(options.convert),
        recursive: scalar(RECURSIVE_KEY)
            .and_then(bool_value)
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
