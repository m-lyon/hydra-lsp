//! A Hydra launch as it is written on a command line: `-cp`, `-cn`, `-cd`, `--main`,
//! `--compose` and overrides. The `run` directive and `hydrust check call` both read it with [`Launch::parse`].

use std::fmt;

use ruff_db::system::{SystemPath, SystemPathBuf};

use super::FileContexts;
use crate::config::{
    ConfigSearchPath, Context, OpenDocuments, Override, OverrideError, SearchPathRoot,
    expand_sweeps, search_path_root, strip_extension,
};
use crate::launch::{EntryError, NamedCode};
use crate::python::environment::PythonConfig;

const FLAGS: [(&str, &str, Flag); 5] = [
    ("-cp", "--config-path", Flag::ConfigPath),
    ("-cn", "--config-name", Flag::ConfigName),
    ("-cd", "--config-dir", Flag::ConfigDir),
    ("--main", "--main", Flag::Main),
    ("--compose", "--compose", Flag::Compose),
];

#[derive(Debug, Clone, Copy)]
enum Flag {
    ConfigPath,
    ConfigName,
    ConfigDir,
    Main,
    Compose,
}

/// The arguments of one launch, as written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Launch {
    /// `-cp`: the directory or `pkg://` package of the primary config. Overrides the
    /// `config_path` of `--main`.
    pub config_path: Option<String>,
    /// `-cn`: the primary config. Overrides the `config_name` of `--main`.
    pub config_name: Option<String>,
    /// `-cd`: an additional config directory, added to the config search path.
    pub config_dir: Option<String>,
    /// `--main`: `module:function`, whose `@hydra.main` decorator gives the defaults of
    /// `-cp` and `-cn`.
    pub main: Option<String>,
    /// `--compose`: `module` or `module:function`, whose `compose` call this launch is. It gives
    /// the defaults of `-cp` and `-cn`.
    pub compose: Option<String>,
    pub overrides: Vec<Override>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchError {
    UnknownFlag(String),
    MissingValue(String),
    Repeated(String),
    UnclosedQuote,
    Override(OverrideError),
    Entry(EntryError),
}

impl std::error::Error for LaunchError {}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFlag(flag) => write!(
                f,
                "unknown flag `{flag}`: expected -cp, -cn, -cd, --main, --compose or an override"
            ),
            Self::MissingValue(flag) => write!(f, "`{flag}` needs a value"),
            Self::Repeated(flag) => write!(f, "`{flag}` is given more than once"),
            Self::UnclosedQuote => f.write_str("a quote is not closed"),
            Self::Override(error) => error.fmt(f),
            Self::Entry(EntryError::Missing) => f.write_str(
                "give the code that launches it, with `--main module:function` or `--compose module:function`",
            ),
            Self::Entry(EntryError::Both) => f.write_str("give only one of `--main` and `--compose`"),
            Self::Entry(error) => error.fmt(f),
        }
    }
}

impl From<OverrideError> for LaunchError {
    fn from(error: OverrideError) -> Self {
        Self::Override(error)
    }
}

impl From<EntryError> for LaunchError {
    fn from(error: EntryError) -> Self {
        Self::Entry(error)
    }
}

/// Whether a positional argument of `hydrust check call` is an override and not a path.
pub fn is_override_argument(argument: &str) -> bool {
    argument.contains('=') || argument.starts_with(['+', '~'])
}

/// The long form of the Hydra short flag `argument`, such as `--config-path` for `-cp`.
pub fn long_flag(argument: &str) -> Option<&'static str> {
    FLAGS
        .iter()
        .find(|(short, long, _)| *short == argument && short != long)
        .map(|(_, long, _)| *long)
}

/// Whether `argument` is the short or the long form of a flag of a launch.
pub fn is_launch_flag(argument: &str) -> bool {
    FLAGS
        .iter()
        .any(|(short, long, _)| [*short, *long].contains(&argument))
}

/// The flag that names the code of a launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryFlag {
    Main,
    Compose,
}

impl EntryFlag {
    fn named(name: &str) -> Option<Self> {
        let (_, _, flag) = FLAGS.iter().find(|(_, long, _)| *long == name)?;
        match flag {
            Flag::Main => Some(Self::Main),
            Flag::Compose => Some(Self::Compose),
            Flag::ConfigPath | Flag::ConfigName | Flag::ConfigDir => None,
        }
    }
}

/// The flag at the end of `text`, the start of a launch, that has no value yet.
pub(crate) fn dangling_entry_flag(text: &str) -> Option<EntryFlag> {
    EntryFlag::named(split_arguments(text).ok()?.last()?)
}

/// The flag and the value of `argument`, such as `--main=app:main`.
pub(crate) fn inline_entry_flag(argument: &str) -> Option<(EntryFlag, &str)> {
    let (name, value) = argument.split_once('=')?;
    Some((EntryFlag::named(name)?, value))
}

/// `text` split into arguments at whitespace. Single and double quotes keep whitespace in
/// one argument.
pub fn split_arguments(text: &str) -> Result<Vec<String>, LaunchError> {
    let arguments = located_arguments(text)?.into_iter();
    let text = |argument: Vec<(usize, char)>| argument.into_iter().map(|(_, char)| char).collect();
    Ok(arguments.map(text).collect())
}

/// [`split_arguments`], with the byte offset in `text` of each character.
pub(crate) fn located_arguments(text: &str) -> Result<Vec<Vec<(usize, char)>>, LaunchError> {
    let mut arguments = Vec::new();
    let mut current = Vec::new();
    let mut started = false;
    let mut quote = None;
    for (offset, char) in text.char_indices() {
        match quote {
            Some(open) if char == open => quote = None,
            Some(_) => current.push((offset, char)),
            None if char == '\'' || char == '"' => {
                quote = Some(char);
                started = true;
            }
            None if char.is_whitespace() => {
                if started {
                    arguments.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push((offset, char));
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err(LaunchError::UnclosedQuote);
    }
    if started {
        arguments.push(current);
    }
    Ok(arguments)
}

impl Launch {
    /// Read a launch from its arguments. A flag takes its value from the next argument,
    /// or after `=` for a long flag. Every other argument is an override.
    pub fn parse<S: AsRef<str>>(arguments: &[S]) -> Result<Self, LaunchError> {
        let mut launch = Self::default();
        let mut arguments = arguments.iter().map(AsRef::as_ref);
        while let Some(argument) = arguments.next() {
            let (name, inline_value) = match argument.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value)),
                _ => (argument, None),
            };
            let flag = FLAGS
                .iter()
                .find(|(short, long, _)| *short == name || *long == name);
            let Some((_, _, flag)) = flag else {
                if argument.starts_with('-') {
                    return Err(LaunchError::UnknownFlag(name.to_string()));
                }
                launch.overrides.push(Override::parse(argument)?);
                continue;
            };
            let value = match inline_value {
                Some(value) => value,
                None => arguments
                    .next()
                    .ok_or_else(|| LaunchError::MissingValue(name.to_string()))?,
            };
            let slot = match flag {
                Flag::ConfigPath => &mut launch.config_path,
                Flag::ConfigName => &mut launch.config_name,
                Flag::ConfigDir => &mut launch.config_dir,
                Flag::Main => &mut launch.main,
                Flag::Compose => &mut launch.compose,
            };
            if slot.replace(value.to_string()).is_some() {
                return Err(LaunchError::Repeated(name.to_string()));
            }
        }
        Ok(launch)
    }

    /// Read a launch from one line of text, as the `run` directive holds it.
    pub fn parse_line(text: &str) -> Result<Self, LaunchError> {
        Self::parse(&split_arguments(text)?)
    }

    /// The contexts of this launch: one, or one per combination of the choices of its
    /// comma lists.
    ///
    /// A relative directory starts at `base`. Where `-cp` or `-cn` is not given, the code that
    /// `--main` or `--compose` names supplies it. As in Hydra, nothing else does.
    pub fn contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        base: &SystemPath,
    ) -> Result<Vec<Context>, LaunchError> {
        let code = NamedCode::read(db, python, self.main.as_deref(), self.compose.as_deref())?;
        code.check(self.config_path.is_some(), self.config_name.is_some())?;
        let primary_root = match &self.config_path {
            Some(config_path) => Some(search_path_root(config_path, base)),
            None => code.config_root,
        };
        let primary = self
            .config_name
            .as_deref()
            .or(code.config_name.as_deref())
            .map(|name| strip_extension(name).to_string());

        let mut roots: Vec<SearchPathRoot> = primary_root.into_iter().collect();
        if let Some(config_dir) = &self.config_dir {
            roots.push(search_path_root(config_dir, base));
        }
        let search_path = ConfigSearchPath::new(roots);
        Ok(expand_sweeps(&self.overrides)
            .into_iter()
            .map(|overrides| Context {
                primary_config: primary.clone(),
                search_path: search_path.clone(),
                overrides,
                base_directory: base.to_path_buf(),
                entry: code.entry.clone(),
                version_base: code.version_base,
                unexpanded_wildcards: false,
            })
            .collect())
    }

    /// The [`contexts`](Self::contexts) of this launch in a `run` directive of a config in
    /// `directory`.
    pub(crate) fn directive_contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        directory: &SystemPath,
    ) -> Result<Vec<Context>, LaunchError> {
        let mut contexts = self.contexts(db, python, directory)?;
        for context in &mut contexts {
            // Hydra resolves `hydra.searchpath` from the current directory of the process, which
            // a directive does not give.
            context.base_directory = python.workspace_root(db).clone();
        }
        Ok(contexts)
    }

    /// Find the contexts of this launch that the config file `path` takes part in: those
    /// whose config search path holds it. A relative directory starts at `base`. The file
    /// is unknown if no context holds it, or if the launch cannot be read.
    pub fn file_contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        open: &dyn OpenDocuments,
        base: &SystemPath,
        path: &SystemPath,
    ) -> FileContexts {
        let contexts: Vec<Context> = self
            .contexts(db, python, base)
            .unwrap_or_default()
            .into_iter()
            .filter(|context| {
                let search_path = context.resolve(db, python, open);
                context.group_of(db, open, &search_path, path).is_some()
            })
            .collect();
        if contexts.is_empty() {
            return FileContexts::unknown();
        }
        FileContexts::explicit(contexts)
    }
}

/// The directory of `root`. `None` for a package that is not found.
pub(super) fn root_directory(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    root: &SearchPathRoot,
    base: &SystemPath,
) -> Option<SystemPathBuf> {
    ConfigSearchPath::new(vec![root.clone()])
        .resolve(db, python, base)
        .directories()
        .first()
        .cloned()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::config::NoOpenDocuments;

    fn launch(text: &str) -> Launch {
        Launch::parse_line(text).unwrap()
    }

    #[test]
    fn reads_flags_and_overrides() {
        let parsed = launch("-cp ../../benchmark -cn ../full/benchmark/sbc -cd extra +a=b ~c");
        assert_eq!(parsed.config_path.as_deref(), Some("../../benchmark"));
        assert_eq!(parsed.config_name.as_deref(), Some("../full/benchmark/sbc"));
        assert_eq!(parsed.config_dir.as_deref(), Some("extra"));
        let overrides: Vec<String> = parsed.overrides.iter().map(Override::to_string).collect();
        assert_eq!(overrides, ["+a=b", "~c"]);

        let long = launch(
            "--config-path=pkg://app.conf --config-name config --config-dir=x --main app.cli:main",
        );
        assert_eq!(long.config_path.as_deref(), Some("pkg://app.conf"));
        assert_eq!(long.config_name.as_deref(), Some("config"));
        assert_eq!(long.config_dir.as_deref(), Some("x"));
        assert_eq!(long.main.as_deref(), Some("app.cli:main"));

        assert_eq!(launch(""), Launch::default());
    }

    #[test]
    fn quotes_keep_whitespace_in_one_argument() {
        assert_eq!(
            split_arguments("  -cp \"my conf\"  name='a b'  x=  ").unwrap(),
            ["-cp", "my conf", "name=a b", "x="]
        );
        assert_eq!(split_arguments("name='a"), Err(LaunchError::UnclosedQuote));
    }

    #[test]
    fn reports_a_launch_it_cannot_read() {
        let error = |text: &str| Launch::parse_line(text).unwrap_err().to_string();
        assert_eq!(
            error("--multirun"),
            "unknown flag `--multirun`: expected -cp, -cn, -cd, --main, --compose or an override"
        );
        assert_eq!(error("-cn"), "`-cn` needs a value");
        assert_eq!(error("-cn a -cn b"), "`-cn` is given more than once");
        assert_eq!(error("db"), "invalid override `db`: expected `key=value`");
    }

    #[test]
    fn splits_paths_from_overrides() {
        for argument in [
            "db=mysql",
            "+experiment=a",
            "~db",
            "++a.b=1",
            "conf/a=b.yaml",
        ] {
            assert!(is_override_argument(argument), "{argument}");
        }
        for argument in ["conf/config.yaml", "conf", ".", "-"] {
            assert!(!is_override_argument(argument), "{argument}");
        }
        assert_eq!(long_flag("-cp"), Some("--config-path"));
        assert_eq!(long_flag("-cn"), Some("--config-name"));
        assert_eq!(long_flag("-cd"), Some("--config-dir"));
        assert_eq!(long_flag("--main"), None);
        assert_eq!(long_flag("-p"), None);
    }

    #[test]
    fn only_the_flags_and_main_give_the_config_path_and_name() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "app.py",
            "import hydra\n\n@hydra.main(config_path='conf', config_name='config')\ndef main(cfg): ...\n",
        );
        fixture.write(
            "bare.py",
            "import hydra\n\n@hydra.main(version_base=None)\ndef main(cfg): ...\n\n@hydra.main()\ndef compat(cfg): ...\n",
        );
        let (db, python) = fixture.env();
        let base = fixture.path("exp");
        let contexts = |text: &str| launch(text).contexts(&db, python, &base).unwrap();
        let directory = |path: &str| SearchPathRoot::Directory(fixture.path(path));

        let empty = contexts("--main launch:main ");
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].primary_config, None);
        assert!(empty[0].search_path.roots.is_empty());

        let named = contexts("--main launch:main -cn config");
        assert_eq!(named[0].primary_config.as_deref(), Some("config"));
        assert!(named[0].search_path.roots.is_empty());

        let moved = contexts("--main launch:main -cp .. -cd ../extra -cn config.yaml");
        assert_eq!(moved[0].primary_config.as_deref(), Some("config"));
        assert_eq!(
            moved[0].search_path.roots,
            [directory("."), directory("extra")]
        );

        let package = contexts("--main launch:main -cp pkg://app.conf -cn config");
        assert_eq!(
            package[0].search_path.roots,
            [SearchPathRoot::Package("app.conf".to_string())]
        );

        let from_main = contexts("--main app:main");
        assert_eq!(from_main[0].primary_config.as_deref(), Some("config"));
        assert_eq!(from_main[0].search_path.roots, [directory("conf")]);

        // From `version_base="1.2"`, a decorator with no `config_path` gives no directory.
        let bare_main = contexts("--main bare:main -cn config");
        assert_eq!(bare_main[0].primary_config.as_deref(), Some("config"));
        assert!(bare_main[0].search_path.roots.is_empty());

        // Below 1.2, it gives the directory of the Python file.
        let compat_main = contexts("--main bare:compat -cn config");
        assert_eq!(compat_main[0].search_path.roots, [directory(".")]);
    }

    #[test]
    fn a_comma_list_gives_one_context_per_choice() {
        let fixture = Fixture::with_launcher();
        let (db, python) = fixture.env();
        let contexts = launch("--main launch:main -cp conf -cn config db=mysql,postgres")
            .contexts(&db, python, &fixture.path("."))
            .unwrap();

        let overrides: Vec<String> = contexts
            .iter()
            .map(|context| context.overrides[0].to_string())
            .collect();
        assert_eq!(overrides, ["db=mysql", "db=postgres"]);
    }

    #[test]
    fn no_name_gives_no_primary() {
        let fixture = Fixture::with_launcher();
        let (db, python) = fixture.env();
        let contexts = launch("--main launch:main -cd conf")
            .contexts(&db, python, &fixture.path("."))
            .unwrap();
        assert_eq!(contexts[0].primary_config, None);
    }

    #[test]
    fn a_file_takes_part_in_the_contexts_whose_search_path_holds_it() {
        let fixture = Fixture::with_launcher();
        fixture.write("conf/config.yaml", "a: 1\n");
        fixture.write("conf/db/mysql.yaml", "host: x\n");
        fixture.write("other/b.yaml", "b: 1\n");
        let (db, python) = fixture.env();
        let base = fixture.path(".");
        let launch = launch("--main launch:main -cp conf -cn config db=mysql,postgres");
        let file_contexts = |path: &str| {
            launch.file_contexts(&db, python, &NoOpenDocuments, &base, &fixture.path(path))
        };

        let held = file_contexts("conf/db/mysql.yaml");
        assert!(held.is_runnable());
        assert_eq!(held.contexts.len(), 2);

        assert_eq!(file_contexts("other/b.yaml"), FileContexts::unknown());
    }

    #[test]
    fn a_compose_call_gives_what_the_launch_does_not() {
        let fixture = Fixture::new();
        fixture.write(
            "app.py",
            "from hydra import compose, initialize\n\nwith initialize(config_path='conf', version_base=None):\n    compose('config')\n\nclass Test:\n    def fit(self):\n        with initialize(config_path='conf', version_base=None):\n            compose('train')\n            compose(name())\n\ndef plain(): ...\n",
        );
        let (db, python) = fixture.env();
        let contexts = |text: &str| {
            let contexts = launch(text).contexts(&db, python, &fixture.path("."));
            contexts.map_err(|error| error.to_string())
        };
        let conf = [SearchPathRoot::Directory(fixture.path("conf"))];

        let module = contexts("--compose app").unwrap();
        assert_eq!(module[0].primary_config.as_deref(), Some("config"));
        assert_eq!(module[0].search_path.roots, conf);
        let method = contexts("--compose app:Test.fit -cn train").unwrap();
        assert_eq!(method[0].primary_config.as_deref(), Some("train"));
        assert_eq!(method[0].search_path.roots, conf);

        for (text, error) in [
            (
                "--compose app:Test.fit",
                "hydrust cannot read one `config_name` from the `compose` calls of `app:Test.fit`. Give it in the runtime context",
            ),
            ("--compose app:plain", "`app:plain` has no `compose` call"),
            (
                "--compose app:",
                "`app:` is not `module` or `module:function`",
            ),
            ("--compose lost", "could not find the module `lost`"),
            (
                "--compose app --main app:main",
                "give only one of `--main` and `--compose`",
            ),
        ] {
            assert_eq!(contexts(text).unwrap_err(), error);
        }
    }
}
