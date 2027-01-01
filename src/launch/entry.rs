//! The Python code that starts a launch: a function with `@hydra.main`, or a `compose` call.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use ruff_db::files::File;

use super::calls::{ComposeCall, compose_calls};
use super::main_decorator::{
    CONFIG_NAME, CONFIG_PATH, HydraMainError, hydra_main, main_function_names,
};
use super::python_files::{mentions, python_files};
use crate::config::{EntryCode, EntryPoint, SearchPathRoot, VersionBase};
use crate::python::environment::{PythonConfig, resolver_environment};
use crate::python::modules::{module_file_for_config, module_name};

/// The code that a declaration names, and what it gives to the launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedCode {
    pub(crate) entry: EntryPoint,
    pub(crate) config_root: Option<SearchPathRoot>,
    pub(crate) config_name: Option<String>,
    pub(crate) version_base: VersionBase,
    /// The arguments that hydrust cannot read, with the error for a launch that needs them.
    unread: Vec<(&'static str, EntryError)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryError {
    Missing,
    Both,
    Main(HydraMainError),
    MalformedCompose(String),
    ModuleNotFound(String),
    NoCompose {
        compose: String,
    },
    ComposeNotRead {
        compose: String,
        argument: &'static str,
    },
}

impl std::error::Error for EntryError {}

impl fmt::Display for EntryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => {
                f.write_str("give the code that launches it, with `main` or `compose`")
            }
            Self::Both => f.write_str("give only one of `main` and `compose`"),
            Self::Main(error) => error.fmt(f),
            Self::MalformedCompose(text) => {
                write!(f, "`{text}` is not `module` or `module:function`")
            }
            Self::ModuleNotFound(module) => write!(f, "could not find the module `{module}`"),
            Self::NoCompose { compose } if compose.contains(':') => {
                write!(f, "`{compose}` has no `compose` call")
            }
            Self::NoCompose { compose } => write!(
                f,
                "the module `{compose}` has no `compose` call outside a function. For a call in a function, write `{compose}:function`"
            ),
            Self::ComposeNotRead { compose, argument } => write!(
                f,
                "hydrust cannot read one `{argument}` from the `compose` calls of `{compose}`. Give it in the runtime context"
            ),
        }
    }
}

impl NamedCode {
    /// Read the code that `main` or `compose` names. A declaration has exactly one of them.
    pub(crate) fn read(
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        main: Option<&str>,
        compose: Option<&str>,
    ) -> Result<Self, EntryError> {
        match (main, compose) {
            (Some(main), None) => Self::from_main(db, python, main),
            (None, Some(compose)) => Self::from_compose(db, python, compose),
            (Some(_), Some(_)) => Err(EntryError::Both),
            (None, None) => Err(EntryError::Missing),
        }
    }

    fn from_main(
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        main: &str,
    ) -> Result<Self, EntryError> {
        let main = hydra_main(db, python, main).map_err(EntryError::Main)?;
        let function = main.function.clone();
        let unread = main.unread.iter().map(|argument| {
            let error = HydraMainError::NotLiteral {
                function: function.clone(),
                argument,
            };
            (*argument, EntryError::Main(error))
        });
        Ok(Self {
            config_root: main.config_root(),
            config_name: main.config_name.clone(),
            version_base: main.version_base,
            unread: unread.collect(),
            entry: EntryPoint {
                path: main.file,
                code: EntryCode::Main,
            },
        })
    }

    fn from_compose(
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        compose: &str,
    ) -> Result<Self, EntryError> {
        let (module, function) = match compose.split_once(':') {
            Some((module, function)) => (module, Some(function)),
            None => (compose, None),
        };
        if module.is_empty() || function.is_some_and(|name| name.is_empty() || name.contains(':')) {
            return Err(EntryError::MalformedCompose(compose.to_string()));
        }
        let not_found = || EntryError::ModuleNotFound(module.to_string());
        let file: File = module_file_for_config(db, python, module).ok_or_else(not_found)?;
        let path = file.path(db).as_system_path().ok_or_else(not_found)?;
        let calls = compose_calls(db, python, file);
        let calls: Vec<&ComposeCall> = calls.iter().filter(|call| call.is_in(function)).collect();
        if calls.is_empty() {
            return Err(EntryError::NoCompose {
                compose: compose.to_string(),
            });
        }
        let mut unread = Vec::new();
        let mut not_read = |argument| {
            let compose = compose.to_string();
            unread.push((argument, EntryError::ComposeNotRead { compose, argument }));
        };
        let initialized = agreed(calls.iter().map(|call| call.initialized.as_ref()));
        if initialized.is_none() {
            not_read(CONFIG_PATH);
        }
        let config_name = agreed(calls.iter().map(|call| call.config_name.as_ref()));
        if config_name.is_none() {
            not_read(CONFIG_NAME);
        }
        Ok(Self {
            entry: EntryPoint {
                path: path.to_path_buf(),
                code: EntryCode::Compose(function.map(str::to_string)),
            },
            config_root: initialized.and_then(|initialized| initialized.root.clone()),
            config_name: config_name.cloned(),
            version_base: initialized
                .map_or(VersionBase::Unknown, |initialized| initialized.version_base),
            unread,
        })
    }

    /// Fail if the launch needs an argument that hydrust cannot read.
    pub(crate) fn check(&self, has_path: bool, has_name: bool) -> Result<(), EntryError> {
        let needed = self.unread.iter().find(|(argument, _)| match *argument {
            CONFIG_PATH => !has_path,
            _ => !has_name,
        });
        needed.map_or(Ok(()), |(_, error)| Err(error.clone()))
    }
}

/// The functions of `module` that `--main` can name.
pub(crate) fn main_functions(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    module: &str,
) -> BTreeSet<String> {
    let file = module_file_for_config(db, python, module);
    file.map(|file| main_function_names(db, python, file))
        .unwrap_or_default()
}

/// Each function with `@hydra.main` in the workspace, as `module:function`.
#[salsa::tracked(returns(clone))]
pub(crate) fn workspace_mains(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Arc<Vec<String>> {
    let environment = resolver_environment(db, python);
    let files = python_files(db, python);
    let mains = files.iter().filter(|file| mentions(db, **file, "hydra"));
    let mains = mains.filter_map(|file| {
        let functions = main_function_names(db, python, *file);
        let module = module_name(db, *file, environment)?;
        Some(
            functions
                .into_iter()
                .map(move |name| format!("{module}:{name}")),
        )
    });
    Arc::new(mains.flatten().collect())
}

/// The functions of `module` that `--compose` can name.
pub(crate) fn compose_functions(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    module: &str,
) -> BTreeSet<String> {
    let file = module_file_for_config(db, python, module);
    let calls = file.map(|file| compose_calls(db, python, file));
    let calls = calls.unwrap_or_default().into_iter();
    calls.filter_map(|call| call.function).collect()
}

/// The value that every item has.
fn agreed<'a, T: PartialEq>(mut items: impl Iterator<Item = Option<&'a T>>) -> Option<&'a T> {
    let first = items.next()??;
    items.all(|item| item == Some(first)).then_some(first)
}
