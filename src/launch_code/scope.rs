//! The functions and the classes around a statement.

/// Whether the function `inner` is `outer`, or is nested in it.
pub(crate) fn is_within(inner: Option<&str>, outer: Option<&str>) -> bool {
    match (inner, outer) {
        (None, None) => true,
        (Some(inner), Some(outer)) => inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.')),
        _ => false,
    }
}

/// A function or a class around a statement.
#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub(super) name: &'a str,
    pub(super) is_function: bool,
}

/// The dotted name of the innermost function of `scopes`.
pub(super) fn function_name(scopes: &[Scope<'_>]) -> Option<String> {
    let last = scopes.iter().rposition(|scope| scope.is_function)?;
    let names: Vec<&str> = scopes[..=last].iter().map(|scope| scope.name).collect();
    Some(names.join("."))
}
