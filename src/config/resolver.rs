//! What the resolvers of OmegaConf and Hydra return, and the key that they read.

use std::ops::Range as Span;

use super::overrides::unquote;
use super::value::split_top_level;
use crate::yaml::{InterpolationKind, InterpolationPath, interpolations, whole_interpolation};

/// The resolvers that OmegaConf 2.3 and Hydra 1.3 register.
pub(crate) const BUILT_IN_RESOLVERS: [&str; 10] = [
    "oc.create",
    "oc.decode",
    "oc.deprecated",
    "oc.dict.keys",
    "oc.dict.values",
    "oc.env",
    "oc.select",
    "hydra",
    "now",
    "python_version",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolverType {
    Str,
    OptionalStr,
    List,
    Mapping,
}

/// The type of the value that `text`, one call of a resolver such as `${oc.env:HOME}`, gives.
/// `None` if hydrust does not know it.
pub(crate) fn resolver_type(text: &str) -> Option<ResolverType> {
    let call = interpolations(text).into_iter().next()?;
    let InterpolationKind::Resolver { name } = call.kind else {
        return None;
    };
    if call.span != (0..text.len()) {
        return None;
    }
    let arguments = text[name.end + 1..text.len() - 1].trim();
    match &text[name] {
        // A variable that is not set gives the text of the default, but `None` for `null`.
        "oc.env" => Some(match split_top_level(arguments, ',').get(1) {
            Some(default) if default.trim().eq_ignore_ascii_case("null") => {
                ResolverType::OptionalStr
            }
            _ => ResolverType::Str,
        }),
        "now" => Some(ResolverType::Str),
        "python_version" => Some(match arguments.trim_matches(['\'', '"']) {
            "" | "major" | "minor" | "micro" => ResolverType::Str,
            _ => ResolverType::OptionalStr,
        }),
        "oc.dict.keys" | "oc.dict.values" => Some(ResolverType::List),
        "oc.create" if arguments.starts_with('[') => Some(ResolverType::List),
        "oc.create" if arguments.starts_with('{') => Some(ResolverType::Mapping),
        _ => None,
    }
}

/// The key that `call`, one call of a resolver such as `${oc.select:db.port,1}`, reads from the
/// config. OmegaConf finds it as it finds the key of an interpolation.
pub(crate) fn key_argument(call: &str) -> Option<InterpolationPath<Span<usize>>> {
    let InterpolationKind::Resolver { name } = whole_interpolation(call)?.kind else {
        return None;
    };
    let arguments = name.end + 1..call.len() - 1;
    if !matches!(
        &call[name],
        "oc.select" | "oc.dict.keys" | "oc.dict.values" | "oc.deprecated"
    ) {
        return None;
    }
    let first = split_top_level(&call[arguments.clone()], ',')[0];
    let argument = unquote(first.trim());
    let start = arguments.start + call[arguments].find(argument)?;
    let interpolation = whole_interpolation(&format!("${{{argument}}}"))?;
    let InterpolationKind::Key(mut path) = interpolation.kind else {
        return None;
    };
    for (_, span) in &mut path.keys {
        *span = start + span.start - 2..start + span.end - 2;
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::resolver::ResolverType::*;

    /// Each row was checked against OmegaConf 2.3 and Hydra 1.3.
    #[test]
    fn gives_the_type_of_a_built_in_resolver() {
        for (text, expected) in [
            ("${oc.env:P}", Some(Str)),
            ("${oc.env:P,8}", Some(Str)),
            ("${oc.env:P,None}", Some(Str)),
            ("${oc.env:P, NULL }", Some(OptionalStr)),
            ("${oc.env:P,'null'}", Some(Str)),
            ("${now:%Y}", Some(Str)),
            ("${python_version:}", Some(Str)),
            ("${python_version: 'micro' }", Some(Str)),
            ("${python_version:bad}", Some(OptionalStr)),
            ("${oc.dict.keys:a}", Some(List)),
            ("${oc.dict.values:a}", Some(List)),
            ("${oc.create: [1]}", Some(List)),
            ("${oc.create:{a: 1}}", Some(Mapping)),
            ("${oc.create:${a}}", None),
            ("${oc.decode:'1'}", None),
            ("${oc.select:a}", None),
            ("${oc.deprecated:a}", None),
            ("${hydra:job.name}", None),
            ("${gpus:}", None),
            ("${a}", None),
            ("${now:%Y}-${now:%m}", None),
        ] {
            assert_eq!(resolver_type(text), expected, "{text}");
        }
    }

    #[test]
    fn a_resolver_that_reads_a_key_gives_its_path() {
        for (call, dots, expected) in [
            ("${oc.select:db.port,3306}", 0, &["db", "port"][..]),
            ("${oc.select: 'db.port' , x}", 0, &["db", "port"]),
            ("${oc.dict.keys:..db}", 2, &["db"]),
            ("${oc.dict.values:db.${x}}", 0, &["db"]),
            ("${oc.deprecated:oc}", 0, &["oc"]),
        ] {
            let path = key_argument(call).expect(call);
            let keys: Vec<_> = path
                .keys
                .iter()
                .map(|(_, span)| &call[span.clone()])
                .collect();
            assert_eq!((path.dots, keys.as_slice()), (dots, expected), "{call}");
            assert_eq!(path.key_names(), expected, "{call}");
        }
        for call in [
            "${oc.env:port}",
            "${db.port}",
            "${oc.select:}",
            "${mine:db.port}",
        ] {
            assert_eq!(key_argument(call), None, "{call}");
        }
    }
}
