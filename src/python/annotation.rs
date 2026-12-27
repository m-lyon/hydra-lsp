//! The values that a type annotation names.

use ruff_python_ast::{Expr, Number, Operator, UnaryOp};
use ruff_python_parser::parse_expression;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AnnotatedValue {
    Str(String),
    Int(i64),
    Bool(bool),
    None,
}

/// The values of the `bool`, `None` and `Literal[...]` parts of `annotation`.
pub(crate) fn annotated_values(annotation: &str) -> Vec<AnnotatedValue> {
    let mut values = Vec::new();
    if let Ok(parsed) = parse_expression(annotation) {
        collect(parsed.expr(), &mut values);
    }
    values
}

fn collect(annotation: &Expr, values: &mut Vec<AnnotatedValue>) {
    let mut add = |value| {
        if !values.contains(&value) {
            values.push(value);
        }
    };
    match annotation {
        Expr::NoneLiteral(_) => add(AnnotatedValue::None),
        Expr::Name(name) if name.id.as_str() == "bool" => {
            add(AnnotatedValue::Bool(true));
            add(AnnotatedValue::Bool(false));
        }
        Expr::StringLiteral(quoted) => {
            for value in annotated_values(quoted.value.to_str()) {
                add(value);
            }
        }
        Expr::BinOp(union) if union.op == Operator::BitOr => {
            collect(&union.left, values);
            collect(&union.right, values);
        }
        Expr::Subscript(subscript) => {
            let name = match subscript.value.as_ref() {
                Expr::Name(name) => name.id.as_str(),
                Expr::Attribute(attribute) => attribute.attr.as_str(),
                _ => return,
            };
            let arguments = match subscript.slice.as_ref() {
                Expr::Tuple(tuple) => tuple.elts.as_slice(),
                argument => std::slice::from_ref(argument),
            };
            match name {
                "Literal" => arguments.iter().filter_map(literal).for_each(add),
                "Union" => arguments.iter().for_each(|it| collect(it, values)),
                "Optional" => {
                    arguments.iter().for_each(|it| collect(it, values));
                    if !values.contains(&AnnotatedValue::None) {
                        values.push(AnnotatedValue::None);
                    }
                }
                "Annotated" | "Final" => {
                    arguments.iter().take(1).for_each(|it| collect(it, values))
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn literal(value: &Expr) -> Option<AnnotatedValue> {
    Some(match value {
        Expr::StringLiteral(text) => AnnotatedValue::Str(text.value.to_str().to_string()),
        Expr::BooleanLiteral(value) => AnnotatedValue::Bool(value.value),
        Expr::NoneLiteral(_) => AnnotatedValue::None,
        Expr::NumberLiteral(number) => match &number.value {
            Number::Int(value) => AnnotatedValue::Int(value.as_i64()?),
            _ => return None,
        },
        Expr::UnaryOp(negative) if negative.op == UnaryOp::USub => {
            match literal(&negative.operand)? {
                AnnotatedValue::Int(value) => AnnotatedValue::Int(-value),
                _ => return None,
            }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::AnnotatedValue::{Bool, Int, None, Str};
    use super::*;

    #[test]
    fn an_annotation_names_its_values() {
        let text = |text: &str| Str(text.to_string());
        for (annotation, expected) in [
            ("bool", vec![Bool(true), Bool(false)]),
            ("Optional[bool]", vec![Bool(true), Bool(false), None]),
            ("Literal['a', 'b'] | None", vec![text("a"), text("b"), None]),
            ("Literal[('a', 'b')]", vec![text("a"), text("b")]),
            (
                "typing.Literal[1, -1, True]",
                vec![Int(1), Int(-1), Bool(true)],
            ),
            ("Union[Literal['a'], int]", vec![text("a")]),
            ("'Literal[\"a\"]'", vec![text("a")]),
            ("int", vec![]),
            ("list[bool]", vec![]),
            ("...", vec![]),
        ] {
            assert_eq!(annotated_values(annotation), expected, "{annotation}");
        }
    }
}
