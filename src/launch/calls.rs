//! The launches that Python files state: `@hydra.main`, and `compose` after `initialize*`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::source::{SourceText, line_index, source_text};
use ruff_db::system::SystemPath;
use ruff_python_ast as ast;
use ruff_python_ast::visitor::Visitor;
use ruff_python_ast::{Expr, Stmt, visitor};
use ruff_source_file::LineIndex;
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::main_decorator::{
    CONFIG_NAME, ConfigPathArgument, config_root, is_hydra_main, read_decorator,
};
use super::python_files::{mentions, python_files};
use super::python_names::{Literal, OVERRIDES, PythonNames, argument, ranged_text};
use super::scope::{Scope, function_name, is_within};
use crate::config::{
    ConfigSearchPath, Context, EntryCode, EntryPoint, Override, SearchPathRoot, VersionBase,
    slashed, strip_extension,
};
use crate::python::environment::PythonConfig;
use crate::python::extract::has_unpacking;
use crate::python::location::lsp_range;
use crate::python::reachable::parsed_file_for_config;
use crate::rules::DiagnosticRule;
use crate::yaml::{RangedText, inline_suppressions};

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
pub(crate) enum Problem {
    /// hydrust cannot read the overrides.
    Skipped(String),
    /// Hydra raises an error for the text of an override.
    Rejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PythonLaunch {
    pub(crate) context: Context,
    pub(crate) call: PythonCall,
    pub(crate) problem: Option<Problem>,
}

/// Where a call writes its primary config and its overrides.
#[derive(Debug, Clone, Default)]
pub(crate) struct LaunchTexts {
    pub(crate) config_name: Option<RangedText>,
    pub(crate) overrides: Vec<RangedText>,
}

/// Every launch of the Python files of the workspace, with its texts.
pub(crate) fn launch_texts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Vec<(File, PythonLaunch, LaunchTexts)> {
    let files = python_files(db, python);
    let found = files.iter().flat_map(|file| {
        let (found, texts) = find_launches(db, python, *file);
        let launches = found.launches.into_iter().zip(texts);
        launches.map(|(launch, texts)| (*file, launch, texts))
    });
    found.collect()
}

/// The launches of every Python file of the workspace, by the file name of the primary
/// config. Equal contexts whose calls ignore the same rules count once.
#[salsa::tracked(returns(clone))]
pub(crate) fn workspace_launches(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Arc<HashMap<String, Vec<PythonLaunch>>> {
    let mut launches: Vec<PythonLaunch> = Vec::new();
    let mut seen: HashSet<(&Context, &BTreeSet<DiagnosticRule>)> = HashSet::new();
    let found: Vec<_> = python_files(db, python)
        .iter()
        .map(|file| file_launches(db, python, *file))
        .collect();
    for launch in found.iter().flat_map(|found| &found.launches) {
        if launch.problem.is_some() || seen.insert((&launch.context, &launch.call.ignored)) {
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

#[salsa::tracked(returns(clone))]
pub(crate) fn file_launches(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> Arc<FileLaunches> {
    Arc::new(find_launches(db, python, file).0)
}

/// The launches of `file`, and the texts of each one.
fn find_launches(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> (FileLaunches, Vec<LaunchTexts>) {
    let Some(path) = file.path(db).as_system_path() else {
        return Default::default();
    };
    if !mentions(db, file, "hydra") {
        return Default::default();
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
        texts: Vec::new(),
    };
    finder.visit_body(parsed.suite());
    (finder.found, finder.texts)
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct FileLaunches {
    launches: Vec<PythonLaunch>,
    compose_calls: Vec<ComposeCall>,
    has_main: bool,
}

impl FileLaunches {
    /// The code of every launch, also of one with arguments that hydrust cannot read.
    pub(super) fn entry_codes(&self) -> BTreeSet<EntryCode> {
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
    /// The texts of each launch of `found`.
    texts: Vec<LaunchTexts>,
}

impl<'a> LaunchFinder<'a> {
    fn push(
        &mut self,
        launch: Initialized,
        primary: &str,
        overrides: Result<Vec<Override>, Problem>,
        call: PythonCall,
        code: EntryCode,
        texts: LaunchTexts,
    ) {
        self.texts.push(texts);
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
            path: slashed(path),
            line: first as u32 + 1,
            is_main,
            ignored,
        }
    }

    fn ranged_text(&self, literal: &ast::ExprStringLiteral) -> RangedText {
        ranged_text(literal, |range| lsp_range(range, &self.lines, &self.text))
    }

    fn config_name(&self, call: &'a ast::ExprCall, position: usize) -> Option<RangedText> {
        match self.names.literal(argument(call, CONFIG_NAME, position)?)? {
            Literal::Text(literal) => Some(self.ranged_text(literal)),
            Literal::None => None,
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
            Some(value) => ConfigPathArgument::given(self.names.literal(value)?.text()),
            None => ConfigPathArgument::NotGiven,
        };
        // Hydra rejects an absolute path here.
        if let ConfigPathArgument::Text(path) = &config_path
            && SystemPath::new(path).is_absolute()
        {
            return None;
        }
        let version_base = self.names.version_base(call, 3);
        Some(Initialized {
            // `initialize` reads `config_path` as `@hydra.main` does.
            root: config_root(self.path, &config_path, version_base),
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
            let texts = LaunchTexts {
                config_name: self.config_name(call, 0),
                overrides: self
                    .override_literals(call)
                    .iter()
                    .flatten()
                    .map(|literal| self.ranged_text(literal))
                    .collect(),
            };
            let overrides = self.overrides(call);
            let python_call = self.python_call(call.range(), false);
            let code = EntryCode::Compose(function);
            self.push(
                initialized,
                config_name,
                overrides,
                python_call,
                code,
                texts,
            );
        }
    }

    fn override_literals(
        &self,
        call: &'a ast::ExprCall,
    ) -> Result<Vec<&'a ast::ExprStringLiteral>, Problem> {
        if has_unpacking(call) {
            return Err(Problem::Skipped(
                "the call unpacks its arguments with `*` or `**`".to_string(),
            ));
        }
        match argument(call, OVERRIDES, 1) {
            None | Some(Expr::NoneLiteral(_)) => Ok(Vec::new()),
            Some(value) => self.names.strings(value).map_err(Problem::Skipped),
        }
    }

    fn overrides(&self, call: &'a ast::ExprCall) -> Result<Vec<Override>, Problem> {
        self.override_literals(call)?
            .into_iter()
            .map(|literal| {
                let text = literal.value.to_str();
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
                        let call = decorator.expression.as_call_expr();
                        let config_name = call.and_then(|call| self.config_name(call, 1));
                        (main, decorator.range(), config_name)
                    });
                self.found.has_main |= main.is_some();
                if let Some((main, range, text)) = main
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
                        LaunchTexts {
                            config_name: text,
                            overrides: Vec::new(),
                        },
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
    use super::*;
    use crate::compose::test_support::Fixture;

    /// Each context whose primary config has the file name `file_name`, as `root | primary | overrides`.
    fn contexts_of(fixture: &Fixture, file_name: &str) -> Vec<String> {
        let (db, python) = fixture.env();
        let root = fixture.path(".");
        workspace_launches(&db, python)
            .get(file_name)
            .into_iter()
            .flatten()
            .filter(|launch| launch.problem.is_none())
            .map(|PythonLaunch { context, .. }| {
                let roots: Vec<String> = context
                    .search_path
                    .roots
                    .iter()
                    .map(|found| match found {
                        SearchPathRoot::Directory(path) => {
                            let relative = path.strip_prefix(&root).unwrap_or(path);
                            slashed(relative)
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

    /// The contexts of `config.yaml` with `source` as `app/run.py`.
    fn from_source(source: &str) -> Vec<String> {
        let fixture = fixture();
        fixture.write("app/run.py", source);
        contexts_of(&fixture, "config.yaml")
    }

    const CONFIG: &str = "app/conf | config | ";

    #[test]
    fn hydra_main_gives_a_context_to_its_primary_config() {
        let fixture = fixture();
        fixture.write(
            "app/run.py",
            "import hydra\n\n@hydra.main(config_path='conf', config_name='config', version_base='1.3')\ndef main(cfg): ...\n",
        );
        assert_eq!(contexts_of(&fixture, "config.yaml"), [CONFIG]);
        assert!(contexts_of(&fixture, "other.yaml").is_empty());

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
    fn a_skipped_call_does_not_hide_an_equal_call_after_it() {
        assert_eq!(
            from_source(
                "from hydra import compose, initialize\n\ndef test(overrides):\n    with initialize('conf'):\n        compose('config', overrides)\n        compose('config')\n        compose('config')\n"
            ),
            [CONFIG]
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
        assert_eq!(contexts_of(&fixture, "config.yaml"), [CONFIG]);

        fixture.write("app/run.py", &source("app/conf"));
        assert!(contexts_of(&fixture, "config.yaml").is_empty());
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
        let (db, python) = fixture.env();
        let launch = workspace_launches(&db, python)["config.yaml"][0].clone();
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
                !contexts_of(&fixture, "config.yml").is_empty(),
                found,
                "{version}"
            );
        }
    }
}
