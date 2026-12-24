//! Reading `config_path`, `config_name` and `version_base` from the `@hydra.main(...)` decorator of a
//! Python function.

use std::fmt;

use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::{Decorator, Expr, Stmt};

use super::launch::search_path_root;
use super::python_names::{PythonNames, argument, has_unpacking};
use crate::compose::{SearchPathRoot, VersionBase};
use crate::python::environment::PythonConfig;
use crate::python::modules::module_file_for_config;
use crate::python::reachable::parsed_file_for_config;

const MAIN: &str = "main";
const CONFIG_PATH: &str = "config_path";
const CONFIG_NAME: &str = "config_name";

/// What the `@hydra.main` decorator of a function declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydraMain {
    /// The Python file that holds the function.
    pub file: SystemPathBuf,
    /// As written: a directory relative to `file`, or a `pkg://` package. `None` when the
    /// decorator gives none.
    pub config_path: Option<String>,
    /// Whether the decorator writes `config_path`, also as `None`.
    pub config_path_given: bool,
    pub config_name: Option<String>,
    /// Unknown when the argument is not a literal.
    pub version_base: VersionBase,
}

impl HydraMain {
    /// The search path root of `config_path`. A relative directory starts at the
    /// directory of the Python file. Where the decorator does not write `config_path`,
    /// Hydra below `version_base="1.2"` uses the directory of the Python file, and from
    /// 1.2 no directory.
    pub fn config_root(&self) -> Option<SearchPathRoot> {
        let directory = self.file.parent()?;
        match (&self.config_path, self.config_path_given, self.version_base) {
            (Some(config_path), ..) => Some(search_path_root(config_path, directory)),
            (None, true, _) | (None, false, VersionBase::Current) => None,
            (None, false, VersionBase::Compat) => {
                Some(SearchPathRoot::Directory(directory.to_path_buf()))
            }
            (None, false, VersionBase::Unknown) => Some(SearchPathRoot::Unsupported(
                "the default `config_path` of `@hydra.main`".to_string(),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HydraMainError {
    /// The text is not `module:function`.
    Malformed(String),
    ModuleNotFound(String),
    FunctionNotFound {
        module: String,
        function: String,
    },
    NoDecorator {
        module: String,
        function: String,
    },
    /// `argument` of the decorator is not a string literal, a constant or `None`.
    NotLiteral {
        function: String,
        argument: &'static str,
    },
}

impl fmt::Display for HydraMainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(text) => write!(f, "`{text}` is not `module:function`"),
            Self::ModuleNotFound(module) => write!(f, "could not find the module `{module}`"),
            Self::FunctionNotFound { module, function } => {
                write!(
                    f,
                    "the module `{module}` has no top-level function `{function}`"
                )
            }
            Self::NoDecorator { module, function } => {
                write!(f, "`{module}:{function}` has no `@hydra.main` decorator")
            }
            Self::NotLiteral { function, argument } => write!(
                f,
                "`{argument}` of the `@hydra.main` decorator of `{function}` is not a string literal"
            ),
        }
    }
}

/// The `main` key of a project-file block.
#[salsa::interned]
struct MainKey {
    text: String,
}

/// [`hydra_main`] for the `main` key of a project-file block. A failure is logged here,
/// in a salsa query, so it is logged once and not on each diagnostics run. It is logged
/// again after the Python file changes.
pub(super) fn project_main(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    main: &str,
) -> Option<HydraMain> {
    project_main_query(db, python, MainKey::new(db, main.to_string()))
}

#[salsa::tracked(returns(clone))]
fn project_main_query<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    main: MainKey<'db>,
) -> Option<HydraMain> {
    match hydra_main(db, python, main.text(db)) {
        Ok(main) => Some(main),
        Err(error) => {
            tracing::warn!("Ignoring a context of the project file: main: {error}");
            None
        }
    }
}

/// Read the `@hydra.main` decorator of `main`, written as `module:function`.
pub fn hydra_main(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    main: &str,
) -> Result<HydraMain, HydraMainError> {
    let malformed = || HydraMainError::Malformed(main.to_string());
    let (module, function) = main.split_once(':').ok_or_else(malformed)?;
    if module.is_empty() || function.is_empty() || function.contains(['.', ':']) {
        return Err(malformed());
    }
    let module_not_found = || HydraMainError::ModuleNotFound(module.to_string());
    let file = module_file_for_config(db, python, module).ok_or_else(module_not_found)?;
    let path = file
        .path(db)
        .as_system_path()
        .ok_or_else(module_not_found)?
        .to_path_buf();
    let parsed = parsed_file_for_config(db, python, file);
    let suite = parsed.suite();

    let definition = suite
        .iter()
        .filter_map(Stmt::as_function_def_stmt)
        .rfind(|definition| definition.name.as_str() == function)
        .ok_or_else(|| HydraMainError::FunctionNotFound {
            module: module.to_string(),
            function: function.to_string(),
        })?;
    let names = PythonNames::of(suite);
    let decorator = definition
        .decorator_list
        .iter()
        .find(|decorator| is_hydra_main(&names, decorator))
        .ok_or_else(|| HydraMainError::NoDecorator {
            module: module.to_string(),
            function: function.to_string(),
        })?;
    read_decorator(&names, &path, decorator).map_err(|argument| HydraMainError::NotLiteral {
        function: function.to_string(),
        argument,
    })
}

pub(super) fn is_hydra_main<'a>(names: &PythonNames<'a>, decorator: &'a Decorator) -> bool {
    let callee = match &decorator.expression {
        Expr::Call(call) => &*call.func,
        other => other,
    };
    names.hydra_attribute(callee) == Some(MAIN)
}

/// Read `decorator`, a `@hydra.main` in the Python file `path`. `Err` is the name of an
/// argument that is not a literal.
pub(super) fn read_decorator<'a>(
    names: &PythonNames<'a>,
    path: &SystemPath,
    decorator: &'a Decorator,
) -> Result<HydraMain, &'static str> {
    let Expr::Call(call) = &decorator.expression else {
        // `@hydra.main` with no call is not valid Hydra, and gives no argument.
        return Ok(HydraMain {
            file: path.to_path_buf(),
            config_path: None,
            config_path_given: false,
            config_name: None,
            version_base: VersionBase::from_argument(None),
        });
    };
    if has_unpacking(call) {
        return Err(CONFIG_PATH);
    }
    let text = |name: &'static str, position: usize| match argument(call, name, position) {
        None => Ok(None),
        Some(value) => names
            .literal(value)
            .map(|literal| literal.text().map(str::to_string))
            .ok_or(name),
    };
    Ok(HydraMain {
        file: path.to_path_buf(),
        config_path: text(CONFIG_PATH, 0)?,
        config_path_given: argument(call, CONFIG_PATH, 0).is_some(),
        config_name: text(CONFIG_NAME, 1)?,
        version_base: names.version_base(call, 2),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::python::test_support::test_db;

    fn read(source: &str, main: &str) -> Result<HydraMain, HydraMainError> {
        let fixture = Fixture::new();
        fixture.write("app/__init__.py", "");
        fixture.write("app/cli.py", source);
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        hydra_main(&db, python, main)
    }

    fn arguments(source: &str) -> (Option<String>, Option<String>) {
        let main = read(source, "app.cli:main").unwrap();
        (main.config_path, main.config_name)
    }

    fn text(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    #[test]
    fn reads_literal_arguments() {
        assert_eq!(
            arguments(
                "import hydra\n\n@hydra.main(version_base=None, config_path=\"conf\", config_name=\"config\")\ndef main(cfg): ...\n"
            ),
            (text("conf"), text("config"))
        );
        assert_eq!(
            arguments(
                "import hydra\n\n@hydra.main('pkg://app.conf', 'train')\ndef main(cfg): ...\n"
            ),
            (text("pkg://app.conf"), text("train"))
        );
        assert_eq!(
            arguments(
                "import hydra\n\n@hydra.main(config_path=None, config_name='x')\ndef main(cfg): ...\n"
            ),
            (None, text("x"))
        );
        assert_eq!(
            arguments("import hydra\n\n@hydra.main(version_base='1.3')\ndef main(cfg): ...\n"),
            (None, None)
        );
    }

    #[test]
    fn reads_the_version_base() {
        let version_base = |arguments: &str| {
            let source = format!("import hydra\n\n@hydra.main({arguments})\ndef main(cfg): ...\n");
            read(&source, "app.cli:main").unwrap().version_base
        };
        assert_eq!(version_base(""), VersionBase::Compat);
        assert_eq!(version_base("config_name='x'"), VersionBase::Compat);
        assert_eq!(version_base("version_base='1.1'"), VersionBase::Compat);
        assert_eq!(version_base("version_base='1.2'"), VersionBase::Current);
        assert_eq!(version_base("version_base='1.3'"), VersionBase::Current);
        assert_eq!(version_base("version_base=None"), VersionBase::Current);
        assert_eq!(version_base("'conf', 'config', '1.1'"), VersionBase::Compat);
        assert_eq!(version_base("'conf', 'config', None"), VersionBase::Current);
        // A value that is not a literal does not make the decorator unreadable.
        assert_eq!(version_base("version_base=BASE"), VersionBase::Unknown);
    }

    #[test]
    fn finds_the_decorator_through_an_alias() {
        assert_eq!(
            arguments("import hydra as hy\n\n@hy.main(config_name='a')\ndef main(cfg): ...\n"),
            (None, text("a"))
        );
        assert_eq!(
            arguments(
                "from hydra import main as hydra_main\n\n@hydra_main(config_name='b')\ndef main(cfg): ...\n"
            ),
            (None, text("b"))
        );
        assert_eq!(
            arguments(
                "import functools\nimport hydra\n\n@functools.cache\n@hydra.main(config_name='c')\ndef main(cfg): ...\n"
            ),
            (None, text("c"))
        );
    }

    #[test]
    fn reads_a_module_constant_that_is_bound_once() {
        let main = "@hydra.main(config_path=CONF, config_name='a')\ndef main(cfg): ...\n";
        assert_eq!(
            arguments(&format!("import hydra\n\nCONF: str = 'conf'\n\n{main}")),
            (text("conf"), text("a"))
        );
        for other in [
            "CONF = 'other'",
            "def f(CONF): ...",
            "def f():\n    CONF = 'x'",
            "if DEBUG:\n    CONF = 'debug'",
            "from settings import CONF",
        ] {
            let source = format!("import hydra\n\nCONF = 'conf'\n{other}\n\n{main}");
            assert!(
                matches!(
                    read(&source, "app.cli:main"),
                    Err(HydraMainError::NotLiteral { .. })
                ),
                "{other}"
            );
        }
    }

    #[test]
    fn the_config_path_starts_at_the_python_file() {
        let main = read(
            "import hydra\n\n@hydra.main(config_path='../conf', config_name='config')\ndef main(cfg): ...\n",
            "app.cli:main",
        )
        .unwrap();
        let SearchPathRoot::Directory(directory) = main.config_root().unwrap() else {
            panic!("expected a directory");
        };
        assert_eq!(
            directory,
            main.file.parent().unwrap().parent().unwrap().join("conf")
        );

        let package = HydraMain {
            config_path: text("pkg://app.conf"),
            ..main
        };
        assert_eq!(
            package.config_root(),
            Some(SearchPathRoot::Package("app.conf".to_string()))
        );
    }

    /// Below `version_base="1.2"`, a decorator that does not write `config_path` uses
    /// the directory of the Python file. From 1.2, and for a written `None`, there is no
    /// directory. An unknown version base gives a root hydrust cannot read.
    #[test]
    fn the_default_config_path_follows_the_version_base() {
        let root = |arguments: &str| {
            let source = format!("import hydra\n\n@hydra.main({arguments})\ndef main(cfg): ...\n");
            let main = read(&source, "app.cli:main").unwrap();
            let directory = main.file.parent().unwrap().to_path_buf();
            (main.config_root(), directory)
        };
        let (compat, directory) = root("config_name='x'");
        assert_eq!(compat, Some(SearchPathRoot::Directory(directory)));
        assert!(matches!(
            root("version_base='1.1'").0,
            Some(SearchPathRoot::Directory(_))
        ));
        assert_eq!(root("version_base='1.2'").0, None);
        assert_eq!(root("version_base=None").0, None);
        assert_eq!(root("config_path=None").0, None);
        assert!(matches!(
            root("version_base=BASE").0,
            Some(SearchPathRoot::Unsupported(_))
        ));
    }

    #[test]
    fn reports_each_failure() {
        let source = "import hydra\n\n@hydra.main(config_path='conf', config_name=name())\ndef main(cfg): ...\n\ndef plain(cfg): ...\n\n@hydra.main(**OPTIONS)\ndef splat(cfg): ...\n";
        let error = |main: &str| read(source, main).unwrap_err().to_string();

        assert_eq!(error("app.cli"), "`app.cli` is not `module:function`");
        assert_eq!(error("app.cli:"), "`app.cli:` is not `module:function`");
        assert_eq!(
            error("app.missing:main"),
            "could not find the module `app.missing`"
        );
        assert_eq!(
            error("app.cli:other"),
            "the module `app.cli` has no top-level function `other`"
        );
        assert_eq!(
            error("app.cli:plain"),
            "`app.cli:plain` has no `@hydra.main` decorator"
        );
        assert_eq!(
            error("app.cli:main"),
            "`config_name` of the `@hydra.main` decorator of `main` is not a string literal"
        );
        assert_eq!(
            error("app.cli:splat"),
            "`config_path` of the `@hydra.main` decorator of `splat` is not a string literal"
        );
    }

    #[test]
    fn a_nested_function_is_not_top_level() {
        let error = read(
            "import hydra\n\nif True:\n    @hydra.main(config_name='a')\n    def main(cfg): ...\n",
            "app.cli:main",
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the module `app.cli` has no top-level function `main`"
        );
    }

    #[test]
    fn another_main_decorator_is_not_hydra() {
        let error = read(
            "import click\n\n@click.main(config_name='a')\ndef main(cfg): ...\n",
            "app.cli:main",
        )
        .unwrap_err();
        assert!(matches!(error, HydraMainError::NoDecorator { .. }));
    }
}
