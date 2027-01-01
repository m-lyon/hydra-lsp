//! Finds every place that has a name, in the configs, the launches and the Python code.

mod graph;
mod mentions;
pub(crate) mod python;
mod scopes;
mod uses;
pub(crate) mod written;

use std::collections::{BTreeSet, HashSet};

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Position, Range};

use self::graph::{Connected, connected};
use self::mentions::{EVERY_APP, Mentions};
use self::python::{PythonPlaces, link};
use self::scopes::{Scope, config_files, declared_launches, document_scope, loads, visit_scopes};
use self::uses::{Changed, uses};
use self::written::{Site, text_in};
use crate::config::{ConfigDocument, Context, EditorOpen, OpenSet};
use crate::database::HydraDatabase;
use crate::ide::launches::OpenLaunches;
use crate::python::environment::PythonConfig;
use crate::python::names::Symbol;
use crate::yaml::contains;
use crate::yaml::document::{Document, is_hydra_file, parsed_yaml};

pub(crate) use self::mentions::Name;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Goal<'a> {
    /// Find what keeps the name from getting a new one. This does not search the Python code.
    PrepareRename,
    /// Find each place that gets this name, and stop at one that cannot get it.
    Rename(&'a str),
    References,
    /// Find the places outside the Python code.
    ConfigReferences,
}

impl Goal<'_> {
    fn is_rename(self) -> bool {
        matches!(self, Self::PrepareRename | Self::Rename(_))
    }
}

/// The name at the cursor in a config.
pub(crate) struct ConfigName {
    pub(crate) text: String,
    pub(crate) range: Range,
    /// Whether it is a part of a `_target_`.
    pub(crate) is_target: bool,
    /// Whether the file has something of Hydra. A launch can also load a file that has nothing.
    pub(crate) is_hydra: bool,
    site: Site,
}

/// The name at the cursor in Python code.
pub(crate) struct PythonName {
    pub(crate) text: String,
    /// The statements that define it.
    pub(crate) symbols: Vec<Symbol>,
    /// Whether it is a parameter or a field, which a config gives as a key.
    pub(crate) is_argument: bool,
}

/// Every place of a name.
#[derive(Debug, Default)]
pub(crate) struct Occurrences {
    pub(crate) names: HashSet<Name>,
    pub(crate) sites: BTreeSet<Place>,
    /// The places that can have the name.
    pub(crate) uncertain: BTreeSet<Place>,
    /// Those of `sites` that define the name in Python code.
    pub(crate) definitions: BTreeSet<Place>,
    /// The texts that have the name between quotes or escapes.
    pub(crate) escaped: Vec<(SystemPathBuf, Range)>,
    /// Why the name cannot change.
    pub(crate) blocked: BTreeSet<String>,
    pub(crate) calls: BTreeSet<String>,
    pub(crate) dependents: BTreeSet<String>,
    /// The `_target_` values whose calls take the name with their `**kwargs`.
    pub(crate) variadic: BTreeSet<String>,
    pub(crate) notebooks: BTreeSet<String>,
    /// The places of the Python names.
    pub(crate) symbols: HashSet<Symbol>,
    /// The config directories of the launches.
    pub(crate) roots: BTreeSet<SystemPathBuf>,
    /// Whether the workspace has too many launches to visit.
    pub(crate) has_more_launches: bool,
    /// Whether the search of the installed packages can add launches or places.
    pub(crate) waits_for_packages: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Place {
    Text(SystemPathBuf, (u32, u32, u32)),
    File(SystemPathBuf),
    Directory(SystemPathBuf),
}

impl Place {
    fn of(site: &Site) -> Option<Self> {
        match site {
            Site::Text {
                path,
                line,
                start,
                end,
            } => Some(Self::Text(path.clone(), (*line, *start, *end))),
            Site::File(path) => Some(Self::File(path.clone())),
            Site::Directory(path) => Some(Self::Directory(path.clone())),
            _ => None,
        }
    }

    pub(crate) fn path(&self) -> &SystemPath {
        let (Self::Text(path, _) | Self::File(path) | Self::Directory(path)) = self;
        path
    }
}

/// The name at `position` of the config `doc`.
pub(crate) fn config_name_at(
    db: &HydraDatabase,
    python: PythonConfig,
    doc: Document,
    position: Position,
) -> Option<ConfigName> {
    let parsed = parsed_yaml(db, doc);
    let (path, content) = (doc.path(db)?, parsed.result().ok()?);
    let is_hydra = is_hydra_file(db, doc)
        || content.defaults.is_some()
        || content.package.is_some()
        || !content.context_directives.runs.is_empty();
    let own = ConfigDocument::Open(doc);
    let document = document_scope(db, python, path, own, EVERY_APP - 1)?;
    let mut in_document = Mentions::new(db, python, None, None);
    in_document.add_scope(&document);
    in_document.targets(path, own);
    let (site, range, is_target) = in_document.found.into_iter().find_map(|mention| {
        let range = text_range(&mention.site)?;
        contains(range, position).then_some((mention.site, range, mention.app == EVERY_APP))
    })?;
    Some(ConfigName {
        text: text_in(doc.text(db), range)?.to_string(),
        range,
        is_target,
        is_hydra,
        site,
    })
}

/// The places of `name`, a name of the config `doc`. `None` if the file is not one of Hydra.
pub(crate) fn occurrences(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    name: &ConfigName,
    goal: Goal<'_>,
) -> Option<Occurrences> {
    let mut search = Search::new(db, python, open, &name.text, goal);
    if name.is_target {
        search.targets();
    } else {
        let is_loaded = search.keys(doc.path(db));
        if search.waits_for_packages && goal.is_rename() {
            return Some(Occurrences {
                waits_for_packages: true,
                ..Occurrences::default()
            });
        }
        if !is_loaded && !name.is_hydra {
            return None;
        }
    }
    Some(search.finish(&name.site))
}

/// The places of `name`, a name of the Python code, in the configs and the project file.
pub(crate) fn config_occurrences(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    name: &PythonName,
) -> Occurrences {
    let Some(first) = name.symbols.first() else {
        return Occurrences::default();
    };
    let mut search = Search::new(db, python, open, &name.text, Goal::ConfigReferences);
    search.targets();
    if name.is_argument {
        search.keys(None);
    }
    for symbol in &name.symbols {
        link(&mut search.mentions, *first, *symbol);
    }
    search.finish(&Site::Symbol(*first))
}

/// The places of `name` in its own document `doc`, as far as the configs that a launch loads
/// with it tell. `None` if the file is not one of Hydra.
pub(crate) fn document_occurrences(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    doc: Document,
    name: &ConfigName,
) -> Option<Vec<Range>> {
    let path = doc.path(db)?;
    let own = ConfigDocument::Open(doc);
    let document = document_scope(db, python, path, own, 0)?;
    let mut mentions = Mentions::new(db, python, Some(&name.text), None);
    mentions.only = Some(path);
    if name.is_target {
        mentions.targets(path, own);
        for text in &document.texts {
            mentions.override_targets(text);
        }
    } else {
        let launches = OpenLaunches::new(db, python, open).compositions(db, python, doc);
        if launches.is_empty() {
            if !name.is_hydra {
                return None;
            }
            mentions.add_scope(&document);
        }
        for (context, composition) in launches {
            mentions.add_scope(&Scope {
                app: 0,
                search_path: context.resolve(db, python, &EditorOpen::new(db)),
                context: Some(context),
                composition,
                texts: document.texts.clone(),
                fragments: Vec::new(),
            });
        }
    }
    let connected = connected(&mentions.found, &name.site);
    let here = connected.sites.iter().filter(|site| match site {
        Site::Text { path: own, .. } => own.as_path() == path,
        _ => false,
    });
    let mut ranges: Vec<Range> = here.filter_map(|site| text_range(site)).collect();
    ranges.sort_by_key(|range| range.start);
    ranges.dedup();
    Some(ranges)
}

/// Every launch that the config files, the project file and the Python files of the workspace
/// declare.
pub(crate) fn declared_contexts(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
) -> Vec<Context> {
    let files = config_files(db, python, open);
    let launches = declared_launches(db, python, open, &files).into_iter();
    launches.map(|(context, _)| context).collect()
}

struct Search<'a> {
    db: &'a HydraDatabase,
    python: PythonConfig,
    open: &'a OpenSet,
    name: &'a str,
    goal: Goal<'a>,
    files: Vec<(SystemPathBuf, ConfigDocument)>,
    mentions: Mentions<'a>,
    places: PythonPlaces<'a>,
    has_more_launches: bool,
    waits_for_packages: bool,
}

impl<'a> Search<'a> {
    fn new(
        db: &'a HydraDatabase,
        python: PythonConfig,
        open: &'a OpenSet,
        name: &'a str,
        goal: Goal<'a>,
    ) -> Self {
        let new_name = match goal {
            Goal::Rename(new_name) => Some(new_name),
            _ => None,
        };
        Self {
            db,
            python,
            open,
            name,
            goal,
            files: config_files(db, python, open),
            mentions: Mentions::new(db, python, Some(name), new_name),
            places: PythonPlaces::new(db, python, name),
            has_more_launches: false,
            waits_for_packages: false,
        }
    }

    /// Read the dotted paths of Python code in the configs and the overrides.
    fn targets(&mut self) {
        for (path, document) in &self.files {
            if document.text(self.db).contains(self.name) {
                self.mentions.targets(path, *document);
            }
        }
        for (_, texts) in declared_launches(self.db, self.python, self.open, &self.files) {
            for text in &texts {
                self.mentions.override_targets(text);
            }
        }
    }

    /// Read the keys, groups and options of each launch, and of the files that no launch loads.
    /// Returns whether a launch loads `config`, the file of the cursor.
    fn keys(&mut self, config: Option<&SystemPath>) -> bool {
        let (db, python) = (self.db, self.python);
        let mentions = &mut self.mentions;
        let mut loaded = HashSet::new();
        let mut is_loaded = false;
        let mut waits = false;
        let visited = visit_scopes(db, python, self.open, config, self.name, &mut |scope| {
            is_loaded |= config.is_some_and(|config| loads(scope, config));
            waits |= scope.composition.waits_for_packages();
            loaded.extend(scope.composition.configs.iter().map(|it| it.path.clone()));
            mentions.add_scope(scope);
        });
        self.has_more_launches = visited.is_break();
        self.waits_for_packages = waits && python.is_searching_packages(db);
        // Python code can join the keys of a file that no launch loads.
        let others = self.files.iter().filter(|(own, document)| {
            !loaded.contains(own)
                && document.text(db).contains(self.name)
                && (config != Some(own) || !is_loaded)
        });
        for (index, (path, document)) in others.enumerate() {
            let app = EVERY_APP - 1 - index;
            if let Some(scope) = document_scope(db, python, path, *document, app) {
                mentions.add_scope(&scope);
            }
        }
        is_loaded
    }

    /// The places of the name at `start`.
    fn finish(mut self, start: &Site) -> Occurrences {
        self.places.link_definitions(&mut self.mentions);
        while self.expand_python_names(start) {}
        let connected = connected(&self.mentions.found, start);
        let places = &self.places;
        let mut found = Occurrences {
            names: connected.names.iter().copied().cloned().collect(),
            has_more_launches: self.has_more_launches,
            waits_for_packages: self.waits_for_packages,
            notebooks: places.notebooks.clone(),
            ..Occurrences::default()
        };
        for site in &connected.sites {
            match site {
                Site::Blocked(reason) => {
                    found.blocked.insert(reason.clone());
                }
                Site::Escaped {
                    path,
                    start,
                    end,
                    reason,
                } => {
                    let range =
                        Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1));
                    found.escaped.push((path.clone(), range));
                    found.blocked.insert(reason.clone());
                }
                Site::Call(call) => {
                    found.calls.insert(call.clone());
                }
                Site::Dependent(place) => {
                    found.dependents.insert(place.clone());
                }
                Site::Variadic(target) => {
                    found.variadic.insert(target.clone());
                }
                _ => found.sites.extend(Place::of(site)),
            }
        }
        let uncertain = connected.uncertain_sites.iter();
        found.uncertain = uncertain.filter_map(|site| Place::of(site)).collect();
        let place = |symbol: &Symbol| Place::of(&places.site(symbol.file, symbol.range));
        let definitions = connected.names.iter().filter_map(|name| match name {
            Name::Python(symbol) if !places.is_kept_import(*symbol) => place(symbol),
            _ => None,
        });
        found.definitions = definitions.collect();

        let changed = changed_names(&self.mentions, &connected, places);
        let searches_uses = match self.goal {
            Goal::Rename(_) => found.blocked.is_empty() && !found.names.is_empty(),
            Goal::References => true,
            Goal::PrepareRename | Goal::ConfigReferences => false,
        };
        if searches_uses {
            let uses = uses(self.db, self.python, self.name, &changed);
            found.sites.extend(uses.certain.iter().filter_map(place));
            let uncertain = uses.uncertain.iter().filter_map(place);
            found.uncertain.extend(uncertain);
        }
        found.symbols = changed.places;
        found.uncertain = &found.uncertain - &found.sites;
        found.roots = self.mentions.roots;
        found
    }

    /// Add the places of the Python names that are the same as `start`. Returns whether there is a
    /// new name.
    fn expand_python_names(&mut self, start: &Site) -> bool {
        let connected = connected(&self.mentions.found, start);
        let names = connected.names.iter().chain(&connected.uncertain_names);
        let symbols: Vec<Symbol> = names
            .filter_map(|name| match name {
                Name::Python(symbol) => Some(*symbol),
                _ => None,
            })
            .collect();
        let mut is_new = false;
        for symbol in symbols {
            is_new |= self.places.expand(&mut self.mentions, symbol, self.goal);
        }
        is_new
    }
}

fn changed_names(
    mentions: &Mentions<'_>,
    connected: &Connected<'_>,
    python: &PythonPlaces<'_>,
) -> Changed {
    let mut changed = Changed::default();
    for name in &connected.names {
        match name {
            Name::Key(path) => drop(changed.keys.insert(path.clone())),
            Name::Group(path) => drop(changed.groups.insert(path.clone())),
            Name::Option(path) => drop(changed.options.insert(path.clone())),
            Name::Unresolved(path) => drop(changed.unresolved.insert(path.clone())),
            Name::Python(_) => {}
        }
    }
    let places = connected.sites.iter();
    changed.places = places
        .filter_map(|site| python.places.get(*site).copied())
        .collect();
    for mention in &mentions.found {
        if let Some(Name::Key(path)) = &mention.name
            && let [.., parent, _] = path.as_slice()
            && !changed.keys.contains(path)
        {
            changed.other_parents.insert(parent.clone());
        }
    }
    changed
}

fn text_range(site: &Site) -> Option<Range> {
    match site {
        Site::Text {
            line, start, end, ..
        } => Some(Range::new(
            Position::new(*line, *start),
            Position::new(*line, *end),
        )),
        _ => None,
    }
}
