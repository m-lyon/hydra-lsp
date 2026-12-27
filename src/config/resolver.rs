//! The types that the resolvers of OmegaConf and Hydra return.

use super::value::split_top_level;
use crate::yaml::{InterpolationKind, interpolations};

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
}
