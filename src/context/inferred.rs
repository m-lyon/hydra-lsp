//! The contexts that the Python files of the workspace state: `@hydra.main`, and `compose` after `initialize*`.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ruff_db::files::{File, directory_listing, system_path_to_file};
use ruff_db::source::{SourceText, line_index, source_text};
use ruff_db::system::{FileType, SystemPath, SystemPathBuf};
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_source_file::LineIndex;
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::Context;
use super::config_store::{Stored, launch_store, workspace_store};
use super::entry::{EntryCode, EntryPoint};
use super::installed::installed_package;
use super::launch::strip_extension;
use super::main_decorator::{HydraMain, is_hydra_main, read_decorator};
use super::overrides::Override;
use super::python_names::{OVERRIDES, PythonNames, argument, has_unpacking};
use super::reach::{Reach, reach};
use crate::compose::{
    ConfigSearchPath, OpenDocuments, SearchPathRoot, VersionBase, compose, same_path,
};
use crate::python::environment::PythonConfig;
use crate::python::reachable::parsed_file_for_config;
use crate::rules::DiagnosticRule;
use crate::yaml::inline_suppressions;

/// The scan stops here, for a workspace root such as a home directory.
const MAX_DIRECTORIES: usize = 10_000;

const SKIPPED_DIRECTORIES: [&str; 3] = ["__pycache__", "node_modules", "site-packages"];

/// A call in a Python file that states a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonCall {
    /// From the workspace root, with `/` separators.
    pub path: String,
    /// 1-based.
    pub line: u32,
    /// Whether the call is `@hydra.main`, whose user can add overrides on the command line.
    pub is_main: bool,
    /// The rules that an `ignore` comment on a line of the call turns off.
    pub ignored: BTreeSet<DiagnosticRule>,
}

impl fmt::Display for PythonCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.path, self.line)
    }
}

/// Why a call gives no context to the primary config that it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Problem {
    /// hydrust cannot read the overrides.
    Skipped(String),
    /// Hydra raises an error for the text of an override.
    Rejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PythonLaunch {
    pub(super) context: Context,
    pub(super) call: PythonCall,
    pub(super) problem: Option<Problem>,
}

/// Search the Python files of the workspace for launches, so that the result is in the cache
/// when a config needs it. Then search the installed packages that their entry points import. A
/// declared launch can use an entry point whose arguments hydrust cannot read.
///
/// Returns whether there are packages that the entry points did not have before.
pub(crate) fn search_python_files(db: &dyn ty_python_semantic::Db, python: PythonConfig) -> bool {
    workspace_launches(db, python);
    if !python.reads_config_store(db) {
        return false;
    }
    workspace_store(db, python);
    let mut unsearched = BTreeSet::new();
    for file in python_files(db, python).iter() {
        let Some(path) = file.path(db).as_system_path() else {
            continue;
        };
        for code in file_launches(db, python, *file).entry_codes() {
            let path = path.to_path_buf();
            let store = launch_store(db, python, &EntryPoint { path, code });
            unsearched.extend(store.unsearched().iter().cloned());
        }
    }
    for module in &unsearched {
        installed_package(db, python, module);
    }
    !unsearched.is_empty()
}

/// Whether a launch of the Python files has a primary config that no file has, and the search of
/// the installed packages can find it. The files that this launch loads are not known.
pub(crate) fn can_find_primary(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
) -> bool {
    workspace_launches(db, python)
        .values()
        .flatten()
        .filter(|launch| launch.problem.is_none())
        .any(|launch| can_find_primary_of(db, python, open, &launch.context))
}

pub(super) fn can_find_primary_of(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    context: &Context,
) -> bool {
    context.can_change(db, python) && {
        let search_path = context.resolve(db, python, open);
        context.primary_file(db, open, &search_path).is_none()
    }
}

/// The launches of the Python files whose primary config is the config file `path`.
pub(super) fn python_launches(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    path: &SystemPath,
) -> Vec<PythonLaunch> {
    let Some(file_name) = path.file_name() else {
        return Vec::new();
    };
    let by_file_name = workspace_launches(db, python);
    let named = by_file_name.get(file_name).into_iter().flatten();
    let named = named.filter(|launch| {
        let search_path = launch.context.resolve(db, python, open);
        launch
            .context
            .primary_file(db, open, &search_path)
            .is_some_and(|file| same_path(&file.path, path))
    });
    let stored = by_file_name.values().flatten().filter(|launch| {
        launch.problem.is_none() && is_loaded_by_stored(db, python, open, &launch.context, path)
    });
    let mut found: Vec<PythonLaunch> = Vec::new();
    for launch in named.chain(stored) {
        let same = found.iter_mut().find(|known| {
            known.problem.is_none()
                && launch.problem.is_none()
                && known.call.ignored == launch.call.ignored
                && known.context.is_same_launch(db, python, &launch.context)
        });
        match same {
            Some(known) if known.call.is_main && !launch.call.is_main => *known = launch.clone(),
            Some(_) => {}
            None => found.push(launch.clone()),
        }
    }
    found
}

/// Whether only `ConfigStore` has the primary config of `context`, and the launch loads the config
/// file `path`. The file then shows the diagnostics of the launch.
pub(super) fn is_loaded_by_stored(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    context: &Context,
    path: &SystemPath,
) -> bool {
    let Some(primary) = context.primary_config.as_deref() else {
        return false;
    };
    let store = launch_store(db, python, &context.entry);
    if store.find(primary).is_none() {
        return false;
    }
    let search_path = context.resolve(db, python, open);
    context.primary_file(db, open, &search_path).is_none()
        && matches!(search_path.find_stored(primary), Some(Stored::Config(_)))
        && reach(db, python, open, context, path) == Reach::Reached
        && !leaves_out(db, python, context, path)
}

/// Whether `context` is a valid launch that does not load the config file `path`. [`reach`] also
/// follows a default that an override replaces.
pub(super) fn leaves_out(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    context: &Context,
    path: &SystemPath,
) -> bool {
    let composition = compose(db, python, context);
    composition.is_composed() && composition.errors.is_empty() && !composition.loads(path)
}

/// The launches of every Python file of the workspace, by the file name of the primary
/// config. Equal contexts whose calls ignore the same rules count once.
#[salsa::tracked(returns(clone))]
fn workspace_launches(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Arc<HashMap<String, Vec<PythonLaunch>>> {
    let mut launches: Vec<PythonLaunch> = Vec::new();
    let mut seen: HashMap<(Context, BTreeSet<DiagnosticRule>), usize> = HashMap::new();
    for file in python_files(db, python).iter() {
        for launch in &file_launches(db, python, *file).launches {
            if launch.problem.is_none() {
                let key = (launch.context.clone(), launch.call.ignored.clone());
                if let Some(index) = seen.get(&key) {
                    let known = &mut launches[*index].call;
                    if known.is_main && !launch.call.is_main {
                        *known = launch.call.clone();
                    }
                    continue;
                }
                seen.insert(key, launches.len());
            }
            launches.push(launch.clone());
        }
    }
    let mut by_file_name: HashMap<String, Vec<PythonLaunch>> = HashMap::new();
    for launch in launches {
        let Some(primary) = &launch.context.primary_config else {
            continue;
        };
        let written = launch.context.version_base.file_name(primary);
        let file_name = written.rsplit('/').next().unwrap_or(&written).to_string();
        by_file_name.entry(file_name).or_default().push(launch);
    }
    Arc::new(by_file_name)
}

/// The Python files under the workspace root, closest first. Hidden and ignored
/// directories, virtual environments and symlinks are skipped.
#[salsa::tracked(returns(clone))]
pub(super) fn python_files(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Arc<Vec<File>> {
    let mut files = Vec::new();
    let mut pending: VecDeque<(SystemPathBuf, Vec<Arc<Gitignore>>)> =
        VecDeque::from([(python.workspace_root(db).clone(), Vec::new())]);
    let mut visited = 0;
    while let Some((directory, mut ignores)) = pending.pop_front() {
        let Ok(listing) = directory_listing(db, &directory) else {
            continue;
        };
        if ["pyvenv.cfg", "conda-meta"]
            .iter()
            .any(|marker| listing.file_type(marker).is_some())
        {
            continue;
        }
        visited += 1;
        if visited > MAX_DIRECTORIES {
            tracing::warn!(
                "Stopped the search for Hydra calls in Python files after {MAX_DIRECTORIES} directories"
            );
            break;
        }
        ignores.extend(gitignore_in(db, &directory).map(Arc::new));
        for (name, file_type) in listing.iter() {
            let path = directory.join(name);
            let is_directory = file_type == FileType::Directory;
            let wanted = match file_type {
                FileType::Directory => {
                    !name.starts_with('.') && !SKIPPED_DIRECTORIES.contains(&name)
                }
                FileType::File => name.ends_with(".py"),
                FileType::Symlink => false,
            };
            if !wanted || is_ignored(&ignores, &path, is_directory) {
                continue;
            }
            if is_directory {
                pending.push_back((path, ignores.clone()));
            } else if let Ok(file) = system_path_to_file(db, &path) {
                files.push(file);
            }
        }
    }
    Arc::new(files)
}

fn gitignore_in(db: &dyn ruff_db::Db, directory: &SystemPath) -> Option<Gitignore> {
    let file = system_path_to_file(db, directory.join(".gitignore")).ok()?;
    let mut builder = GitignoreBuilder::new(directory.as_std_path());
    for line in source_text(db, file).as_str().lines() {
        // A line that is not a valid glob ignores nothing.
        let _ = builder.add_line(None, line);
    }
    builder.build().ok()
}

fn is_ignored(ignores: &[Arc<Gitignore>], path: &SystemPath, is_directory: bool) -> bool {
    ignores
        .iter()
        .rev()
        .map(|ignore| ignore.matched(path.as_std_path(), is_directory))
        .find(|found| !found.is_none())
        .is_some_and(|found| matches!(found, Match::Ignore(_)))
}

/// Whether the Python file `file` contains `text`.
pub(super) fn mentions(db: &dyn ruff_db::Db, file: File, text: &str) -> bool {
    // `source_text` would keep the text of every Python file in memory.
    let _ = file.revision(db);
    file.path(db).as_system_path().is_some_and(|path| {
        db.system()
            .read_to_string(path)
            .is_ok_and(|content| content.contains(text))
    })
}

#[salsa::tracked(returns(clone))]
fn file_launches(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> Arc<FileLaunches> {
    let Some(path) = file.path(db).as_system_path() else {
        return Arc::default();
    };
    if !mentions(db, file, "hydra") {
        return Arc::default();
    }
    let parsed = parsed_file_for_config(db, python, file);
    let mut finder = LaunchFinder {
        names: PythonNames::of(parsed.suite()),
        path,
        base: python.workspace_root(db),
        text: source_text(db, file),
        lines: line_index(db, file),
        initialized: None,
        scopes: Vec::new(),
        found: FileLaunches::default(),
    };
    finder.visit_body(parsed.suite());
    Arc::new(finder.found)
}

/// What an `initialize*` call gives to the `compose` calls after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Initialized {
    pub(super) root: Option<SearchPathRoot>,
    pub(super) version_base: VersionBase,
}

/// A `compose` call, with what hydrust can read of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ComposeCall {
    /// `None` outside a function.
    pub(super) function: Option<String>,
    pub(super) start: TextSize,
    pub(super) initialized: Option<Initialized>,
    pub(super) config_name: Option<String>,
}

impl ComposeCall {
    /// Whether the call is in `function`, or outside every function for `None`.
    pub(super) fn is_in(&self, function: Option<&str>) -> bool {
        is_within(self.function.as_deref(), function)
    }
}

/// Whether the function `inner` is `outer`, or is nested in it.
pub(super) fn is_within(inner: Option<&str>, outer: Option<&str>) -> bool {
    match (inner, outer) {
        (None, None) => true,
        (Some(inner), Some(outer)) => inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.')),
        _ => false,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FileLaunches {
    launches: Vec<PythonLaunch>,
    compose_calls: Vec<ComposeCall>,
    has_main: bool,
}

impl FileLaunches {
    /// The code of every launch, also of one with arguments that hydrust cannot read.
    fn entry_codes(&self) -> BTreeSet<EntryCode> {
        let calls = self.compose_calls.iter();
        calls
            .map(|call| EntryCode::Compose(call.function.clone()))
            .chain(self.has_main.then_some(EntryCode::Main))
            .collect()
    }
}

/// Every `compose` call of a file.
pub(super) fn compose_calls(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> Vec<ComposeCall> {
    file_launches(db, python, file).compose_calls.clone()
}

/// A function or a class around a statement.
#[derive(Clone, Copy)]
pub(super) struct Scope<'a> {
    pub(super) name: &'a str,
    pub(super) is_function: bool,
}

/// The dotted name of the innermost function of `scopes`.
pub(super) fn function_name(scopes: &[Scope<'_>]) -> Option<String> {
    let last = scopes.iter().rposition(|scope| scope.is_function)?;
    let names: Vec<&str> = scopes[..=last].iter().map(|scope| scope.name).collect();
    Some(names.join("."))
}

struct LaunchFinder<'a> {
    names: PythonNames<'a>,
    path: &'a SystemPath,
    /// Hydra resolves a relative `hydra.searchpath` root from the current directory.
    base: &'a SystemPath,
    text: SourceText,
    lines: LineIndex,
    /// `None` when no `initialize*` call applies, or when it cannot be read.
    initialized: Option<Initialized>,
    scopes: Vec<Scope<'a>>,
    found: FileLaunches,
}

impl<'a> LaunchFinder<'a> {
    fn push(
        &mut self,
        launch: Initialized,
        primary: &str,
        overrides: Result<Vec<Override>, Problem>,
        call: PythonCall,
        code: EntryCode,
    ) {
        let (overrides, problem) = match overrides {
            Ok(overrides) => (overrides, None),
            Err(problem) => (Vec::new(), Some(problem)),
        };
        self.found.launches.push(PythonLaunch {
            context: Context {
                primary_config: Some(strip_extension(primary).to_string()),
                search_path: ConfigSearchPath::new(launch.root.into_iter().collect()),
                overrides,
                base_directory: self.base.to_path_buf(),
                entry: EntryPoint {
                    path: self.path.to_path_buf(),
                    code,
                },
                version_base: launch.version_base,
                unexpanded_wildcards: false,
            },
            call,
            problem,
        });
    }

    fn python_call(&self, range: TextRange, is_main: bool) -> PythonCall {
        let first = self.lines.line_index(range.start()).to_zero_indexed();
        let last = self.lines.line_index(range.end()).to_zero_indexed();
        let ignored = self
            .text
            .as_str()
            .lines()
            .skip(first)
            .take(last - first + 1)
            .flat_map(inline_suppressions)
            .collect();
        let path = self.path.strip_prefix(self.base).unwrap_or(self.path);
        PythonCall {
            path: path.as_str().replace('\\', "/"),
            line: first as u32 + 1,
            is_main,
            ignored,
        }
    }

    fn text(&self, call: &'a ast::ExprCall, name: &str, position: usize) -> Option<&'a str> {
        self.names.literal(argument(call, name, position)?)?.text()
    }

    fn initialize(&self, call: &'a ast::ExprCall) -> Option<Initialized> {
        // With `caller_stack_depth`, the path starts at the file of another caller.
        if has_unpacking(call) || argument(call, "caller_stack_depth", 2).is_some() {
            return None;
        }
        let config_path = match argument(call, "config_path", 0) {
            Some(value) => self.names.literal(value)?.text(),
            None => None,
        };
        // Hydra rejects an absolute path here.
        if config_path.is_some_and(|path| SystemPath::new(path).is_absolute()) {
            return None;
        }
        let version_base = self.names.version_base(call, 3);
        // `initialize` reads `config_path` as `@hydra.main` does.
        let as_main = HydraMain {
            file: self.path.to_path_buf(),
            config_path: config_path.map(str::to_string),
            config_path_given: argument(call, "config_path", 0).is_some(),
            config_name: None,
            version_base,
            function: String::new(),
            unread: Vec::new(),
        };
        Some(Initialized {
            root: as_main.config_root(),
            version_base,
        })
    }

    fn initialize_config_module(&self, call: &'a ast::ExprCall) -> Option<Initialized> {
        let module = self.text(call, "config_module", 0)?;
        (!has_unpacking(call)).then(|| Initialized {
            root: Some(SearchPathRoot::Package(module.to_string())),
            version_base: self.names.version_base(call, 2),
        })
    }

    fn initialize_config_dir(&self, call: &'a ast::ExprCall) -> Option<Initialized> {
        let directory = self.text(call, "config_dir", 0)?;
        // Hydra rejects a relative path here.
        let is_absolute = SystemPath::new(directory).is_absolute();
        (is_absolute && !has_unpacking(call)).then(|| Initialized {
            root: Some(SearchPathRoot::Directory(directory.into())),
            version_base: self.names.version_base(call, 2),
        })
    }

    fn compose(&mut self, call: &'a ast::ExprCall) {
        let function = function_name(&self.scopes);
        let config_name = self.text(call, "config_name", 0);
        self.found.compose_calls.push(ComposeCall {
            function: function.clone(),
            start: call.start(),
            initialized: self.initialized.clone(),
            config_name: config_name.map(str::to_string),
        });
        if let Some(initialized) = self.initialized.clone()
            && let Some(config_name) = config_name
        {
            let overrides = self.overrides(call);
            let python_call = self.python_call(call.range(), false);
            let code = EntryCode::Compose(function);
            self.push(initialized, config_name, overrides, python_call, code);
        }
    }

    fn overrides(&self, call: &'a ast::ExprCall) -> Result<Vec<Override>, Problem> {
        if has_unpacking(call) {
            return Err(Problem::Skipped(
                "the call unpacks its arguments with `*` or `**`".to_string(),
            ));
        }
        let texts = match argument(call, OVERRIDES, 1) {
            None | Some(Expr::NoneLiteral(_)) => return Ok(Vec::new()),
            Some(value) => self.names.strings(value).map_err(Problem::Skipped)?,
        };
        texts
            .into_iter()
            .map(|text| {
                let reason = match Override::parse(text) {
                    Ok(item) if !item.is_sweep() => return Ok(item),
                    Ok(_) => "it is a sweep, which `compose` does not accept",
                    Err(error) => error.reason,
                };
                Err(Problem::Rejected(format!(
                    "Hydra rejects the override `{text}`: {reason}"
                )))
            })
            .collect()
    }
}

impl<'a> Visitor<'a> for LaunchFinder<'a> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        let before = self.initialized.clone();
        match statement {
            Stmt::FunctionDef(function) => {
                let main = function
                    .decorator_list
                    .iter()
                    .find(|decorator| is_hydra_main(&self.names, decorator))
                    .map(|decorator| {
                        let name = function.name.as_str();
                        let main = read_decorator(&self.names, self.path, name, decorator);
                        (main, decorator.range())
                    });
                self.found.has_main |= main.is_some();
                if let Some((main, range)) = main
                    && main.unread.is_empty()
                    && let Some(config_name) = &main.config_name
                {
                    let launch = Initialized {
                        root: main.config_root(),
                        version_base: main.version_base,
                    };
                    let python_call = self.python_call(range, true);
                    self.push(
                        launch,
                        config_name,
                        Ok(Vec::new()),
                        python_call,
                        EntryCode::Main,
                    );
                }
                // The function can run after another `initialize*` call.
                self.initialized = None;
                self.scopes.push(Scope {
                    name: function.name.as_str(),
                    is_function: true,
                });
                visitor::walk_stmt(self, statement);
                self.scopes.pop();
                self.initialized = before;
            }
            Stmt::ClassDef(class) => {
                self.scopes.push(Scope {
                    name: class.name.as_str(),
                    is_function: false,
                });
                visitor::walk_stmt(self, statement);
                self.scopes.pop();
            }
            Stmt::With(_) => {
                visitor::walk_stmt(self, statement);
                self.initialized = before;
            }
            Stmt::If(_) | Stmt::For(_) | Stmt::While(_) | Stmt::Try(_) | Stmt::Match(_) => {
                visitor::walk_stmt(self, statement);
                // The call that made the change does not always run.
                if self.initialized != before {
                    self.initialized = None;
                }
            }
            _ => visitor::walk_stmt(self, statement),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        visitor::walk_expr(self, expr);
        let Expr::Call(call) = expr else {
            return;
        };
        match self.names.hydra_attribute(&call.func) {
            Some("initialize") => self.initialized = self.initialize(call),
            Some("initialize_config_module") => {
                self.initialized = self.initialize_config_module(call);
            }
            Some("initialize_config_dir") => self.initialized = self.initialize_config_dir(call),
            Some("compose") => self.compose(call),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use salsa::Setter;

    use super::*;
    use crate::compose::NoOpenDocuments;
    use crate::compose::test_support::Fixture;
    use crate::python::test_support::{test_db, write_file, write_venv};

    /// Each context that names `path`, as `root | primary | overrides`.
    fn contexts_of(fixture: &Fixture, path: &str) -> Vec<String> {
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        let root = fixture.path(".");
        python_launches(&db, python, &NoOpenDocuments, &fixture.path(path))
            .iter()
            .filter(|launch| launch.problem.is_none())
            .map(|PythonLaunch { context, .. }| {
                let roots: Vec<String> = context
                    .search_path
                    .roots()
                    .iter()
                    .map(|found| match found {
                        SearchPathRoot::Directory(path) => {
                            let relative = path.strip_prefix(&root).unwrap_or(path);
                            relative.as_str().replace('\\', "/")
                        }
                        SearchPathRoot::Package(package) => format!("pkg://{package}"),
                        SearchPathRoot::Unsupported(text) => format!("unsupported {text}"),
                    })
                    .collect();
                let overrides: Vec<String> =
                    context.overrides.iter().map(ToString::to_string).collect();
                format!(
                    "{} | {} | {}",
                    roots.join(","),
                    context.primary_config.as_deref().unwrap_or("-"),
                    overrides.join(" ")
                )
            })
            .collect()
    }

    fn fixture() -> Fixture {
        let fixture = Fixture::new();
        for path in ["app/__init__.py", "app/conf/__init__.py"] {
            fixture.write(path, "");
        }
        fixture.write("app/conf/config.yaml", "a: 1\n");
        fixture.write("app/conf/other.yaml", "a: 1\n");
        fixture
    }

    /// The contexts of `app/conf/config.yaml` with `source` as `app/run.py`.
    fn from_source(source: &str) -> Vec<String> {
        let fixture = fixture();
        fixture.write("app/run.py", source);
        contexts_of(&fixture, "app/conf/config.yaml")
    }

    const CONFIG: &str = "app/conf | config | ";

    #[test]
    fn hydra_main_gives_a_context_to_its_primary_config() {
        let fixture = fixture();
        fixture.write(
            "app/run.py",
            "import hydra\n\n@hydra.main(config_path='conf', config_name='config', version_base='1.3')\ndef main(cfg): ...\n",
        );
        assert_eq!(contexts_of(&fixture, "app/conf/config.yaml"), [CONFIG]);
        assert!(contexts_of(&fixture, "app/conf/other.yaml").is_empty());

        assert_eq!(
            from_source(
                "try:\n    from hydra import main\nexcept ImportError:\n    raise\n\nclass App:\n    @main('conf', 'config.yaml')\n    def run(cfg): ...\n"
            ),
            [CONFIG]
        );
    }

    #[test]
    fn compose_takes_the_config_path_of_the_initialize_call_around_it() {
        assert_eq!(
            from_source(
                "def test():\n    from hydra import compose, initialize\n    with initialize('conf'):\n        compose('config', ['db=mysql', '+a.b=1'])\n        compose(config_name='config', overrides=('~db',))\n        compose(config_name='other')\n"
            ),
            [
                "app/conf | config | db=mysql +a.b=1",
                "app/conf | config | ~db"
            ]
        );
        assert_eq!(
            from_source(
                "import hydra\n\nPACKAGE = 'app.conf'\nwith hydra.initialize_config_module(config_module=PACKAGE):\n    cfg = hydra.compose(config_name='config')\n"
            ),
            ["pkg://app.conf | config | "]
        );
    }

    #[test]
    fn initialize_config_dir_needs_an_absolute_directory() {
        let fixture = fixture();
        let source = |directory: &str| {
            format!(
                "from hydra import compose, initialize_config_dir\n\nwith initialize_config_dir({directory:?}):\n    compose('config')\n"
            )
        };
        fixture.write("app/run.py", &source(fixture.path("app/conf").as_str()));
        assert_eq!(contexts_of(&fixture, "app/conf/config.yaml"), [CONFIG]);

        fixture.write("app/run.py", &source("app/conf"));
        assert!(contexts_of(&fixture, "app/conf/config.yaml").is_empty());
    }

    #[test]
    fn an_initialize_statement_applies_to_the_compose_calls_after_it() {
        let run = |body: &str| {
            from_source(&format!(
                "from hydra import compose, initialize\n\ndef f(debug):\n{body}"
            ))
        };
        assert_eq!(
            run("    initialize(config_path='conf')\n    return compose('config')\n"),
            [CONFIG]
        );
        assert_eq!(
            run(
                "    initialize('conf')\n    with initialize('elsewhere'):\n        pass\n    compose('config')\n"
            ),
            [CONFIG]
        );
        let none = Vec::<String>::new();
        assert_eq!(run("    compose('config')\n    initialize('conf')\n"), none);
        assert_eq!(
            run("    if debug:\n        initialize('conf')\n    compose('config')\n"),
            none
        );
        assert_eq!(
            run("    initialize('conf')\n\ndef g():\n    compose('config')\n"),
            none
        );
    }

    #[test]
    fn a_call_that_is_not_literal_gives_no_context() {
        for (initialize, compose) in [
            ("path", "'config'"),
            ("'conf', caller_stack_depth=2", "'config'"),
            ("**options", "'config'"),
            ("'conf'", "name"),
            ("'conf'", "'config', overrides=overrides"),
            ("'conf'", "'config', overrides=['a=1', f'b={b}']"),
            ("'conf'", "'config', overrides=['a=1'] + extra"),
            ("'conf'", "'config', **options"),
            // `compose` rejects a sweep.
            ("'conf'", "'config', overrides=['db=a,b']"),
        ] {
            let source = format!(
                "from hydra import compose, initialize\n\nwith initialize({initialize}):\n    compose({compose})\n"
            );
            assert!(from_source(&source).is_empty(), "{source}");
        }
        assert!(
            from_source(
                "from other import compose, initialize\n\nwith initialize('conf'):\n    compose('config')\n"
            )
            .is_empty()
        );
    }

    /// The overrides of a `compose` call with `arguments` after the statements `before`.
    fn overrides_of(before: &str, arguments: &str) -> Result<String, Problem> {
        let fixture = fixture();
        fixture.write(
            "app/run.py",
            &format!(
                "from hydra import compose, initialize\n{before}\nwith initialize('conf'):\n    compose('config', {arguments})\n"
            ),
        );
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        let config = fixture.path("app/conf/config.yaml");
        let launches = python_launches(&db, python, &NoOpenDocuments, &config);
        let launch = launches.into_iter().next().unwrap();
        match launch.problem {
            Some(problem) => Err(problem),
            None => Ok(launch
                .context
                .overrides
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ")),
        }
    }

    #[test]
    fn a_module_level_list_of_strings_is_read() {
        for (before, arguments) in [
            ("X = ['a=1', 'b=2']", "X"),
            ("X = ('a=1', 'b=2')", "overrides=X"),
            ("X: list[str] = ['a=1', 'b=2']", "X"),
            ("B = 'b=2'\nX = ['a=1', B]", "X"),
            ("X = ['a=1', 'b=2']\ndef f():\n    compose('other', X)", "X"),
        ] {
            assert_eq!(
                overrides_of(before, arguments),
                Ok("a=1 b=2".to_string()),
                "{before}"
            );
        }
    }

    #[test]
    fn a_skipped_call_says_why_its_overrides_are_not_read() {
        let other_use = "the file also uses `x` in another place, which can change it";
        for (before, arguments, reason) in [
            ("def f(x): ...", "x", "`x` is a function argument"),
            ("from a import x", "x", "`x` is imported"),
            ("", "x", "`x` is not assigned in the file"),
            (
                "x = ['a=1']\nx = ['a=2']",
                "x",
                "`x` is assigned more than once",
            ),
            (
                "x = ['a=1']\nx += ['a=2']",
                "x",
                "`x` is assigned more than once",
            ),
            (
                "def f():\n    x = ['a=1']",
                "x",
                "`x` is not assigned at the top level of the file",
            ),
            ("x = ['a=1']\nx.append('a=2')", "x", other_use),
            ("x = ['a=1']\nother.compose('c', x)", "x", other_use),
            ("x = f()", "x", "`x` is not a list of plain strings"),
            ("", "f()", "they are not a list of plain strings"),
            ("", "['a=1', f'b={n}']", "item 2 is not a plain string"),
            ("def f(x): ...", "['a=1', x]", "`x` is a function argument"),
            (
                "",
                "**options",
                "the call unpacks its arguments with `*` or `**`",
            ),
        ] {
            assert_eq!(
                overrides_of(before, arguments),
                Err(Problem::Skipped(reason.to_string())),
                "{before} {arguments}"
            );
        }
    }

    #[test]
    fn equal_calls_give_one_context() {
        let fixture = fixture();
        for path in ["app/a.py", "app/b.py"] {
            fixture.write(
                path,
                "from hydra import compose, initialize\n\nwith initialize('conf'):\n    compose('config')\n",
            );
        }
        assert_eq!(contexts_of(&fixture, "app/conf/config.yaml"), [CONFIG]);
    }

    #[test]
    fn the_yml_rule_follows_the_version_base() {
        for (version, found) in [("'1.1'", true), ("'1.3'", false)] {
            let fixture = Fixture::new();
            fixture.write("conf/config.yml", "a: 1\n");
            fixture.write(
                "run.py",
                &format!(
                    "from hydra import compose, initialize\n\nwith initialize('conf', version_base={version}):\n    compose('config.yml')\n"
                ),
            );
            assert_eq!(
                !contexts_of(&fixture, "conf/config.yml").is_empty(),
                found,
                "{version}"
            );
        }
    }

    #[test]
    fn hidden_ignored_and_environment_directories_are_not_scanned() {
        let fixture = Fixture::new();
        fixture.write("conf/config.yaml", "a: 1\n");
        fixture.write(".gitignore", "/build\n*_generated.py\n");
        fixture.write("env/pyvenv.cfg", "");
        fixture.write("src/.gitignore", "!kept_generated.py\n");
        let call = |name: &str| {
            format!(
                "from hydra import compose, initialize\n\nwith initialize('../conf'):\n    compose('config', ['from={name}'])\n"
            )
        };
        for path in [
            "build/a.py",
            "env/b.py",
            ".hidden/c.py",
            "node_modules/d.py",
            "src/e_generated.py",
            "src/kept_generated.py",
            "tests/f.py",
        ] {
            fixture.write(path, &call(path));
        }
        assert_eq!(
            contexts_of(&fixture, "conf/config.yaml"),
            [
                "conf | config | from=src/kept_generated.py",
                "conf | config | from=tests/f.py"
            ]
        );
    }

    #[test]
    fn the_search_includes_entry_points_whose_arguments_are_not_read() {
        let main = |arguments: &str| {
            format!("import hydra\nimport lib\n\n@hydra.main({arguments})\ndef main(cfg): ...\n")
        };
        let compose = "import hydra\n\ndef run(name):\n    import lib\n    hydra.compose(name)\n";
        for (source, needs_refresh) in [
            (main("version_base=None, config_path='conf'"), true),
            (main("config_path=PATH, config_name='config'"), true),
            (compose.to_string(), true),
            (
                main("config_path='conf'").replace("import lib\n", ""),
                false,
            ),
            ("import hydra\nimport lib\n".to_string(), false),
        ] {
            let fixture = Fixture::new();
            let site_packages = write_venv(&fixture.root.join(".venv"), "3.12");
            write_file(&site_packages.join("lib.py"), "");
            fixture.write("app.py", &source);
            let mut db = test_db();
            let python = PythonConfig::frozen(&db, fixture.path("."), Some(fixture.path(".venv")));
            python.set_is_searching_packages(&mut db).to(true);
            assert_eq!(search_python_files(&db, python), needs_refresh, "{source}");
        }
    }
}
