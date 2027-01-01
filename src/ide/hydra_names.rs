//! What the names that Hydra and OmegaConf define do.

use tower_lsp::lsp_types::{Position, Range};

use crate::yaml::{
    ARGS_KEY, CONVERT_KEY, DefaultKind, EntryArgument, GLOBAL_PACKAGE, HERE_PACKAGE,
    InterpolationKind, PACKAGE_DIRECTIVE, PARTIAL_KEY, ParsedContent, RECURSIVE_KEY, SELF_ENTRY,
    TARGET_KEY, contains, line_range, utf16_col_to_byte_offset, utf16_len,
};

/// The description of the name at `position` of the document `content`, and its range.
pub(super) fn description_at(
    text: &str,
    content: &ParsedContent,
    position: Position,
) -> Option<(&'static str, Range)> {
    let line = text.lines().nth(position.line as usize)?;
    let mut ranges: Vec<Range> = Vec::new();
    for found in &content.interpolations {
        if let InterpolationKind::Resolver { name } = found.interpolation.kind {
            ranges.push(name);
        }
    }
    if let Some(header) = &content.package {
        ranges.push(header.range);
        if header.range.start.line == position.line {
            let start = utf16_len(&line[..line.find(PACKAGE_DIRECTIVE)?]);
            let end = start + utf16_len(PACKAGE_DIRECTIVE);
            ranges.push(line_range(position.line, start, end));
        }
    }
    let defaults = content.defaults.as_ref();
    if let Some(entry) = defaults.and_then(|defaults| defaults.entry_at(position)) {
        match &entry.kind {
            DefaultKind::SelfConfig => ranges.push(entry.range),
            DefaultKind::Config(config) => {
                ranges.extend(config.package.as_ref().map(|it| it.range))
            }
            DefaultKind::Group(group) => ranges.extend(group.package.as_ref().map(|it| it.range)),
            DefaultKind::Malformed => {}
        }
    }
    let argument = content.arguments_at(position).into_iter().next();
    if let Some(argument) = argument.filter(|it| it.entry.argument == EntryArgument::HydraKeyword) {
        let start = argument.range.start.character;
        let written = &line[utf16_col_to_byte_offset(line, start as usize)..];
        // Every keyword is ASCII.
        let is_name = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
        let length = written.find(|ch| !is_name(ch)).unwrap_or(written.len());
        ranges.push(line_range(position.line, start, start + length as u32));
    }
    let range = ranges
        .into_iter()
        .find(|range| contains(*range, position))?;
    let column = |position: Position| utf16_col_to_byte_offset(line, position.character as usize);
    let name = line.get(column(range.start)..column(range.end))?;
    Some((description(name.trim_matches(['\'', '"']))?, range))
}

fn description(name: &str) -> Option<&'static str> {
    Some(match name {
        TARGET_KEY => "The class or the function that `instantiate` calls.",
        ARGS_KEY => "The positional arguments of the call.",
        PARTIAL_KEY => {
            "With `true`, `instantiate` returns a `functools.partial` and does not call the `_target_`."
        }
        RECURSIVE_KEY => {
            "With `false`, `instantiate` does not instantiate the `_target_` nodes in the arguments."
        }
        CONVERT_KEY => {
            "How `instantiate` converts the dicts and the lists in the arguments: `none`, `partial`, `object` or `all`."
        }
        SELF_ENTRY => {
            "This config. It replaces the values of the entries above it, and the entries below it replace its values."
        }
        PACKAGE_DIRECTIVE => "Where the composed config has the content of this file.",
        GLOBAL_PACKAGE => "The top level of the composed config.",
        HERE_PACKAGE => "The package of the config that has this defaults list.",
        "oc.create" => "Makes a config from a dict or a list.",
        "oc.decode" => "Reads a text as a value: `${oc.decode:'1'}` gives the number 1.",
        "oc.deprecated" => {
            "The value of another key, with a warning that this key is deprecated: `${oc.deprecated:new_key}`."
        }
        "oc.dict.keys" => "The keys of a dict, as a list: `${oc.dict.keys:key}`.",
        "oc.dict.values" => "The values of a dict, as a list: `${oc.dict.values:key}`.",
        "oc.env" => "The value of an environment variable: `${oc.env:NAME,default}`.",
        "oc.select" => {
            "The value of a key, or the default if the config does not have the key: `${oc.select:key,default}`."
        }
        "hydra" => "A value of the config of Hydra itself: `${hydra:job.name}`.",
        "now" => "The date and the time of the run, as `strftime` writes them: `${now:%Y-%m-%d}`.",
        "python_version" => {
            "The Python version, up to its `major`, `minor` or `micro` part: `${python_version:minor}`."
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BUILT_IN_RESOLVERS;
    use crate::yaml::{HYDRA_KEYWORDS, parse};

    #[test]
    fn every_keyword_and_resolver_has_a_description() {
        for name in HYDRA_KEYWORDS.iter().chain(&BUILT_IN_RESOLVERS) {
            assert!(description(name).is_some(), "{name}");
        }
    }

    #[test]
    fn a_name_has_a_description_only_where_hydra_reads_it() {
        for (text, expected) in [
            ("# @pack|age db\n", Some((2, 10))),
            ("# @package _glo|bal_\n", Some((11, 19))),
            ("# @package d|b\n", None),
            ("defaults: [_se|lf_]\n", Some((11, 17))),
            ("defaults: [a@_gl|obal_: b]\n", Some((13, 21))),
            ("defaults: [a|@_global_: b]\n", None),
            ("a: [_se|lf_]\n", None),
            ("a: {😀: 1, '_part|ial_': true}\n", None),
            ("a: {😀: 1, _part|ial_: true}\n", Some((11, 20))),
            ("a: {_partial_: tr|ue}\n", None),
            ("a: ${a}😀${oc.e|nv:X}\n", Some((11, 17))),
            ("a: ${oc.env|:X}\n", Some((5, 11))),
            ("a: ${mi|ne:X}\n", None),
            ("a: oc.e|nv\n", None),
        ] {
            let cursor = text[..text.find('|').unwrap()].encode_utf16().count() as u32;
            let text = text.replace('|', "");
            let content = parse(&text).unwrap();
            let found = description_at(&text, &content, Position::new(0, cursor));
            let columns = found.map(|(_, range)| (range.start.character, range.end.character));
            assert_eq!(columns, expected, "{text}");
        }
    }
}
