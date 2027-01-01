//! The launches of the workspace, with a launch for each option of their groups.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::Arc;

use ruff_db::files::directory_listing;
use ruff_db::system::{SystemPath, SystemPathBuf};
use tower_lsp::lsp_types::{Position, Range};

use super::written::Written;
use crate::compose::{ComposedConfig, Composition, FoundConfig, Inclusion, Resolution};
use crate::compose::{ResolvedSearchPath, compose, in_hydra_group, override_key, resolve_default};
use crate::config::{
    ConfigDocument, ConfigId, ConfigSearchPath, Context, EditorOpen, EntryCode, EntryPoint,
    OpenDocuments, OpenSet, Override, OverrideKind, SearchPathRoot, VersionBase, config_name,
    parent_group, path_key, slashed, strip_extension, sweep_function,
};
use crate::context::{
    ProjectFile, TomlText, WildcardOptions, block_texts, file_contexts, is_launch_flag,
    load_project_file, located_arguments, long_flag,
};
use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::launch::{launch_texts, workspace_launches, yaml_files};
use crate::python::environment::PythonConfig;
use crate::yaml::{ContextDirectives, DefaultKind, RangedText, RunDirective, utf16_len};

/// The search stops here.
const MAX_SCOPES: usize = 5_000;

/// A launch, and the files that name its configs.
pub(super) struct Scope {
    /// The launches of one app have the same number: a name is the same in all of them.
    pub(super) app: usize,
    /// `None` for a file that no launch loads.
    pub(super) context: Option<Context>,
    pub(super) composition: Arc<Composition>,
    pub(super) search_path: ResolvedSearchPath,
    pub(super) texts: Vec<LaunchText>,
    /// The files of a config directory that the launch cannot load.
    pub(super) fragments: Vec<(SystemPathBuf, ConfigDocument)>,
}

/// Where a file declares a launch.
#[derive(Debug, Clone, Default)]
pub(super) struct LaunchText {
    pub(super) config_names: Vec<Written>,
    pub(super) overrides: Vec<Written>,
    /// The values of `--main` and `--compose`.
    pub(super) entries: Vec<Written>,
    /// The values of `--config-path` and `--config-dir`.
    pub(super) directories: Vec<Written>,
}

/// A group whose options are launches of their own.
struct Choice {
    context: Context,
    base: usize,
    group: String,
    key: String,
    /// The `+group=option` override that selects the option.
    added: Option<usize>,
}

struct Explorer<'a> {
    db: &'a HydraDatabase,
    python: PythonConfig,
    open: EditorOpen<'a>,
    /// A config with one of these texts can have a mention.
    wanted: &'a [&'a str],
    visit: &'a mut dyn FnMut(&Scope),
    visited: usize,
    /// A launch for each primary config and search path, by its context with no override.
    bases: Vec<Context>,
    base_ids: HashMap<Context, usize>,
    /// The configs that a launch loads: its base, the override key and [`chosen_name`].
    chosen: HashSet<(usize, String, String)>,
    loaded: HashSet<(usize, String)>,
    choices: Vec<Choice>,
    choice_keys: HashSet<(usize, String)>,
}

/// Call `visit` with each launch that can have a text of `wanted`. Breaks if there are too many.
/// `config` is the file of the cursor, if that is a config: a config directory that no launch
/// names is then of interest only if it has this file.
pub(super) fn visit_scopes(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    config: Option<&SystemPath>,
    wanted: &[&str],
    visit: &mut dyn FnMut(&Scope),
) -> ControlFlow<()> {
    let files = config_files(db, python, open);
    let mut explorer = Explorer {
        db,
        python,
        open: EditorOpen::new(db),
        wanted,
        visit,
        visited: 0,
        bases: Vec::new(),
        base_ids: HashMap::new(),
        chosen: HashSet::new(),
        loaded: HashSet::new(),
        choices: Vec::new(),
        choice_keys: HashSet::new(),
    };
    for (context, texts) in declared_launches(db, python, open, &files) {
        explorer.launch(context, texts)?;
    }
    explorer.launches_of_files(config, &files)?;
    explorer.options()?;
    explorer.other_files(&files)?;
    explorer.options()
}

/// Whether hydrust knows a launch that loads `path`. Call it with every scope of
/// [`visit_scopes`].
pub(super) fn loads(scope: &Scope, path: &SystemPath) -> bool {
    scope.composition.loads(path) || scope.fragments.iter().any(|(own, _)| own.as_path() == path)
}

/// The file `path` with no other config, for a file that no launch loads.
pub(super) fn document_scope(
    db: &HydraDatabase,
    python: PythonConfig,
    path: &SystemPath,
    document: ConfigDocument,
    app: usize,
) -> Option<Scope> {
    let parsed = document.parsed(db);
    let content = parsed.result().ok()?;
    let composition =
        Composition::of_document(document, path.to_path_buf(), content.tree.as_ref()?);
    let runs = content.context_directives.runs.iter();
    let shown = shown_path(db, python, path);
    Some(Scope {
        app,
        context: None,
        composition: Arc::new(composition),
        search_path: ResolvedSearchPath::from_directories([]),
        texts: runs.map(|run| directive_text(path, &shown, run)).collect(),
        fragments: Vec::new(),
    })
}

/// The open YAML files, then those of the workspace.
pub(super) fn config_files(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
) -> Vec<(SystemPathBuf, ConfigDocument)> {
    let documents = open.documents();
    let documents = documents.filter_map(|doc| {
        let path = doc.path(db)?.to_path_buf();
        Some((path, ConfigDocument::Open(doc)))
    });
    let files = yaml_files(db, python);
    let on_disk = files.iter().filter_map(|file| {
        let path = file.path(db).as_system_path()?;
        let is_open = open.open_document(path).is_some();
        (!is_open).then(|| (path.to_path_buf(), ConfigDocument::Disk(*file)))
    });
    documents.chain(on_disk).collect()
}

/// Every launch that the config files, the project file and the Python files declare, with the
/// texts that declare it.
pub(super) fn declared_launches(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
    files: &[(SystemPathBuf, ConfigDocument)],
) -> Vec<(Context, Vec<LaunchText>)> {
    let mut launches: Vec<(Context, Vec<LaunchText>)> = Vec::new();
    let mut known: HashMap<Context, usize> = HashMap::new();
    let mut add = |context: Context, text: LaunchText| {
        let index = *known.entry(context.clone()).or_insert_with(|| {
            launches.push((context, Vec::new()));
            launches.len() - 1
        });
        launches[index].1.push(text);
    };
    for (path, document) in files {
        if !document.text(db).contains("hydrust:") {
            continue;
        }
        let parsed = document.parsed(db);
        let Ok(content) = parsed.result() else {
            continue;
        };
        let shown = shown_path(db, python, path);
        for run in &content.context_directives.runs {
            let directives = ContextDirectives {
                runs: vec![run.clone()],
                fragment: None,
            };
            let wildcards = WildcardOptions::Expand;
            let found = file_contexts(db, python, open, None, wildcards, path, &directives);
            for found in found.contexts {
                if found.origin.directive.is_some() {
                    add(found.context, directive_text(path, &shown, run));
                }
            }
        }
    }

    let project = load_project_file(db, python.workspace_root(db)).unwrap_or(None);
    for (launch, text) in project
        .iter()
        .flat_map(|project| block_launches(db, python, project))
    {
        for (path, _) in files {
            let found = launch.file_contexts(db, python, open, WildcardOptions::Expand, path);
            for found in found.contexts {
                add(found.context, text.clone());
            }
        }
    }

    for (file, launch, texts) in launch_texts(db, python) {
        let written = |text: &RangedText| Written::in_python(db, python, file, text);
        let text = LaunchText {
            config_names: texts.config_name.iter().map(written).collect(),
            overrides: texts.overrides.iter().map(written).collect(),
            ..LaunchText::default()
        };
        add(launch.context, text);
    }
    launches
}

/// The contexts that the config files, the project file and the Python files declare, as
/// [`file_contexts`] gives them for each file.
pub(crate) fn declared_contexts(
    db: &HydraDatabase,
    python: PythonConfig,
    open: &OpenSet,
) -> Vec<Context> {
    let mut contexts: Vec<Context> = Vec::new();
    let mut known: HashSet<Context> = HashSet::new();
    let mut add = |context: Context| {
        if known.insert(context.clone()) {
            contexts.push(context);
        }
    };
    let project = load_project_file(db, python.workspace_root(db)).unwrap_or(None);
    let mut files = config_files(db, python, open);
    files.retain(|(_, document)| project.is_some() || document.text(db).contains("hydrust:"));

    let by_file_name = workspace_launches(db, python);
    let launches = by_file_name.values().flatten();
    let mut launches: Vec<_> = launches.filter(|it| it.problem.is_none()).collect();
    launches.sort_by_key(|launch| (&launch.call.path, launch.call.line));
    for launch in launches {
        let search_path = launch.context.resolve(db, python, open);
        match launch.context.primary_file(db, open, &search_path) {
            Some(primary) => files.push((primary.path, primary.document)),
            // `ConfigStore` can have the primary config.
            None => add(launch.context.clone()),
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    files.retain(|(path, _)| seen.insert(path_key(path)));
    let no_directives = ContextDirectives::default();
    for (path, document) in &files {
        let parsed = document.parsed(db);
        let directives = parsed
            .result()
            .map_or(&no_directives, |content| &content.context_directives);
        let wildcards = WildcardOptions::Expand;
        let project = project.as_ref();
        let found = file_contexts(db, python, open, project, wildcards, path, directives);
        found.contexts.into_iter().for_each(|it| add(it.context));
    }
    contexts
}

fn directive_text(path: &SystemPath, shown: &str, run: &RunDirective) -> LaunchText {
    let line = run.range.start.line;
    let start = run.range.end.character - 1 - utf16_len(&run.text);
    let mut text = LaunchText::default();
    let arguments = located_arguments(&run.text).unwrap_or_default();
    let mut arguments = arguments.into_iter().map(|argument| {
        let written: String = argument.iter().map(|(_, char)| char).collect();
        (written, argument)
    });
    let place = |argument: &[(usize, char)], skipped: usize| {
        let mut written = String::new();
        let mut characters = Vec::new();
        for (offset, character) in &argument[skipped..] {
            let column = start + utf16_len(&run.text[..*offset]);
            characters.push((written.len(), Position::new(line, column)));
            written.push(*character);
        }
        if written.is_empty() {
            return Written::unclear("", shown, Some(path), run.range);
        }
        Written::at(path, written, characters)
    };
    while let Some((written, argument)) = arguments.next() {
        let flag = match written.split_once('=') {
            Some((flag, _)) if flag.starts_with("--") => flag,
            _ => written.as_str(),
        };
        if !is_launch_flag(flag) {
            text.overrides.push(place(&argument, 0));
            continue;
        }
        let value = if flag.len() < written.len() {
            Some(place(&argument, flag.chars().count() + 1))
        } else {
            arguments.next().map(|(_, value)| place(&value, 0))
        };
        match long_flag(flag).unwrap_or(flag) {
            "--config-name" => text.config_names.extend(value),
            "--main" | "--compose" => text.entries.extend(value),
            "--config-path" | "--config-dir" => text.directories.extend(value),
            _ => {}
        }
    }
    text
}

/// Each launch of `project` as a project file of its own, with its texts.
fn block_launches(
    db: &HydraDatabase,
    python: PythonConfig,
    project: &ProjectFile,
) -> Vec<(ProjectFile, LaunchText)> {
    let Ok(file) = ruff_db::files::system_path_to_file(db, &project.path) else {
        return Vec::new();
    };
    let source = ruff_db::source::source_text(db, file);
    let source = source.as_str();
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(at, _)| at + 1))
        .collect();
    let shown = shown_path(db, python, &project.path);
    let position = |offset: usize| {
        let line = line_starts.partition_point(|start| *start <= offset) - 1;
        let column = utf16_len(&source[line_starts[line]..offset]);
        Position::new(line as u32, column)
    };
    let written = |text: &TomlText| match &text.span {
        Some(span) => {
            let characters = text.text.char_indices();
            let characters = characters.map(|(offset, _)| (offset, position(span.start + offset)));
            Written::at(&project.path, text.text.clone(), characters.collect())
        }
        None => {
            let start = position(text.start);
            let path = Some(project.path.as_path());
            Written::unclear(&text.text, &shown, path, Range::new(start, start))
        }
    };
    let blocks = project.blocks.iter().zip(block_texts(source));
    let launches = blocks.flat_map(|(block, texts)| {
        let config_names: Vec<Written> = texts.config_names.iter().map(written).collect();
        let entries: Vec<Written> = texts.entries.iter().map(written).collect();
        let directories: Vec<Written> = texts.directories.iter().map(written).collect();
        let launches = block.overrides.iter().zip(texts.overrides);
        launches
            .map(|(overrides, texts)| {
                let mut block = block.clone();
                block.overrides = vec![overrides.clone()];
                let launch = ProjectFile {
                    path: project.path.clone(),
                    blocks: vec![block],
                };
                let text = LaunchText {
                    config_names: config_names.clone(),
                    overrides: texts.iter().map(written).collect(),
                    entries: entries.clone(),
                    directories: directories.clone(),
                };
                (launch, text)
            })
            .collect::<Vec<_>>()
    });
    launches.collect()
}

impl Explorer<'_> {
    fn launch(&mut self, mut context: Context, texts: Vec<LaunchText>) -> ControlFlow<()> {
        // A sweep function gives no option, and Hydra composes the rest without it.
        context.overrides.retain(|item| {
            let value = item.value.as_deref();
            value.and_then(sweep_function).is_none()
        });
        let composition = compose(self.db, self.python, &context);
        self.scope(context, composition, texts, Vec::new())
    }

    fn scope(
        &mut self,
        context: Context,
        composition: Arc<Composition>,
        texts: Vec<LaunchText>,
        fragments: Vec<(SystemPathBuf, ConfigDocument)>,
    ) -> ControlFlow<()> {
        if self.visited == MAX_SCOPES {
            return ControlFlow::Break(());
        }
        self.visited += 1;
        let scope = Scope {
            app: self.base(&context),
            search_path: context.resolve(self.db, self.python, &self.open),
            context: Some(context),
            composition,
            texts,
            fragments,
        };
        (self.visit)(&scope);
        self.record(&scope);
        ControlFlow::Continue(())
    }

    fn base(&mut self, context: &Context) -> usize {
        let mut base = context.clone();
        base.overrides.clear();
        base.unexpanded_wildcards = false;
        *self.base_ids.entry(base).or_insert_with(|| {
            self.bases.push(context.clone());
            self.bases.len() - 1
        })
    }

    /// Record the configs of `scope`, and the groups that they select from.
    fn record(&mut self, scope: &Scope) {
        let context = scope.context.as_ref().expect("a launch");
        let base = scope.app;
        let composition = &scope.composition;
        let legacy = scope.search_path.version_base().loads_yml();
        for (index, config) in composition.configs.iter().enumerate() {
            self.loaded.insert((base, path_key(&config.path)));
            if let Inclusion::Override(index) = config.included_by {
                let item = &context.overrides[index];
                let group = item.key.trim_matches('/').to_string();
                let key = item.with_value("").to_string();
                self.chosen.insert((base, key.clone(), chosen_name(config)));
                self.add_choice(context, base, group, key, Some(index));
            }
            let Some(defaults) = config.defaults(self.db) else {
                continue;
            };
            let holder = parent_group(&config.config_path);
            for entry in &defaults.entries {
                let DefaultKind::Group(group) = &entry.kind else {
                    continue;
                };
                let path = group.group_path(holder);
                let is_dynamic = group.group.text.contains("${");
                if group.override_keyword.is_some() || is_dynamic || in_hydra_group(&path) {
                    continue;
                }
                let key = override_key(group, holder, &config.package, legacy);
                for other in &composition.configs {
                    if let Inclusion::Entry {
                        config,
                        entry: range,
                        ..
                    } = &other.included_by
                        && *config == ConfigId(index as u32)
                        && *range == entry.range
                    {
                        self.chosen.insert((base, key.clone(), chosen_name(other)));
                    }
                }
                self.add_choice(context, base, path, key, None);
            }
        }
    }

    fn add_choice(
        &mut self,
        context: &Context,
        base: usize,
        group: String,
        key: String,
        added: Option<usize>,
    ) {
        if self.choice_keys.insert((base, key.clone())) {
            self.choices.push(Choice {
                context: context.clone(),
                base,
                group,
                key,
                added,
            });
        }
    }

    /// Whether a launch of the config `document` can have a new mention.
    fn is_relevant(&self, document: ConfigDocument) -> bool {
        let text = document.text(self.db);
        self.has_wanted(&text) || text.contains("defaults:")
    }

    fn has_wanted(&self, text: &str) -> bool {
        self.wanted.iter().any(|wanted| text.contains(wanted))
    }

    /// Visit a launch for each option of each group that no launch selects.
    fn options(&mut self) -> ControlFlow<()> {
        let mut next = 0;
        while next < self.choices.len() {
            let choice = &self.choices[next];
            next += 1;
            let search_path = choice.context.resolve(self.db, self.python, &self.open);
            let is_wanted_group = choice
                .group
                .split('/')
                .any(|part| self.wanted.contains(&part));
            let mut launches = Vec::new();
            let store = search_path.store();
            let mut options = options_of(self.db, &search_path, &choice.group);
            options.extend(store.options(&choice.group).map(str::to_string));
            for option in options {
                let config_path = format!("{}/{option}", choice.group);
                let is_stored = store.find(&config_path).is_some();
                let (name, is_relevant) = match search_path.find(self.db, &self.open, &config_path)
                {
                    Some(FoundConfig::File(file)) => (
                        path_key(&file.path),
                        is_stored || self.is_relevant(file.document),
                    ),
                    Some(FoundConfig::Stored(_)) => (config_path, true),
                    None => continue,
                };
                let chosen = (choice.base, choice.key.clone(), name);
                let is_wanted = is_wanted_group || self.wanted.contains(&option.as_str());
                if self.chosen.contains(&chosen) || !(is_wanted || is_relevant) {
                    continue;
                }
                let mut context = choice.context.clone();
                match choice.added {
                    Some(index) => {
                        context.overrides[index] = context.overrides[index].with_value(&option);
                    }
                    None => {
                        let Ok(item) = Override::parse(&format!("{}={option}", choice.key)) else {
                            continue;
                        };
                        context.overrides.push(item);
                    }
                }
                launches.push(context);
            }
            for context in launches {
                self.launch(context, Vec::new())?;
            }
        }
        self.choices.clear();
        ControlFlow::Continue(())
    }

    /// Visit a launch for each file of a config directory that no launch loads, and that has the
    /// wanted text in its text or its group.
    fn other_files(&mut self, files: &[(SystemPathBuf, ConfigDocument)]) -> ControlFlow<()> {
        for base in 0..self.bases.len() {
            let context = self.bases[base].clone();
            let search_path = context.resolve(self.db, self.python, &self.open);
            let loads_yml = search_path.version_base().loads_yml();
            let mut fragments = Vec::new();
            for (path, document) in files {
                let mut directories = search_path.directories().iter().flatten();
                let Some(relative) = directories.find_map(|it| path.strip_prefix(it).ok()) else {
                    continue;
                };
                let mut groups = relative.parent().into_iter().flat_map(|it| it.components());
                let is_wanted = groups.any(|group| self.wanted.contains(&group.as_str()))
                    || self.has_wanted(&document.text(self.db));
                if self.loaded.contains(&(base, path_key(path))) || !is_wanted {
                    continue;
                }
                let relative = slashed(relative);
                let Some(config_path) = config_name(&relative, loads_yml) else {
                    continue;
                };
                if !self.is_launched(&context, config_path, path)? {
                    fragments.push((path.clone(), *document));
                }
            }
            if !fragments.is_empty() {
                let composition = compose(self.db, self.python, &context);
                self.scope(context, composition, Vec::new(), fragments)?;
            }
        }
        ControlFlow::Continue(())
    }

    /// Visit a launch of `context` that also loads the config `config_path`, the file `path`.
    fn is_launched(
        &mut self,
        context: &Context,
        config_path: &str,
        path: &SystemPath,
    ) -> ControlFlow<(), bool> {
        if in_hydra_group(config_path) {
            return ControlFlow::Continue(false);
        }
        let mut launches = Vec::new();
        match config_path.rsplit_once('/') {
            None => launches.push(Context {
                primary_config: Some(config_path.to_string()),
                overrides: Vec::new(),
                ..context.clone()
            }),
            Some((group, option)) => {
                for kind in [OverrideKind::Add, OverrideKind::Change] {
                    let mut context = context.clone();
                    context.overrides.push(Override {
                        kind,
                        key: group.to_string(),
                        package: None,
                        value: Some(option.to_string()),
                    });
                    launches.push(context);
                }
            }
        }
        for context in launches {
            let composition = compose(self.db, self.python, &context);
            if composition.loads(path) {
                self.scope(context, composition, Vec::new(), Vec::new())?;
                return ControlFlow::Continue(true);
            }
        }
        ControlFlow::Continue(false)
    }

    /// Visit a launch of each file with a defaults list that is in no config directory of a
    /// launch. The directory in which the list finds a config is then the config directory.
    fn launches_of_files(
        &mut self,
        config: Option<&SystemPath>,
        files: &[(SystemPathBuf, ConfigDocument)],
    ) -> ControlFlow<()> {
        let mut roots: Vec<SystemPathBuf> = Vec::new();
        for context in &self.bases {
            let search_path = context.resolve(self.db, self.python, &self.open);
            roots.extend(search_path.directories().iter().flatten().cloned());
        }
        if config.is_some_and(|config| roots.iter().any(|root| config.starts_with(root))) {
            return ControlFlow::Continue(());
        }
        let workspace = self.python.workspace_root(self.db).clone();
        // A primary config is above the groups, so it gives the directory first.
        let mut files: Vec<_> = files.iter().collect();
        files.sort_by_key(|(path, _)| (path.components().count(), path));
        for (path, document) in files {
            let key = path_key(path);
            // A launch can load a file outside its config directories: `-cn ../full/config`.
            let is_known = roots.iter().any(|root| path.starts_with(root))
                || self.loaded.iter().any(|(_, loaded)| *loaded == key);
            if is_known || !document.text(self.db).contains("defaults:") {
                continue;
            }
            let parsed = document.parsed(self.db);
            let defaults = parsed.result().ok().and_then(|it| it.defaults.clone());
            let Some(defaults) = defaults else {
                continue;
            };
            let above = path.ancestors().skip(1);
            let mut above = above.take_while(|root| root.starts_with(&workspace));
            let root = above.find(|root| {
                let search_path = ResolvedSearchPath::from_directories([root.to_path_buf()]);
                let Some(group) = search_path.group_of(path) else {
                    return false;
                };
                defaults.entries.iter().any(|entry| {
                    let found = resolve_default(self.db, &search_path, &self.open, &group, entry);
                    let mut found = found.iter();
                    found.any(|found| matches!(found.resolution, Resolution::Found(_)))
                })
            });
            let Some(root) = root else {
                continue;
            };
            roots.push(root.to_path_buf());
            if config.is_some_and(|config| !config.starts_with(root)) {
                continue;
            }
            let relative = slashed(path.strip_prefix(root).unwrap_or(path));
            let name = strip_extension(&relative);
            let context = Context {
                primary_config: Some(name.to_string()),
                search_path: ConfigSearchPath::new(vec![SearchPathRoot::Directory(
                    root.to_path_buf(),
                )]),
                overrides: Vec::new(),
                base_directory: workspace.clone(),
                // No code launches it.
                entry: EntryPoint {
                    path: root.join("__main__.py"),
                    code: EntryCode::Main,
                },
                version_base: VersionBase::Unknown,
                unexpanded_wildcards: false,
            };
            self.launch(context, Vec::new())?;
        }
        ControlFlow::Continue(())
    }
}

/// One Python file can store several configs, so its path does not identify a stored config.
fn chosen_name(config: &ComposedConfig) -> String {
    match config.document {
        ConfigDocument::Python(_) => config.config_path.clone(),
        _ => path_key(&config.path),
    }
}

/// The names of the config files of `group`.
pub(super) fn options_of(
    db: &HydraDatabase,
    search_path: &ResolvedSearchPath,
    group: &str,
) -> Vec<String> {
    let loads_yml = search_path.version_base().loads_yml();
    let mut options = Vec::new();
    for directory in search_path.directories().iter().flatten() {
        let directory = SystemPath::absolute(group, directory);
        let Ok(listing) = directory_listing(db, &directory) else {
            continue;
        };
        for (name, _) in listing.iter() {
            let Some(option) = config_name(name, loads_yml) else {
                continue;
            };
            if listing.entry_is_file(db, &directory, name) {
                options.push(option.to_string());
            }
        }
    }
    options
}
