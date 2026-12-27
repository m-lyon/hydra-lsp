//! Reads the annotations of dataclass fields.

use std::sync::Arc;

use super::fields::ClassKind;
use super::{MAX_DEPTH, PythonModule, last_name};
use crate::config::{TypeHint, ValueType};
use ruff_python_ast as ast;
use ruff_python_ast::Expr;

impl PythonModule<'_> {
    pub(super) fn hint(&self, annotation: &Expr) -> TypeHint {
        self.hint_at(annotation, 0)
    }

    fn hint_at(&self, annotation: &Expr, depth: usize) -> TypeHint {
        let unknown = TypeHint::required(ValueType::Unknown);
        if depth > MAX_DEPTH {
            return unknown;
        }
        let nested = |expr| self.hint_at(expr, depth + 1);
        let value_type = match annotation {
            Expr::StringLiteral(literal) => {
                return match ruff_python_parser::parse_expression(literal.value.to_str()) {
                    Ok(parsed) => nested(parsed.expr()),
                    Err(_) => unknown,
                };
            }
            Expr::BinOp(union) if union.op == ast::Operator::BitOr => {
                return self.union(&[&union.left, &union.right], depth);
            }
            Expr::Subscript(subscript) => {
                let arguments: Vec<&Expr> = match &*subscript.slice {
                    Expr::Tuple(tuple) => tuple.elts.iter().collect(),
                    argument => vec![argument],
                };
                match (last_name(&subscript.value), arguments.as_slice()) {
                    (Some("Optional"), [argument]) => {
                        return TypeHint {
                            optional: true,
                            ..nested(argument)
                        };
                    }
                    (Some("Union"), arguments) => return self.union(arguments, depth),
                    (Some("List" | "list" | "Tuple" | "tuple" | "Sequence"), [element, ..]) => {
                        ValueType::List(Arc::new(nested(element)))
                    }
                    (Some("Dict" | "dict" | "Mapping"), [_, element]) => {
                        ValueType::Dict(Arc::new(nested(element)))
                    }
                    (Some("Annotated"), [argument, ..]) => return nested(argument),
                    _ => ValueType::Unknown,
                }
            }
            Expr::Name(_) | Expr::Attribute(_) => match last_name(annotation) {
                Some("Any") => ValueType::Any,
                Some("str") => ValueType::Str,
                Some("int") => ValueType::Int,
                Some("float") => ValueType::Float,
                Some("bool") => ValueType::Bool,
                Some("bytes") => ValueType::Bytes,
                Some("Path") => ValueType::Path,
                Some("List" | "list" | "Tuple" | "tuple") => {
                    ValueType::List(Arc::new(TypeHint::any()))
                }
                Some("Dict" | "dict") => ValueType::Dict(Arc::new(TypeHint::any())),
                _ => {
                    if let Expr::Name(name) = annotation
                        && let Some(alias) = self.constant(name.id.as_str())
                    {
                        return nested(alias);
                    }
                    self.class_type(annotation)
                }
            },
            _ => ValueType::Unknown,
        };
        TypeHint::required(value_type)
    }

    fn class_type(&self, annotation: &Expr) -> ValueType {
        let Some(class) = self.class(annotation) else {
            return ValueType::Unknown;
        };
        match self.kind_of(&class) {
            ClassKind::Dataclass => ValueType::Class(Arc::new(class)),
            ClassKind::Enum(class) => ValueType::Enum(class),
            ClassKind::Other => ValueType::Unknown,
        }
    }

    fn union(&self, members: &[&Expr], depth: usize) -> TypeHint {
        let mut optional = false;
        let mut types: Vec<ValueType> = Vec::new();
        for member in members {
            if member.is_none_literal_expr() {
                optional = true;
                continue;
            }
            let member = self.hint_at(member, depth + 1);
            optional |= member.optional;
            match member.value_type {
                ValueType::Union(nested) => types.extend(nested.iter().cloned()),
                value_type => types.push(value_type),
            }
        }
        let value_type = match types.len() {
            1 => types.remove(0),
            _ if types.contains(&ValueType::Any) => ValueType::Any,
            _ => ValueType::Union(types.into()),
        };
        TypeHint {
            value_type,
            optional,
        }
    }
}

#[cfg(test)]
mod tests {
    use ruff_python_ast::Stmt;

    use super::super::test_support::with_module;
    use super::*;

    #[test]
    fn each_annotation_has_a_type() {
        let source = "from dataclasses import dataclass\nfrom enum import Enum\n@dataclass\nclass A: ...\nclass E(Enum): ...\nclass Other: ...\nIds = list[int]\n";
        for (annotation, expected) in [
            ("Any", "Any"),
            ("int", "int"),
            ("pathlib.Path", "Path"),
            ("Optional[int]", "Optional[int]"),
            ("int | None", "Optional[int]"),
            ("Union[int, None, str]", "Optional[Union[int, str]]"),
            ("Union[int, Union[str, bool]]", "Union[int, str, bool]"),
            ("Union[int, Any]", "Any"),
            ("list", "List[Any]"),
            ("tuple[int, ...]", "List[int]"),
            ("Dict[str, Optional[float]]", "Dict[str, Optional[float]]"),
            ("Annotated[int, 'x']", "int"),
            ("'list[int]'", "List[int]"),
            ("Ids", "List[int]"),
            ("A", "A"),
            ("E", "E"),
            ("Other", "unknown"),
            ("Callable[[], int]", "unknown"),
        ] {
            let annotated = format!("{source}x: {annotation} = None\n");
            let hint = with_module(&annotated, |module| {
                let parsed = module.definitions.parsed();
                let Some(Stmt::AnnAssign(statement)) = parsed.suite().last() else {
                    unreachable!()
                };
                module.hint(&statement.annotation)
            });
            let shown = match hint.value_type {
                ValueType::Unknown => "unknown".to_string(),
                _ => hint.to_string(),
            };
            assert_eq!(shown, expected, "{annotation}");
        }
    }
}
