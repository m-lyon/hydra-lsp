//! What each launch calls the names that a file writes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range as Span;

use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::Range;

use super::scopes::{LaunchText, Scope};
use super::written::{Site, Written, span_in};
use crate::compose::{ComposedConfig, Inclusion, NamedKey};
use crate::config::{
    ComposedKind, ComposedNode, ConfigDocument, ConfigId, Override, OverrideKind, Source,
    has_wildcard, is_group_key, is_hydra_key, key_argument, option_list, parent_group, same_path,
    select, split_top_level, strip_extension, sweep_function, unquote,
};
use crate::database::HydraDatabase;
use crate::ide::launches::{launch_label, shown_path};
use crate::ide::signature_help::keyword_parameter;
use crate::ide::target_definition::definition;
use crate::launch::StoredConfig;
use crate::python::environment::PythonConfig;
use crate::structured_config::structured_class;
use crate::yaml::{
    ConfigEntry, ConfigNode, DEFAULTS_KEY, DefaultKind, DefaultsEntry, GLOBAL_PACKAGE,
    GROUP_PACKAGE, HERE_PACKAGE, HYDRA_KEY, InterpolationKind, InterpolationPath, MISSING,
    NAME_PACKAGE, NodeKind, RangedText, TARGET_KEY, interpolations, normalize_config_path,
    utf16_col_to_byte_offset, utf16_len,
};

/// The Hydra keys whose keys are overrides.
const SWEEPER_KEYS: [&str; 2] = ["params", "search_space"];

/// What a launch calls a name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Name {
    /// The path of a key in the composed config.
    Key(Vec<String>),
    /// The path of a group from the root of the search path.
    Group(String),
    /// The path of a config from the root of the search path.
    Option(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Mention {
    /// The app that `name` is a name in.
    pub(super) app: usize,
    /// `None` if hydrust does not know what the text names.
    pub(super) name: Option<Name>,
    pub(super) site: Site,
}

/// Collects each place that has the name `wanted`, in each launch. With no name, it collects
/// every name of one file.
pub(super) struct Mentions<'a> {
    pub(super) db: &'a HydraDatabase,
    pub(super) python: PythonConfig,
    pub(super) wanted: Option<&'a str>,
    /// The name to give.
    pub(super) new_name: Option<&'a str>,
    pub(super) found: Vec<Mention>,
    /// The config directories of the launches.
    pub(super) roots: BTreeSet<SystemPathBuf>,
    /// The app of the scope that it reads.
    app: usize,
    /// The names of that scope.
    names: HashSet<Name>,
    known: HashSet<Mention>,
    /// Whether each `_target_` has an argument `wanted`.
    targets: HashMap<String, bool>,
}

impl<'a> Mentions<'a> {
    pub(super) fn new(
        db: &'a HydraDatabase,
        python: PythonConfig,
        wanted: Option<&'a str>,
        new_name: Option<&'a str>,
    ) -> Self {
        Self {
            db,
            python,
            wanted,
            new_name,
            found: Vec::new(),
            roots: BTreeSet::new(),
            app: 0,
            names: HashSet::new(),
            known: HashSet::new(),
            targets: HashMap::new(),
        }
    }

    pub(super) fn add_scope(&mut self, scope: &Scope) {
        self.app = scope.app;
        let directories = scope.search_path.directories().iter().flatten();
        self.roots.extend(directories.cloned());
        let mut reader = ScopeReader {
            scope,
            legacy: scope.search_path.version_base().loads_yml(),
            mentions: self,
        };
        reader.read();
        for name in std::mem::take(&mut self.names) {
            self.add_paths(scope, name);
        }
        self.names.clear();
    }

    fn wants(&self, text: &str) -> bool {
        self.wanted.is_none_or(|wanted| wanted == text)
    }

    fn add(&mut self, name: impl Into<Option<Name>>, site: Site) {
        let mention = Mention {
            app: self.app,
            name: name.into(),
            site,
        };
        self.names.extend(mention.name.clone());
        if self.known.insert(mention.clone()) {
            self.found.push(mention);
        }
    }

    fn shown(&self, path: &SystemPath) -> String {
        shown_path(self.db, self.python, path)
    }

    /// Add the files and directories of `name`, and what keeps it from getting the new name.
    fn add_paths(&mut self, scope: &Scope, name: Name) {
        let system = ruff_db::Db::system(self.db);
        let (path, extension) = match &name {
            Name::Key(path) => {
                let root = &scope.composition.root;
                if path[0] == HYDRA_KEY {
                    let reason = "Hydra defines the keys of its own config `hydra`";
                    self.add(name, Site::Blocked(reason.to_string()));
                } else if let Some(new_name) = self.new_name
                    && select(root, path).is_some()
                    && let Some(parent) = select(root, &path[..path.len() - 1])
                    && parent.entry(new_name).is_some()
                {
                    let mut taken = path[..path.len() - 1].to_vec();
                    taken.push(new_name.to_string());
                    let label = scope.context.as_ref().map(launch_label);
                    let place = match label {
                        Some(label) => format!("The config of `{label}`"),
                        None => "The file".to_string(),
                    };
                    let reason = format!("{place} already has the key `{}`", taken.join("."));
                    self.add(name, Site::Blocked(reason));
                }
                return;
            }
            Name::Group(path) => (path, None),
            Name::Option(path) => {
                let file_name = scope.search_path.version_base().file_name(path);
                let file_name = file_name.rsplit('/').next().unwrap_or(&file_name);
                let extension = file_name.rsplit_once('.').map(|(_, it)| it.to_string());
                (path, extension)
            }
        };
        if is_hydra_key(path) && path != HYDRA_KEY {
            let reason = "Hydra defines the groups in its own group `hydra`".to_string();
            self.add(name, Site::Blocked(reason));
            return;
        }
        let mut found = Vec::new();
        for directory in scope.search_path.directories().iter().flatten() {
            let relative = match &extension {
                Some(_) => scope.search_path.version_base().file_name(path),
                None => path.into(),
            };
            let full = SystemPath::absolute(&*relative, directory);
            let exists = match &extension {
                Some(_) => system.is_file(&full),
                None => system.is_directory(&full),
            };
            if !exists {
                continue;
            }
            if let Some(new_name) = self.new_name
                && let Some(parent) = full.parent()
            {
                let new = match &extension {
                    Some(extension) => parent.join(format!("{new_name}.{extension}")),
                    None => parent.join(new_name),
                };
                if !same_path(&full, &new) && system.path_exists(&new) {
                    let reason = format!("`{}` already exists", self.shown(&new));
                    found.push(Site::Blocked(reason));
                }
            }
            found.push(match &extension {
                Some(_) => Site::File(full),
                None => Site::Directory(full),
            });
        }
        let store = scope.search_path.store();
        if extension.is_some() {
            let stored = store.find(path).map(|stored| stored.into_configs());
            for config in stored.unwrap_or_default() {
                found.push(stored_site(&config, path));
            }
        } else if let Some(config) = store.config_below(path) {
            found.push(stored_site(config, path));
        }
        for site in found {
            self.add(name.clone(), site);
        }
    }

    /// Whether the call of `target` has an argument with the wanted name.
    fn is_argument(&mut self, target: &str, name: &str) -> bool {
        if let Some(found) = self.targets.get(target) {
            return *found;
        }
        let found = definition(self.db, self.python, target, |found| {
            let info = &found.definition_info;
            let Some(signature) = info.call_signature() else {
                return false;
            };
            let skipped = usize::from(info.implicit_param().is_some());
            let mut overloads = signature.overloads.iter().chain([signature]);
            overloads.any(|signature| {
                let parameters: Vec<_> = signature.parameters.iter().skip(skipped).collect();
                keyword_parameter(&parameters, name)
                    .is_some_and(|index| !parameters[index].is_variadic())
            })
        });
        let found = found.unwrap_or(false);
        self.targets.insert(target.to_string(), found);
        found
    }
}

fn stored_site(config: &StoredConfig, name: &str) -> Site {
    Site::Blocked(format!(
        "The call at {} stores `{name}` in `ConfigStore`, and hydrust does not change Python code",
        config.call
    ))
}

/// The config files of one launch, as the launch reads them.
struct ScopeReader<'a, 'b> {
    mentions: &'b mut Mentions<'a>,
    scope: &'b Scope,
    /// Below `version_base="1.2"`.
    legacy: bool,
}

impl ScopeReader<'_, '_> {
    fn read(&mut self) {
        let scope = self.scope;
        for index in 0..scope.composition.configs.len() {
            let id = ConfigId(index as u32);
            let config = scope.composition.config(id);
            self.stored(config);
            if !matches!(config.document, ConfigDocument::Python(_)) {
                self.config(&config.path, config.document, &keys(&config.package));
            }
            self.defaults(id, config);
            self.placement(config);
        }
        for (path, document) in &scope.fragments {
            self.fragment(path, *document);
        }
        if self.mentions.wanted.is_some() {
            self.composed();
        }
        for text in &scope.texts {
            self.launch_text(text);
        }
    }

    fn wants(&self, text: &str) -> bool {
        self.mentions.wants(text)
    }

    fn written(&self, path: &SystemPath, text: &RangedText) -> Written {
        Written::in_file(path, &self.mentions.shown(path), text)
    }

    /// The place of the key `text`, which `path` has at `range` with its quotes.
    fn key_site(&self, path: &SystemPath, text: &str, range: Range) -> Site {
        let mut range = range;
        let width = range.end.character.checked_sub(range.start.character);
        if width == Some(utf16_len(text) + 2) {
            range.start.character += 1;
            range.end.character -= 1;
        }
        let text = RangedText {
            text: text.to_string(),
            range,
        };
        self.written(path, &text).site(0..text.text.len())
    }

    /// The names that Python code gives to the keys of `config`.
    fn stored(&mut self, config: &ComposedConfig) {
        let (Some(stored), Some(wanted)) = (&config.stored, self.mentions.wanted) else {
            return;
        };
        let Some(node) = &stored.node else {
            return;
        };
        let package = keys(&config.package);
        let mut found = Vec::new();
        node.walk(&mut package.clone(), &mut |path, node| {
            if node.entry(wanted).is_some() {
                found.push(key(path, wanted));
            }
        });
        for name in found {
            self.mentions.add(name, stored_site(stored, wanted));
        }
    }

    /// The keys and the interpolations of the config file `path`, which is at `package`.
    fn config(&mut self, path: &SystemPath, document: ConfigDocument, package: &[String]) {
        let parsed = document.parsed(self.mentions.db);
        let Ok(content) = parsed.result() else {
            return;
        };
        if let Some(tree) = &content.tree {
            for entry in tree.entries().unwrap_or_default() {
                if entry.key_text() != Some(DEFAULTS_KEY) {
                    let mut place = package.to_vec();
                    self.entry(path, entry, &mut place);
                }
            }
        }
        for found in &content.interpolations {
            let value = [package, &found.path].concat();
            match &found.interpolation.kind {
                InterpolationKind::Key(names) => {
                    self.interpolation(&value, names, &|_, range| Site::text(path, *range));
                }
                InterpolationKind::Resolver { .. } => {
                    let range = found.interpolation.span;
                    if let Some(text) = text_at(self.mentions.db, document, range) {
                        let written = self.written(path, &RangedText { text, range });
                        self.resolver_key(&value, &written.text, 0, &|span| written.site(span));
                    }
                }
                InterpolationKind::Invalid => {}
            }
        }
    }

    fn entry(&mut self, path: &SystemPath, entry: &ConfigEntry, place: &mut Vec<String>) {
        if entry.is_merge_key() {
            // The keys of the merged mappings are keys of this one.
            let merged = match &entry.value.kind {
                NodeKind::Sequence(items) => items.as_slice(),
                _ => std::slice::from_ref(&entry.value),
            };
            for mapping in merged {
                self.node(path, mapping, place);
            }
            return;
        }
        let Some(text) = entry.key_text() else {
            return;
        };
        if let [.., hydra, sweeper, params] = place.as_slice()
            && place.len() == 3
            && hydra == HYDRA_KEY
            && sweeper == "sweeper"
            && SWEEPER_KEYS.contains(&params.as_str())
        {
            let is_value = params == SWEEPER_KEYS[0];
            self.sweeper_entry(path, entry, is_value);
            return;
        }
        if self.wants(text) {
            let site = self.key_site(path, text, entry.key.range);
            self.mentions.add(key(place, text), site);
        }
        place.push(text.to_string());
        self.node(path, &entry.value, place);
        place.pop();
    }

    fn node(&mut self, path: &SystemPath, node: &ConfigNode, place: &mut Vec<String>) {
        match &node.kind {
            NodeKind::Mapping(entries) => {
                for entry in entries {
                    self.entry(path, entry, place);
                }
            }
            NodeKind::Sequence(items) => {
                for (index, item) in items.iter().enumerate() {
                    place.push(index.to_string());
                    self.node(path, item, place);
                    place.pop();
                }
            }
            NodeKind::Scalar(_) | NodeKind::Other => {}
        }
    }

    /// An entry of `hydra.sweeper.params`: an override with its values.
    fn sweeper_entry(&mut self, path: &SystemPath, entry: &ConfigEntry, has_value: bool) {
        let written = |node: &ConfigNode| {
            let scalar = node.scalar()?;
            let text = RangedText {
                text: scalar.text.clone(),
                range: scalar.text_range(node.range).unwrap_or(node.range),
            };
            Some(self.written(path, &text))
        };
        let Some(key) = written(&entry.key) else {
            return;
        };
        let value = written(&entry.value).filter(|_| has_value);
        let text = match &value {
            Some(value) => format!("{}={}", key.text, value.text),
            None => format!("{}=", key.text),
        };
        self.override_text(&text, &|span| {
            if span.end <= key.text.len() {
                return key.site(span);
            }
            let start = key.text.len() + 1;
            let value = value.as_ref().expect("a value");
            value.site(span.start - start..span.end - start)
        });
    }

    /// The names of the interpolation `names`, in the value at `value`.
    fn interpolation<S>(
        &mut self,
        value: &[String],
        names: &InterpolationPath<S>,
        site: &dyn Fn(&str, &S) -> Site,
    ) {
        let view = self.scope.composition.view();
        let keys = names.key_names();
        for (index, (text, place)) in names.keys.iter().enumerate() {
            if !self.wants(text) {
                continue;
            }
            let named = |end: usize| view.named_key(value, names.dots, &keys[..end]);
            let name = match named(index + 1) {
                NamedKey::Found(path) => Some(path),
                // The key is not there, but its parents are.
                NamedKey::Absent(path)
                    if index == 0 || matches!(named(index), NamedKey::Found(_)) =>
                {
                    Some(path)
                }
                _ => None,
            };
            let is_index = name.as_ref().is_some_and(|path| {
                let parent = select(&self.scope.composition.root, &path[..path.len() - 1]);
                parent.is_some_and(|parent| parent.items().is_some())
            });
            let site = site(text, place);
            if is_index {
                let reason = format!("`{text}` is a position in a list");
                let name = name.clone().map(Name::Key);
                self.mentions.add(name, Site::Blocked(reason));
            }
            self.mentions.add(name.map(Name::Key), site);
        }
    }

    /// The key or the group that `call`, the call of a resolver in the value at `value`, reads.
    /// The call is at the byte `start` of the text of `site`.
    fn resolver_key(
        &mut self,
        value: &[String],
        call: &str,
        start: usize,
        site: &dyn Fn(Span<usize>) -> Site,
    ) {
        self.choices(call, start, site);
        if let Some(names) = key_argument(call) {
            self.interpolation(value, &names, &|_, part| {
                site(start + part.start..start + part.end)
            });
        }
    }

    /// The group in `${hydra:runtime.choices.group}`, the `call` at the byte `start` of the text
    /// of `site`.
    fn choices(&mut self, call: &str, start: usize, site: &dyn Fn(Span<usize>) -> Site) {
        let named = call
            .strip_prefix("${")
            .and_then(|text| text.trim_start().strip_prefix("hydra:"))
            .and_then(|text| text.trim_start().strip_prefix("runtime.choices."))
            .and_then(|text| text.split('}').next());
        if let Some(named) = named {
            self.choice_key(call, span_in(call, named.trim_end()), &|span| {
                site(start + span.start..start + span.end)
            });
        }
    }

    /// The group and the package of the override key at `span` of `text`. Returns the group.
    fn choice_key(
        &mut self,
        text: &str,
        span: Span<usize>,
        site: &dyn Fn(Span<usize>) -> Site,
    ) -> String {
        let key = &text[span];
        let (group, package) = match key.split_once('@') {
            Some((group, package)) => (group, Some(package)),
            None => (key, None),
        };
        let path = self.config_path("", text, span_in(text, group), false, site);
        if let Some(package) = package {
            self.package(&[], Some(group), None, text, span_in(text, package), site);
        }
        path
    }

    /// The interpolations of `text`, the value at `value`.
    fn text_interpolations(
        &mut self,
        value: &[String],
        text: &str,
        span: Span<usize>,
        site: &dyn Fn(Span<usize>) -> Site,
    ) {
        for found in interpolations(&text[span.clone()]) {
            if let Some(names) = found.key_path() {
                self.interpolation(value, names, &|_, part| {
                    site(span.start + part.start..span.start + part.end)
                });
            } else {
                let start = span.start + found.span.start;
                let call = &text[start..span.start + found.span.end];
                self.resolver_key(value, call, start, site);
            }
        }
    }

    /// The groups in the path at `span` of `text`, which starts in the group `holder`. With
    /// `has_option`, the last part is a config. Returns the whole path.
    fn config_path(
        &mut self,
        holder: &str,
        text: &str,
        span: Span<usize>,
        has_option: bool,
        site: &dyn Fn(Span<usize>) -> Site,
    ) -> String {
        let path = &text[span];
        let mut parts: Vec<(&str, Option<Span<usize>>)> = Vec::new();
        if !path.starts_with('/') {
            let holder = holder.split('/').filter(|part| !part.is_empty());
            parts.extend(holder.map(|part| (part, None)));
        }
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." if parts.last().is_some_and(|(last, _)| *last != "..") => {
                    parts.pop();
                }
                _ => parts.push((part, Some(span_in(text, part)))),
            }
        }
        let join = |parts: &[(&str, Option<Span<usize>>)]| {
            let parts: Vec<&str> = parts.iter().map(|(part, _)| *part).collect();
            parts.join("/")
        };
        for (index, (part, span)) in parts.iter().enumerate() {
            let Some(span) = span else {
                continue;
            };
            let path = join(&parts[..=index]);
            if has_option && index + 1 == parts.len() {
                let stem = self.stem(part);
                if self.wants(stem) {
                    let name = Name::Option(strip_extension(&path).to_string());
                    let span = span.start..span.start + stem.len();
                    self.mentions.add(name, site(span));
                }
            } else if self.wants(part) {
                self.mentions.add(Name::Group(path), site(span.clone()));
            }
        }
        join(&parts)
    }

    /// `option` with no extension of a config file.
    fn stem<'t>(&self, option: &'t str) -> &'t str {
        let stem = strip_extension(option);
        match stem.strip_suffix(".yml") {
            Some(stem) if self.legacy => stem,
            _ => stem,
        }
    }

    /// The keys in the package at `span` of `text`, for a config of the group `group` in a config
    /// at `parent`. With no `group`, `_group_` is a key like any other, and so is `_name_` with no
    /// `config_path` or from `version_base` 1.2.
    fn package(
        &mut self,
        parent: &[String],
        group: Option<&str>,
        config_path: Option<&str>,
        text: &str,
        span: Span<usize>,
        site: &dyn Fn(Span<usize>) -> Site,
    ) {
        let package = &text[span];
        let mut path = match package.contains(GROUP_PACKAGE) {
            true => Vec::new(),
            false => parent.to_vec(),
        };
        let config_path = config_path.filter(|_| self.legacy);
        for part in package.split('.') {
            match (part, group, config_path) {
                (GLOBAL_PACKAGE, ..) => path.clear(),
                (HERE_PACKAGE, ..) if part == package => {}
                (GROUP_PACKAGE, Some(group), _) => {
                    let group = normalize_config_path(group);
                    let mut above = String::new();
                    for part in group.split('/') {
                        above.push_str(part);
                        path.push(part.to_string());
                        if self.wants(part) {
                            let app = self.mentions.app;
                            let link = Site::Link(above.as_str().into(), path.join("."), app);
                            self.mentions.add(Name::Key(path.clone()), link.clone());
                            self.mentions.add(Name::Group(above.clone()), link);
                        }
                        above.push('/');
                    }
                }
                (NAME_PACKAGE, _, Some(config_path)) => {
                    let option = strip_extension(config_path);
                    let name = self.stem(option.rsplit('/').next().unwrap_or(option));
                    path.push(name.to_string());
                    if self.wants(name) {
                        let link = Site::Link(option.into(), path.join("."), self.mentions.app);
                        self.mentions.add(Name::Key(path.clone()), link.clone());
                        self.mentions.add(Name::Option(option.to_string()), link);
                    }
                }
                _ => {
                    if self.wants(part) {
                        self.mentions
                            .add(key(&path, part), site(span_in(text, part)));
                    }
                    path.push(part.to_string());
                }
            }
        }
    }

    /// The entries of the defaults list of `config`, which is the config `id`.
    fn defaults(&mut self, id: ConfigId, config: &ComposedConfig) {
        let Some(defaults) = config.defaults(self.mentions.db) else {
            return;
        };
        let stored = match (&config.stored, config.document) {
            (Some(stored), ConfigDocument::Python(_)) => Some(stored.clone()),
            _ => None,
        };
        let path = config.path.as_path();
        let shown = self.mentions.shown(path);
        let place = |text: &RangedText| {
            let written = Written::in_file(path, &shown, text);
            let stored = stored.clone();
            move |span: Span<usize>| match &stored {
                Some(stored) => stored_site(stored, &written.text[span]),
                None => written.site(span),
            }
        };
        let dependent = |text: &RangedText| match &stored {
            Some(stored) => stored.call.to_string(),
            None => format!("{shown}:{}", text.range.start.line + 1),
        };
        let holder = parent_group(&config.config_path);
        let parent = keys(&config.package);
        for DefaultsEntry { kind, range, .. } in &defaults.entries {
            match kind {
                DefaultKind::Config(entry) => {
                    let text = &entry.path.text;
                    if text.contains("${") {
                        let site = place(&entry.path);
                        self.dynamic_path(holder, text, &dependent(&entry.path), &site);
                    } else if !is_dynamic(text) {
                        self.config_path(holder, text, 0..text.len(), true, &place(&entry.path));
                    }
                    if let Some(package) = &entry.package {
                        let path = entry.config_path(holder);
                        let group = parent_group(&path);
                        self.entry_package(
                            id,
                            *range,
                            &parent,
                            group,
                            &package.text,
                            &place(package),
                        );
                    }
                }
                DefaultKind::Group(entry) => {
                    let text = &entry.group.text;
                    let group = entry.group_path(holder);
                    if !is_dynamic(text) {
                        self.config_path(holder, text, 0..text.len(), false, &place(&entry.group));
                    }
                    if let Some(package) = &entry.package {
                        self.entry_package(
                            id,
                            *range,
                            &parent,
                            &group,
                            &package.text,
                            &place(package),
                        );
                    }
                    for option in entry.options.selected() {
                        let span = 0..option.text.len();
                        if option.text.contains("${") {
                            let entry = dependent(option);
                            self.dynamic_path(&group, &option.text, &entry, &place(option));
                        } else if !is_dynamic(&option.text) && !is_dynamic(text) {
                            self.config_path(&group, &option.text, span, true, &place(option));
                        }
                    }
                }
                DefaultKind::SelfConfig | DefaultKind::Malformed => {}
            }
        }
    }

    /// The keys in `package`, the package of the entry `entry` of the config `id`, for each config
    /// that the entry selects.
    fn entry_package(
        &mut self,
        id: ConfigId,
        entry: Range,
        parent: &[String],
        group: &str,
        package: &str,
        site: &dyn Fn(Span<usize>) -> Site,
    ) {
        let configs = self.scope.composition.configs.iter();
        let selected = configs.filter(|config| {
            matches!(&config.included_by, Inclusion::Entry { config, entry: range, .. }
                if *config == id && *range == entry)
        });
        let mut paths: Vec<_> = selected
            .map(|config| Some(config.config_path.as_str()))
            .collect();
        if paths.is_empty() {
            paths.push(None);
        }
        for path in paths {
            let span = 0..package.len();
            self.package(parent, Some(group), path, package, span, site);
        }
    }

    /// The groups that `text`, an option or a path with interpolations in a defaults list, names:
    /// those before the first interpolation, which start in the group `holder`, and those in the
    /// interpolations. `${db}` is the option of the group `db`, and `${db@backup}` is its option at
    /// the package `backup`. `entry` is where the entry is.
    fn dynamic_path(
        &mut self,
        holder: &str,
        text: &str,
        entry: &str,
        site: &dyn Fn(Span<usize>) -> Site,
    ) {
        let fixed = text.split("${").next().unwrap_or_default();
        if let Some(end) = fixed.rfind('/') {
            self.config_path(holder, text, 0..end, false, site);
        }
        for found in interpolations(text) {
            if let Some(names) = found.key_path()
                && let [(_, span)] = names.keys.as_slice()
                && names.dots == 0
            {
                let group = self.choice_key(text, span.clone(), site);
                if let Some(wanted) = self.mentions.wanted {
                    let option = Name::Option(format!("{group}/{wanted}"));
                    let site = Site::Dependent(entry.to_string());
                    self.mentions.add(option, site);
                }
            }
        }
    }

    /// The names that place `config` in the composed config: those of its header, or its group.
    fn placement(&mut self, config: &ComposedConfig) {
        let composition = &self.scope.composition;
        let context = self.scope.context.as_ref();
        let config_group = parent_group(&config.config_path);
        let (parent, has_package) = match &config.included_by {
            Inclusion::Primary => ("", false),
            Inclusion::Override(index) => {
                let item = context.and_then(|context| context.overrides.get(*index));
                ("", item.is_some_and(|item| item.package.is_some()))
            }
            Inclusion::Entry {
                config: parent,
                entry,
                ..
            } => {
                let parent = composition.config(*parent);
                let defaults = parent.defaults(self.mentions.db);
                let mut entries = defaults.into_iter().flat_map(|defaults| defaults.entries);
                let entry = entries.find(|it| it.range == *entry);
                let has_package = entry.is_some_and(|entry| match &entry.kind {
                    DefaultKind::Group(entry) => entry.package.is_some(),
                    DefaultKind::Config(entry) => entry.package.is_some(),
                    _ => false,
                });
                (parent.package.as_str(), has_package)
            }
        };
        // The text after the `@` gives the package.
        if has_package {
            return;
        }
        // Hydra replaces `_group_` in a header only below 1.2.
        let header_group = self.legacy.then_some(config_group);
        let config_path = Some(config.config_path.as_str());
        let package = keys(&config.package);
        let is_stored = matches!(config.document, ConfigDocument::Python(_));
        if is_stored {
            let stored = config.stored.as_ref();
            if let Some((stored, header)) =
                stored.and_then(|stored| Some((stored, stored.package.as_ref()?)))
            {
                let text = &header.package;
                self.package(
                    &[],
                    header_group,
                    config_path,
                    text,
                    0..text.len(),
                    &|span| stored_site(stored, &text[span]),
                );
                return;
            }
        } else {
            let parsed = config.document.parsed(self.mentions.db);
            let header = parsed.result().ok().and_then(|it| it.package.clone());
            // Hydra reads no `_group_` header below 1.2: it is the default.
            if let Some(header) = header.filter(|it| !self.legacy || it.package != GROUP_PACKAGE) {
                let text = RangedText {
                    text: header.package,
                    range: header.range,
                };
                let written = self.written(&config.path, &text);
                let span = 0..text.text.len();
                self.package(&[], header_group, config_path, &text.text, span, &|span| {
                    written.site(span)
                });
                return;
            }
        }
        if self.mentions.wanted.is_none() {
            return;
        }

        let parent = keys(parent);
        let groups: Vec<&str> = config_group
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let own = package.strip_prefix(parent.as_slice()).unwrap_or(&package);
        // The package is the part of the group that the entry writes.
        let start = (0..groups.len()).rev().find(|start| {
            let end = start + own.len();
            groups.get(*start..end).is_some_and(|part| part == own)
        });
        for (index, text) in own.iter().enumerate() {
            if !self.wants(text) {
                continue;
            }
            let name = Name::Key(package[..=package.len() - own.len() + index].to_vec());
            match start {
                Some(start) => {
                    let group = Name::Group(groups[..=start + index].join("/"));
                    let link = Site::Link(config.path.clone(), config.package.clone(), index);
                    self.mentions.add(name, link.clone());
                    self.mentions.add(group, link);
                }
                None => {
                    let shown = self.mentions.shown(&config.path);
                    let reason =
                        format!("hydrust does not know what puts `{shown}` at the key `{text}`");
                    self.mentions.add(name, Site::Blocked(reason));
                }
            }
        }
    }

    /// The keys of the composed config that no config file has at their path: those of a copy,
    /// of a dataclass and of the arguments of a call.
    fn composed(&mut self) {
        let Some(wanted) = self.mentions.wanted else {
            return;
        };
        let composition = &self.scope.composition;
        let mut found: Vec<(Vec<String>, &ComposedNode)> = Vec::new();
        composition.root.walk(&mut Vec::new(), &mut |path, node| {
            if node.entry(wanted).is_some() {
                found.push((path.to_vec(), node));
            }
        });
        for (path, node) in found {
            let ComposedKind::Mapping(mapping) = &node.kind else {
                continue;
            };
            let name = key(&path, wanted);
            let class = mapping.class.as_ref().filter(|class| {
                let class = structured_class(self.mentions.db, self.mentions.python, class);
                class.is_some_and(|class| class.node.entry(wanted).is_some())
            });
            if let Some(class) = class {
                let reason = format!(
                    "`{wanted}` is a field of the dataclass `{}`, and hydrust does not change Python code",
                    class.name
                );
                self.mentions.add(name.clone(), Site::Blocked(reason));
            }
            let entry = mapping.entry(wanted).expect("the entry");
            if let Source::File { config, range } = entry.key_source
                && range != Range::default()
                && !matches!(
                    composition.config(config).document,
                    ConfigDocument::Python(_)
                )
            {
                let site = self.key_site(&composition.config(config).path, wanted, range);
                self.mentions.add(name.clone(), site);
            }
            if wanted != TARGET_KEY
                && let Some((_, target)) = mapping.target()
                && !is_dynamic(&target.text)
                && self.mentions.is_argument(&target.text, wanted)
            {
                let reason = format!(
                    "`{wanted}` is an argument of `{}`, and hydrust does not change Python code",
                    target.text
                );
                self.mentions.add(name, Site::Blocked(reason));
            }
        }
    }

    /// The interpolations from the root, and the groups in `${hydra:runtime.choices.group}`, in a
    /// file that the launch does not load.
    fn fragment(&mut self, path: &SystemPath, document: ConfigDocument) {
        let parsed = document.parsed(self.mentions.db);
        let Ok(content) = parsed.result() else {
            return;
        };
        for found in &content.interpolations {
            let range = found.interpolation.span;
            match &found.interpolation.kind {
                InterpolationKind::Key(names) if names.dots == 0 => {
                    self.interpolation(&[], names, &|_, range| Site::text(path, *range));
                }
                InterpolationKind::Resolver { .. } => {
                    let Some(text) = text_at(self.mentions.db, document, range) else {
                        continue;
                    };
                    let written = self.written(path, &RangedText { text, range });
                    self.choices(&written.text, 0, &|span| written.site(span));
                    if let Some(names) = key_argument(&written.text)
                        && names.dots == 0
                    {
                        self.interpolation(&[], &names, &|_, span| written.site(span.clone()));
                    }
                }
                _ => {}
            }
        }
    }

    fn launch_text(&mut self, text: &LaunchText) {
        let context = self.scope.context.as_ref();
        let primary = context.and_then(|context| context.primary_config.as_deref());
        for name in &text.config_names {
            let path = normalize_config_path(strip_extension(&name.text));
            if self.mentions.wanted.is_none() || primary == Some(path.as_str()) {
                let span = 0..name.text.len();
                self.config_path("", &name.text, span, true, &|span| name.site(span));
            }
        }
        for item in &text.overrides {
            self.override_text(&item.text, &|span| item.site(span));
        }
    }

    /// The names in the override `text`.
    fn override_text(&mut self, text: &str, site: &dyn Fn(Span<usize>) -> Site) {
        let Ok(item) = Override::parse(text) else {
            return;
        };
        let start = text.len() - text.trim_start_matches(['+', '~']).len();
        let end = text.find('=').unwrap_or(text.len());
        let key_text = &text[start..end];
        let value = text.get(end + 1..).unwrap_or_default();
        let is_dict = value.trim_start().starts_with('{');
        let group = item.key.trim_matches('/');
        let has_group = self.scope.search_path.has_group(self.mentions.db, group);
        let is_group = has_group && !is_dict && !is_hydra_key(group);
        let is_any = self.mentions.wanted.is_none();

        if is_group || is_any && is_group_key(&item.key) {
            self.choice_key(text, span_in(text, key_text), site);
            for option in options(value) {
                let is_name = !option.is_empty()
                    && !option.eq_ignore_ascii_case("null")
                    && !has_wildcard(option)
                    && !option.contains(['$', '(', '{']);
                if is_name {
                    let span = span_in(text, option);
                    self.config_path(group, text, span, true, site);
                }
            }
        }
        if is_group {
            return;
        }
        let mut path = Vec::new();
        for part in item_keys(key_text.split('@').next().unwrap_or_default()) {
            if self.wants(part) && !(is_any && is_group_key(&item.key)) {
                self.mentions
                    .add(key(&path, part), site(span_in(text, part)));
            }
            path.push(part.to_string());
        }
        if item.kind != OverrideKind::Delete {
            self.override_value(&mut path, text, value, site);
        }
    }

    /// The keys and the interpolations in `value`, a part of the override `text`.
    fn override_value(
        &mut self,
        path: &mut Vec<String>,
        text: &str,
        value: &str,
        site: &dyn Fn(Span<usize>) -> Site,
    ) {
        let value = value.trim();
        let inner = |open: char, close: char| value.strip_prefix(open)?.strip_suffix(close);
        if let Some(entries) = inner('{', '}') {
            for entry in split_top_level(entries, ',') {
                let Some((name, value)) = entry.split_once(':') else {
                    continue;
                };
                let name = unquote(name.trim());
                if self.wants(name) {
                    self.mentions
                        .add(key(path, name), site(span_in(text, name)));
                }
                path.push(name.to_string());
                self.override_value(path, text, value, site);
                path.pop();
            }
        } else if let Some(items) = inner('[', ']') {
            for (index, item) in split_top_level(items, ',').into_iter().enumerate() {
                path.push(index.to_string());
                self.override_value(path, text, item, site);
                path.pop();
            }
        } else {
            self.text_interpolations(path, text, span_in(text, value), site);
        }
    }
}

/// The options that `value`, the value of a group override, can select.
fn options(value: &str) -> Vec<&str> {
    let trimmed = value.trim();
    let list = match option_list(trimmed) {
        Some(_) => &trimmed[1..trimmed.len() - 1],
        None if sweep_function(trimmed).is_some() => trimmed
            .split_once('(')
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .unwrap_or_default(),
        None => trimmed,
    };
    split_top_level(list, ',')
        .into_iter()
        .map(|option| unquote(option.trim()))
        .collect()
}

/// The keys of an override key: `a`, `b` and `0` for `a.b[0]`.
fn item_keys(key: &str) -> impl Iterator<Item = &str> {
    key.split(['.', '[', ']']).filter(|part| !part.is_empty())
}

fn key(parent: &[String], name: &str) -> Name {
    let mut path = parent.to_vec();
    path.push(name.to_string());
    Name::Key(path)
}

fn keys(package: &str) -> Vec<String> {
    let parts = package.split('.').filter(|_| !package.is_empty());
    parts.map(str::to_string).collect()
}

fn is_dynamic(text: &str) -> bool {
    text == MISSING || text.contains("${")
}

fn text_at(db: &HydraDatabase, document: ConfigDocument, range: Range) -> Option<String> {
    let text = document.text(db);
    let line = text.lines().nth(range.start.line as usize)?;
    let byte = |column: u32| utf16_col_to_byte_offset(line, column as usize);
    (range.start.line == range.end.line)
        .then(|| line[byte(range.start.character)..byte(range.end.character)].to_string())
}
