//! The contexts that the Python files of the workspace state: `@hydra.main`, and `compose` after `initialize*`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ruff_db::files::{File, directory_listing, system_path_to_file};
use ruff_db::source::source_text;
use ruff_db::system::{FileType, SystemPath, SystemPathBuf};
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};

use super::Context;
use super::launch::strip_extension;
use super::main_decorator::{HydraMain, is_hydra_main, read_decorator};
use super::overrides::Override;
use super::python_names::{PythonNames, argument, has_unpacking};
use crate::compose::{ConfigSearchPath, OpenDocuments, SearchPathRoot, VersionBase, same_path};
use crate::python::environment::PythonConfig;
use crate::python::reachable::parsed_file_for_config;

/// The scan stops here, for a workspace root such as a home directory.
const MAX_DIRECTORIES: usize = 10_000;

const SKIPPED_DIRECTORIES: [&str; 3] = ["__pycache__", "node_modules", "site-packages"];

/// The contexts of the Python files whose primary config is the config file `path`.
pub(super) fn inferred_contexts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    path: &SystemPath,
) -> Vec<Context> {
    let Some(file_name) = path.file_name() else {
        return Vec::new();
    };
    let by_file_name = workspace_contexts(db, python);
    let Some(contexts) = by_file_name.get(file_name) else {
        return Vec::new();
    };
    contexts
        .iter()
        .filter(|context| {
            let search_path = context.resolve(db, python, open);
            context
                .primary_file(db, open, &search_path)
                .is_some_and(|file| same_path(&file.path, path))
        })
        .cloned()
        .collect()
}

/// The contexts of every Python file of the workspace, by the file name of the primary config.
#[salsa::tracked(returns(clone))]
fn workspace_contexts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Arc<HashMap<String, Vec<Context>>> {
    let mut seen = HashSet::new();
    let mut by_file_name: HashMap<String, Vec<Context>> = HashMap::new();
    for file in python_files(db, python).iter() {
        for context in file_contexts(db, python, *file).iter() {
            let Some(primary) = &context.primary_config else {
                continue;
            };
            if !seen.insert(context.clone()) {
                continue;
            }
            let written = context.version_base.file_name(primary);
            let file_name = written.rsplit('/').next().unwrap_or(&written);
            by_file_name
                .entry(file_name.to_string())
                .or_default()
                .push(context.clone());
        }
    }
    Arc::new(by_file_name)
}

/// The Python files under the workspace root, closest first. Hidden and ignored
/// directories, virtual environments and symlinks are skipped.
#[salsa::tracked(returns(clone))]
fn python_files(db: &dyn ty_python_semantic::Db, python: PythonConfig) -> Arc<Vec<File>> {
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

#[salsa::tracked(returns(clone))]
fn file_contexts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> Arc<Vec<Context>> {
    let Some(path) = file.path(db).as_system_path() else {
        return Arc::default();
    };
    // `source_text` would keep the text of every Python file in memory.
    let _ = file.revision(db);
    let mentions_hydra = db
        .system()
        .read_to_string(path)
        .is_ok_and(|text| text.contains("hydra"));
    if !mentions_hydra {
        return Arc::default();
    }
    let parsed = parsed_file_for_config(db, python, file);
    let mut finder = LaunchFinder {
        names: PythonNames::of(parsed.suite()),
        path,
        base: python.workspace_root(db),
        initialized: None,
        contexts: Vec::new(),
    };
    finder.visit_body(parsed.suite());
    Arc::new(finder.contexts)
}

/// What an `initialize*` call gives to the `compose` calls after it.
#[derive(Clone, PartialEq)]
struct Initialized {
    root: Option<SearchPathRoot>,
    version_base: VersionBase,
}

struct LaunchFinder<'a> {
    names: PythonNames<'a>,
    path: &'a SystemPath,
    /// Hydra resolves a relative `hydra.searchpath` root from the current directory.
    base: &'a SystemPath,
    /// `None` when no `initialize*` call applies, or when it cannot be read.
    initialized: Option<Initialized>,
    contexts: Vec<Context>,
}

impl<'a> LaunchFinder<'a> {
    fn push(&mut self, launch: Initialized, primary: &str, overrides: Vec<Override>) {
        self.contexts.push(Context {
            primary_config: Some(strip_extension(primary).to_string()),
            search_path: ConfigSearchPath::new(launch.root.into_iter().collect()),
            overrides,
            base_directory: self.base.to_path_buf(),
            version_base: launch.version_base,
            unexpanded_wildcards: false,
        });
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
        if has_unpacking(call) {
            return;
        }
        if let Some(initialized) = self.initialized.clone()
            && let Some(config_name) = self.text(call, "config_name", 0)
            && let Some(overrides) = self.overrides(argument(call, "overrides", 1))
        {
            self.push(initialized, config_name, overrides);
        }
    }

    /// `None` for overrides that are not literals, and for those that `compose` rejects.
    fn overrides(&self, value: Option<&'a Expr>) -> Option<Vec<Override>> {
        let items = match value {
            None | Some(Expr::NoneLiteral(_)) => return Some(Vec::new()),
            Some(Expr::List(list)) => &list.elts,
            Some(Expr::Tuple(tuple)) => &tuple.elts,
            Some(_) => return None,
        };
        items
            .iter()
            .map(|item| Override::parse(self.names.literal(item)?.text()?).ok())
            .map(|item| item.filter(|item| !item.is_sweep()))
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
                    .and_then(|decorator| read_decorator(&self.names, self.path, decorator).ok());
                if let Some(main) = main
                    && let Some(config_name) = &main.config_name
                {
                    let launch = Initialized {
                        root: main.config_root(),
                        version_base: main.version_base,
                    };
                    self.push(launch, config_name, Vec::new());
                }
                // The function can run after another `initialize*` call.
                self.initialized = None;
                visitor::walk_stmt(self, statement);
                self.initialized = before;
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
    use super::*;
    use crate::compose::NoOpenDocuments;
    use crate::compose::test_support::Fixture;
    use crate::python::test_support::test_db;

    /// Each context that names `path`, as `root | primary | overrides`.
    fn contexts_of(fixture: &Fixture, path: &str) -> Vec<String> {
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        let root = fixture.path(".");
        inferred_contexts(&db, python, &NoOpenDocuments, &fixture.path(path))
            .iter()
            .map(|context| {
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
}
