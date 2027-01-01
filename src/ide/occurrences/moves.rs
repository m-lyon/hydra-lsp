//! The changes of the configs and the overrides that keep each launch the same when files move.

mod groups;
mod modules;
mod selections;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Range as Span;

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Position, Range};

use self::groups::change_selections;
use self::modules::Modules;
use self::selections::{Selections, Text};
use super::mentions::Name;
use super::scopes::{declared_launches, visit_scopes};
use super::written::Site;
use crate::config::{OpenSet, path_key, slashed};
use crate::database::HydraDatabase;
use crate::ide::launches::config_files;
use crate::python::environment::PythonConfig;
use crate::yaml::is_yaml_path;

/// The old and the new path of each file and directory that moves.
#[derive(Debug, Clone, Default)]
pub(crate) struct Moves(Vec<(SystemPathBuf, SystemPathBuf)>);

impl Moves {
    pub(crate) fn new(moves: impl IntoIterator<Item = (SystemPathBuf, SystemPathBuf)>) -> Self {
        Self(moves.into_iter().collect())
    }

    /// The path of `path` after the moves. `None` if it does not move.
    fn moved(&self, path: &SystemPath) -> Option<SystemPathBuf> {
        path.ancestors().find_map(|above| {
            let key = path_key(above);
            let (_, new) = self.0.iter().find(|(old, _)| path_key(old) == key)?;
            let rest = path.strip_prefix(above).ok()?;
            Some(match rest.as_str() {
                "" => new.clone(),
                _ => new.join(rest),
            })
        })
    }

    fn place(&self, path: &SystemPath) -> SystemPathBuf {
        self.moved(path).unwrap_or_else(|| path.to_path_buf())
    }

    /// Whether `directory` loses or changes a file.
    fn touches(&self, directory: &SystemPath) -> bool {
        self.moved(directory).is_some() || self.0.iter().any(|(old, _)| old.starts_with(directory))
    }
}

/// A text at one place, and its text after the moves. They are equal if a launch keeps the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewText {
    pub(crate) range: Range,
    pub(crate) old: String,
    pub(crate) new: String,
}

/// What a text is a part of. It sets which characters the text can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Syntax {
    /// An entry of a defaults list, or its option.
    Entry,
    Override,
    /// A config directory, the name of a primary config, or a module.
    Path,
}

impl Syntax {
    /// Whether a text in place of `old` can be `new`. `new` can have each character of `old`.
    fn can_write(self, old: &str, new: &str, is_in_yaml: bool) -> bool {
        let special = match self {
            Self::Entry => "'\"\\[]{},:#$*?&!|>%@`",
            Self::Override => "'\"\\[]{},()=$*?",
            Self::Path if is_in_yaml => "'\"\\[]{},*?",
            Self::Path => "'\"\\[]*?",
        };
        // In YAML, an override and a path can be in a `run` directive, which a space splits.
        let has_space = self == Self::Entry || !is_in_yaml;
        let is_special = |character: char| {
            special.contains(character)
                || character.is_control()
                || !has_space && character.is_whitespace()
        };
        // The package comes from names that the configs already have.
        let path = match new.rsplit_once('@') {
            Some((path, package)) if !package.contains('/') => path,
            _ => new,
        };
        new.trim() == new
            && !new.starts_with("- ")
            && !path.contains(|character| is_special(character) && !old.contains(character))
    }
}

#[derive(Debug, Default)]
pub(crate) struct MoveChanges {
    workspace: SystemPathBuf,
    pub(crate) texts: BTreeMap<SystemPathBuf, Vec<NewText>>,
    /// The new names, with what each one names.
    pub(crate) names: Vec<(String, HashSet<Name>)>,
    /// The entries whose config name hydrust does not know before Hydra runs.
    pub(crate) dependents: BTreeSet<String>,
    /// The references that cannot follow, because their new override key has a `.`.
    pub(crate) references: BTreeSet<String>,
    /// The names of the primary configs whose package changes.
    pub(crate) packages: BTreeSet<String>,
    /// The patterns of `config-dir` that do not match a config directory at its new path.
    pub(crate) patterns: BTreeSet<String>,
    /// Whether the workspace has too many launches to visit.
    pub(crate) has_more_launches: bool,
}

impl MoveChanges {
    /// Give the text `old` at `site` the text `new`.
    fn change(
        &mut self,
        site: &Site,
        old: &str,
        new: String,
        syntax: Syntax,
    ) -> Result<(), String> {
        let (path, line, start, end) = match site {
            Site::Text {
                path,
                line,
                start,
                end,
            } => (path, *line, *start, *end),
            Site::Escaped { reason, .. } | Site::Blocked(reason) if old != new => {
                return Err(reason.clone());
            }
            _ => return Ok(()),
        };
        let is_in_yaml = is_yaml_path(path.as_std_path());
        if old != new && !syntax.can_write(old, &new, is_in_yaml) {
            let shown = slashed(path.strip_prefix(&self.workspace).unwrap_or(path));
            return Err(format!(
                "hydrust cannot write `{new}` in place of `{old}` at {shown}:{}",
                line + 1
            ));
        }
        self.add(path, line, start..end, old, new);
        Ok(())
    }

    /// Note that a launch needs `text` as it is.
    fn keep(&mut self, text: &Text) {
        if let Site::Text {
            path,
            line,
            start,
            end,
        } = &text.site
        {
            self.add(path, *line, *start..*end, &text.text, text.text.clone());
        }
    }

    fn add(&mut self, path: &SystemPath, line: u32, columns: Span<u32>, old: &str, new: String) {
        let text = NewText {
            range: Range::new(
                Position::new(line, columns.start),
                Position::new(line, columns.end),
            ),
            old: old.to_string(),
            new,
        };
        let texts = self.texts.entry(path.to_path_buf()).or_default();
        if !texts.contains(&text) {
            texts.push(text);
        }
    }
}

/// What the configs and the overrides have to change when `moves` is done. The error says why
/// they cannot follow.
pub(crate) fn move_changes(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    moves: &Moves,
) -> Result<MoveChanges, String> {
    let mut changes = MoveChanges {
        workspace: python.workspace_root(db).clone(),
        ..MoveChanges::default()
    };
    let files = config_files(db, python, open);
    let launches = declared_launches(db, python, open, &files);

    let mut modules = Modules::new(db, python, moves, &files);
    for (path, document) in &files {
        modules.config(path, *document, &mut changes)?;
    }
    for (_, texts) in &launches {
        for text in texts {
            modules.launch_text(text, &mut changes)?;
        }
    }

    if files.iter().any(|(path, _)| moves.moved(path).is_some()) {
        let mut selections = Selections::new(db, python, moves);
        let mut waits = false;
        // A file with none of these texts selects nothing.
        let wanted = ["defaults", "runtime.choices", "sweeper"];
        let visited = visit_scopes(db, python, open, None, &wanted, &mut |scope| {
            waits |= scope.composition.waits_for_packages();
            selections.add_scope(scope);
        });
        if waits && python.is_searching_packages(db) {
            return Err(
                "hydrust still searches the installed packages. Try again soon".to_string(),
            );
        }
        changes.has_more_launches = visited.is_break();
        change_selections(selections, &mut changes)?;
    }
    Ok(changes)
}
