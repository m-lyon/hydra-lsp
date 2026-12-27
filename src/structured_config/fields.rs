//! Reads the fields of dataclasses and the members of enums.

use std::sync::Arc;

use ruff_db::files::File;
use ruff_python_ast as ast;
use ruff_python_ast::{Expr, Number, Stmt, UnaryOp};
use ruff_text_size::Ranged;

use super::{PythonModule, last_name};
use crate::config::{
    ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, EnumClass, StructuredClass, schema,
};
use crate::python::environment::PythonConfig;
use crate::python::location::{ClassRef, PythonLocation};
use crate::yaml::MISSING;

/// Base classes that add no field.
const FIELDLESS_BASES: [&str; 5] = ["object", "ABC", "Protocol", "Generic", "NamedTuple"];

#[salsa::interned]
struct StructuredKey {
    #[returns(copy)]
    file: File,
    #[returns(ref)]
    name: String,
}

/// What a class is to OmegaConf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ClassKind {
    Dataclass,
    Enum(Arc<EnumClass>),
    Other,
}

/// The dataclass `class`. `None` if it is not a dataclass, or if hydrust cannot read one of its
/// base classes.
pub(crate) fn structured_class(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    class: &ClassRef,
) -> Option<Arc<StructuredClass>> {
    read_class(
        db,
        python,
        StructuredKey::new(db, class.file, class.name.clone()),
    )
}

/// Whether `class` is `other` or a subclass of it. `true` if hydrust cannot read `class`.
pub(crate) fn is_subclass(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    class: &ClassRef,
    other: &ClassRef,
) -> bool {
    structured_class(db, python, class).is_none_or(|class| class.ancestors.contains(other))
}

#[salsa::tracked(returns(clone), lru = 512, cycle_result = no_class)]
fn read_class<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: StructuredKey<'db>,
) -> Option<Arc<StructuredClass>> {
    let class = ClassRef {
        file: key.file(db),
        name: key.name(db).clone(),
    };
    if class_kind(db, python, key) != ClassKind::Dataclass {
        return None;
    }
    let module = PythonModule::new(db, python, class.file)?;
    let definition = module.class_definition(&class.name)?;
    let source = module.source(definition.name.range());
    let mut fields = ComposedMapping {
        entries: Vec::new(),
        sources: vec![source],
        class: None,
    };
    let mut attributes = fields.clone();
    let mut ancestors = vec![class.clone()];
    let mut is_frozen = is_frozen_dataclass(definition);
    // The first base class wins, so its fields are added last.
    for base in definition.bases().iter().rev() {
        if module.is_fieldless(base) {
            continue;
        }
        let base = module.class(base)?;
        match module.kind_of(&base) {
            ClassKind::Dataclass => {}
            ClassKind::Enum(_) => return None,
            ClassKind::Other => {
                ancestors.push(base);
                continue;
            }
        }
        let base = structured_class(db, python, &base)?;
        for entry in base.node.entries() {
            fields.put(entry.clone());
        }
        for entry in &base.attributes.entries {
            attributes.put(entry.clone());
        }
        ancestors.extend(base.ancestors.iter().cloned());
        is_frozen |= base.is_frozen;
    }
    if is_decorated(definition) {
        for statement in &definition.body {
            let Stmt::AnnAssign(field) = statement else {
                continue;
            };
            module.read_field(field, &mut fields, &mut attributes);
        }
    }
    fields.class = Some(Arc::new(class));
    Some(Arc::new(StructuredClass {
        location: PythonLocation {
            file: module.file,
            path: module.file.path(db).as_system_path()?.to_path_buf(),
            range: module.range(definition.name.range()),
        },
        node: ComposedNode::untyped(source, ComposedKind::Mapping(fields)),
        attributes,
        ancestors,
        is_frozen,
    }))
}

fn no_class(
    _db: &dyn ty_python_semantic::Db,
    _id: salsa::Id,
    _python: PythonConfig,
    _key: StructuredKey,
) -> Option<Arc<StructuredClass>> {
    None
}

/// Read from the header of the class only, so a field can have the type of its own class.
#[salsa::tracked(returns(clone), lru = 512, cycle_result = other_class)]
fn class_kind<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: StructuredKey<'db>,
) -> ClassKind {
    let Some(module) = PythonModule::new(db, python, key.file(db)) else {
        return ClassKind::Other;
    };
    let Some(definition) = module.class_definition(key.name(db)) else {
        return ClassKind::Other;
    };
    if is_decorated(definition) {
        return ClassKind::Dataclass;
    }
    for base in definition.bases() {
        if matches!(
            last_name(base),
            Some("Enum" | "IntEnum" | "StrEnum" | "Flag" | "IntFlag")
        ) {
            return ClassKind::Enum(Arc::new(EnumClass {
                name: definition.name.to_string(),
                members: enum_members(definition),
            }));
        }
        if !module.is_fieldless(base)
            && let Some(base) = module.class(base)
            && module.kind_of(&base) == ClassKind::Dataclass
        {
            return ClassKind::Dataclass;
        }
    }
    ClassKind::Other
}

fn other_class(
    _db: &dyn ty_python_semantic::Db,
    _id: salsa::Id,
    _python: PythonConfig,
    _key: StructuredKey,
) -> ClassKind {
    ClassKind::Other
}

fn is_decorated(class: &ast::StmtClassDef) -> bool {
    class.decorator_list.iter().any(|decorator| {
        let name = match &decorator.expression {
            Expr::Call(call) => last_name(&call.func),
            name => last_name(name),
        };
        name == Some("dataclass")
    })
}

fn is_frozen_dataclass(class: &ast::StmtClassDef) -> bool {
    class
        .decorator_list
        .iter()
        .filter_map(|decorator| decorator.expression.as_call_expr())
        .filter(|call| last_name(&call.func) == Some("dataclass"))
        .filter_map(|call| call.arguments.find_keyword("frozen"))
        .any(|keyword| {
            keyword
                .value
                .as_boolean_literal_expr()
                .is_some_and(|literal| literal.value)
        })
}

fn enum_members(class: &ast::StmtClassDef) -> Vec<(String, Option<i64>)> {
    class
        .body
        .iter()
        .filter_map(|statement| match statement {
            Stmt::Assign(assign) => match assign.targets.as_slice() {
                [Expr::Name(name)] => Some((name.id.to_string(), integer_value(&assign.value))),
                _ => None,
            },
            Stmt::AnnAssign(assign) => {
                let name = assign.target.as_name_expr()?;
                let value = assign.value.as_deref()?;
                Some((name.id.to_string(), integer_value(value)))
            }
            _ => None,
        })
        .collect()
}

fn integer_value(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::NumberLiteral(ast::ExprNumberLiteral {
            value: Number::Int(value),
            ..
        }) => value.as_i64(),
        Expr::UnaryOp(unary) if unary.op == UnaryOp::USub => {
            integer_value(&unary.operand).map(|value| -value)
        }
        _ => None,
    }
}

impl PythonModule<'_> {
    fn is_fieldless(&self, base: &Expr) -> bool {
        last_name(base).is_some_and(|name| FIELDLESS_BASES.contains(&name))
    }

    pub(super) fn kind_of(&self, class: &ClassRef) -> ClassKind {
        let key = StructuredKey::new(self.db, class.file, class.name.clone());
        class_kind(self.db, self.python, key)
    }

    /// Add the field that `statement` declares to `fields`, and its default to `attributes`.
    ///
    /// `dataclass` reads a default as an attribute of the class, so a field with no value has the
    /// default of a base class. It removes the attribute of a field with a `default_factory`.
    fn read_field(
        &self,
        statement: &ast::StmtAnnAssign,
        fields: &mut ComposedMapping,
        attributes: &mut ComposedMapping,
    ) {
        let Expr::Name(name) = &*statement.target else {
            return;
        };
        if matches!(
            last_name(&statement.annotation),
            Some("ClassVar" | "InitVar" | "KW_ONLY")
        ) {
            return;
        }
        let key_source = self.source(name.range());
        let missing = || ComposedNode::untyped(key_source, schema::string(MISSING));
        let mut is_attribute = true;
        let value = match statement.value.as_deref() {
            None => {
                is_attribute = false;
                let inherited = attributes
                    .entries
                    .iter()
                    .find(|entry| entry.key == *name.id);
                inherited.map_or_else(missing, |entry| entry.value.clone())
            }
            Some(Expr::Call(call)) if last_name(&call.func) == Some("field") => {
                let argument = |name| {
                    let keyword = call.arguments.find_keyword(name);
                    keyword.map(|keyword| &keyword.value)
                };
                if argument("metadata").is_some_and(is_ignored) {
                    return;
                }
                if let Some(default) = argument("default") {
                    self.value(default)
                } else if let Some(factory) = argument("default_factory") {
                    is_attribute = false;
                    self.produced(factory)
                } else {
                    is_attribute = false;
                    missing()
                }
            }
            Some(value) => self.value(value),
        };
        if is_attribute {
            attributes.put(ComposedEntry {
                key: name.id.to_string(),
                key_source,
                value: value.clone(),
            });
        }
        let hint = self.hint(&statement.annotation);
        fields.put(ComposedEntry {
            key: name.id.to_string(),
            key_source,
            value: self.assigned(&hint, value),
        });
    }
}

/// Whether the `metadata` of a field tells OmegaConf to leave the field out.
fn is_ignored(metadata: &Expr) -> bool {
    let Expr::Dict(metadata) = metadata else {
        return false;
    };
    metadata.items.iter().any(|item| {
        let is_key = |key: &Expr| {
            matches!(key, Expr::StringLiteral(key) if key.value.to_str() == "omegaconf_ignore")
        };
        item.key.as_ref().is_some_and(is_key)
            && matches!(&item.value, Expr::BooleanLiteral(value) if value.value)
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::with_module;
    use super::*;
    use crate::compose::test_support::json;

    /// The dataclass `A` of the file `source`.
    fn read(source: &str) -> Option<Arc<StructuredClass>> {
        let source = format!("from dataclasses import dataclass, field\n{source}");
        with_module(&source, |module| {
            let class = ClassRef {
                file: module.file,
                name: "A".to_string(),
            };
            structured_class(module.db, module.python, &class)
        })
    }

    fn fields(source: &str) -> String {
        read(source).map_or("none".to_string(), |class| json(&class.node))
    }

    #[test]
    fn a_field_has_its_default() {
        for (body, expected) in [
            ("a: int", r#"{"a":"???"}"#),
            ("a: int = 1", r#"{"a":1}"#),
            ("a: int = field(default=1)", r#"{"a":1}"#),
            (
                "a: list = field(default_factory=lambda: [1])",
                r#"{"a":[1]}"#,
            ),
            ("a: dict = field(default_factory=dict)", r#"{"a":{}}"#),
            ("a: int = field()", r#"{"a":"???"}"#),
            (
                "a: int = field(default=1, metadata={'omegaconf_ignore': True})",
                "{}",
            ),
            ("a: ClassVar[int] = 1", "{}"),
            ("a = 1", "{}"),
        ] {
            let source = format!("@dataclass\nclass A:\n    {body}\n");
            assert_eq!(fields(&source), expected, "{body}");
        }
    }

    #[test]
    fn a_dataclass_has_the_fields_of_its_base_classes() {
        let bases = "@dataclass\nclass B:\n    x: int = 1\n    y: int = 1\n@dataclass\nclass C:\n    y: int = 2\n    z: int = 2\nclass D: ...\nclass E(Enum): ...\n";
        for (class, expected) in [
            ("@dataclass\nclass A(B): y: int = 3", r#"{"x":1,"y":3}"#),
            ("@dataclass\nclass A(B): y: int", r#"{"x":1,"y":1}"#),
            ("@dataclass\nclass A(B, C): ...", r#"{"y":1,"z":2,"x":1}"#),
            // Only the decorator reads the fields of a class.
            ("class A(B): z: int = 3", r#"{"x":1,"y":1}"#),
            ("@dataclass\nclass A(D): x: int = 1", r#"{"x":1}"#),
            ("@dataclass\nclass A(E): x: int = 1", "none"),
            ("@dataclass\nclass A(Unknown): x: int = 1", "none"),
            ("class A(D): x: int = 1", "none"),
        ] {
            assert_eq!(fields(&format!("{bases}{class}\n")), expected, "{class}");
        }
    }

    #[test]
    fn a_subclass_of_a_frozen_dataclass_is_frozen() {
        for (source, expected) in [
            ("@dataclass\nclass A: ...\n", false),
            ("@dataclass(frozen=True)\nclass A: ...\n", true),
            (
                "@dataclass(frozen=True)\nclass B: ...\n@dataclass\nclass A(B): ...\n",
                true,
            ),
        ] {
            assert_eq!(read(source).unwrap().is_frozen, expected, "{source}");
        }
    }
}
