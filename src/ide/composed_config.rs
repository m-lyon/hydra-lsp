//! The composed config of a launch as YAML text, with what supplies each value.

use std::collections::HashMap;

use crate::compose::{Cause, ComposeErrorKind, Composition, NotComposed, UnknownKind, compose};
use crate::config::{ComposedKind, ComposedNode, Context, OpenSet, Source, same_path};
use crate::database::HydraDatabase;
use crate::ide::launches::{OpenLaunches, launch_label, shown_path};
use crate::ide::occurrences::declared_contexts;
use crate::python::environment::PythonConfig;
use crate::yaml::document::Document;
use crate::yaml::{ConfigNode, ConfigScalar, HYDRA_KEY, NodeKind, Scalar, parse};

/// A launch that loads a config, with a label that no other launch of the config has.
pub(crate) struct LabelledLaunch {
    pub(crate) label: String,
    context: Context,
}

/// The launches of the contexts of `doc`, or if it has none, every launch of the workspace that
/// loads it.
pub(crate) fn launches_of(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
) -> Vec<LabelledLaunch> {
    let Some(path) = doc.path(db) else {
        return Vec::new();
    };
    let own = OpenLaunches::new(db, python, open).own_contexts(db, python, doc);
    let is_own = own.is_some();
    let mut contexts = own.unwrap_or_else(|| declared_contexts(db, python, open));
    contexts.retain(|context| {
        let composition = compose(db, python, context);
        let mut errors = composition.errors.iter();
        composition.loads(path)
            || is_own && composition.configs.is_empty()
            || errors.any(|error| match &error.kind {
                ComposeErrorKind::ConfigNotParsed { path: failed, .. } => same_path(failed, path),
                _ => false,
            })
    });

    let mut counts: HashMap<String, usize> = HashMap::new();
    for context in &contexts {
        *counts.entry(launch_label(context)).or_default() += 1;
    }
    let mut used: HashMap<String, usize> = HashMap::new();
    let launches = contexts.into_iter().map(|context| {
        let mut label = launch_label(&context);
        if counts[&label] > 1 {
            let entry = shown_path(db, python, &context.entry.path);
            label = format!("{label} ({entry})");
        }
        let count = used.entry(label.clone()).or_default();
        *count += 1;
        if *count > 1 {
            label = format!("{label} #{count}");
        }
        LabelledLaunch { label, context }
    });
    launches.collect()
}

/// The composed config of `launch`. Like `--cfg job` of Hydra, it leaves out the config of Hydra.
pub(crate) fn composed_config(
    db: &HydraDatabase,
    python: PythonConfig,
    launch: &LabelledLaunch,
) -> String {
    let composition = compose(db, python, &launch.context);
    let label = launch.label.replace('\n', " ");
    let mut text = format!("# The composed config of `{label}`\n");
    let writer = Writer {
        db,
        python,
        context: &launch.context,
        composition: &composition,
    };
    for problem in writer.problems() {
        text.push_str(&format!("# {}\n", problem.replace('\n', " ")));
    }
    text.push('\n');
    let mut lines = Vec::new();
    for entry in composition.root.entries() {
        if entry.key != HYDRA_KEY {
            writer.entry(&entry.key, &entry.value, 0, None, &mut lines);
        }
    }
    if lines.is_empty() && !composition.configs.is_empty() {
        text.push_str("{}\n");
    }
    text + &aligned(&lines)
}

struct Line {
    indent: usize,
    text: String,
    comment: Option<String>,
}

/// The lines, with the comments of neighbours at the same indent in one column.
fn aligned(lines: &[Line]) -> String {
    let mut text = String::new();
    let runs = lines.chunk_by(|one, other| {
        one.indent == other.indent && one.comment.is_some() && other.comment.is_some()
    });
    for run in runs {
        let width = |line: &Line| line.text.chars().count();
        let widest = run.iter().map(width).max().unwrap_or_default();
        for line in run {
            text.push_str(&" ".repeat(line.indent));
            text.push_str(&line.text);
            if let Some(comment) = &line.comment {
                text.push_str(&" ".repeat(widest - width(line) + 2));
                text.push_str("# ");
                text.push_str(comment);
            }
            text.push('\n');
        }
    }
    text
}

struct Writer<'a> {
    db: &'a HydraDatabase,
    python: PythonConfig,
    context: &'a Context,
    composition: &'a Composition,
}

impl Writer<'_> {
    /// What Hydra rejects, and what hydrust does not know.
    fn problems(&self) -> Vec<String> {
        let overrides = &self.context.overrides;
        let mut problems = Vec::new();
        match &self.composition.not_composed {
            Some(NotComposed::SweepFunction { index, function }) => problems.push(format!(
                "hydrust does not compose it: the override '{}' calls '{function}'",
                overrides[*index]
            )),
            Some(NotComposed::NoPrimary) => {
                problems.push("hydrust does not know the primary config".to_string());
            }
            Some(NotComposed::PrimaryNotFound) => {
                problems.push("hydrust does not find the primary config".to_string());
            }
            None => {}
        }
        if self.composition.can_change {
            problems.push(
                "hydrust still searches the installed packages, which can change this config"
                    .to_string(),
            );
        }
        for error in &self.composition.errors {
            let place = match &error.kind {
                // The message names the file.
                ComposeErrorKind::ConfigNotParsed { .. } => String::new(),
                _ => self.place(&error.cause),
            };
            problems.push(error.message(overrides) + &place);
        }
        for unknown in &self.composition.unknown {
            let message = match (&unknown.kind, &unknown.cause) {
                // The errors give the reason.
                (UnknownKind::DefaultNotFound, Cause::Override(_)) => None,
                (UnknownKind::DefaultNotFound, _) => Some(
                    "hydrust does not find the config that a defaults-list entry selects"
                        .to_string(),
                ),
                (UnknownKind::Reported, Cause::Primary) => {
                    Some("hydrust could not parse the primary config".to_string())
                }
                _ => unknown.message(overrides),
            };
            if let Some(message) = message {
                problems.push(message + &self.place(&unknown.cause));
            }
        }
        problems
    }

    fn place(&self, cause: &Cause) -> String {
        match cause {
            Cause::Entry { path, range } => {
                let path = shown_path(self.db, self.python, path);
                format!(" ({path}:{})", range.start.line + 1)
            }
            Cause::Primary | Cause::Override(_) => String::new(),
        }
    }

    /// The file or the override that `source` names.
    fn origin(&self, source: Source) -> String {
        match source {
            Source::Override(index) => {
                let item = self.context.overrides.get(index);
                item.map_or_else(String::new, |item| format!("override {item}"))
            }
            _ => match self.composition.location(source) {
                Some((path, _)) => shown_path(self.db, self.python, path),
                None => String::new(),
            },
        }
    }

    /// Write `value` after `key`. `list` is the origin of the list that it is in.
    fn entry(
        &self,
        key: &str,
        value: &ComposedNode,
        indent: usize,
        list: Option<&str>,
        lines: &mut Vec<Line>,
    ) {
        self.value(format!("{}:", key_text(key)), value, indent, list, lines);
    }

    fn value(
        &self,
        start: String,
        value: &ComposedNode,
        indent: usize,
        list: Option<&str>,
        lines: &mut Vec<Line>,
    ) {
        let origin = self.origin(value.source);
        let comment = (list != Some(origin.as_str()) && !origin.is_empty()).then(|| origin.clone());
        let mut push = |text: String, comment: Option<String>| {
            lines.push(Line {
                indent,
                text,
                comment: comment.map(|comment| comment.replace('\n', " ")),
            });
        };
        match &value.kind {
            ComposedKind::Scalar(scalar) => {
                push(format!("{start} {}", scalar_text(scalar)), comment);
            }
            ComposedKind::Other => {
                let unread = "hydrust cannot read the value";
                push(
                    start,
                    Some(match comment {
                        Some(comment) => format!("{comment}, {unread}"),
                        None => unread.to_string(),
                    }),
                );
            }
            ComposedKind::Mapping(mapping) if mapping.entries.is_empty() => {
                push(format!("{start} {{}}"), comment);
            }
            ComposedKind::Sequence(items) if items.is_empty() => {
                push(format!("{start} []"), comment);
            }
            ComposedKind::Mapping(mapping) => {
                push(start, None);
                for entry in &mapping.entries {
                    self.entry(&entry.key, &entry.value, indent + 2, list, lines);
                }
            }
            ComposedKind::Sequence(items) => {
                push(start, comment);
                for item in items {
                    self.item(item, indent + 2, &origin, lines);
                }
            }
        }
    }

    fn item(&self, item: &ComposedNode, indent: usize, list: &str, lines: &mut Vec<Line>) {
        let entries = item.entries();
        if entries.is_empty() {
            self.value("-".to_string(), item, indent, Some(list), lines);
            return;
        }
        let first = lines.len();
        for entry in entries {
            self.entry(&entry.key, &entry.value, indent + 2, Some(list), lines);
        }
        // The first key is on the line of the `-`.
        let line = &mut lines[first];
        line.indent = indent;
        line.text = format!("- {}", line.text);
    }
}

fn key_text(key: &str) -> String {
    let plain = Scalar::plain(key);
    match is_read_as(&format!("{key}: 1"), |node| {
        let NodeKind::Mapping(entries) = &node.kind else {
            return false;
        };
        matches!(entries.as_slice(), [entry] if entry.key.scalar() == Some(&plain))
    }) {
        true => key.to_string(),
        false => quoted(key),
    }
}

/// `scalar` as YAML reads it after `key: `, with quotes if it needs them.
fn scalar_text(scalar: &Scalar) -> String {
    let value = scalar.config_value();
    if value == ConfigScalar::Null {
        return "null".to_string();
    }
    let plain = Scalar::plain(&scalar.text);
    let is_plain = plain.config_value() == value
        && is_read_as(&format!("k: {}", scalar.text), |node| {
            let NodeKind::Mapping(entries) = &node.kind else {
                return false;
            };
            matches!(entries.as_slice(), [entry] if entry.value.scalar() == Some(&plain))
        });
    match is_plain {
        true => scalar.text.clone(),
        false => quoted(&scalar.text),
    }
}

fn is_read_as(text: &str, is_same: impl Fn(&ConfigNode) -> bool) -> bool {
    let parsed = parse(text);
    !text.contains(needs_escape) && parsed.is_ok_and(|it| it.tree.as_ref().is_some_and(is_same))
}

/// Whether YAML readers reject `c`, or read it as a line break, outside an escape.
fn needs_escape(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}')
}

/// `text` in double quotes. The escapes of JSON are also escapes of YAML.
fn quoted(text: &str) -> String {
    let mut quoted = String::new();
    for c in serde_json::Value::from(text).to_string().chars() {
        match needs_escape(c) {
            true => quoted.push_str(&format!("\\u{:04x}", u32::from(c))),
            false => quoted.push(c),
        }
    }
    quoted
}

#[cfg(test)]
mod tests {
    use salsa::Setter;

    use super::*;
    use crate::compose::test_support::{Fixture, context};
    use crate::python::test_support::{test_db, write_file, write_venv};

    #[test]
    fn the_header_tells_once_that_the_packages_are_still_searched() {
        let fixture = Fixture::with_files(&[
            (
                "app.py",
                "import hydra\nimport lib\n\n@hydra.main(config_path='conf', config_name='config', version_base=None)\ndef main(cfg): ...\n",
            ),
            ("conf/config.yaml", "a: 1\n"),
            ("conf/stored.yaml", "defaults:\n  - one\n  - two\n"),
        ]);
        let site_packages = write_venv(&fixture.root.join(".venv"), "3.12");
        write_file(&site_packages.join("lib.py"), "");
        let mut db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some(fixture.path(".venv")));
        for (is_searching, count) in [(true, 1), (false, 0)] {
            python.set_is_searching_packages(&mut db).to(is_searching);
            for primary in ["config", "stored"] {
                let launch = LabelledLaunch {
                    label: primary.to_string(),
                    context: context(&fixture, primary, &[]),
                };
                let text = composed_config(&db, python, &launch);
                let found = text
                    .matches("still searches the installed packages")
                    .count();
                assert_eq!(found, count, "{text}");
            }
        }
    }
}
