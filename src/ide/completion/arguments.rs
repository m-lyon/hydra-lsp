//! Completion of the keys of a mapping, and of the values of the arguments of a `_target_`.

use std::collections::HashSet;

use tower_lsp::lsp_types::{
    CompletionItem, CompletionItemKind, Documentation, MarkupContent, MarkupKind, Position, Range,
};

use super::config_keys::config_keys;
use super::{item, spaced};
use crate::database::HydraDatabase;
use crate::ide::composed_calls::DocumentCompositions;
use crate::ide::hover::docstrings;
use crate::ide::target_definition::{call_definitions, definition};
use crate::python::annotation::{AnnotatedValue, annotated_values};
use crate::python::docstring::parameter_docs;
use crate::python::environment::PythonConfig;
use crate::python::model::{DefaultStyle, DefinitionInfo, ParameterInfo, ParameterKind};
use crate::yaml::{
    ARGS_KEY, ArgumentAtCursor, CompletedText, ConfigScalar, ConvertMode, HYDRA_KEYWORDS,
    HydraObject, InstantiateFlag, ParsedContent, Scalar, TARGET_KEY,
};

/// Finds the call that an entry of the document is an argument of.
pub(super) struct Lookup<'a> {
    pub(super) db: &'a HydraDatabase,
    pub(super) python_config: PythonConfig,
    /// The document, with the entry at the cursor completed.
    pub(super) content: Option<&'a ParsedContent>,
    pub(super) launches: Option<&'a DocumentCompositions>,
}

/// The mapping that an entry is in.
struct Entry<'a> {
    mapping: Range,
    /// The keys that the mapping has.
    written: Vec<&'a str>,
    /// The parameters that a new entry can set, for each launch. `None` if the mapping describes
    /// no call.
    arguments: Option<Vec<Argument>>,
}

/// A parameter that an entry can set.
struct Argument {
    parameter: ParameterInfo,
    description: Option<String>,
    /// Whether the call has no value for it yet, and needs one.
    is_needed: bool,
}

impl Lookup<'_> {
    fn entry(&self, key_start: Position) -> Option<Entry<'_>> {
        let content = self.content?;
        let found = content.arguments_at(key_start).into_iter().next()?;
        let mapping = found.entry.mapping;
        Some(Entry {
            mapping,
            written: content.keys_of(mapping),
            arguments: self.arguments(content, &found),
        })
    }

    fn arguments(
        &self,
        content: &ParsedContent,
        found: &ArgumentAtCursor,
    ) -> Option<Vec<Argument>> {
        let mapping = found.entry.mapping;
        let calls = self
            .launches
            .map(|launches| launches.calls(self.db, mapping));
        let calls = calls.unwrap_or_default();
        let arguments = if !calls.is_empty() {
            call_definitions(self.db, self.python_config, &calls, |def, call| {
                call_arguments(&def.definition_info, &call.object)
            })
            .map(|found| found.into_iter().flat_map(|(_, found)| found).collect())
        } else {
            let object = found
                .target_key
                .and_then(|key| content.object_with_target_at(key))
                .filter(|object| {
                    !object.has_missing_target() && !object.has_interpolated_target()
                })?;
            definition(self.db, self.python_config, &object.target.value, |def| {
                call_arguments(&def.definition_info, object)
            })
            .map(Option::unwrap_or_default)
        };
        Some(arguments.unwrap_or_default())
    }

    /// The keys that the mapping at `key_start` does not have: the names of the arguments, the
    /// other keys of the composed config, then the Hydra keywords.
    pub(super) fn names(
        &self,
        key_start: Position,
        text: &CompletedText,
        has_colon: bool,
    ) -> Vec<CompletionItem> {
        let Some(entry) = self.entry(key_start) else {
            return Vec::new();
        };
        let is_call = entry.arguments.is_some();
        let arguments = entry.arguments.unwrap_or_default();
        let config_keys = self
            .content
            .zip(self.launches)
            .map(|(content, launches)| {
                config_keys(
                    self.db,
                    self.python_config,
                    launches,
                    content,
                    entry.mapping,
                )
            })
            .unwrap_or_default();
        let replaced = |name: &str| {
            let key = config_keys.iter().find(|key| key.name == name)?;
            key.replaces()
        };
        let colon = if has_colon { "" } else { ": " };
        let mut seen: HashSet<&str> = entry.written.into_iter().collect();
        let mut items = Vec::new();
        for (index, argument) in arguments.iter().enumerate() {
            let parameter = &argument.parameter;
            if parameter.is_variadic()
                || parameter.kind == ParameterKind::PositionalOnly
                || !seen.insert(&parameter.name)
            {
                continue;
            }
            let order = if argument.is_needed { 0 } else { 1 };
            let description = argument.description.clone().into_iter();
            let description: Vec<String> = description.chain(replaced(&parameter.name)).collect();
            items.push(CompletionItem {
                detail: Some(parameter.label(DefaultStyle::Value)),
                documentation: (!description.is_empty()).then(|| {
                    Documentation::MarkupContent(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: description.join("\n\n"),
                    })
                }),
                sort_text: Some(format!("{order}{index:04}")),
                ..item(
                    &parameter.name,
                    CompletionItemKind::FIELD,
                    text.range,
                    format!("{}{colon}", parameter.name),
                )
            });
        }
        for (index, key) in config_keys.iter().enumerate() {
            if let Some(written) = key_text(&key.name)
                && seen.insert(&key.name)
            {
                items.push(CompletionItem {
                    detail: key.detail(),
                    sort_text: Some(format!("2{index:04}")),
                    ..item(
                        &key.name,
                        key.kind(),
                        text.range,
                        format!("{written}{colon}"),
                    )
                });
            }
        }
        for keyword in HYDRA_KEYWORDS.iter().filter(|_| is_call) {
            if *keyword != TARGET_KEY && seen.insert(keyword) {
                items.push(CompletionItem {
                    sort_text: Some(format!("3{keyword}")),
                    ..item(
                        *keyword,
                        CompletionItemKind::KEYWORD,
                        text.range,
                        format!("{keyword}{colon}"),
                    )
                });
            }
        }
        items
    }

    /// The values that the entry `key` at `key_start` can have.
    pub(super) fn values(
        &self,
        key_start: Position,
        key: &str,
        text: &CompletedText,
    ) -> Vec<CompletionItem> {
        let values = match InstantiateFlag::from_key(key) {
            Some(InstantiateFlag::Partial | InstantiateFlag::Recursive) => {
                vec![AnnotatedValue::Bool(true), AnnotatedValue::Bool(false)]
            }
            Some(InstantiateFlag::Convert) => ConvertMode::NAMES
                .iter()
                .map(|name| AnnotatedValue::Str(name.to_string()))
                .collect(),
            None if key == ARGS_KEY => Vec::new(),
            None => {
                let arguments = self.entry(key_start).and_then(|entry| entry.arguments);
                let mut values = Vec::new();
                let parameters = arguments.into_iter().flatten();
                for Argument { parameter, .. } in parameters {
                    let is_named = parameter.name == key
                        && !parameter.is_variadic()
                        && parameter.kind != ParameterKind::PositionalOnly;
                    let annotation = parameter.type_annotation.filter(|_| is_named);
                    for value in annotated_values(annotation.as_deref().unwrap_or_default()) {
                        if !values.contains(&value) {
                            values.push(value);
                        }
                    }
                }
                values
            }
        };
        let written = values.into_iter().filter_map(|value| {
            let new_text = yaml_text(&value, text.is_quoted)?;
            let (label, kind) = match value {
                AnnotatedValue::Str(value) => (value, CompletionItemKind::ENUM_MEMBER),
                _ => (new_text.clone(), CompletionItemKind::VALUE),
            };
            Some((label, kind, new_text))
        });
        written
            .enumerate()
            .map(|(index, (label, kind, new_text))| CompletionItem {
                sort_text: Some(format!("{index:04}")),
                ..item(label, kind, text.range, spaced(text, text.range, &new_text))
            })
            .collect()
    }
}

/// The parameters of the call of `object` that its positional arguments do not set.
fn call_arguments(definition_info: &DefinitionInfo, object: &HydraObject) -> Vec<Argument> {
    let Some(signature) = definition_info.call_signature() else {
        return Vec::new();
    };
    let implicit = usize::from(definition_info.implicit_param().is_some());
    let arguments = &object.parameters;
    let positional = arguments.iter().filter(|it| it.is_positional()).count();
    let called = match signature.overloads.as_slice() {
        [] => std::slice::from_ref(signature),
        overloads => overloads,
    };
    let mut found = Vec::new();
    for signature in called {
        let docs: Vec<_> = docstrings(definition_info, signature, signature)
            .map(parameter_docs)
            .collect();
        let mut filled = positional;
        for parameter in signature.parameters.iter().skip(implicit) {
            if parameter.binds_positionally() && filled > 0 {
                filled -= 1;
                continue;
            }
            let is_set = arguments
                .iter()
                .any(|argument| argument.key() == Some(parameter.name.as_str()));
            let doc = docs.iter().find_map(|docs| docs.get(&parameter.name));
            found.push(Argument {
                parameter: parameter.clone(),
                description: doc.map(|doc| doc.description.clone()),
                is_needed: parameter.is_required() && !is_set,
            });
        }
    }
    found
}

/// `key` as YAML writes it. `None` if a plain `key` is not a string, because hydrust does not know
/// whether the config has the string or the other value.
fn key_text(key: &str) -> Option<String> {
    let is_string = matches!(Scalar::plain(key).config_value(), ConfigScalar::Str(_));
    let text = AnnotatedValue::Str(key.to_string());
    is_string.then(|| yaml_text(&text, false))?
}

/// `value` as YAML writes it. `None` if it cannot be between the quotes that are there.
fn yaml_text(value: &AnnotatedValue, is_quoted: bool) -> Option<String> {
    let AnnotatedValue::Str(text) = value else {
        return (!is_quoted).then(|| match value {
            AnnotatedValue::Bool(value) => value.to_string(),
            AnnotatedValue::Int(value) => value.to_string(),
            AnnotatedValue::None | AnnotatedValue::Str(_) => "null".to_string(),
        });
    };
    if is_quoted {
        return (!text.contains(['"', '\'', '\\'])).then(|| text.clone());
    }
    let is_plain = matches!(Scalar::plain(text).config_value(), ConfigScalar::Str(_))
        && text.starts_with(|ch: char| ch.is_alphanumeric() || ch == '_')
        && text
            .chars()
            .all(|ch| ch.is_alphanumeric() || ['_', '-', '.', '/', '+'].contains(&ch));
    Some(match is_plain {
        true => text.clone(),
        false => format!("'{}'", text.replace('\'', "''")),
    })
}
