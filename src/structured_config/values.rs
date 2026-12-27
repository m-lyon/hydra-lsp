//! Reads literal values of Python code.

use std::sync::Arc;

use ruff_python_ast as ast;
use ruff_python_ast::{Expr, Number, UnaryOp};
use ruff_text_size::Ranged;
use ty_python_core::definition::DefinitionKind;

use super::fields::structured_class;
use super::{MAX_DEPTH, PythonModule, last_name};
use crate::config::{
    ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, Source, StructuredClass, schema,
};
use crate::python::location::ClassRef;
use crate::yaml::MISSING;

impl PythonModule<'_> {
    /// The dataclass that `node`, the argument of `ConfigStore.store`, is or is made of.
    pub(crate) fn node_class(&self, node: &Expr) -> Option<Arc<StructuredClass>> {
        let class = match node {
            Expr::Call(call) if last_name(&call.func) == Some("structured") => {
                return self.node_class(call.arguments.args.first()?);
            }
            Expr::Call(call) => self.class(&call.func)?,
            _ => self.class(node)?,
        };
        structured_class(self.db, self.python, &class)
    }

    /// The config that OmegaConf makes of the value of `expr`, with [`ComposedKind::Other`] for
    /// each part that hydrust does not read.
    pub(crate) fn value(&self, expr: &Expr) -> ComposedNode {
        self.value_at(expr, 0)
    }

    fn value_at(&self, expr: &Expr, depth: usize) -> ComposedNode {
        let source = self.source(expr.range());
        let node = |kind| ComposedNode::untyped(source, kind);
        if depth > MAX_DEPTH {
            return node(ComposedKind::Other);
        }
        let nested = |expr| self.value_at(expr, depth + 1);
        let kind = match expr {
            Expr::NoneLiteral(_) => schema::null(),
            Expr::BooleanLiteral(literal) => schema::boolean(literal.value),
            Expr::StringLiteral(literal) => schema::string(literal.value.to_str()),
            Expr::NumberLiteral(literal) => match &literal.value {
                Number::Int(value) => schema::integer(&value.to_string()),
                Number::Float(value) => schema::float(*value),
                Number::Complex { .. } => ComposedKind::Other,
            },
            Expr::UnaryOp(unary) if unary.op == UnaryOp::USub => match &*unary.operand {
                Expr::NumberLiteral(literal) => match &literal.value {
                    Number::Int(value) => schema::integer(&format!("-{value}")),
                    Number::Float(value) => schema::float(-value),
                    Number::Complex { .. } => ComposedKind::Other,
                },
                _ => ComposedKind::Other,
            },
            Expr::List(ast::ExprList { elts, .. }) | Expr::Tuple(ast::ExprTuple { elts, .. }) => {
                if elts.iter().any(Expr::is_starred_expr) {
                    ComposedKind::Other
                } else {
                    ComposedKind::Sequence(elts.iter().map(nested).collect())
                }
            }
            Expr::Dict(dict) => {
                let mut mapping = ComposedMapping {
                    entries: Vec::new(),
                    sources: vec![source],
                    class: None,
                };
                for item in &dict.items {
                    let Some((key, key_source)) = item.key.as_ref().and_then(|key| {
                        let node = nested(key);
                        Some((node.scalar()?.text.clone(), node.source))
                    }) else {
                        return node(ComposedKind::Other);
                    };
                    mapping.put(ComposedEntry {
                        key,
                        key_source,
                        value: nested(&item.value),
                    });
                }
                ComposedKind::Mapping(mapping)
            }
            Expr::Name(_) | Expr::Attribute(_) if last_name(expr) == Some("MISSING") => {
                schema::string(MISSING)
            }
            Expr::Name(name) => {
                if let Some(value) = self.constant(name.id.as_str()) {
                    return nested(value);
                }
                return self.class_value(expr, source);
            }
            Expr::Attribute(_) => return self.class_value(expr, source),
            Expr::Call(call) => return self.call_value(call, source, depth),
            _ => ComposedKind::Other,
        };
        node(kind)
    }

    /// What the `default_factory` `factory` returns.
    pub(super) fn produced(&self, factory: &Expr) -> ComposedNode {
        let source = self.source(factory.range());
        match factory {
            Expr::Lambda(lambda) => self.value(&lambda.body),
            Expr::Name(name) if name.id.as_str() == "list" => {
                ComposedNode::untyped(source, ComposedKind::Sequence(Vec::new()))
            }
            Expr::Name(name) if name.id.as_str() == "dict" => ComposedNode::empty_mapping(source),
            _ => match self.class(factory) {
                Some(class) => self.instance(&class, source),
                None => ComposedNode::untyped(source, ComposedKind::Other),
            },
        }
    }

    /// The config of the dataclass `class` with its defaults, for a use at `source`.
    fn instance(&self, class: &ClassRef, source: Source) -> ComposedNode {
        match structured_class(self.db, self.python, class) {
            Some(class) => class.node.clone(),
            None => ComposedNode::untyped(source, ComposedKind::Other),
        }
    }

    /// The value of the module-level name `name`, if the module assigns it once.
    pub(super) fn constant(&self, name: &str) -> Option<&Expr> {
        let definitions = self
            .definitions
            .definitions(self.definitions.module_scope(), name);
        let [definition] = definitions.as_slice() else {
            return None;
        };
        let parsed = self.definitions.parsed();
        let value = match definition.kind(self.db) {
            DefinitionKind::Assignment(assignment)
                if assignment.unpack().is_none() && assignment.target(parsed).is_name_expr() =>
            {
                assignment.value(parsed)
            }
            DefinitionKind::AnnotatedAssignment(assignment) => assignment.value(parsed)?,
            _ => return None,
        };
        // Such as `CONFIG["a"] = 1` or `CONFIG.update(...)`.
        let can_change = matches!(value, Expr::Dict(_) | Expr::List(_) | Expr::Call(_))
            && has_use_of_member(self.text.as_str(), name);
        (!can_change).then_some(value)
    }

    fn class_value(&self, expr: &Expr, source: Source) -> ComposedNode {
        match self.class(expr) {
            Some(class) => self.instance(&class, source),
            None => ComposedNode::untyped(source, ComposedKind::Other),
        }
    }

    fn call_value(&self, call: &ast::ExprCall, source: Source, depth: usize) -> ComposedNode {
        let unread = || ComposedNode::untyped(source, ComposedKind::Other);
        let arguments = &call.arguments;
        let is_unpacked = arguments.args.iter().any(Expr::is_starred_expr)
            || arguments
                .keywords
                .iter()
                .any(|keyword| keyword.arg.is_none());
        if is_unpacked {
            return unread();
        }
        let text = |expr: &Expr| {
            self.value_at(expr, depth + 1)
                .scalar()
                .map(|s| s.text.clone())
        };
        match (last_name(&call.func), &*arguments.args) {
            (Some("structured" | "create" | "DictConfig"), [value, ..]) => {
                let value = self.value_at(value, depth + 1);
                // `OmegaConf.create` parses a string as YAML.
                return if value.scalar().is_some() {
                    unread()
                } else {
                    value
                };
            }
            (Some("II"), [path]) => {
                return text(path).map_or_else(unread, |path| {
                    ComposedNode::untyped(source, schema::string(&format!("${{{path}}}")))
                });
            }
            (Some("SI"), [value]) => return self.value_at(value, depth + 1),
            _ => {}
        }
        if let Expr::Name(name) = &*call.func
            && arguments.args.is_empty()
        {
            match name.id.as_str() {
                "list" => return ComposedNode::untyped(source, ComposedKind::Sequence(Vec::new())),
                "dict" => {
                    let mut node = ComposedNode::empty_mapping(source);
                    let mapping = node.mapping_mut().expect("a mapping");
                    for keyword in &arguments.keywords {
                        let name = keyword.arg.as_ref().expect("no unpacking");
                        mapping.put(ComposedEntry {
                            key: name.to_string(),
                            key_source: self.source(name.range()),
                            value: self.value_at(&keyword.value, depth + 1),
                        });
                    }
                    return node;
                }
                _ => {}
            }
        }
        let Some(class) = self.class(&call.func) else {
            return unread();
        };
        let mut instance = self.instance(&class, source);
        let Some(fields) = instance.mapping_mut() else {
            return unread();
        };
        let names: Vec<String> = fields
            .entries
            .iter()
            .map(|field| field.key.clone())
            .collect();
        let positional = arguments
            .args
            .iter()
            .enumerate()
            .map(|(index, value)| (names.get(index).cloned(), value.range(), value));
        let keywords = arguments.keywords.iter().map(|keyword| {
            let name = keyword.arg.as_ref().expect("no unpacking");
            (Some(name.to_string()), name.range(), &keyword.value)
        });
        for (name, name_range, value) in positional.chain(keywords) {
            let Some(field) = name.and_then(|name| fields.entry_mut(&name)) else {
                return unread();
            };
            let value = self.value_at(value, depth + 1);
            field.key_source = self.source(name_range);
            field.value = match field.value.hint.clone() {
                Some(hint) => self.assigned(&hint, value),
                None => value,
            };
        }
        instance
    }
}

/// Whether `text` has `name` with a `.` or a `[` after it.
fn has_use_of_member(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(start, _)| {
        let is_inside_name = text[..start]
            .chars()
            .next_back()
            .is_some_and(|before| before.is_alphanumeric() || before == '_');
        !is_inside_name && text[start + name.len()..].starts_with(['.', '['])
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::with_module;
    use super::*;
    use crate::compose::test_support::json;

    /// The value of `X` in the file `source`, as JSON.
    fn value(source: &str) -> String {
        with_module(source, |module| {
            json(&module.value(module.constant("X").expect("one assignment")))
        })
    }

    #[test]
    fn literals_and_containers_are_read() {
        for (source, expected) in [
            ("X = None", "null"),
            ("X = True", "true"),
            ("X = 'a'", r#""a""#),
            ("X = -3", "-3"),
            ("X = -0.5", "-0.5"),
            ("X = 1j", r#""<other>""#),
            ("X: list[int] = [1, (2, 3)]", "[1,[2,3]]"),
            ("X = [1, *y]", r#""<other>""#),
            ("X = {'a': 1, 2: {'b': []}}", r#"{"a":1,"2":{"b":[]}}"#),
            ("X = {'a': 1, **y}", r#""<other>""#),
            ("X = {'a': f()}", r#"{"a":"<other>"}"#),
        ] {
            assert_eq!(value(source), expected, "{source}");
        }
    }

    #[test]
    fn calls_of_omegaconf_and_of_builtin_types_are_read() {
        for (source, expected) in [
            ("X = MISSING", r#""???""#),
            ("X = omegaconf.MISSING", r#""???""#),
            ("X = II('a.b')", r#""${a.b}""#),
            ("X = SI('${a}')", r#""${a}""#),
            ("X = OmegaConf.create({'a': 1})", r#"{"a":1}"#),
            ("X = OmegaConf.create('a: 1')", r#""<other>""#),
            ("X = dict(a=1, b=[2])", r#"{"a":1,"b":[2]}"#),
            ("X = dict(**y)", r#""<other>""#),
            ("X = list()", "[]"),
        ] {
            assert_eq!(value(source), expected, "{source}");
        }
    }

    #[test]
    fn a_name_has_the_value_of_its_only_assignment() {
        for (source, expected) in [
            ("Y = [1]\nX = Y", "[1]"),
            ("Y = 1\nY = 2\nX = Y", r#""<other>""#),
            ("Y = [1]\nY.append(2)\nX = Y", r#""<other>""#),
            ("Y, Z = 1, 2\nX = Y", r#""<other>""#),
            ("X = X", r#""<other>""#),
        ] {
            assert_eq!(value(source), expected, "{source}");
        }
    }

    #[test]
    fn the_arguments_of_a_dataclass_replace_its_defaults() {
        let class = "from dataclasses import dataclass\n@dataclass\nclass A:\n    n: int = 1\n    s: str = 'a'\n";
        for (call, expected) in [
            ("A", r#"{"n":1,"s":"a"}"#),
            ("A()", r#"{"n":1,"s":"a"}"#),
            ("A(2, s='b')", r#"{"n":2,"s":"b"}"#),
            ("A(1, 'b', 3)", r#""<other>""#),
            ("A(z=1)", r#""<other>""#),
            ("A(**y)", r#""<other>""#),
        ] {
            assert_eq!(value(&format!("{class}X = {call}\n")), expected, "{call}");
        }
    }

    #[test]
    fn a_use_of_a_member_needs_the_whole_name() {
        for text in ["CFG.update(b=2)", "x = 1\nCFG[\"b\"] = 2"] {
            assert!(has_use_of_member(text, "CFG"), "{text}");
        }
        for text in ["MY_CFG.update(b=2)", "store(node=CFG)", "CFG_2[\"b\"] = 2"] {
            assert!(!has_use_of_member(text, "CFG"), "{text}");
        }
    }
}
