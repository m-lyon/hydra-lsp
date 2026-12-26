//! The configs that `ConfigStore` calls store: those that the code of a launch and its imports run, and those of the whole workspace.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use ruff_db::files::{File, system_path_to_file};
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextSize};
use tower_lsp::lsp_types::Range;

use super::entry::{EntryCode, EntryPoint};
use super::inferred::{Scope, compose_calls, function_name, is_within, mentions, python_files};
use super::installed::{InstalledPackage, installed_package, is_read};
use super::launch::strip_extension;
use super::parent_group;
use super::python_names::{Literal, PythonNames, argument, has_unpacking};
use super::store_object::{is_store_call, module_at, packages};
use crate::compose::{ComposedKind, ComposedNode, PythonLocation, config_node};
use crate::python::environment::{PythonConfig, site_packages};
use crate::python::modules::{ImportedModule, imported_module};
use crate::python::reachable::parsed_file_for_config;
use crate::python::structured_config::PythonModule;
use crate::yaml::{
    ConfigNode, DEFAULTS_KEY, DefaultsList, PackageHeader, defaults_list, normalize_config_path,
};

/// A call that stores a config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreCall {
    pub location: PythonLocation,
    /// From the workspace root, with `/` separators.
    shown_path: String,
}

impl fmt::Display for StoreCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let line = self.location.range.start.line + 1;
        write!(f, "{}:{line}", self.shown_path)
    }
}

/// A config that a call stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredConfig {
    /// The group and the name, such as `db/mysql`.
    pub config_path: String,
    pub package: Option<PackageHeader>,
    pub call: StoreCall,
    /// The dataclass that the config is made of.
    pub class: Option<PythonLocation>,
    /// `None` if hydrust cannot read it.
    pub node: Option<ComposedNode>,
    /// `node` as a YAML file writes it.
    pub tree: Option<ConfigNode>,
    pub defaults: Option<DefaultsList>,
}

impl StoredConfig {
    /// Where the content of the config is: its dataclass, else the call.
    pub fn definition(&self) -> &PythonLocation {
        self.class.as_ref().unwrap_or(&self.call.location)
    }
}

/// A call whose group or name hydrust cannot read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnreadCall {
    call: StoreCall,
    group: Option<String>,
    name: Option<String>,
}

impl UnreadCall {
    fn can_store(&self, config_path: &str) -> bool {
        let name = config_path.rsplit('/').next();
        self.group
            .as_deref()
            .is_none_or(|group| group == parent_group(config_path))
            && self.name.as_deref().is_none_or(|own| Some(own) == name)
    }
}

/// When a statement runs, from what hydrust can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Time {
    /// In its place in the file.
    InOrder,
    /// In its place in the file, or never. For a file that an earlier import can have run, also
    /// before its place.
    Maybe,
    /// The function that holds it can run at any time.
    Unordered,
}

/// A call that can give a config.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    config: Arc<StoredConfig>,
    /// The start of the block of statements that holds the call.
    block: TextSize,
    time: Time,
    /// Whether an import that always runs loads the file of the call.
    is_imported: bool,
}

/// The configs that a set of `store` calls gives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigStore {
    /// The calls that can give each config. Hydra uses only one of them.
    configs: BTreeMap<String, Vec<Candidate>>,
    unread: Vec<UnreadCall>,
    /// Every call of the workspace, for a config that this store does not have.
    workspace: Option<Arc<ConfigStore>>,
    /// The file of the launch, from the workspace root. Empty for the store of the workspace.
    entry: String,
    /// Whether `ConfigStore` support is off.
    is_off: bool,
    /// The imported modules whose installed packages are not searched yet. They can store any
    /// config.
    unsearched: BTreeSet<String>,
}

/// What a [`ConfigStore`] has for a config path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stored {
    Config(Arc<StoredConfig>),
    /// Several calls store the config, and hydrust does not know which one is the last.
    Several(Vec<Arc<StoredConfig>>),
    /// hydrust does not know if the code of the launch runs the calls.
    NotImported {
        configs: Vec<Arc<StoredConfig>>,
        /// The file of the launch.
        entry: String,
    },
    /// The call has a group or a name that hydrust cannot read, and it can store the config.
    Possible(StoreCall),
    /// The search of the installed packages still runs. The configs are those of the other code.
    NotSearched(Vec<Arc<StoredConfig>>),
}

impl Stored {
    /// The configs that it can be, of those that hydrust can read.
    pub(crate) fn into_configs(self) -> Vec<Arc<StoredConfig>> {
        match self {
            Self::Config(config) => vec![config],
            Self::Several(configs)
            | Self::NotImported { configs, .. }
            | Self::NotSearched(configs) => configs,
            Self::Possible(_) => Vec::new(),
        }
    }
}

impl ConfigStore {
    pub(crate) fn is_off(&self) -> bool {
        self.is_off
    }

    pub(super) fn unsearched(&self) -> &BTreeSet<String> {
        &self.unsearched
    }

    /// Whether the search of the installed packages can add configs, or replace them.
    pub(crate) fn can_change(&self) -> bool {
        !self.unsearched.is_empty()
    }

    pub(crate) fn find(&self, config_path: &str) -> Option<Stored> {
        let found = self.find_searched(config_path);
        if self.can_change() {
            let configs = found.map_or(Vec::new(), Stored::into_configs);
            return Some(Stored::NotSearched(configs));
        }
        found
    }

    fn find_searched(&self, config_path: &str) -> Option<Stored> {
        let config_path = strip_extension(config_path);
        let not_imported = |configs| Stored::NotImported {
            configs,
            entry: self.entry.clone(),
        };
        let configs: Vec<Arc<StoredConfig>> = self
            .configs
            .get(config_path)
            .into_iter()
            .flatten()
            .map(|candidate| candidate.config.clone())
            .collect();
        match configs.as_slice() {
            [] => {}
            [config] if self.configs[config_path][0].is_imported => {
                return Some(Stored::Config(config.clone()));
            }
            [_] => return Some(not_imported(configs)),
            _ => return Some(Stored::Several(configs)),
        }
        let unread = self.unread.iter();
        if let Some(unread) = unread.into_iter().find(|call| call.can_store(config_path)) {
            return Some(Stored::Possible(unread.call.clone()));
        }
        Some(match self.workspace.as_ref()?.find(config_path)? {
            Stored::Config(config) => not_imported(vec![config]),
            Stored::Several(configs) | Stored::NotImported { configs, .. } => not_imported(configs),
            other => other,
        })
    }

    pub(crate) fn has_group(&self, group: &str) -> bool {
        let prefix = format!("{group}/");
        !group.is_empty()
            && self.configs.iter().any(|(path, candidates)| {
                path.starts_with(&prefix) && candidates.iter().any(|found| found.is_imported)
            })
    }

    pub(crate) fn can_have_group(&self, group: &str) -> bool {
        let prefix = format!("{group}/");
        !group.is_empty() && self.configs.keys().any(|path| path.starts_with(&prefix))
            || self.unread.iter().any(|unread| {
                unread.group.as_deref().is_none_or(|stored| {
                    stored == group
                        || stored
                            .strip_prefix(group)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            })
            || self
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.can_have_group(group))
    }

    /// The names of the configs of `group`.
    pub(crate) fn options(&self, group: &str) -> impl Iterator<Item = &str> {
        let prefix = format!("{}/", normalize_config_path(group));
        self.configs
            .iter()
            .filter(|(_, candidates)| candidates.iter().any(|found| found.is_imported))
            .filter_map(move |(path, _)| path.strip_prefix(&prefix))
            .filter(|name| !name.contains('/'))
    }

    /// Whether the code of two launches stores the same configs.
    pub(super) fn has_same_configs(&self, other: &Self) -> bool {
        self.configs == other.configs && self.unread == other.unread
    }

    /// Add a call that runs after the calls of this store. Returns whether it replaces a call
    /// that a later import can run again.
    fn add(&mut self, candidate: Candidate) -> bool {
        let path = candidate.config.config_path.clone();
        let known = self.configs.entry(path).or_default();
        let location = &candidate.config.call.location;
        let replaces_maybe = candidate.time == Time::InOrder
            && known.iter().any(|earlier| earlier.time == Time::Maybe);
        known.retain(|earlier| {
            let is_same_block = earlier.block == candidate.block
                && earlier.config.call.location.file == location.file;
            let is_replaced = candidate.time == Time::InOrder && earlier.time != Time::Unordered;
            !is_same_block && !is_replaced
        });
        known.push(candidate);
        replaces_maybe
    }

    /// Set that the functions which hold a call ran before now, or do not run.
    fn end_functions(&mut self) {
        for candidate in self.configs.values_mut().flatten() {
            candidate.time = candidate.time.min(Time::Maybe);
        }
    }

    /// Keep one of the calls that give an equal config.
    fn merge_equal(&mut self) {
        for candidates in self.configs.values_mut() {
            let mut kept: Vec<Candidate> = Vec::new();
            for candidate in candidates.drain(..) {
                let same = kept
                    .iter_mut()
                    .find(|known| is_equal(&known.config, &candidate.config));
                match same {
                    Some(known) => known.is_imported |= candidate.is_imported,
                    None => kept.push(candidate),
                }
            }
            *candidates = kept;
        }
    }
}

fn is_equal(one: &StoredConfig, other: &StoredConfig) -> bool {
    let package = |config: &StoredConfig| {
        let header = config.package.as_ref();
        header.map(|header| header.package.clone())
    };
    one.class.is_some()
        && one.class == other.class
        && one.node == other.node
        && package(one) == package(other)
}

/// Every call of the workspace of `python`, as if each one runs.
#[salsa::tracked(returns(clone))]
pub(crate) fn workspace_store(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Arc<ConfigStore> {
    let mut store = ConfigStore::default();
    for file in python_files(db, python).iter() {
        if !mentions(db, *file, ".store") {
            continue;
        }
        for step in file_steps(db, python, *file).iter() {
            match &step.action {
                Action::Import(_) => {}
                Action::Store { config, block } => {
                    store.add(Candidate {
                        config: config.clone(),
                        block: *block,
                        time: Time::Unordered,
                        is_imported: true,
                    });
                }
                Action::UnreadStore(call) => store.unread.push(call.clone()),
            }
        }
    }
    store.merge_equal();
    Arc::new(store)
}

#[salsa::interned]
struct EntryKey {
    #[returns(ref)]
    entry: EntryPoint,
}

/// The configs that the code of a launch stores before the launch: the code itself, and the
/// files that it imports.
pub(super) fn launch_store(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    entry: &EntryPoint,
) -> Arc<ConfigStore> {
    if !python.reads_config_store(db) {
        return Arc::new(ConfigStore {
            is_off: true,
            ..ConfigStore::default()
        });
    }
    entry_store(db, python, EntryKey::new(db, entry.clone()))
}

#[salsa::tracked(returns(clone))]
fn entry_store<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: EntryKey<'db>,
) -> Arc<ConfigStore> {
    let entry = key.entry(db);
    let mut store = match system_path_to_file(db, &entry.path) {
        Ok(file) => Execution::new(db, python, entry, file).run(),
        Err(_) => ConfigStore::default(),
    };
    store.merge_equal();
    store.entry = shown_path(db, python, &entry.path);
    store.workspace = Some(workspace_store(db, python));
    Arc::new(store)
}

fn shown_path(db: &dyn ty_python_semantic::Db, python: PythonConfig, path: &SystemPath) -> String {
    let packages = site_packages(db, python).iter();
    packages
        .chain([python.workspace_root(db)])
        .find_map(|root| path.strip_prefix(root).ok())
        .unwrap_or(path)
        .as_str()
        .replace('\\', "/")
}

/// One file that runs.
struct Frame {
    steps: Vec<(Step, Time)>,
    next: usize,
    path: SystemPathBuf,
    /// The installed package of the file.
    package: Option<Arc<InstalledPackage>>,
    time: Time,
    is_imported: bool,
}

/// A file that runs, or one that runs when nothing is above it.
enum Task {
    Run(Frame),
    Enter {
        file: File,
        package: Option<Arc<InstalledPackage>>,
        time: Time,
        is_imported: bool,
    },
    /// The call of the function that starts the launch.
    Call,
}

/// Runs the imports and the `store` calls of a launch in the order in which Python runs them.
struct Execution<'db> {
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    /// Python also imports from the directory of a script.
    script_directory: SystemPathBuf,
    /// The top-level package of the entry point.
    package: Option<String>,
    imported: HashSet<File>,
    /// The files that an import can have run, with the time of the import and the value of
    /// `replaced` then.
    maybe_imported: HashMap<File, (Time, usize)>,
    /// How many calls replaced a call that an import can run again.
    replaced: usize,
    tasks: Vec<Task>,
    store: ConfigStore,
}

impl<'db> Execution<'db> {
    fn new(
        db: &'db dyn ty_python_semantic::Db,
        python: PythonConfig,
        entry: &EntryPoint,
        file: File,
    ) -> Self {
        let directory = entry.path.parent().unwrap_or(&entry.path);
        let packages: Vec<&SystemPath> = packages(db, directory).collect();
        let mut execution = Self {
            db,
            python,
            script_directory: directory.to_path_buf(),
            package: packages
                .last()
                .and_then(|package| package.file_name())
                .map(str::to_string),
            imported: HashSet::from([file]),
            maybe_imported: HashMap::new(),
            replaced: 0,
            tasks: Vec::new(),
            store: ConfigStore::default(),
        };
        let [module, function] = entry_steps(db, python, entry, file);
        let run = |steps| {
            Task::Run(Frame {
                steps,
                next: 0,
                path: entry.path.clone(),
                package: None,
                time: Time::InOrder,
                is_imported: true,
            })
        };
        execution.tasks = vec![run(function), Task::Call, run(module)];
        for package in packages {
            if let Ok(file) = system_path_to_file(db, package.join("__init__.py")) {
                execution.tasks.push(Task::Enter {
                    file,
                    package: None,
                    time: Time::InOrder,
                    is_imported: true,
                });
            }
        }
        execution
    }

    fn run(mut self) -> ConfigStore {
        while let Some(task) = self.tasks.last_mut() {
            let frame = match task {
                Task::Run(frame) => frame,
                Task::Call => {
                    self.tasks.pop();
                    self.store.end_functions();
                    continue;
                }
                Task::Enter {
                    file,
                    package,
                    time,
                    is_imported,
                } => {
                    let (file, time, is_imported) = (*file, *time, *is_imported);
                    let package = package.take();
                    self.tasks.pop();
                    self.enter(file, package, time, is_imported);
                    continue;
                }
            };
            let Some((step, time)) = frame.steps.get(frame.next).cloned() else {
                self.tasks.pop();
                continue;
            };
            frame.next += 1;
            let is_imported = frame.is_imported;
            let is_run = is_imported && time == Time::InOrder;
            let time = time.max(frame.time);
            match step.action {
                Action::Import(import) => {
                    let (path, package) = (frame.path.clone(), frame.package.clone());
                    let files = self.files_of(&import, &path, package);
                    let tasks = files.into_iter().map(|(file, package)| Task::Enter {
                        file,
                        package,
                        time,
                        is_imported: is_run,
                    });
                    self.tasks.extend(tasks.rev());
                }
                Action::Store { config, block } => {
                    let candidate = Candidate {
                        config,
                        block,
                        time,
                        is_imported,
                    };
                    self.replaced += usize::from(self.store.add(candidate));
                }
                Action::UnreadStore(call) => self.store.unread.push(call),
            }
        }
        self.store
    }

    /// Run `file` for an import at `time`. `is_imported` is whether the import always runs.
    fn enter(
        &mut self,
        file: File,
        package: Option<Arc<InstalledPackage>>,
        time: Time,
        is_imported: bool,
    ) {
        if self.imported.contains(&file) {
            return;
        }
        let earlier = self.maybe_imported.get(&file).copied();
        let time = if is_imported {
            self.imported.insert(file);
            earlier.map_or(time, |_| Time::Maybe)
        } else {
            let is_known = earlier.is_some_and(|(earlier, replaced)| {
                earlier == Time::Unordered || (earlier == time && replaced == self.replaced)
            });
            if is_known {
                return;
            }
            self.maybe_imported.insert(file, (time, self.replaced));
            time
        };
        let Some(path) = file.path(self.db).as_system_path() else {
            return;
        };
        let steps = file_steps(self.db, self.python, file);
        let steps = steps.iter().filter(|step| !step.is_script_only);
        self.tasks.push(Task::Run(Frame {
            steps: steps.map(|step| (step.clone(), step.time())).collect(),
            next: 0,
            path: path.to_path_buf(),
            package,
            time,
            is_imported,
        }));
    }

    /// The files that `import` runs in the file `importer` of `package`, each with its
    /// installed package.
    fn files_of(
        &mut self,
        import: &Import,
        importer: &SystemPath,
        package: Option<Arc<InstalledPackage>>,
    ) -> Vec<(File, Option<Arc<InstalledPackage>>)> {
        if let Some(package) = package {
            let files = package.files_of(self.db, import, importer).into_iter();
            return files
                .filter(|file| package.can_store(*file))
                .map(|file| (file, Some(package.clone())))
                .collect();
        }
        let names = import.names();
        let own = self.package.clone();
        let own = own.as_deref();
        let (db, python) = (self.db, self.python);
        let find = |module: &str| imported_module(db, python, module, own);
        if import.level > 0 || names.first().is_some_and(|top| find(top).is_none()) {
            let files = import.files_from(self.db, importer, &self.script_directory);
            return files.into_iter().map(|file| (file, None)).collect();
        }
        let is_searching = self.python.is_searching_packages(self.db);
        let module = names.join(".");
        let mut installed = None;
        let mut files = Vec::new();
        for count in 1..=names.len() {
            match find(&names[..count].join(".")) {
                Some(ImportedModule::Own(file)) => files.push((file, None)),
                Some(ImportedModule::Installed(_)) if is_searching => {
                    if is_read(&module) {
                        self.store.unsearched.insert(module.clone());
                    }
                }
                Some(ImportedModule::Installed(file)) => {
                    let package = installed
                        .get_or_insert_with(|| installed_package(self.db, self.python, &module));
                    if package.can_store(file) {
                        files.push((file, Some(package.clone())));
                    }
                }
                Some(ImportedModule::NotRead) | None => {}
            }
        }
        files
    }
}

/// The steps of the file that starts the launch, up to the launch: those of the module, and
/// those of the function that calls `compose`.
fn entry_steps(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    entry: &EntryPoint,
    file: File,
) -> [Vec<(Step, Time)>; 2] {
    let call = match &entry.code {
        EntryCode::Main => None,
        EntryCode::Compose(function) => compose_calls(db, python, file)
            .into_iter()
            .rfind(|call| call.is_in(function.as_deref())),
    };
    let caller = call.as_ref().and_then(|call| call.function.as_deref());
    let is_before = |step: &Step| call.as_ref().is_none_or(|call| step.start < call.start);
    let (mut module, mut function) = (Vec::new(), Vec::new());
    for step in file_steps(db, python, file).iter() {
        let own = step.function.as_deref();
        // The function of the call, and the functions around it.
        let is_around = own.is_some() && is_within(caller, own);
        let is_inside = caller.is_some() && is_within(own, caller);
        if (caller.is_none() || is_around || is_inside) && !is_before(step) {
            continue;
        }
        let time = match step.time() {
            Time::Unordered if is_around && step.is_conditional => Time::Maybe,
            Time::Unordered if is_around => Time::InOrder,
            time if step.is_script_only && caller.is_some() => time.max(Time::Maybe),
            time => time,
        };
        let steps = match is_around || is_inside {
            true => &mut function,
            false => &mut module,
        };
        steps.push((step.clone(), time));
    }
    [module, function]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Import {
    /// How many dots are before the name.
    level: u32,
    module: String,
}

impl Import {
    fn names(&self) -> Vec<&str> {
        self.module
            .split('.')
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// The files that the import runs in the file `importer`, if absolute names start in the
    /// directory `root`.
    pub(super) fn files_from(
        &self,
        db: &dyn ruff_db::Db,
        importer: &SystemPath,
        root: &SystemPath,
    ) -> Vec<File> {
        let base = match self.level {
            0 => Some(root),
            level => importer.ancestors().nth(level as usize),
        };
        let names = self.names();
        base.map_or(Vec::new(), |base| {
            (1..=names.len())
                .filter_map(|count| module_at(db, base, &names[..count]))
                .collect()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Action {
    Import(Import),
    Store {
        config: Arc<StoredConfig>,
        block: TextSize,
    },
    UnreadStore(UnreadCall),
}

/// An import or a `store` call of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Step {
    pub(super) action: Action,
    start: TextSize,
    function: Option<String>,
    /// Whether it is in a branch that does not always run.
    is_conditional: bool,
    /// Whether it is below `if __name__ == "__main__"`.
    pub(super) is_script_only: bool,
}

impl Step {
    fn time(&self) -> Time {
        if self.function.is_some() {
            Time::Unordered
        } else if self.is_conditional {
            Time::Maybe
        } else {
            Time::InOrder
        }
    }
}

/// The imports and the `store` calls of `file`, in their order in the file.
#[salsa::tracked(returns(clone))]
pub(super) fn file_steps(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> Arc<Vec<Step>> {
    let parsed = parsed_file_for_config(db, python, file);
    let Some(path) = file.path(db).as_system_path() else {
        return Arc::default();
    };
    let shown_path = shown_path(db, python, path);
    let mut finder = StepFinder {
        db,
        python,
        file,
        names: PythonNames::of(parsed.suite()),
        module: OnceCell::new(),
        call: |range| StoreCall {
            location: PythonLocation {
                file,
                path: path.to_path_buf(),
                range,
            },
            shown_path: shown_path.clone(),
        },
        block: TextSize::default(),
        scopes: Vec::new(),
        is_conditional: false,
        is_script_only: false,
        steps: Vec::new(),
    };
    finder.visit_body(parsed.suite());
    Arc::new(finder.steps)
}

struct StepFinder<'a, 'db, C> {
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
    names: PythonNames<'a>,
    /// Read for the first `store` call.
    module: OnceCell<Option<PythonModule<'db>>>,
    call: C,
    /// The start of the block of statements that is read.
    block: TextSize,
    scopes: Vec<Scope<'a>>,
    is_conditional: bool,
    is_script_only: bool,
    steps: Vec<Step>,
}

impl<'a, C: Fn(Range) -> StoreCall> StepFinder<'a, '_, C> {
    fn push(&mut self, start: TextSize, action: Action) {
        self.steps.push(Step {
            action,
            start,
            function: function_name(&self.scopes),
            is_conditional: self.is_conditional,
            is_script_only: self.is_script_only,
        });
    }

    fn import(&mut self, start: TextSize, level: u32, module: String) {
        self.push(start, Action::Import(Import { level, module }));
    }

    fn conditional_body(&mut self, body: &'a [Stmt]) {
        let around = std::mem::replace(&mut self.is_conditional, true);
        self.visit_body(body);
        self.is_conditional = around;
    }

    fn scope(&mut self, name: &'a str, is_function: bool, statement: &'a Stmt) {
        // A branch around a function does not say when the function runs.
        let around = self.is_conditional;
        self.is_conditional &= !is_function;
        self.scopes.push(Scope { name, is_function });
        visitor::walk_stmt(self, statement);
        self.scopes.pop();
        self.is_conditional = around;
    }

    fn if_statement(&mut self, statement: &'a ast::StmtIf) {
        self.visit_expr(&statement.test);
        let others = statement
            .elif_else_clauses
            .iter()
            .map(|clause| &clause.body);
        if is_type_checking(&statement.test) {
            for body in others {
                self.visit_body(body);
            }
        } else if is_script_test(&statement.test) {
            let around = std::mem::replace(&mut self.is_script_only, true);
            self.visit_body(&statement.body);
            self.is_script_only = around;
        } else {
            self.conditional_body(&statement.body);
            for body in others {
                self.conditional_body(body);
            }
        }
    }

    fn store(&mut self, call: &'a ast::ExprCall) {
        let read = || PythonModule::new(self.db, self.python, self.file);
        let Some(module) = self.module.get_or_init(read) else {
            return;
        };
        let text = |name, position| {
            let value = argument(call, name, position).filter(|_| !has_unpacking(call))?;
            self.names.literal(value)
        };
        let store_call = (self.call)(module.range(call.range()));
        let name = text("name", 0)
            .and_then(Literal::text)
            .map(|name| strip_extension(name).to_string());
        let group = if has_unpacking(call) {
            None
        } else if argument(call, "group", 2).is_none() {
            Some(String::new())
        } else {
            text("group", 2).map(|group| normalize_config_path(group.text().unwrap_or_default()))
        };
        let (Some(name), Some(group)) = (&name, &group) else {
            let unread = UnreadCall {
                call: store_call,
                group,
                name,
            };
            self.push(call.start(), Action::UnreadStore(unread));
            return;
        };
        let config_path = normalize_config_path(&format!("{group}/{name}"));
        let package_argument = argument(call, "package", 3);
        let package = package_argument.and_then(|package| {
            Some(PackageHeader {
                package: self.names.literal(package)?.text()?.to_string(),
                range: module.range(package.range()),
            })
        });
        let is_package_known =
            package_argument.is_none_or(|package| self.names.literal(package).is_some());
        let node = argument(call, "node", 1);
        let content = node
            .filter(|_| is_package_known)
            .map(|node| module.value(node))
            .filter(|node| matches!(node.kind, ComposedKind::Mapping(_)))
            .filter(|node| {
                node.get(DEFAULTS_KEY)
                    .is_none_or(|defaults| defaults.kind != ComposedKind::Other)
            });
        let tree = content.as_ref().map(config_node);
        let config = Arc::new(StoredConfig {
            config_path,
            package,
            call: store_call,
            class: node
                .and_then(|node| module.node_class(node))
                .map(|class| class.location.clone()),
            defaults: tree.as_ref().and_then(defaults_list),
            tree,
            node: content,
        });
        let block = self.block;
        self.push(call.start(), Action::Store { config, block });
    }
}

fn is_type_checking(test: &Expr) -> bool {
    match test {
        Expr::Name(name) => name.id.as_str() == "TYPE_CHECKING",
        Expr::Attribute(attribute) => attribute.attr.as_str() == "TYPE_CHECKING",
        _ => false,
    }
}

/// Whether `test` is `__name__ == "__main__"`.
fn is_script_test(test: &Expr) -> bool {
    let Expr::Compare(compare) = test else {
        return false;
    };
    *compare.ops == [ast::CmpOp::Eq]
        && matches!(
            &*compare.operands,
            [Expr::Name(name), Expr::StringLiteral(text)]
                if name.id.as_str() == "__name__" && text.value.to_str() == "__main__"
        )
}

impl<'a, C: Fn(Range) -> StoreCall> Visitor<'a> for StepFinder<'a, '_, C> {
    fn visit_body(&mut self, body: &'a [Stmt]) {
        let around = self.block;
        if let Some(first) = body.first() {
            self.block = first.start();
        }
        visitor::walk_body(self, body);
        self.block = around;
    }

    fn visit_stmt(&mut self, statement: &'a Stmt) {
        match statement {
            Stmt::Import(import) => {
                for alias in &import.names {
                    self.import(import.start(), 0, alias.name.to_string());
                }
            }
            Stmt::ImportFrom(import) => {
                let module = import.module.as_ref().map_or("", |module| module.as_str());
                self.import(import.start(), import.level, module.to_string());
                for alias in &import.names {
                    let submodule = format!("{module}.{}", alias.name);
                    self.import(import.start(), import.level, submodule);
                }
            }
            Stmt::FunctionDef(function) => self.scope(&function.name, true, statement),
            Stmt::ClassDef(class) => self.scope(&class.name, false, statement),
            Stmt::If(statement) => self.if_statement(statement),
            Stmt::Try(statement) => {
                self.visit_body(&statement.body);
                for ast::ExceptHandler::ExceptHandler(handler) in &statement.handlers {
                    self.conditional_body(&handler.body);
                }
                self.visit_body(&statement.orelse);
                self.visit_body(&statement.finalbody);
            }
            Stmt::For(_) | Stmt::While(_) | Stmt::Match(_) => {
                let around = std::mem::replace(&mut self.is_conditional, true);
                visitor::walk_stmt(self, statement);
                self.is_conditional = around;
            }
            _ => visitor::walk_stmt(self, statement),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        visitor::walk_expr(self, expr);
        if let Expr::Call(call) = expr
            && is_store_call(self.db, self.python, self.file, &self.scopes, &call.func)
        {
            self.store(call);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::python::test_support::test_db;

    /// Each stored config as `path @package line,line`, and each call that is not read as
    /// `? line`.
    fn stored(files: &[(&str, &str)]) -> Vec<String> {
        let fixture = Fixture::new();
        for (path, source) in files {
            fixture.write(path, source);
        }
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        let store = workspace_store(&db, python);
        let configs = store.configs.iter().map(|(path, configs)| {
            let package = configs[0].config.package.as_ref();
            let package = package.map_or(String::new(), |header| format!(" @{}", header.package));
            let calls: Vec<String> = configs.iter().map(|c| c.config.call.to_string()).collect();
            format!("{path}{package} {}", calls.join(" "))
        });
        let unread = store
            .unread
            .iter()
            .map(|unread| format!("? {}", unread.call));
        configs.chain(unread).collect()
    }

    const IMPORT: &str = "from hydra.core.config_store import ConfigStore\n";

    fn from_source(source: &str) -> Vec<String> {
        stored(&[("a.py", &format!("{IMPORT}{source}"))])
    }

    #[test]
    fn a_store_call_is_found_through_the_names_of_the_store() {
        for source in [
            "ConfigStore.instance().store(name='x', node={})\n",
            "ConfigStore.instance().store('x.yaml', {})\n",
            "ConfigStore().store('x', {})\n",
            "cs = ConfigStore.instance(); cs.store('x', {})\n",
            "def add(cs: ConfigStore): cs.store('x', {})\n",
        ] {
            assert_eq!(from_source(source), ["x a.py:2"], "{source}");
        }
        assert_eq!(
            stored(&[(
                "a.py",
                "import hydra.core.config_store as c\nc.ConfigStore.instance().store('x', {})\n"
            )]),
            ["x a.py:2"]
        );
        // Another object with a method `store`.
        assert_eq!(from_source("db = connect()\ndb.store('x', {})\n"), [""; 0]);
    }

    #[test]
    fn a_store_object_can_have_any_name() {
        for source in [
            "db = ConfigStore.instance()\ndb.store('x', {})\n",
            "a = b = ConfigStore.instance()\nb.store('x', {})\n",
            "cs = ConfigStore.instance(); registry = cs\nregistry.store('x', {})\n",
            "cs: ConfigStore = make()\ncs.store('x', {})\n",
            "def add(cs: 'ConfigStore'):\n    cs.store('x', {})\n",
            "cs = ConfigStore.instance()\ndef add(): cs.store('x', {})\ndef other(cs): ...\n",
            "cs = connect()\ndef add(cs: ConfigStore): cs.store('x', {})\n",
        ] {
            assert_eq!(from_source(source), ["x a.py:3"], "{source}");
        }
        // Another object with the name `cs`.
        for source in [
            "cs = ConfigStore.instance()\ncs = connect()\ncs.store('x', {})\n",
            "cs = ConfigStore.instance()\ndef add(cs): cs.store('x', {})\n",
            "a = b\nb = a\na.store('x', {})\n",
        ] {
            assert_eq!(from_source(source), [""; 0], "{source}");
        }
    }

    #[test]
    fn a_name_has_the_value_of_its_last_assignment() {
        let own = "cs = ConfigStore.instance()\n";
        for (source, line) in [
            (format!("{own}cs.store('x', {{}})\ncs = 1\n"), 3),
            (format!("cs = connect()\n{own}cs.store('x', {{}})\n"), 4),
            (
                format!("cs = connect()\ndef f():\n    {own}    cs.store('x', {{}})\n"),
                5,
            ),
            (
                format!("cs = None\nif FAST:\n    {own}cs.store('x', {{}})\n"),
                5,
            ),
            (
                format!("cs = connect()\nif FAST:\n    {own}    cs.store('x', {{}})\n"),
                5,
            ),
            (
                format!(
                    "cs = None\ndef f():\n    global cs\n    {own}def g(): cs.store('x', {{}})\n"
                ),
                6,
            ),
            (format!("{own}def f(cs=cs):\n    cs.store('x', {{}})\n"), 4),
            (
                format!("{own}f(lambda cs: 1, [cs for cs in y])\ncs.store('x', {{}})\n"),
                4,
            ),
        ] {
            assert_eq!(from_source(&source), [format!("x a.py:{line}")], "{source}");
        }
        for source in [
            format!("{own}cs = connect()\ncs.store('x', {{}})\n"),
            format!("{own}def f(cs): cs.store('x', {{}})\n"),
            format!("{own}if FAST:\n    cs = connect()\ncs.store('x', {{}})\n"),
            format!("{own}for i in y:\n    cs.store('x', {{}})\n    cs = connect()\n"),
            format!("{own}with connect() as cs:\n    cs.store('x', {{}})\n"),
            "a = b\nb = a\na.store('x', {})\n".to_string(),
        ] {
            assert_eq!(from_source(&source), [""; 0], "{source}");
        }
    }

    #[test]
    fn a_store_object_can_be_an_attribute() {
        let init = "    def __init__(self): self.db = ConfigStore.instance()\n";
        let add = "    def add(self): self.db.store('x', {})\n";
        for source in [
            format!("class A:\n{init}{add}"),
            format!("class A:\n    db = ConfigStore.instance()\n{add}"),
            format!("class A:\n    db: ConfigStore\n{add}"),
            format!("class A:\n    db: ConfigStore | None = None\n{add}"),
            format!("class A:\n    def __init__(self, cs: ConfigStore): self.db = cs\n{add}"),
            format!("class A:\n{init}A().db.store('x', {{}})\n"),
        ] {
            assert_eq!(from_source(&source), ["x a.py:4"], "{source}");
        }
        for source in [
            format!("class A:\n{init}class B(A):\n{add}"),
            format!("class A:\n{init}a = A()\na.db.store('x', {{}})\n"),
            format!("class A:\n{init}def f(a: A):\n    a.db.store('x', {{}})\n"),
        ] {
            assert_eq!(from_source(&source), ["x a.py:5"], "{source}");
        }
        // In a base class of another file.
        let base = format!("{IMPORT}class A:\n{init}");
        let child = format!("from base import A\nclass B(A):\n{add}");
        let files = [("base.py", base.as_str()), ("child.py", &child)];
        assert_eq!(stored(&files), ["x child.py:3"]);

        for source in [
            format!("class A:\n    def __init__(self, db): self.db = db\n{add}"),
            format!("class A:\n{init}    def reset(self): self.db = connect()\n{add}"),
            format!("class A:\n{init}class B:\n{add}"),
        ] {
            assert_eq!(from_source(&source), [""; 0], "{source}");
        }
    }

    #[test]
    fn a_store_object_can_come_from_another_file() {
        let made = format!("{IMPORT}cs = ConfigStore.instance()\n");
        for (init, user) in [
            ("", "from p.made import cs\ncs.store('x', {})\n"),
            ("", "from p.made import cs as db\ndb.store('x', {})\n"),
            ("", "from .made import cs\ncs.store('x', {})\n"),
            ("", "from . import made\nmade.cs.store('x', {})\n"),
            ("", "from p import made as m\nm.cs.store('x', {})\n"),
            ("", "import p.made\np.made.cs.store('x', {})\n"),
            ("", "import p.made as m\nm.cs.store('x', {})\n"),
            ("", "from .made import *\ncs.store('x', {})\n"),
            (
                "",
                "from .made import ConfigStore\nConfigStore.instance().store('x', {})\n",
            ),
            (
                "from .made import cs\n",
                "from p import cs\ncs.store('x', {})\n",
            ),
            (
                "from .made import *\n",
                "from . import cs\ncs.store('x', {})\n",
            ),
            (
                "from .made import cs as registry\n",
                "import p\np.registry.store('x', {})\n",
            ),
            (
                "from . import made\n",
                "from . import made\nmade.cs.store('x', {})\n",
            ),
            (
                "from p import made\n",
                "import p.made\np.made.cs.store('x', {})\n",
            ),
        ] {
            let files = [
                ("p/__init__.py", init),
                ("p/made.py", &made),
                ("p/user.py", user),
            ];
            assert_eq!(stored(&files), ["x p/user.py:2"], "{init}{user}");
        }
        // The files of a script directory below the workspace root.
        let files = [
            ("scripts/made.py", made.as_str()),
            (
                "scripts/p/user.py",
                "from made import cs\ncs.store('x', {})\n",
            ),
        ];
        assert_eq!(stored(&files), ["x scripts/p/user.py:2"]);

        for made in [
            "cs = connect()\n",
            "def f():\n    from hydra.core.config_store import ConfigStore\n    cs = ConfigStore.instance()\n",
            "from user import cs\n",
        ] {
            let user = "from made import cs\ncs.store('x', {})\n";
            let files = [("made.py", made), ("user.py", user)];
            assert_eq!(stored(&files), [""; 0], "{made}");
        }
    }

    #[test]
    fn the_group_and_the_package_are_read() {
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\nG = 'db/engine'\ncs.store('x', {}, G, 'a.b')\ncs.store(name='x', node={}, group='db', package='_global_')\n"
            ),
            ["db/engine/x @a.b a.py:4", "db/x @_global_ a.py:5"]
        );
    }

    #[test]
    fn a_name_that_code_builds_is_not_read() {
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\nfor i in range(2):\n    cs.store(f'x{i}', {})\ncs.store(**options)\ncs.store('y', {}, group=group())\n"
            ),
            ["? a.py:4", "? a.py:5", "? a.py:6"]
        );
    }

    #[test]
    fn the_last_call_of_a_block_replaces_the_earlier_ones() {
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\ncs.store('x', {})\ncs.store('x', {'a': 1})\n"
            ),
            ["x a.py:4"]
        );
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\nif fast:\n    cs.store('x', {})\nelse:\n    cs.store('x', {'a': 1})\n"
            ),
            ["x a.py:4 a.py:6"]
        );
    }

    #[test]
    fn two_files_that_store_the_same_dataclass_agree() {
        let schema = "from dataclasses import dataclass\n\n@dataclass\nclass A:\n    n: int = 1\n";
        let call = |node: &str| {
            format!("{IMPORT}from schema import A\nConfigStore.instance().store('x', {node})\n")
        };
        assert_eq!(
            stored(&[
                ("a.py", &call("A")),
                ("b.py", &call("A")),
                ("schema.py", schema)
            ]),
            ["x a.py:3"]
        );
        assert_eq!(
            stored(&[
                ("a.py", &call("A")),
                ("b.py", &call("A(n=2)")),
                ("schema.py", schema)
            ]),
            ["x a.py:3 b.py:3"]
        );
    }

    /// What the launch that `app.py` starts has for the config `x`: `path:line` for one
    /// config, and the calls after a mark for the rest.
    fn launched(code: EntryCode, files: &[(&str, &str)]) -> String {
        let fixture = Fixture::new();
        for (path, source) in files {
            fixture.write(path, source);
        }
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        let entry = EntryPoint {
            path: fixture.path("app.py"),
            code,
        };
        let calls = |configs: &[Arc<StoredConfig>]| {
            let calls: Vec<String> = configs.iter().map(|c| c.call.to_string()).collect();
            calls.join(" ")
        };
        match launch_store(&db, python, &entry).find("x") {
            None => "none".to_string(),
            Some(Stored::Config(config)) => config.call.to_string(),
            Some(Stored::Several(configs)) => format!("several {}", calls(&configs)),
            Some(Stored::NotImported { configs, .. }) => format!("? {}", calls(&configs)),
            Some(Stored::Possible(call)) => format!("possible {call}"),
            Some(Stored::NotSearched(configs)) => format!("not searched {}", calls(&configs)),
        }
    }

    /// A file that stores the config `x` on its line 2.
    const X: &str =
        "from hydra.core.config_store import ConfigStore\nConfigStore.instance().store('x', {})\n";

    fn from_main(files: &[(&str, &str)]) -> String {
        launched(EntryCode::Main, files)
    }

    #[test]
    fn a_config_comes_from_the_files_that_the_launch_imports() {
        for (app, path) in [
            ("import a\n", "a.py"),
            ("import p.a\n", "p/a.py"),
            ("import p.a\n", "p/__init__.py"),
            ("from p import a\n", "p/a.py"),
            ("from p.a import f\n", "p/a.py"),
            ("try:\n    import a\nexcept ImportError: ...\n", "a.py"),
        ] {
            let init = ("p/__init__.py", "");
            let files = [("app.py", app), init, (path, X)];
            assert_eq!(from_main(&files), format!("{path}:2"), "{app}");
        }
        // Through another file, and through a relative import.
        assert_eq!(
            from_main(&[
                ("app.py", "import p\n"),
                ("p/__init__.py", "from . import a\n"),
                ("p/a.py", "from .b import f\n"),
                ("p/b.py", X),
            ]),
            "p/b.py:2"
        );
    }

    #[test]
    fn a_config_that_no_import_reaches_is_only_possible() {
        for app in [
            "",
            "if FAST:\n    import a\n",
            "def later():\n    import a\n",
            "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    import a\n",
        ] {
            assert_eq!(
                from_main(&[("app.py", app), ("a.py", X)]),
                "? a.py:2",
                "{app}"
            );
        }
        assert_eq!(from_main(&[("app.py", "import a\n"), ("a.py", "")]), "none");
    }

    #[test]
    fn the_last_call_in_the_order_of_the_imports_wins() {
        let app = |app: &str| from_main(&[("app.py", app), ("a.py", X), ("b.py", X)]);
        assert_eq!(app("import a\nimport b\n"), "b.py:2");
        assert_eq!(app("import b\nimport a\n"), "a.py:2");
        // Python runs a file once.
        assert_eq!(app("import a\nimport b\nimport a\n"), "b.py:2");
        assert_eq!(app(&format!("{X}import a\n")), "a.py:2");
        assert_eq!(app(&format!("import a\n{X}")), "app.py:3");
        assert_eq!(
            app("import a\nif FAST:\n    import b\n"),
            "several a.py:2 b.py:2"
        );
    }

    #[test]
    fn the_file_of_a_package_runs_before_its_modules() {
        let init = format!("from . import b\n{X}");
        let files = [
            ("p/__init__.py", init.as_str()),
            ("p/a.py", ""),
            ("p/b.py", X),
        ];
        let app = |app| from_main(&[&[("app.py", app)], &files[..]].concat());
        assert_eq!(app("import p.a\n"), "p/__init__.py:3");
        assert_eq!(app("import p.b\n"), "p/__init__.py:3");
    }

    #[test]
    fn a_file_that_can_have_run_earlier_does_not_win() {
        let app = |app: &str| from_main(&[("app.py", app), ("a.py", X), ("b.py", X)]);
        assert_eq!(
            app("if FAST:\n    import a\nimport b\nimport a\n"),
            "several b.py:2 a.py:2"
        );
        assert_eq!(
            app("if FAST:\n    import a\nimport b\nif FAST:\n    import a\n"),
            "several b.py:2 a.py:2"
        );
    }

    #[test]
    fn a_compose_call_has_the_configs_that_are_stored_before_it() {
        let app = "from hydra import compose\n\ndef one():\n    import a\n    compose('c')\n\ndef two():\n    import b\n    compose('c')\n";
        let of = |function: &str| {
            let code = EntryCode::Compose(Some(function.to_string()));
            launched(code, &[("app.py", app), ("a.py", X), ("b.py", X)])
        };
        assert_eq!(of("one"), "a.py:2");
        assert_eq!(of("two"), "b.py:2");

        let app = "from hydra import compose\nimport a\ncompose('c')\nimport b\n";
        let files = [("app.py", app), ("a.py", X), ("b.py", X)];
        assert_eq!(launched(EntryCode::Compose(None), &files), "a.py:2");
    }
}
