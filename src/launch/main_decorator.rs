//! Reading `config_path`, `config_name` and `version_base` from the `@hydra.main(...)` decorator of a
//! Python function.

use std::collections::BTreeSet;
use std::fmt;

use ruff_db::files::File;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::{Decorator, Expr, Stmt, StmtFunctionDef};

use super::python_names::{PythonNames, argument};
use crate::config::{SearchPathRoot, VersionBase, search_path_root};
use crate::python::environment::PythonConfig;
use crate::python::extract::has_unpacking;
use crate::python::location::ClassRef;
use crate::python::modules::module_file_for_config;
use crate::python::reachable::parsed_file_for_config;
use crate::structured_config::PythonModule;

const MAIN: &str = "main";
pub(super) const CONFIG_PATH: &str = "config_path";
pub(super) const CONFIG_NAME: &str = "config_name";

/// What the `@hydra.main` decorator of a function declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydraMain {
    /// The Python file that holds the function.
    pub file: SystemPathBuf,
    pub function: String,
    pub config_path: ConfigPathArgument,
    pub config_name: Option<String>,
    /// Unknown when the argument is not a literal.
    pub version_base: VersionBase,
    /// The arguments that are not a string literal, a constant or `None`.
    pub unread: Vec<&'static str>,
}

impl HydraMain {
    pub fn config_root(&self) -> Option<SearchPathRoot> {
        config_root(&self.file, &self.config_path, self.version_base)
    }
}

/// The `config_path` argument of a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigPathArgument {
    NotGiven,
    /// The literal `None`, or a value that is not read.
    None,
    /// As written: a directory relative to the Python file, or a `pkg://` package.
    Text(String),
}

impl ConfigPathArgument {
    /// The argument with the text `text`. `None` for one that has no text.
    pub(super) fn given(text: Option<&str>) -> Self {
        text.map_or(Self::None, |text| Self::Text(text.to_string()))
    }
}

/// The search path root of the `config_path` of a call in `file`. A relative directory starts
/// at the directory of the Python file. Where the call does not write `config_path`,
/// Hydra below `version_base="1.2"` uses the directory of the Python file, and from
/// 1.2 no directory.
pub(super) fn config_root(
    file: &SystemPath,
    config_path: &ConfigPathArgument,
    version_base: VersionBase,
) -> Option<SearchPathRoot> {
    let directory = file.parent()?;
    match (config_path, version_base) {
        (ConfigPathArgument::Text(text), _) => Some(search_path_root(text, directory)),
        (ConfigPathArgument::None, _) | (_, VersionBase::Current) => None,
        (_, VersionBase::Compat) => Some(SearchPathRoot::Directory(directory.to_path_buf())),
        (_, VersionBase::Unknown) => Some(SearchPathRoot::Unsupported(
            "the default `config_path` of `@hydra.main`".to_string(),
        )),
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

impl std::error::Error for HydraMainError {}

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
    Ok(read_decorator(&names, &path, function, decorator))
}

/// The names of the functions in `file` that have `@hydra.main`.
pub(super) fn main_function_names(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> BTreeSet<String> {
    let parsed = parsed_file_for_config(db, python, file);
    let names = PythonNames::of(parsed.suite());
    decorated_functions(parsed.suite(), &names)
        .map(|function| function.name.to_string())
        .collect()
}

/// The functions of `suite` that have `@hydra.main`.
fn decorated_functions<'a>(
    suite: &'a [Stmt],
    names: &PythonNames<'a>,
) -> impl Iterator<Item = &'a StmtFunctionDef> {
    let functions = suite.iter().filter_map(Stmt::as_function_def_stmt);
    functions.filter(|function| {
        let mut decorators = function.decorator_list.iter();
        decorators.any(|decorator| is_hydra_main(names, decorator))
    })
}

/// The class in the annotation of the config parameter of the `@hydra.main` function in `file`.
/// `None` if the file has several of these functions.
pub(crate) fn main_config_class(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> Option<ClassRef> {
    let parsed = parsed_file_for_config(db, python, file);
    let names = PythonNames::of(parsed.suite());
    let mut mains = decorated_functions(parsed.suite(), &names);
    let main = mains.next().filter(|_| mains.next().is_none())?;
    let annotation = main.parameters.iter().next()?.annotation()?;
    PythonModule::new(db, python, file)?.class(annotation)
}

pub(super) fn is_hydra_main<'a>(names: &PythonNames<'a>, decorator: &'a Decorator) -> bool {
    let callee = match &decorator.expression {
        Expr::Call(call) => &*call.func,
        other => other,
    };
    names.hydra_attribute(callee) == Some(MAIN)
}

/// Read `decorator`, the `@hydra.main` of `function` in the Python file `path`.
pub(super) fn read_decorator<'a>(
    names: &PythonNames<'a>,
    path: &SystemPath,
    function: &str,
    decorator: &'a Decorator,
) -> HydraMain {
    let mut main = HydraMain {
        file: path.to_path_buf(),
        function: function.to_string(),
        config_path: ConfigPathArgument::NotGiven,
        config_name: None,
        version_base: VersionBase::NOT_GIVEN,
        unread: Vec::new(),
    };
    let Expr::Call(call) = &decorator.expression else {
        // `@hydra.main` with no call is not valid Hydra, and gives no argument.
        return main;
    };
    if has_unpacking(call) {
        main.unread = vec![CONFIG_PATH, CONFIG_NAME];
        main.version_base = VersionBase::Unknown;
        return main;
    }
    let mut text = |name: &'static str, position: usize| {
        let literal = names.literal(argument(call, name, position)?);
        if literal.is_none() {
            main.unread.push(name);
        }
        literal?.text()
    };
    let config_path = text(CONFIG_PATH, 0);
    main.config_name = text(CONFIG_NAME, 1).map(str::to_string);
    if argument(call, CONFIG_PATH, 0).is_some() {
        main.config_path = ConfigPathArgument::given(config_path);
    }
    main.version_base = names.version_base(call, 2);
    main
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::Fixture;

    fn read(source: &str, main: &str) -> Result<HydraMain, HydraMainError> {
        let fixture = Fixture::new();
        fixture.write("app/__init__.py", "");
        fixture.write("app/cli.py", source);
        let (db, python) = fixture.env();
        hydra_main(&db, python, main)
    }

    fn arguments(source: &str) -> (Option<String>, Option<String>) {
        let main = read(source, "app.cli:main").unwrap();
        let config_path = match main.config_path {
            ConfigPathArgument::Text(text) => Some(text),
            _ => None,
        };
        (config_path, main.config_name)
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
            let main = read(&source, "app.cli:main").unwrap();
            assert_eq!(main.unread, ["config_path"], "{other}");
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
            config_path: ConfigPathArgument::Text("pkg://app.conf".to_string()),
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
        // The context can give what the decorator does not.
        assert_eq!(
            read(source, "app.cli:main").unwrap().unread,
            ["config_name"]
        );
        let splat = read(source, "app.cli:splat").unwrap();
        assert_eq!(splat.unread, ["config_path", "config_name"]);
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
