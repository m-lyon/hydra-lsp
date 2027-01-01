//! The places that select a config, in each launch.

use std::collections::{BTreeSet, HashMap};
use std::ops::Range as Span;

use ruff_db::files::{FileError, system_path_to_file};
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::Range;

use super::{Moves, Syntax};
use crate::compose::{ComposedConfig, in_hydra_group, is_dynamic, override_key};
use crate::config::{
    ConfigDocument, EditorOpen, Override, config_name, has_wildcard, normalize, parent_group,
    relative_from, slashed, strip_extension,
};
use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::ide::occurrences::mentions::{SweptOverride, chosen_group, options, text_at};
use crate::ide::occurrences::scopes::{Scope, options_of};
use crate::ide::occurrences::written::{Site, Written, span_in};
use crate::python::environment::PythonConfig;
use crate::yaml::{
    DefaultKind, DefaultsEntry, DefaultsList, GLOBAL_PACKAGE, GROUP_PACKAGE, GroupDefault,
    InterpolationKind, RangedText, interpolations, is_yaml_path, normalize_config_path,
    resolve_config_path, utf16_len,
};

/// A text, and the place to change it at.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Text {
    pub(super) text: String,
    pub(super) site: Site,
}

/// The path of a config after the moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NewPath {
    Same,
    Moved(String),
    /// The file is in no config directory.
    Lost,
    /// There was no config before the moves.
    Missing,
}

/// Whether the header of a config gives its package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Header {
    None,
    Own,
    /// The package has the group in it.
    WithGroup,
}

#[derive(Debug, Clone)]
pub(super) struct Choice {
    pub(super) text: Text,
    /// The path before the moves, from the root of the search path.
    pub(super) config_path: String,
    pub(super) new: NewPath,
    pub(super) header: Header,
}

impl Choice {
    /// The path after the moves. `None` if there is no config.
    pub(super) fn new_path(&self) -> Option<&str> {
        match &self.new {
            NewPath::Same => Some(&self.config_path),
            NewPath::Moved(path) => Some(path),
            NewPath::Lost | NewPath::Missing => None,
        }
    }

    pub(super) fn moves(&self) -> bool {
        matches!(self.new, NewPath::Moved(_) | NewPath::Lost)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    /// `- group: option`
    Group,
    /// `- override group: option`
    OverrideEntry,
    /// `group=option`
    Override,
    /// `${group}`, which gives the option.
    Reference,
    /// `- config`
    Config,
    /// The name of a primary config.
    Name,
}

impl Form {
    pub(super) fn syntax(self) -> Syntax {
        match self {
            Self::Group | Self::OverrideEntry | Self::Reference | Self::Config => Syntax::Entry,
            Self::Override => Syntax::Override,
            Self::Name => Syntax::Path,
        }
    }
}

/// The override key of a group in one launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Key {
    pub(super) key: String,
    /// The package of the config that has the entry.
    pub(super) parent_package: String,
    pub(super) legacy: bool,
}

/// A text that selects configs.
#[derive(Debug)]
pub(super) struct Selection {
    pub(super) form: Form,
    /// The whole text and its place, for a message.
    pub(super) label: String,
    /// `group@package`, or the path of a config with its package.
    pub(super) key: Text,
    /// The group of the file that has the text, before and after the moves.
    pub(super) holder: (String, String),
    /// The path of the group from the root. Empty for a config.
    pub(super) group: String,
    /// The path of the group after the moves, in each config directory that has it.
    pub(super) new_groups: BTreeSet<String>,
    /// The headers of all configs of the group, if it moves and `choices` does not give them.
    pub(super) group_headers: Vec<Header>,
    pub(super) choices: Vec<Choice>,
    /// Whether it selects configs that hydrust cannot list.
    pub(super) is_open: bool,
    pub(super) keys: Vec<Key>,
    /// Whether two launches find different files.
    pub(super) is_unclear: bool,
}

impl Selection {
    pub(super) fn moves_group(&self) -> bool {
        self.new_groups.iter().any(|group| *group != self.group)
    }
}

pub(super) struct Selections<'a> {
    db: &'a HydraDatabase,
    python: PythonConfig,
    moves: &'a Moves,
    pub(super) found: Vec<Selection>,
    /// The index of each selection, by its key, its holder and its group. These differ if one config
    /// directory is in another one.
    index: HashMap<(Text, (String, String), String), usize>,
    /// The selection that each one is connected to: one launch gives them the same key.
    parents: Vec<usize>,
    pub(super) dependents: BTreeSet<String>,
    /// The names of the primary configs whose package changes.
    pub(super) packages: BTreeSet<String>,
}

impl<'a> Selections<'a> {
    pub(super) fn new(db: &'a HydraDatabase, python: PythonConfig, moves: &'a Moves) -> Self {
        Self {
            db,
            python,
            moves,
            found: Vec::new(),
            index: HashMap::new(),
            parents: Vec::new(),
            dependents: BTreeSet::new(),
            packages: BTreeSet::new(),
        }
    }

    pub(super) fn add_scope(&mut self, scope: &Scope) {
        let directories = scope.search_path.directories().iter().flatten();
        let roots: Vec<_> = directories
            .map(|root| (root.clone(), self.moves.place(root)))
            .collect();
        let mut reader = Reader {
            scope,
            legacy: scope.search_path.version_base().loads_yml(),
            keys: HashMap::new(),
            open: EditorOpen::new(self.db),
            roots,
            selections: self,
        };
        reader.read();
    }

    fn root(&self, mut index: usize) -> usize {
        while self.parents[index] != index {
            index = self.parents[index];
        }
        index
    }

    /// The selections that change together.
    pub(super) fn connected(&self) -> Vec<Vec<&Selection>> {
        let mut sets: HashMap<usize, usize> = HashMap::new();
        let mut connected: Vec<Vec<&Selection>> = Vec::new();
        for (index, selection) in self.found.iter().enumerate() {
            let set = *sets.entry(self.root(index)).or_insert_with(|| {
                connected.push(Vec::new());
                connected.len() - 1
            });
            connected[set].push(selection);
        }
        connected
    }

    fn add(&mut self, selection: Selection) -> usize {
        let id = (
            selection.key.clone(),
            selection.holder.clone(),
            selection.group.clone(),
        );
        let Some(index) = self.index.get(&id).copied() else {
            self.found.push(selection);
            let index = self.found.len() - 1;
            self.parents.push(index);
            self.index.insert(id, index);
            return index;
        };
        let known = &mut self.found[index];
        known.new_groups.extend(selection.new_groups);
        known.group_headers.extend(selection.group_headers);
        for key in selection.keys {
            if !known.keys.contains(&key) {
                known.keys.push(key);
            }
        }
        for (known_choice, choice) in known.choices.iter_mut().zip(selection.choices) {
            match (&known_choice.new, &choice.new) {
                (_, NewPath::Missing) => {}
                (NewPath::Missing, _) => *known_choice = choice,
                (known_path, path) => known.is_unclear |= known_path != path,
            }
        }
        index
    }
}

/// Reads the configs and the texts of one launch.
struct Reader<'a, 'b> {
    scope: &'b Scope,
    /// Below `version_base="1.2"`.
    legacy: bool,
    /// The first selection of each override key.
    keys: HashMap<String, usize>,
    open: EditorOpen<'a>,
    /// Each config directory, before and after the moves.
    roots: Vec<(SystemPathBuf, SystemPathBuf)>,
    selections: &'b mut Selections<'a>,
}

impl Reader<'_, '_> {
    fn read(&mut self) {
        let scope = self.scope;
        for config in &scope.composition.configs {
            self.config(config);
        }
        for (path, document) in &scope.fragments {
            let Some(group) = scope.search_path.group_of(path) else {
                continue;
            };
            let parsed = document.parsed(self.selections.db);
            let Ok(content) = parsed.result() else {
                continue;
            };
            let package = match &content.package {
                Some(header) if header.package == GLOBAL_PACKAGE => String::new(),
                Some(header) => header.package.clone(),
                None => group.replace('/', "."),
            };
            if let Some(defaults) = &content.defaults {
                let config_path = format!("{group}/config");
                self.defaults(path, &config_path, &package, defaults, &in_file(path));
            }
            self.references(path, *document);
        }
        for text in &scope.texts {
            for name in &text.config_names {
                self.config_name(name);
            }
            for item in &text.overrides {
                self.override_text(&item.text, &|span| item.site(span));
                self.override_references(item);
            }
        }
    }

    fn config(&mut self, config: &ComposedConfig) {
        let (db, python) = (self.selections.db, self.selections.python);
        let defaults = config.defaults(db);
        let (path, config_path) = (config.path.as_path(), config.config_path.as_str());
        if let ConfigDocument::Python(file) = config.document {
            if let Some(defaults) = defaults {
                let written =
                    |text: &RangedText, _: &str| Written::in_python(db, python, file, text);
                self.defaults(path, config_path, &config.package, &defaults, &written);
            }
            return;
        }
        if let Some(defaults) = defaults {
            self.defaults(
                path,
                config_path,
                &config.package,
                &defaults,
                &in_file(path),
            );
        }
        self.references(path, config.document);
        if config.package.is_empty() {
            self.sweeper(path, config.document);
        }
    }

    fn shown(&self, path: &SystemPath) -> String {
        shown_path(self.selections.db, self.selections.python, path)
    }

    /// The path after the moves of the config file `path`, which a launch loads as `config_path`.
    fn new_path(&self, path: &SystemPath, config_path: &str) -> Option<String> {
        let new = self.selections.moves.place(path);
        let group = parent_group(config_path);
        let mut roots = self.roots.iter();
        let own = roots.find(|(root, _)| Some(&*normalize(&root.join(group))) == path.parent());
        let relative = match own {
            Some((_, root)) if config_path.starts_with("../") => relative_from(&new, root),
            own => self.path_in_root(&new, own.map(|(_, root)| root))?,
        };
        config_name(&relative, self.legacy).map(str::to_string)
    }

    /// The path of `new` from the config directory `own` if it is in there, else from another one.
    fn path_in_root(&self, new: &SystemPath, own: Option<&SystemPathBuf>) -> Option<String> {
        let mut roots = own
            .into_iter()
            .chain(self.roots.iter().map(|(_, root)| root));
        roots.find_map(|root| Some(slashed(new.strip_prefix(root).ok()?)))
    }

    fn choice(&self, text: Text, config_path: String) -> Choice {
        let db = self.selections.db;
        let found = self
            .scope
            .search_path
            .find_config(db, &self.open, &config_path);
        let Some(file) = found else {
            let is_stored = self.scope.search_path.find_stored(&config_path).is_some();
            return Choice {
                text,
                config_path,
                new: match is_stored {
                    true => NewPath::Same,
                    false => NewPath::Missing,
                },
                header: Header::None,
            };
        };
        let header = self.header(file.document);
        // Only the extension differs in `db/mysql.yaml`.
        let config_path = strip_extension(&config_path).to_string();
        let new = match self.new_path(&file.path, &config_path) {
            Some(path) if path == config_path => NewPath::Same,
            Some(path) => NewPath::Moved(path),
            None => NewPath::Lost,
        };
        Choice {
            text,
            config_path,
            new,
            header,
        }
    }

    fn header(&self, document: ConfigDocument) -> Header {
        let parsed = document.parsed(self.selections.db);
        let header = parsed.result().ok().and_then(|it| it.package.as_ref());
        match header {
            Some(header) if self.legacy && header.package == GROUP_PACKAGE => Header::None,
            Some(header) if self.legacy && header.package.contains(GROUP_PACKAGE) => {
                Header::WithGroup
            }
            Some(_) => Header::Own,
            None => Header::None,
        }
    }

    fn new_groups(&self, group: &str) -> BTreeSet<String> {
        // Hydra and its plugins also have configs in these groups, and those do not move.
        if in_hydra_group(group) {
            return BTreeSet::new();
        }
        let roots = self.roots.iter().filter_map(|(root, new_root)| {
            let directory = root.join(group);
            let found = system_path_to_file(self.selections.db, &directory);
            if !matches!(found, Err(FileError::IsADirectory)) {
                return None;
            }
            self.path_in_root(&self.selections.moves.place(&directory), Some(new_root))
        });
        roots.collect()
    }

    fn group_headers(&self, group: &str) -> Vec<Header> {
        let (db, search_path) = (self.selections.db, &self.scope.search_path);
        let options = options_of(db, search_path, group).into_iter();
        let files = options.filter_map(|option| {
            search_path.find_config(db, &self.open, &format!("{group}/{option}"))
        });
        let mut headers = Vec::new();
        for file in files {
            let header = self.header(file.document);
            if !headers.contains(&header) {
                headers.push(header);
            }
        }
        headers
    }

    /// Whether the moves change the configs of `group`.
    fn touches(&self, group: &str) -> bool {
        let mut roots = self.roots.iter();
        roots.any(|(root, _)| self.selections.moves.touches(&root.join(group)))
    }

    fn add(&mut self, mut selection: Selection) {
        let mut choices = selection.choices.iter();
        let is_unknown = selection.is_open || choices.all(|it| it.new == NewPath::Missing);
        if is_unknown && selection.moves_group() {
            selection.group_headers = self.group_headers(&selection.group);
        }
        let keys = selection.keys.clone();
        let index = self.selections.add(selection);
        for key in keys {
            let first = *self.keys.entry(key.key).or_insert(index);
            let (first, index) = (self.selections.root(first), self.selections.root(index));
            self.selections.parents[index] = first;
        }
    }

    /// The defaults list of the config `config_path`, the file `path` at `package`.
    fn defaults(
        &mut self,
        path: &SystemPath,
        config_path: &str,
        package: &str,
        defaults: &DefaultsList,
        written: &dyn Fn(&RangedText, &str) -> Written,
    ) {
        let shown = self.shown(path);
        let group = parent_group(config_path).to_string();
        let new_group = match self.selections.moves.moved(path) {
            Some(_) if is_yaml_path(path.as_std_path()) => match self.new_path(path, config_path) {
                Some(path) => parent_group(&path).to_string(),
                // No launch can load the file after the moves.
                None => return,
            },
            _ => group.clone(),
        };
        let holder = (group, new_group);
        let text = |text: &RangedText| Text {
            text: text.text.clone(),
            site: written(text, &shown).site(0..text.text.len()),
        };
        for DefaultsEntry { kind, range } in &defaults.entries {
            let place = format!("{shown}:{}", range.start.line + 1);
            match kind {
                DefaultKind::Config(entry) => {
                    let path = resolve_config_path(&holder.0, &entry.path.text);
                    if entry.path.text.contains("${") {
                        self.dynamic(&path, &place);
                        continue;
                    }
                    if is_dynamic(&entry.path.text) {
                        continue;
                    }
                    let key = text(&with_package(&entry.path, entry.package.as_ref()));
                    let mut choice = self.choice(key.clone(), path.clone());
                    if in_hydra_group(&path) && !choice.moves() {
                        if holder.0 == holder.1 {
                            continue;
                        }
                        // Hydra or a plugin can have the config, and it stays there.
                        choice.new = NewPath::Same;
                    }
                    self.add(Selection {
                        form: Form::Config,
                        label: format!("`- {}` at {place}", key.text),
                        choices: vec![choice],
                        key,
                        holder: holder.clone(),
                        group: String::new(),
                        new_groups: BTreeSet::new(),
                        group_headers: Vec::new(),
                        is_open: false,
                        keys: Vec::new(),
                        is_unclear: false,
                    });
                }
                DefaultKind::Group(entry) => {
                    self.group(entry, &holder, package, &place, &text);
                }
                DefaultKind::SelfConfig | DefaultKind::Malformed => {}
            }
        }
    }

    fn group(
        &mut self,
        entry: &GroupDefault,
        holder: &(String, String),
        package: &str,
        place: &str,
        text: &dyn Fn(&RangedText) -> Text,
    ) {
        let group = entry.group_path(&holder.0);
        if is_dynamic(&entry.group.text) {
            return;
        }
        let key = text(&with_package(&entry.group, entry.package.as_ref()));
        let (form, keyword) = match entry.override_keyword {
            Some(_) => (Form::OverrideEntry, "override "),
            None => (Form::Group, ""),
        };
        let options = entry.options.selected();
        let names: Vec<&str> = options.iter().map(|it| it.text.as_str()).collect();
        let names = match names.as_slice() {
            [] => "null".to_string(),
            [name] => name.to_string(),
            names => format!("[{}]", names.join(", ")),
        };
        let mut choices = Vec::new();
        let mut is_open = false;
        for option in options {
            if is_dynamic(&option.text) {
                is_open = true;
                self.option_references(&option.text, text(option), &group, place);
                continue;
            }
            let path = normalize_config_path(&format!("{group}/{}", option.text));
            choices.push(self.choice(text(option), path));
        }
        let holder_stays = holder.0 == holder.1;
        if in_hydra_group(&group) && holder_stays && !choices.iter().any(Choice::moves) {
            return;
        }
        self.add(Selection {
            form,
            label: format!("`{keyword}{}: {names}` at {place}", key.text),
            key,
            holder: holder.clone(),
            new_groups: self.new_groups(&group),
            group_headers: Vec::new(),
            group,
            choices,
            is_open,
            keys: vec![Key {
                key: override_key(entry, &holder.0, package, self.legacy),
                parent_package: package.to_string(),
                legacy: self.legacy,
            }],
            is_unclear: false,
        });
    }

    /// The groups in `${group}`, in `option`, an option of `group` at `place`.
    fn option_references(&mut self, option: &str, text: Text, group: &str, place: &str) {
        self.dynamic(&format!("{group}/{option}"), place);
        for found in interpolations(option) {
            if let Some(names) = found.key_path()
                && let [(name, span)] = names.keys.as_slice()
                && names.dots == 0
            {
                let site = part(&text, span.clone());
                self.reference(name, site, place);
            }
        }
    }

    /// `path` has an interpolation.
    fn dynamic(&mut self, path: &str, place: &str) {
        let fixed = path.split("${").next().unwrap_or_default();
        let group = normalize_config_path(parent_group(fixed));
        if !group.is_empty() && self.touches(&group) {
            self.selections.dependents.insert(place.to_string());
        }
    }

    /// The option of the group `key`, which the text at `site` reads.
    fn reference(&mut self, key: &str, site: Site, place: &str) {
        let (group, package) = split_key(key);
        let group = normalize_config_path(group);
        if !self.has_group(&group) {
            return;
        }
        let key = Text {
            text: key.to_string(),
            site,
        };
        self.add(Selection {
            form: Form::Reference,
            label: place.to_string(),
            keys: vec![self.launch_key(&group, package)],
            key,
            holder: Default::default(),
            new_groups: self.new_groups(&group),
            group_headers: Vec::new(),
            group,
            choices: Vec::new(),
            is_open: false,
            is_unclear: false,
        });
    }

    fn has_group(&self, group: &str) -> bool {
        let search_path = &self.scope.search_path;
        !group.is_empty() && search_path.has_group(self.selections.db, group)
    }

    fn launch_key(&self, group: &str, package: Option<&str>) -> Key {
        Key {
            key: canonical_key(group, package),
            parent_package: String::new(),
            legacy: self.legacy,
        }
    }

    /// `${hydra:runtime.choices.group}` in the values of a config file.
    fn references(&mut self, path: &SystemPath, document: ConfigDocument) {
        let db = self.selections.db;
        let parsed = document.parsed(db);
        let Ok(content) = parsed.result() else {
            return;
        };
        for found in &content.interpolations {
            let range = found.interpolation.span;
            if matches!(found.interpolation.kind, InterpolationKind::Resolver { .. })
                && let Some(call) = text_at(db, document, range)
                && let Some(group) = chosen_group(&call)
            {
                let shown = self.shown(path);
                let place = format!("{shown}:{}", range.start.line + 1);
                let (span, key) = (span_in(&call, group), group.to_string());
                let written = Written::in_file(path, &shown, &RangedText { text: call, range });
                self.reference(&key, written.site(span), &place);
            }
        }
    }

    /// The overrides in `hydra.sweeper.params`.
    fn sweeper(&mut self, path: &SystemPath, document: ConfigDocument) {
        let parsed = document.parsed(self.selections.db);
        let tree = parsed.result().ok().and_then(|it| it.tree.as_ref());
        let Some(tree) = tree else {
            return;
        };
        for item in SweptOverride::in_config(path, &self.shown(path), tree) {
            self.override_text(&item.text(), &|span| item.site(span));
        }
    }

    fn config_name(&mut self, name: &Written) {
        if let Some(wildcard) = name.text.find(['*', '?']) {
            if let Some(end) = name.text[..wildcard].rfind('/') {
                self.pattern_directory(name, end);
            }
            return;
        }
        let context = self.scope.context.as_ref();
        let primary = context.and_then(|context| context.primary_config.as_deref());
        let path = normalize_config_path(strip_extension(&name.text));
        if primary != Some(path.as_str()) {
            return;
        }
        let key = Text {
            text: name.text.clone(),
            site: name.site(0..name.text.len()),
        };
        let choice = self.choice(key.clone(), path);
        if choice.header != Header::Own
            && let Some(new) = choice.new_path()
            && parent_group(new) != parent_group(&choice.config_path)
        {
            let label = self.label(&name.text, &key.site);
            self.selections.packages.insert(label);
        }
        self.add_config_name(name, choice);
    }

    /// The directory `..end` of the pattern `name`, which is a path from the primary directory.
    fn pattern_directory(&mut self, name: &Written, end: usize) {
        let primary = self.scope.search_path.directories().first();
        let Some(Some(root)) = primary else {
            return;
        };
        let moves = self.selections.moves;
        let directory = normalize(&root.join(&name.text[..end]));
        let config_path = relative_from(&directory, root);
        let new = relative_from(&moves.place(&directory), &moves.place(root));
        let choice = Choice {
            text: Text {
                text: name.text[..end].to_string(),
                site: name.site(0..end),
            },
            new: match new == config_path {
                true => NewPath::Same,
                false => NewPath::Moved(new),
            },
            config_path,
            header: Header::None,
        };
        self.add_config_name(name, choice);
    }

    fn add_config_name(&mut self, name: &Written, choice: Choice) {
        let key = choice.text.clone();
        self.add(Selection {
            form: Form::Name,
            label: self.label(&name.text, &key.site),
            choices: vec![choice],
            key,
            holder: Default::default(),
            group: String::new(),
            new_groups: BTreeSet::new(),
            group_headers: Vec::new(),
            is_open: false,
            keys: Vec::new(),
            is_unclear: false,
        });
    }

    fn label(&self, text: &str, site: &Site) -> String {
        match self.place(site) {
            Some(place) => format!("`{text}` at {place}"),
            None => format!("`{text}`"),
        }
    }

    fn place(&self, site: &Site) -> Option<String> {
        let (path, line) = match site {
            Site::Text { path, line, .. } => (path, *line),
            Site::Escaped { path, start, .. } => (path, start.0),
            _ => return None,
        };
        Some(format!("{}:{}", self.shown(path), line + 1))
    }

    /// The group that `item` selects from. `None` if `item` changes a value.
    fn override_group(&self, item: &Override) -> Option<String> {
        let value = item.value.as_deref().unwrap_or_default();
        let group = normalize_config_path(&item.key);
        (!value.trim_start().starts_with('{') && self.has_group(&group)).then_some(group)
    }

    /// `${hydra:runtime.choices.group}` in the value of an override that selects no config.
    fn override_references(&mut self, item: &Written) {
        let Ok(parsed) = Override::parse(&item.text) else {
            return;
        };
        if self.override_group(&parsed).is_some() {
            return;
        }
        for found in interpolations(&item.text) {
            if let Some(group) = chosen_group(&item.text[found.span]) {
                let site = item.site(span_in(&item.text, group));
                let place = self.place(&site);
                let place = place.unwrap_or_else(|| format!("`{}`", item.text));
                self.reference(group, site, &place);
            }
        }
    }

    fn override_text(&mut self, text: &str, site: &dyn Fn(Span<usize>) -> Site) {
        let Ok(item) = Override::parse(text) else {
            return;
        };
        let Some(group) = self.override_group(&item) else {
            return;
        };
        let start = text.len() - text.trim_start_matches(['+', '~']).len();
        let end = text.find('=').unwrap_or(text.len());
        let value = text.get(end + 1..).unwrap_or_default();
        let at = |part: &str| Text {
            text: part.to_string(),
            site: site(span_in(text, part)),
        };
        let mut choices = Vec::new();
        let mut is_open = false;
        for option in options(value) {
            if has_wildcard(option) || option.contains(['$', '(', '{']) {
                is_open = true;
            } else if !option.is_empty() && !option.eq_ignore_ascii_case("null") {
                let path = normalize_config_path(&format!("{group}/{option}"));
                choices.push(self.choice(at(option), path));
            }
        }
        let key = at(&text[start..end]);
        self.add(Selection {
            form: Form::Override,
            label: self.label(text, &key.site),
            keys: vec![self.launch_key(&group, item.package.as_deref())],
            key,
            holder: Default::default(),
            new_groups: self.new_groups(&group),
            group_headers: Vec::new(),
            group,
            choices,
            is_open,
            is_unclear: false,
        });
    }
}

fn in_file(path: &SystemPath) -> impl Fn(&RangedText, &str) -> Written {
    move |text, shown| Written::in_file(path, shown, text)
}

/// `name@package` as one text.
fn with_package(name: &RangedText, package: Option<&RangedText>) -> RangedText {
    match package {
        Some(package) => RangedText {
            text: format!("{}@{}", name.text, package.text),
            range: Range::new(name.range.start, package.range.end),
        },
        None => name.clone(),
    }
}

/// The site of the bytes `span` of `text`.
fn part(text: &Text, span: Span<usize>) -> Site {
    match &text.site {
        Site::Text {
            path, line, start, ..
        } => {
            let column = |byte: usize| start + utf16_len(&text.text[..byte]);
            Site::Text {
                path: path.clone(),
                line: *line,
                start: column(span.start),
                end: column(span.end),
            }
        }
        site => site.clone(),
    }
}

pub(super) fn split_key(key: &str) -> (&str, Option<&str>) {
    match key.split_once('@') {
        Some((group, package)) => (group, Some(package)),
        None => (key, None),
    }
}

/// The override key that Hydra gives `group` at `package`.
pub(super) fn canonical_key(group: &str, package: Option<&str>) -> String {
    match package {
        Some(package) if package != group.replace('/', ".") => format!("{group}@{package}"),
        _ => group.to_string(),
    }
}
