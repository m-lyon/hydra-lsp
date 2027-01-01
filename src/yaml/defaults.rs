//! The defaults list of a config: the top-level `defaults` key, parsed into typed entries.

use tower_lsp::lsp_types::{Position, Range};

use super::keywords::{DEFAULTS_KEY, SELF_ENTRY};
use super::position::{contains, line_range, utf16_len};
use super::scalar::{ConfigScalar, Scalar};
use super::tree::{ConfigNode, NodeKind};

const OPTIONAL: &str = "optional";
const OVERRIDE: &str = "override";

/// A piece of text with the range it is written at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangedText {
    pub text: String,
    pub range: Range,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultsList {
    /// The range of the `defaults` key.
    pub key_range: Range,
    pub entries: Vec<DefaultsEntry>,
}

impl DefaultsList {
    /// The entry that `position` is in.
    pub fn entry_at(&self, position: Position) -> Option<&DefaultsEntry> {
        self.entries
            .iter()
            .find(|entry| contains(entry.range, position))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultsEntry {
    /// The range of the whole list item.
    pub range: Range,
    pub kind: DefaultKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultKind {
    /// `- _self_`: where this config's own content goes in the merge order.
    SelfConfig,
    /// `- name`: one config, by path.
    Config(ConfigDefault),
    /// `- group: option`: an option of a config group.
    Group(GroupDefault),
    /// An item Hydra rejects, such as a number or a mapping with two keys.
    Malformed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDefault {
    /// The path as it is written, such as `base`, `/db/mysql` or `../shared/base`.
    pub path: RangedText,
    /// The package after `@`.
    pub package: Option<RangedText>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupDefault {
    /// The group as it is written, such as `db`, `/db` or `../db`.
    pub group: RangedText,
    /// The package after `@`.
    pub package: Option<RangedText>,
    pub options: DefaultOptions,
    /// The range of the `optional` keyword.
    pub optional: Option<Range>,
    /// The range of the `override` keyword.
    pub override_keyword: Option<Range>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultOptions {
    /// `group: null`: no option is selected.
    Null(Range),
    One(RangedText),
    /// `group: [a, b]`.
    Many(Vec<RangedText>),
}

impl DefaultOptions {
    pub fn selected(&self) -> &[RangedText] {
        match self {
            Self::Null(_) => &[],
            Self::One(option) => std::slice::from_ref(option),
            Self::Many(options) => options,
        }
    }
}

impl ConfigDefault {
    /// The path of the config from the root of the search path, with no extension, for an
    /// entry in a config of the group `parent_group`.
    pub fn config_path(&self, parent_group: &str) -> String {
        resolve_config_path(parent_group, &self.path.text)
    }
}

impl GroupDefault {
    /// The path of the group from the root of the search path, for an entry in a config of
    /// the group `parent_group`.
    pub fn group_path(&self, parent_group: &str) -> String {
        resolve_config_path(parent_group, &self.group.text)
    }
}

impl DefaultsEntry {
    /// The range of the config name or the option at `position`.
    pub(crate) fn selection_at(&self, position: Position) -> Option<Range> {
        let selected = match &self.kind {
            DefaultKind::Config(config) => std::slice::from_ref(&config.path),
            DefaultKind::Group(group) => group.options.selected(),
            DefaultKind::SelfConfig | DefaultKind::Malformed => &[],
        };
        let mut ranges = selected.iter().map(|selected| selected.range);
        ranges.find(|range| contains(*range, position))
    }
}

/// `path` from the root of the search path: relative to `parent_group` unless it starts with
/// `/`, and with its `.` and `..` segments resolved. A path that leaves the root keeps its
/// leading `..` segments.
pub(crate) fn resolve_config_path(parent_group: &str, path: &str) -> String {
    match path.strip_prefix('/') {
        Some(absolute) => normalize_config_path(absolute),
        None => normalize_config_path(&format!("{parent_group}/{path}")),
    }
}

/// `path` with its empty, `.` and `..` segments resolved.
pub fn normalize_config_path(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." if segments.last().is_some_and(|last| *last != "..") => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    segments.join("/")
}

/// The defaults list of the config `root`, when it has a `defaults` key that holds a list.
pub(crate) fn defaults_list(root: &ConfigNode) -> Option<DefaultsList> {
    let entry = root.entry(DEFAULTS_KEY)?;
    let entries = entry.value.items()?.iter().map(defaults_entry).collect();
    Some(DefaultsList {
        key_range: entry.key.range,
        entries,
    })
}

fn defaults_entry(item: &ConfigNode) -> DefaultsEntry {
    let kind = match &item.kind {
        NodeKind::Scalar(scalar) => config_default(item, scalar),
        NodeKind::Mapping(entries) => match entries.as_slice() {
            [entry] => group_default(&entry.key, &entry.value),
            _ => None,
        },
        _ => None,
    };
    DefaultsEntry {
        range: item.range,
        kind: kind.unwrap_or(DefaultKind::Malformed),
    }
}

fn config_default(item: &ConfigNode, scalar: &Scalar) -> Option<DefaultKind> {
    let ConfigScalar::Str(text) = scalar.config_value() else {
        return None;
    };
    if text == SELF_ENTRY {
        return Some(DefaultKind::SelfConfig);
    }
    let (path, package) = split_package(item, scalar, 0, text.len());
    Some(DefaultKind::Config(ConfigDefault { path, package }))
}

fn group_default(key: &ConfigNode, value: &ConfigNode) -> Option<DefaultKind> {
    // Hydra takes the key as a string whatever its YAML type.
    let scalar = key.scalar()?;
    let text = scalar.text.as_str();
    let options = default_options(value)?;

    // As in Hydra, the last word is the group and the words before it are keywords.
    let group_start = text.rfind(' ').map_or(0, |space| space + 1);
    let mut optional = None;
    let mut override_keyword = None;
    let mut offset = 0;
    for word in text[..group_start].split(' ') {
        let range = || part_range(key, scalar, offset, offset + word.len());
        match word {
            OPTIONAL => optional = Some(range()),
            OVERRIDE => override_keyword = Some(range()),
            _ => {}
        }
        offset += word.len() + 1;
    }

    let (group, package) = split_package(key, scalar, group_start, text.len());
    Some(DefaultKind::Group(GroupDefault {
        group,
        package,
        options,
        optional,
        override_keyword,
    }))
}

fn default_options(value: &ConfigNode) -> Option<DefaultOptions> {
    match &value.kind {
        NodeKind::Scalar(scalar) => match scalar.config_value() {
            ConfigScalar::Null => Some(DefaultOptions::Null(value.range)),
            ConfigScalar::Str(_) => Some(DefaultOptions::One(option(value, scalar))),
            _ => None,
        },
        NodeKind::Sequence(items) => items
            .iter()
            .map(|item| {
                let scalar = item.scalar()?;
                matches!(scalar.config_value(), ConfigScalar::Str(_)).then(|| option(item, scalar))
            })
            .collect::<Option<Vec<_>>>()
            .map(DefaultOptions::Many),
        _ => None,
    }
}

fn option(node: &ConfigNode, scalar: &Scalar) -> RangedText {
    RangedText {
        text: scalar.text.clone(),
        range: part_range(node, scalar, 0, scalar.text.len()),
    }
}

/// Split the bytes `start..end` of `scalar` at its first `@` into a path and a package.
fn split_package(
    node: &ConfigNode,
    scalar: &Scalar,
    start: usize,
    end: usize,
) -> (RangedText, Option<RangedText>) {
    let part = |from: usize, to: usize| RangedText {
        text: scalar.text[from..to].to_string(),
        range: part_range(node, scalar, from, to),
    };
    match scalar.text[start..end].find('@') {
        Some(at) => (part(start, start + at), Some(part(start + at + 1, end))),
        None => (part(start, end), None),
    }
}

/// The range of the bytes `start..end` of the text of `scalar`, which is written at `node`.
///
/// Falls back to the range of the whole node when the text cannot be mapped back to the
/// source one character for one: a block scalar, one with escapes, or one over several lines.
fn part_range(node: &ConfigNode, scalar: &Scalar, start: usize, end: usize) -> Range {
    let Some(text) = scalar.text_range(node.range) else {
        return node.range;
    };
    let column = |byte: usize| text.start.character + utf16_len(&scalar.text[..byte]);
    line_range(text.start.line, column(start), column(end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse;

    fn defaults(content: &str) -> DefaultsList {
        parse(content).unwrap().defaults.expect("a defaults list")
    }

    /// The only entry of a defaults list written as `item`.
    fn entry(item: &str) -> DefaultKind {
        let mut list = defaults(&format!("defaults:\n  - {item}\n"));
        assert_eq!(list.entries.len(), 1, "{item}");
        list.entries.remove(0).kind
    }

    fn group(item: &str) -> GroupDefault {
        match entry(item) {
            DefaultKind::Group(group) => group,
            other => panic!("{item}: expected a group default, got {other:?}"),
        }
    }

    fn config(item: &str) -> ConfigDefault {
        match entry(item) {
            DefaultKind::Config(config) => config,
            other => panic!("{item}: expected a config default, got {other:?}"),
        }
    }

    /// A range on line 1, where `entry` puts its item. The item starts at column 4.
    fn on_line_1(start: u32, end: u32) -> Range {
        Range::new(Position::new(1, start), Position::new(1, end))
    }

    fn text(text: &str, start: u32, end: u32) -> RangedText {
        RangedText {
            text: text.to_string(),
            range: on_line_1(start, end),
        }
    }

    #[test]
    fn config_in_the_same_group() {
        assert_eq!(
            config("base"),
            ConfigDefault {
                path: text("base", 4, 8),
                package: None,
            }
        );
    }

    #[test]
    fn config_at_a_package() {
        assert_eq!(
            config("sub/base@pkg.a"),
            ConfigDefault {
                path: text("sub/base", 4, 12),
                package: Some(text("pkg.a", 13, 18)),
            }
        );
    }

    #[test]
    fn group_option() {
        assert_eq!(
            group("db: mysql"),
            GroupDefault {
                group: text("db", 4, 6),
                package: None,
                options: DefaultOptions::One(text("mysql", 8, 13)),
                optional: None,
                override_keyword: None,
            }
        );
    }

    #[test]
    fn group_option_at_a_package() {
        let default = group("db@backup.db: mysql");
        assert_eq!(default.group, text("db", 4, 6));
        assert_eq!(default.package, Some(text("backup.db", 7, 16)));
        assert_eq!(default.options, DefaultOptions::One(text("mysql", 18, 23)));
    }

    #[test]
    fn override_keyword() {
        let default = group("override db: postgres");
        assert_eq!(default.override_keyword, Some(on_line_1(4, 12)));
        assert_eq!(default.optional, None);
        assert_eq!(default.group, text("db", 13, 15));
        assert_eq!(
            default.options,
            DefaultOptions::One(text("postgres", 17, 25))
        );
    }

    #[test]
    fn optional_keyword() {
        let default = group("optional experiment: baseline");
        assert_eq!(default.optional, Some(on_line_1(4, 12)));
        assert_eq!(default.override_keyword, None);
        assert_eq!(default.group, text("experiment", 13, 23));
    }

    #[test]
    fn both_keywords_and_a_package() {
        let default = group("optional override db@pkg: mysql");
        assert_eq!(default.optional, Some(on_line_1(4, 12)));
        assert_eq!(default.override_keyword, Some(on_line_1(13, 21)));
        assert_eq!(default.group, text("db", 22, 24));
        assert_eq!(default.package, Some(text("pkg", 25, 28)));
    }

    #[test]
    fn null_option() {
        for item in ["db: null", "db: ~", "db:"] {
            let default = group(item);
            assert!(matches!(default.options, DefaultOptions::Null(_)), "{item}");
            assert!(default.options.selected().is_empty());
        }
        assert_eq!(
            group("optional experiment: null").options,
            DefaultOptions::Null(on_line_1(25, 29))
        );
    }

    #[test]
    fn several_options() {
        let default = group("db: [mysql, postgres]");
        assert_eq!(
            default.options,
            DefaultOptions::Many(vec![text("mysql", 9, 14), text("postgres", 16, 24)])
        );
        assert_eq!(default.options.selected().len(), 2);

        let block = defaults("defaults:\n  - db:\n      - mysql\n      - postgres\n");
        let DefaultKind::Group(default) = &block.entries[0].kind else {
            panic!("expected a group default");
        };
        let options = default.options.selected();
        assert_eq!(options[1].text, "postgres");
        assert_eq!(options[1].range.start, Position::new(3, 8));
    }

    #[test]
    fn self_entry() {
        assert_eq!(entry("_self_"), DefaultKind::SelfConfig);
    }

    #[test]
    fn absolute_paths() {
        let default = group("/db: mysql");
        assert_eq!(default.group, text("/db", 4, 7));
        assert_eq!(default.group_path("server/apache"), "db");

        let default = config("/db/mysql");
        assert_eq!(default.path, text("/db/mysql", 4, 13));
        assert_eq!(default.config_path("server"), "db/mysql");
    }

    #[test]
    fn relative_paths_start_at_the_group_of_the_config() {
        assert_eq!(config("base").config_path(""), "base");
        assert_eq!(config("base").config_path("db"), "db/base");
        assert_eq!(group("engine: innodb").group_path("db"), "db/engine");
        assert_eq!(group("engine: innodb").group_path(""), "engine");
    }

    #[test]
    fn parent_segments_are_resolved() {
        assert_eq!(config("../shared/base").config_path("db"), "shared/base");
        assert_eq!(config("../shared/base").config_path("a/b"), "a/shared/base");
        assert_eq!(config("/a/../shared/base").config_path("db"), "shared/base");
        assert_eq!(group("../db: mysql").group_path("server"), "db");
        assert_eq!(group("./db: mysql").group_path("server"), "server/db");
    }

    #[test]
    fn a_path_can_leave_the_root() {
        assert_eq!(
            config("/../shared/base").config_path("db"),
            "../shared/base"
        );
        assert_eq!(config("../../x").config_path("db"), "../x");
        assert_eq!(normalize_config_path("a/../../b/./c//d"), "../b/c/d");
    }

    #[test]
    fn quoted_entries_keep_exact_ranges() {
        let default = group("\"override db@pkg\": 'mysql'");
        assert_eq!(default.override_keyword, Some(on_line_1(5, 13)));
        assert_eq!(default.group, text("db", 14, 16));
        assert_eq!(default.package, Some(text("pkg", 17, 20)));
        assert_eq!(default.options, DefaultOptions::One(text("mysql", 24, 29)));

        // A quoted `null` is the option named `null`.
        assert_eq!(
            group("db: 'null'").options,
            DefaultOptions::One(text("null", 9, 13))
        );
    }

    #[test]
    fn an_escaped_scalar_falls_back_to_the_range_of_the_node() {
        let default = config("\"ba\\u0073e@pkg\"");
        assert_eq!(default.path.text, "base");
        assert_eq!(default.path.range, on_line_1(4, 19));
        assert_eq!(default.package.unwrap().range, on_line_1(4, 19));
    }

    #[test]
    fn utf16_ranges() {
        let default = group("d😀@p: é");
        assert_eq!(default.group, text("d😀", 4, 7));
        assert_eq!(default.package, Some(text("p", 8, 9)));
        assert_eq!(default.options, DefaultOptions::One(text("é", 11, 12)));
    }

    #[test]
    fn malformed_entries() {
        for item in [
            "1",
            "null",
            "db: 1",
            "db: true",
            "db: {a: b}",
            "db: [mysql, 1]",
            "[a, b]",
            "{db: mysql, optional: true}",
        ] {
            assert_eq!(entry(item), DefaultKind::Malformed, "{item}");
        }
    }

    #[test]
    fn entries_keep_their_order_and_ranges() {
        let list = defaults("a: 1\ndefaults:\n  - base\n  - db: mysql\n  - _self_\n");

        assert_eq!(
            list.key_range,
            Range::new(Position::new(1, 0), Position::new(1, 8))
        );
        assert_eq!(list.entries.len(), 3);
        assert_eq!(
            list.entries[1].range,
            Range::new(Position::new(3, 4), Position::new(3, 13))
        );
        assert_eq!(list.entries[2].kind, DefaultKind::SelfConfig);

        assert_eq!(
            list.entry_at(Position::new(3, 9)).map(|entry| &entry.kind),
            Some(&list.entries[1].kind)
        );
        assert!(list.entry_at(Position::new(0, 0)).is_none());
    }

    #[test]
    fn only_a_top_level_list_is_a_defaults_list() {
        assert!(
            parse("defaults:\n  run:\n    shell: bash\n")
                .unwrap()
                .defaults
                .is_none()
        );
        assert!(
            parse("job:\n  defaults:\n    - a\n")
                .unwrap()
                .defaults
                .is_none()
        );
        assert!(
            parse("defaults: []\n")
                .unwrap()
                .defaults
                .unwrap()
                .entries
                .is_empty()
        );
    }
}
