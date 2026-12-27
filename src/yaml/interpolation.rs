//! The `${...}` interpolations in a scalar, as the grammar of OmegaConf reads them.

use std::collections::HashMap;
use std::ops::Range as Span;

use tower_lsp::lsp_types::{Position, Range};

use super::position::utf16_len;
use super::tree::{ConfigNode, NodeKind};

/// The deepest nesting of interpolations that is read. The ones above it are `Invalid`.
const MAX_DEPTH: usize = 64;

/// One `${...}`. `S` is where a part of it is: bytes of the scalar, or a range of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interpolation<S = Span<usize>> {
    pub span: S,
    pub kind: InterpolationKind<S>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpolationKind<S> {
    /// It names a key of the config, such as `${db.port}`.
    Key(InterpolationPath<S>),
    /// It calls a resolver, such as `${oc.env:HOME}`.
    Resolver { name: S },
    /// OmegaConf rejects it, or its position in the file is not known.
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpolationPath<S> {
    /// The number of leading dots. `0` for a path from the root.
    pub dots: usize,
    pub keys: Vec<(String, S)>,
    /// Whether another interpolation gives one of the keys. `keys` then ends before it.
    pub is_dynamic: bool,
}

/// An interpolation in a config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigInterpolation {
    /// The keys and list indexes from the root of the file to the scalar.
    pub path: Vec<String>,
    /// The range of the scalar.
    pub scalar: Range,
    pub interpolation: Interpolation<Range>,
}

impl<S> InterpolationPath<S> {
    pub fn key_names(&self) -> Vec<String> {
        self.keys.iter().map(|(key, _)| key.clone()).collect()
    }
}

impl<S> Interpolation<S> {
    pub fn key_path(&self) -> Option<&InterpolationPath<S>> {
        match &self.kind {
            InterpolationKind::Key(path) => Some(path),
            _ => None,
        }
    }
}

impl Interpolation {
    /// Whether this interpolation of `text` is all of it, so that it gives a value and not a part
    /// of a string.
    pub(crate) fn is_all_of(&self, text: &str) -> bool {
        self.span == (0..text.len())
    }
}

/// Every interpolation in `text`, each before the ones that are nested in it.
pub fn interpolations(text: &str) -> Vec<Interpolation> {
    let mut reader = Reader {
        text,
        found: Vec::new(),
        read: HashMap::new(),
        depth: 0,
    };
    reader.text(0, None);
    reader.found
}

/// The interpolation that is all of `text`. An unclosed one is `Invalid`.
pub(crate) fn whole_interpolation(text: &str) -> Option<Interpolation> {
    let first = interpolations(text).into_iter().next()?;
    first.is_all_of(text).then_some(first)
}

/// Whether `text` is one valid interpolation, such as `${model.width}` or
/// `${oc.env:HOME,${x}}`.
pub(crate) fn is_interpolation(text: &str) -> bool {
    text.starts_with("${")
        && whole_interpolation(text).is_some_and(|found| found.kind != InterpolationKind::Invalid)
}

/// Whether `character` can be in a key of an interpolation.
pub(crate) fn is_key_character(character: char) -> bool {
    !character.is_whitespace() && !r#"\${}()[]:.'""#.contains(character)
}

struct Reader<'a> {
    text: &'a str,
    found: Vec<Interpolation>,
    /// The interpolation at each start that was read, with the ones nested in it. An invalid
    /// one is read again, and each level would double the work.
    read: HashMap<usize, Vec<Interpolation>>,
    depth: usize,
}

impl Reader<'_> {
    fn rest(&self, at: usize) -> &str {
        &self.text[at..]
    }

    fn skip_blanks(&self, at: usize) -> usize {
        self.text.len() - self.rest(at).trim_start_matches([' ', '\t']).len()
    }

    /// Read plain text from `at`: to the end, or to the end of a string in the quotes `quote`.
    fn text(&mut self, mut at: usize, quote: Option<char>) -> usize {
        let mut is_escaped = false;
        while let Some(character) = self.rest(at).chars().next() {
            if !is_escaped && self.rest(at).starts_with("${") {
                at = self.interpolation(at);
                continue;
            }
            at += character.len_utf8();
            if !is_escaped && Some(character) == quote {
                return at;
            }
            is_escaped = character == '\\' && !is_escaped;
        }
        at
    }

    /// Read the interpolation at `start`, and return its end.
    fn interpolation(&mut self, start: usize) -> usize {
        if let Some(read) = self.read.get(&start) {
            self.found.extend_from_slice(read);
            return read[0].span.end;
        }
        let index = self.found.len();
        self.found.push(Interpolation {
            span: start..self.text.len(),
            kind: InterpolationKind::Invalid,
        });
        if self.depth == MAX_DEPTH {
            return self.text.len();
        }
        self.depth += 1;
        let (kind, end) = match self.key_or_resolver(start + 2) {
            Some((kind, Some(end))) => (kind, end),
            _ => {
                self.found.truncate(index + 1);
                let end = self.arguments(start + 2);
                (InterpolationKind::Invalid, end.unwrap_or(self.text.len()))
            }
        };
        self.found[index] = Interpolation {
            span: start..end,
            kind,
        };
        self.depth -= 1;
        self.read.insert(start, self.found[index..].to_vec());
        end
    }

    /// What is after a `${`, and where its `}` ends.
    fn key_or_resolver(
        &mut self,
        start: usize,
    ) -> Option<(InterpolationKind<Span<usize>>, Option<usize>)> {
        let name_start = self.skip_blanks(start);
        let dots =
            self.rest(name_start).len() - self.rest(name_start).trim_start_matches('.').len();
        let mut at = name_start + dots;
        let mut path = InterpolationPath {
            dots,
            keys: Vec::new(),
            is_dynamic: false,
        };
        let mut is_bracketed = self.rest(at).starts_with('[');
        let mut has_brackets = is_bracketed;
        at += usize::from(is_bracketed);
        loop {
            if self.rest(at).starts_with("${") {
                at = self.interpolation(at);
                path.is_dynamic = true;
            } else {
                let rest = self.rest(at);
                let end = at + rest.find(|c| !is_key_character(c)).unwrap_or(rest.len());
                if end == at {
                    return None;
                }
                if !path.is_dynamic {
                    path.keys.push((self.text[at..end].to_string(), at..end));
                }
                at = end;
            }
            if is_bracketed {
                at += self.rest(at).starts_with(']').then_some(1)?;
            }
            match self.rest(at).chars().next()? {
                '.' => is_bracketed = false,
                '[' => is_bracketed = true,
                ':' if dots == 0 && !has_brackets => {
                    let name = name_start..at;
                    return Some((InterpolationKind::Resolver { name }, self.arguments(at + 1)));
                }
                _ => {
                    at = self.skip_blanks(at);
                    let end = self.rest(at).starts_with('}').then_some(at + 1);
                    return Some((InterpolationKind::Key(path), end));
                }
            }
            has_brackets |= is_bracketed;
            at += 1;
        }
    }

    /// Read the arguments of a resolver from `at`, and return the end of the `}` after them.
    fn arguments(&mut self, mut at: usize) -> Option<usize> {
        let mut depth = 1;
        loop {
            if self.rest(at).starts_with("${") {
                at = self.interpolation(at);
                continue;
            }
            let character = self.rest(at).chars().next()?;
            at += character.len_utf8();
            match character {
                '{' => depth += 1,
                '}' => depth -= 1,
                '\'' | '"' => at = self.text(at, Some(character)),
                '\\' if self.rest(at).starts_with(['\\', '\'', '"', '{', '}']) => at += 1,
                _ => {}
            }
            if depth == 0 {
                return Some(at);
            }
        }
    }
}

/// The interpolations in the values of `tree`, which is written in `lines`.
pub(super) fn config_interpolations(tree: &ConfigNode, lines: &[&str]) -> Vec<ConfigInterpolation> {
    let mut found: Vec<ConfigInterpolation> = Vec::new();
    collect(tree, lines, &mut Vec::new(), &mut found);
    found.sort_by_key(|found| found.scalar.start);
    // The uses of an alias have the range of its anchor.
    let mut previous: Option<(Range, Vec<String>)> = None;
    found.retain(|found| match &previous {
        Some((scalar, path)) if *scalar == found.scalar => *path == found.path,
        _ => {
            previous = Some((found.scalar, found.path.clone()));
            true
        }
    });
    found
}

fn collect(
    node: &ConfigNode,
    lines: &[&str],
    path: &mut Vec<String>,
    found: &mut Vec<ConfigInterpolation>,
) {
    match &node.kind {
        NodeKind::Scalar(scalar) if scalar.text.contains("${") => {
            let located = locate(&scalar.text, node.range, lines);
            found.extend(
                located
                    .into_iter()
                    .map(|interpolation| ConfigInterpolation {
                        path: path.clone(),
                        scalar: node.range,
                        interpolation,
                    }),
            );
        }
        NodeKind::Mapping(_) => {
            for entry in node.entries_written_here() {
                let Some(key) = entry.key_text() else {
                    continue;
                };
                path.push(key.to_string());
                collect(&entry.value, lines, path, found);
                path.pop();
            }
        }
        NodeKind::Sequence(_) => {
            let items = node.items().unwrap_or_default().iter().enumerate();
            for (index, item) in items.filter(|(_, item)| node.encloses(item)) {
                path.push(index.to_string());
                collect(item, lines, path, found);
                path.pop();
            }
        }
        NodeKind::Scalar(_) | NodeKind::Other => {}
    }
}

/// The interpolations of `text`, the scalar that is written at `scalar`.
fn locate(text: &str, scalar: Range, lines: &[&str]) -> Vec<Interpolation<Range>> {
    let mut located = Vec::new();
    // The outermost interpolation, and the line and column that its text starts at.
    let mut outer: (Span<usize>, Option<(u32, usize)>) = (0..0, None);
    for interpolation in interpolations(text) {
        if interpolation.span.start >= outer.0.end {
            let span = interpolation.span.clone();
            let place = place_of(text, &span, scalar, lines);
            outer = (span, place);
        }
        let Some((line, column)) = outer.1 else {
            located.push(Interpolation {
                span: scalar,
                kind: InterpolationKind::Invalid,
            });
            continue;
        };
        let written = lines[line as usize];
        let position = |offset: usize| {
            let end = column + offset - outer.0.start;
            Position::new(line, utf16_len(&written[..end]))
        };
        located.push(in_file(interpolation, |span| {
            Range::new(position(span.start), position(span.end))
        }));
    }
    located
}

fn in_file(
    interpolation: Interpolation,
    range: impl Fn(Span<usize>) -> Range,
) -> Interpolation<Range> {
    let kind = match interpolation.kind {
        InterpolationKind::Key(path) => InterpolationKind::Key(InterpolationPath {
            dots: path.dots,
            keys: path
                .keys
                .into_iter()
                .map(|(key, span)| (key, range(span)))
                .collect(),
            is_dynamic: path.is_dynamic,
        }),
        InterpolationKind::Resolver { name } => InterpolationKind::Resolver { name: range(name) },
        InterpolationKind::Invalid => InterpolationKind::Invalid,
    };
    Interpolation {
        span: range(interpolation.span),
        kind,
    }
}

/// The line and the byte column where `text[span]` is written. The quotes, escapes and line
/// breaks of YAML move it, so this looks for the text itself.
fn place_of(text: &str, span: &Span<usize>, scalar: Range, lines: &[&str]) -> Option<(u32, usize)> {
    let wanted = &text[span.clone()];
    let before = text
        .match_indices(wanted)
        .take_while(|(at, _)| *at < span.start)
        .count();
    (scalar.start.line..=scalar.end.line)
        .flat_map(|number| {
            let line = lines.get(number as usize).copied().unwrap_or_default();
            let first = match number == scalar.start.line {
                true => {
                    super::position::utf16_col_to_byte_offset(line, scalar.start.character as usize)
                }
                false => 0,
            };
            let matches = line[first..].match_indices(wanted);
            matches.map(move |(at, _)| (number, first + at))
        })
        .nth(before)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse;

    /// Each interpolation as its text, with `key` after the dots and keys, or `call`.
    fn read(text: &str) -> Vec<String> {
        interpolations(text)
            .into_iter()
            .map(|found| {
                let written = &text[found.span];
                match found.kind {
                    InterpolationKind::Key(path) => {
                        let dynamic = if path.is_dynamic { " + ?" } else { "" };
                        let keys = path.key_names().join(" ");
                        format!("{written} key {}{keys}{dynamic}", ".".repeat(path.dots))
                    }
                    InterpolationKind::Resolver { name } => {
                        format!("{written} call {}", &text[name])
                    }
                    InterpolationKind::Invalid => format!("{written} invalid"),
                }
            })
            .collect()
    }

    #[test]
    fn tells_a_single_interpolation_from_other_text() {
        for text in ["${a}", "${oc.env:A,${b}}", "${r:'}'}"] {
            assert!(is_interpolation(text), "{text}");
        }
        for text in ["${a}${b}", "x${a}", "${a", "${a${b}", "${a b}", "$a"] {
            assert!(!is_interpolation(text), "{text}");
        }
    }

    /// Each row was checked against OmegaConf 2.3.
    #[test]
    fn reads_the_forms_of_omegaconf() {
        for (text, expected) in [
            ("a", &[][..]),
            ("$a {b}", &[]),
            ("${a}", &["${a} key a"]),
            ("${ a.b }", &["${ a.b } key a b"]),
            ("${a[0].b}", &["${a[0].b} key a 0 b"]),
            ("${[a][b]}", &["${[a][b]} key a b"]),
            ("${.x}", &["${.x} key .x"]),
            ("${..x.y}", &["${..x.y} key ..x y"]),
            ("${k-1}/${a/b}", &["${k-1} key k-1", "${a/b} key a/b"]),
            ("${é}", &["${é} key é"]),
            (r"\${a}", &[]),
            (r"\\${a}", &["${a} key a"]),
            ("$${a}", &["${a} key a"]),
            ("${a.${b}}", &["${a.${b}} key a + ?", "${b} key b"]),
            ("${${b}.a}", &["${${b}.a} key  + ?", "${b} key b"]),
            ("${oc.env:X}", &["${oc.env:X} call oc.env"]),
            (
                "${r:{q: ${a}}, [${b}]}",
                &["${r:{q: ${a}}, [${b}]} call r", "${a} key a", "${b} key b"],
            ),
            ("${r:'}'}${a}", &["${r:'}'} call r", "${a} key a"]),
            (
                r#"${r:"a\"${b}}"}"#,
                &[r#"${r:"a\"${b}}"} call r"#, "${b} key b"],
            ),
            (r"${r:'\${a}'}", &[r"${r:'\${a}'} call r"]),
            (r"${r:\${a}}", &[r"${r:\${a}} call r", "${a} key a"]),
        ] {
            assert_eq!(read(text), expected, "{text}");
        }
    }

    #[test]
    fn a_form_that_omegaconf_rejects_is_invalid() {
        for text in [
            "${}", "${.}", "${a.}", "${a..b}", "${a[}", "${a[0]b}", "${a", "${a .b}", "${a b}",
            "${.a:b}", "${a.${b}", "${r:", "${r:'}",
        ] {
            let found = interpolations(text);
            assert_eq!(found[0].kind, InterpolationKind::Invalid, "{text}");
            assert_eq!(found[0].span, 0..text.len(), "{text}");
        }
        assert_eq!(read("${a b${c}}-${d}")[0], "${a b${c}} invalid");
        assert_eq!(read("${a b${c}}-${d}")[1..], ["${c} key c", "${d} key d"]);
    }

    #[test]
    fn deep_nesting_is_invalid() {
        let nested = |levels: usize| format!("{}a{}", "${".repeat(levels), "}".repeat(levels));
        assert!(is_interpolation(&nested(64)));
        assert!(!is_interpolation(&nested(65)));
        for text in [nested(20_000), "${".repeat(20_000), "${r:".repeat(20_000)] {
            assert_eq!(interpolations(&text)[0].kind, InterpolationKind::Invalid);
        }
    }

    /// The line, start and end of each key, and the path of its scalar.
    fn located(yaml: &str) -> Vec<(String, u32, u32, u32)> {
        let parsed = parse(yaml).unwrap();
        let mut keys = Vec::new();
        for found in &parsed.interpolations {
            for (key, range) in found
                .interpolation
                .key_path()
                .iter()
                .flat_map(|it| &it.keys)
            {
                assert_eq!(range.start.line, range.end.line);
                let line = yaml.lines().nth(range.start.line as usize).unwrap();
                let units: Vec<u16> = line.encode_utf16().collect();
                let span = range.start.character as usize..range.end.character as usize;
                assert_eq!(&String::from_utf16(&units[span]).unwrap(), key);
                keys.push((
                    found.path.join("."),
                    range.start.line,
                    range.start.character,
                    range.end.character,
                ));
            }
        }
        keys
    }

    fn at(path: &str, line: u32, start: u32, end: u32) -> (String, u32, u32, u32) {
        (path.to_string(), line, start, end)
    }

    #[test]
    fn each_key_has_its_position_in_the_file() {
        let yaml = "a: ${x.y}\nl:\n  - 'it''s ${x}'\n  - {k: \"\\t😀${x}\"}\nt: |\n  one\n  two ${x}\nf: one\n  \\${x} ${x}\n";
        assert_eq!(
            located(yaml),
            [
                at("a", 0, 5, 6),
                at("a", 0, 7, 8),
                at("l.0", 2, 13, 14),
                at("l.1.k", 3, 15, 16),
                at("t", 6, 8, 9),
                at("f", 8, 10, 11),
            ]
        );
    }

    #[test]
    fn an_interpolation_that_is_not_written_on_one_line_has_no_keys() {
        let yaml = "a: \"${oc.env:X,\n  ${b}}\"\n";
        assert!(located(yaml).is_empty());
        assert_eq!(parse(yaml).unwrap().interpolations.len(), 2);
    }

    #[test]
    fn a_defaults_list_and_the_use_of_an_alias_give_none() {
        let yaml = "defaults:\n  - db: ${x}\na: &a ${y}\nb: *a\nc: &c {d: ${z}}\ne: *c\n";
        let yaml = yaml.replace("${z}", "'${z}'");
        assert_eq!(located(&yaml), [at("a", 2, 8, 9), at("c.d", 4, 13, 14)]);
    }
}
