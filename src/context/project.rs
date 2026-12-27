//! The project file: `hydrust.toml`, or `[tool.hydrust]` in `pyproject.toml`, with the
//! `[[context]]` blocks that say which launches the project has.

use std::collections::HashSet;
use std::sync::Arc;

use ruff_db::files::{File, system_path_to_file};
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use serde::Deserialize;

use super::expand::expand_wildcards;
use super::inferred::{can_find_primary_of, is_loaded_by_stored, leaves_out};
use super::launch::root_directory;
use super::{ContextOrigin, FileContext, FileContexts, FileStatus, WildcardOptions};
use crate::config::{
    CONFIG_EXTENSION, ConfigSearchPath, Context, EntryPoint, OpenDocuments, Override,
    SearchPathRoot, VersionBase, YML_EXTENSION, expand_sweeps, has_wildcard, is_group_key,
    matches_absolute, matches_path, matching_ancestors, normalize, relative_from, search_path_root,
    strip_extension,
};
use crate::launch_code::{EntryError, NamedCode};
use crate::python::environment::PythonConfig;

const HYDRUST_TOML: &str = "hydrust.toml";
const PYPROJECT_TOML: &str = "pyproject.toml";

/// The names of the project file, in order of precedence.
pub const PROJECT_FILE_NAMES: [&str; 2] = [HYDRUST_TOML, PYPROJECT_TOML];

pub fn is_project_file_name(name: &str) -> bool {
    PROJECT_FILE_NAMES.contains(&name)
}

/// The contexts a project declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectFile {
    /// The file the blocks come from. Relative paths in it start at its directory.
    pub path: SystemPathBuf,
    pub blocks: Vec<ContextBlock>,
}

/// One `[[context]]` block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextBlock {
    /// `module:function`, whose `@hydra.main` decorator gives the defaults of
    /// `config-path` and `config-name`.
    pub main: Option<String>,
    /// `module` or `module:function`, whose `compose` call launches the block. It gives the
    /// defaults of `config-path` and `config-name`.
    pub compose: Option<String>,
    /// The directory or `pkg://` package of the primary config. Overrides the
    /// `config_path` of `main`.
    pub config_path: Option<String>,
    /// The primary configs. A name can be a glob and can contain `..`.
    pub config_names: Vec<String>,
    /// An additional config directory, added to the config search path. It can be a glob; each match is the search path of
    /// the files under it.
    pub config_dir: Option<String>,
    /// The overrides of each launch. One empty list when the block gives none.
    pub overrides: Vec<Vec<Override>>,
    /// Globs of the files and directories the block does not apply to.
    pub exclude: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct RawBlock {
    main: Option<String>,
    compose: Option<String>,
    config_path: Option<String>,
    config_name: Option<OneOrMany>,
    config_dir: Option<String>,
    overrides: Option<RawOverrides>,
    exclude: Option<OneOrMany>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(text) => vec![text],
            Self::Many(texts) => texts,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawOverrides {
    One(Vec<String>),
    Many(Vec<Vec<String>>),
}

impl ContextBlock {
    fn from_raw(raw: RawBlock) -> Result<Self, String> {
        let config_names = raw.config_name.map(OneOrMany::into_vec).unwrap_or_default();
        let exclude = raw.exclude.map(OneOrMany::into_vec).unwrap_or_default();
        let launches = match raw.overrides {
            None => vec![Vec::new()],
            Some(RawOverrides::One(launch)) => vec![launch],
            Some(RawOverrides::Many(launches)) => launches,
        };
        let overrides = launches
            .iter()
            .map(|launch| {
                launch
                    .iter()
                    .map(|text| Override::parse(text).map_err(|error| error.to_string()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;
        match (&raw.main, &raw.compose) {
            (None, None) => return Err(EntryError::Missing.to_string()),
            (Some(_), Some(_)) => return Err(EntryError::Both.to_string()),
            _ => {}
        }
        Ok(Self {
            main: raw.main,
            compose: raw.compose,
            config_path: raw.config_path,
            config_names,
            config_dir: raw.config_dir,
            overrides,
            exclude,
        })
    }
}

/// The blocks in the text of the project file named `name`. `None` for a `pyproject.toml`
/// with no `[tool.hydrust]` table.
fn parse_blocks(name: &str, text: &str) -> Result<Option<Vec<ContextBlock>>, String> {
    let document: toml::Table = text.parse().map_err(|error: toml::de::Error| {
        // The message of the toml crate ends with a line break.
        error.to_string().trim_end().to_string()
    })?;
    let table = if name == PYPROJECT_TOML {
        let Some(tool) = document.get("tool").and_then(|tool| tool.get("hydrust")) else {
            return Ok(None);
        };
        tool.as_table()
            .ok_or_else(|| "`tool.hydrust` must be a table".to_string())?
    } else {
        if document.contains_key("tool") {
            return Err(format!(
                "`{HYDRUST_TOML}` takes `[[context]]` at the top level, not `[[tool.hydrust.context]]`"
            ));
        }
        &document
    };
    let Some(contexts) = table.get("context") else {
        return Ok(Some(Vec::new()));
    };
    let contexts = contexts
        .as_array()
        .ok_or_else(|| "`context` must be an array of tables: write `[[context]]`".to_string())?;
    contexts
        .iter()
        .enumerate()
        .map(|(index, context)| {
            let in_block = |error: String| format!("context {}: {error}", index + 1);
            let raw: RawBlock = context
                .clone()
                .try_into()
                .map_err(|error: toml::de::Error| in_block(error.message().to_string()))?;
            ContextBlock::from_raw(raw).map_err(in_block)
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// The result of reading one project file. Equality is by pointer, as for `ParsedYaml`.
#[derive(Clone)]
pub struct ParsedProjectFile {
    inner: Arc<Result<Option<ProjectFile>, String>>,
}

impl PartialEq for ParsedProjectFile {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for ParsedProjectFile {}

/// Depends on the text of `file`, so it is read again after `File::sync_path` reports a
/// change to it.
#[salsa::tracked(returns(clone), no_eq)]
fn parsed_project_file(db: &dyn ruff_db::Db, file: File) -> ParsedProjectFile {
    let path = file.path(db).as_system_path().map(SystemPath::to_path_buf);
    let name = path.as_deref().and_then(SystemPath::file_name);
    let result = match (&path, name) {
        (Some(path), Some(name)) => parse_blocks(name, source_text(db, file).as_str())
            .map(|blocks| {
                blocks.map(|blocks| ProjectFile {
                    path: path.clone(),
                    blocks,
                })
            })
            .map_err(|error| format!("{path}: {error}")),
        _ => Ok(None),
    };
    if let Err(error) = &result {
        tracing::warn!("Ignoring the project file: {error}");
    }
    ParsedProjectFile {
        inner: Arc::new(result),
    }
}

/// The closest project file to the directory `root`: the search starts at `root` and
/// goes up through its ancestors. The first directory with a `hydrust.toml`, or a
/// `pyproject.toml` with a `[tool.hydrust]` table, gives the project file. `Ok(None)`
/// when no ancestor has a project file. `Err` holds the message for the first file that
/// cannot be read, also when it is above `root`.
///
/// The files are read through `ruff_db` files, so the result follows `File::sync_path`.
pub fn load_project_file(
    db: &dyn ruff_db::Db,
    root: &SystemPath,
) -> Result<Option<ProjectFile>, String> {
    let root = SystemPath::absolute(root, db.system().current_directory());
    for directory in root.ancestors() {
        if let Some(project) = project_file_in(db, directory)? {
            return Ok(Some(project));
        }
    }
    Ok(None)
}

/// The project file in `directory` only: `hydrust.toml`, else the `[tool.hydrust]`
/// table of `pyproject.toml`.
fn project_file_in(
    db: &dyn ruff_db::Db,
    directory: &SystemPath,
) -> Result<Option<ProjectFile>, String> {
    for name in PROJECT_FILE_NAMES {
        let Ok(file) = system_path_to_file(db, directory.join(name)) else {
            continue;
        };
        match &*parsed_project_file(db, file).inner {
            Ok(None) => continue,
            Ok(Some(project)) => return Ok(Some(project.clone())),
            Err(error) => return Err(error.clone()),
        }
    }
    Ok(None)
}

/// What one block says about one file.
#[derive(Default)]
struct BlockMatch {
    contexts: Vec<Context>,
    /// Whether the file is in a config directory of the block.
    inside: bool,
    /// Whether a `config-name` of the block with no wildcard names the file.
    named: bool,
    /// Whether the search of the installed packages can find a launch that loads the file.
    can_change: bool,
}

impl ProjectFile {
    /// The directory that the relative paths of the file start at.
    pub fn directory(&self) -> &SystemPath {
        self.path.parent().unwrap_or(&self.path)
    }

    /// The contexts of the config file `path`: those of every block that makes it
    /// runnable, in the order of the blocks.
    pub fn file_contexts(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        open: &dyn OpenDocuments,
        wildcards: WildcardOptions,
        path: &SystemPath,
    ) -> FileContexts {
        let mut inside = false;
        let mut can_change = false;
        let mut contexts: Vec<FileContext> = Vec::new();
        let mut seen: HashSet<Context> = HashSet::new();
        for block in &self.blocks {
            let found = block.match_file(db, python, open, self.directory(), path);
            inside |= found.inside;
            can_change |= found.can_change;
            for context in found.contexts {
                let written = context.overrides.clone();
                let launches = match wildcards {
                    WildcardOptions::Expand => expand_wildcards(db, python, open, context),
                    WildcardOptions::Skip => vec![context],
                };
                let expanded = launches.len() != 1 || launches[0].overrides != written;
                for launch in launches {
                    if expanded && leaves_out(db, python, &launch, path) {
                        continue;
                    }
                    if seen.insert(launch.clone()) {
                        contexts.push(FileContext {
                            context: launch,
                            origin: ContextOrigin {
                                pattern: expanded.then(|| written.clone()),
                                ..ContextOrigin::default()
                            },
                        });
                    }
                }
            }
        }
        let status = if !contexts.is_empty() {
            FileStatus::Runnable
        } else if inside {
            FileStatus::Fragment
        } else {
            FileStatus::Unknown
        };
        FileContexts {
            status,
            contexts,
            can_change,
            ..FileContexts::unknown()
        }
    }
}

impl ProjectFile {
    /// Whether a `config-name` with no wildcard names the config file `path`.
    pub(super) fn names(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        open: &dyn OpenDocuments,
        path: &SystemPath,
    ) -> bool {
        self.blocks.iter().any(|block| {
            block
                .match_file(db, python, open, self.directory(), path)
                .named
        })
    }
}

impl ContextBlock {
    /// Whether an `exclude` glob matches `path` or one of its directories. A relative
    /// glob starts at `directory`.
    fn excludes(&self, directory: &SystemPath, path: &SystemPath) -> bool {
        self.exclude.iter().any(|pattern| {
            let pattern = normalize(&SystemPath::absolute(pattern, directory));
            path.ancestors()
                .any(|candidate| matches_absolute(&pattern, candidate))
        })
    }

    /// The code that launches the block. `None` if hydrust cannot read it, with a warning.
    fn code(&self, db: &dyn ty_python_semantic::Db, python: PythonConfig) -> Option<NamedCode> {
        let key = CodeKey::new(
            db,
            self.main.clone(),
            self.compose.clone(),
            self.config_path.is_some(),
            !self.config_names.is_empty(),
        );
        block_code(db, python, key)
    }

    fn match_file(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        open: &dyn OpenDocuments,
        directory: &SystemPath,
        path: &SystemPath,
    ) -> BlockMatch {
        if self.excludes(directory, path) {
            return BlockMatch::default();
        }
        let Some(code) = self.code(db, python) else {
            return BlockMatch::default();
        };
        let primary_root = match &self.config_path {
            Some(config_path) => Some(search_path_root(config_path, directory)),
            None => code.config_root.clone(),
        };
        let primary_directory = primary_root
            .as_ref()
            .and_then(|root| root_directory(db, python, root, directory));
        let config_names: Vec<&str> = if self.config_names.is_empty() {
            code.config_name.as_deref().into_iter().collect()
        } else {
            self.config_names.iter().map(String::as_str).collect()
        };

        let extras = self.config_directories(db, python, directory, path);
        let launches: Vec<Vec<Override>> = self
            .overrides
            .iter()
            .flat_map(|overrides| expand_sweeps(overrides))
            .collect();

        let mut found = BlockMatch::default();
        for (extra_root, extra_directory) in extras {
            let search_path =
                ConfigSearchPath::new(primary_root.iter().cloned().chain(extra_root).collect());
            let launch = BlockLaunch {
                search_path: &search_path,
                base: directory,
                primary_directory: primary_directory.as_deref(),
                extra_directory: extra_directory.as_deref(),
                config_names: &config_names,
                version_base: code.version_base,
                entry: &code.entry,
            };
            found.inside |= launch.holds(path);
            found.named |= launch.is_primary(path, |name| {
                !has_wildcard(name) && self.config_names.iter().any(|written| written == name)
            });
            for overrides in &launches {
                let mut contexts = launch.contexts(path, overrides);
                if contexts.is_empty() {
                    contexts = launch.named_contexts(overrides);
                    found.can_change |= contexts
                        .iter()
                        .any(|context| can_find_primary_of(db, python, open, context));
                    contexts.retain(|context| is_loaded_by_stored(db, python, open, context, path));
                }
                for context in contexts {
                    if !found.contexts.contains(&context) {
                        found.contexts.push(context);
                    }
                }
            }
        }
        found
    }

    /// Each directory that the config directory can be for the file `path`, with its root.
    fn config_directories(
        &self,
        db: &dyn ty_python_semantic::Db,
        python: PythonConfig,
        directory: &SystemPath,
        path: &SystemPath,
    ) -> Vec<(Option<SearchPathRoot>, Option<SystemPathBuf>)> {
        let Some(config_dir) = &self.config_dir else {
            return vec![(None, None)];
        };
        match search_path_root(config_dir, directory) {
            // Only the text of the key is a pattern: the directory it starts at can
            // hold `?`, as the `\\?\` prefix of a Windows path does.
            SearchPathRoot::Directory(pattern) if has_wildcard(config_dir) => {
                let matches: Vec<_> = matching_ancestors(&pattern, path)
                    .map(|found| {
                        let found = found.to_path_buf();
                        (Some(SearchPathRoot::Directory(found.clone())), Some(found))
                    })
                    .collect();
                if matches.is_empty() {
                    // The directory of this launch is not known from this file.
                    vec![(Some(SearchPathRoot::Unsupported(config_dir.clone())), None)]
                } else {
                    matches
                }
            }
            root => {
                let found = root_directory(db, python, &root, directory);
                vec![(Some(root), found)]
            }
        }
    }
}

#[salsa::interned]
struct CodeKey {
    main: Option<String>,
    compose: Option<String>,
    has_path: bool,
    has_name: bool,
}

/// A failure is logged here, in a salsa query, so it is logged once and not on each diagnostics
/// run. It is logged again after the Python file changes.
#[salsa::tracked(returns(clone))]
fn block_code<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: CodeKey<'db>,
) -> Option<NamedCode> {
    let (main, compose) = (key.main(db), key.compose(db));
    let code = NamedCode::read(db, python, main.as_deref(), compose.as_deref()).and_then(|code| {
        code.check(*key.has_path(db), *key.has_name(db))
            .map(|()| code)
    });
    match code {
        Ok(code) => Some(code),
        Err(error) => {
            let name = if main.is_some() { "main" } else { "compose" };
            tracing::warn!("Ignoring a context of the project file: {name}: {error}");
            None
        }
    }
}

/// A block with one directory chosen for its config directory.
struct BlockLaunch<'a> {
    search_path: &'a ConfigSearchPath,
    base: &'a SystemPath,
    primary_directory: Option<&'a SystemPath>,
    extra_directory: Option<&'a SystemPath>,
    config_names: &'a [&'a str],
    version_base: VersionBase,
    entry: &'a EntryPoint,
}

impl BlockLaunch<'_> {
    fn directories(&self) -> impl Iterator<Item = &SystemPath> {
        [self.primary_directory, self.extra_directory]
            .into_iter()
            .flatten()
    }

    fn holds(&self, path: &SystemPath) -> bool {
        self.directories()
            .any(|directory| path.starts_with(directory))
    }

    fn context(&self, primary: Option<String>, overrides: Vec<Override>) -> Context {
        let unexpanded_wildcards = overrides
            .iter()
            .any(|item| is_group_key(&item.key) && item.value.as_deref().is_some_and(has_wildcard));
        Context {
            primary_config: primary,
            search_path: self.search_path.clone(),
            overrides,
            base_directory: self.base.to_path_buf(),
            entry: self.entry.clone(),
            version_base: self.version_base,
            unexpanded_wildcards,
        }
    }

    /// `path` with no extension that Hydra adds: a `.yml` name is written whole.
    fn stem<'p>(&self, path: &'p SystemPath) -> Option<&'p SystemPath> {
        match path.as_str().strip_suffix(CONFIG_EXTENSION) {
            Some(stem) => Some(SystemPath::new(stem)),
            None => (self.version_base.loads_yml() && path.as_str().ends_with(YML_EXTENSION))
                .then_some(path),
        }
    }

    /// Whether one of the config names that `accepts` keeps matches the config file `path`.
    fn is_primary(&self, path: &SystemPath, accepts: impl Fn(&str) -> bool) -> bool {
        let (Some(stem), Some(primary_directory)) = (self.stem(path), self.primary_directory)
        else {
            return false;
        };
        self.config_names
            .iter()
            .filter(|name| accepts(name))
            .any(|name| {
                let pattern = normalize(&primary_directory.join(strip_extension(name)));
                matches_absolute(&pattern, stem)
            })
    }

    /// The contexts with `launch` as the overrides, one for each config name with no wildcard.
    fn named_contexts(&self, launch: &[Override]) -> Vec<Context> {
        self.config_names
            .iter()
            .filter(|name| !has_wildcard(name))
            .map(|name| self.context(Some(strip_extension(name).to_string()), launch.to_vec()))
            .collect()
    }

    /// The contexts with `launch` as the overrides that make the config file `path` runnable: as
    /// a primary config, else as the config that an override selects.
    fn contexts(&self, path: &SystemPath, launch: &[Override]) -> Vec<Context> {
        let Some(stem) = self.stem(path) else {
            return Vec::new();
        };

        if let Some(primary_directory) = self.primary_directory
            && self.is_primary(path, |_| true)
        {
            let primary = relative_from(stem, primary_directory);
            return vec![self.context(Some(primary), launch.to_vec())];
        }

        let mut contexts = Vec::new();
        for root in self.directories() {
            let Ok(relative) = stem.strip_prefix(root) else {
                continue;
            };
            let config_path = relative.as_str().replace('\\', "/");
            for (index, item) in launch.iter().enumerate() {
                let Some(pattern) = item.config_path() else {
                    continue;
                };
                if !matches_path(&pattern, &config_path) {
                    continue;
                }
                let group = item.key.trim_matches('/');
                let mut overrides = launch.to_vec();
                overrides[index] = if has_wildcard(group) {
                    // The pattern does not say where the group ends, so the option
                    // is the file name.
                    let Some((group, option)) = config_path.rsplit_once('/') else {
                        continue;
                    };
                    Override {
                        key: group.to_string(),
                        value: Some(option.to_string()),
                        ..item.clone()
                    }
                } else {
                    let Some(option) = config_path
                        .get(group.len() + 1..)
                        .filter(|option| !option.is_empty())
                    else {
                        continue;
                    };
                    item.with_value(option)
                };
                let named = self.named_contexts(&overrides);
                if named.is_empty() {
                    contexts.push(self.context(None, overrides));
                }
                contexts.extend(named);
            }
        }
        contexts
    }
}

#[cfg(test)]
mod tests {
    use ruff_db::files::File;

    use super::*;
    use crate::compose::compose;
    use crate::compose::test_support::Fixture;
    use crate::config::NoOpenDocuments;
    use crate::database::HydraDatabase;
    use crate::python::test_support::test_db;

    const ISSUE_EXAMPLE: &str = r#"
[[tool.hydrust.context]]
main = "my_app.cli:main"
config-dir = "experiments/*/configs"
overrides = ["+experiment=*"]

[[tool.hydrust.context]]
main = "launch:main"
config-path = "pkg://my_app.conf.benchmark"
config-name = ["*", "../full/benchmark/*"]
overrides = [[], ["predictor=baseline"]]
"#;

    fn blocks(name: &str, text: &str) -> Vec<ContextBlock> {
        parse_blocks(name, text).unwrap().unwrap()
    }

    fn error(name: &str, text: &str) -> String {
        parse_blocks(name, text).unwrap_err()
    }

    fn texts(launches: &[Vec<Override>]) -> Vec<Vec<String>> {
        launches
            .iter()
            .map(|launch| launch.iter().map(Override::to_string).collect())
            .collect()
    }

    #[test]
    fn reads_the_blocks_of_a_pyproject() {
        let blocks = blocks(PYPROJECT_TOML, ISSUE_EXAMPLE);

        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].main.as_deref(), Some("my_app.cli:main"));
        assert_eq!(
            blocks[0].config_dir.as_deref(),
            Some("experiments/*/configs")
        );
        assert_eq!(texts(&blocks[0].overrides), [["+experiment=*"]]);
        assert_eq!(
            blocks[1].config_path.as_deref(),
            Some("pkg://my_app.conf.benchmark")
        );
        assert_eq!(blocks[1].config_names, ["*", "../full/benchmark/*"]);
        assert_eq!(
            texts(&blocks[1].overrides),
            [vec![], vec!["predictor=baseline".to_string()]]
        );
    }

    #[test]
    fn reads_the_same_keys_at_the_top_of_a_hydrust_toml() {
        let blocks = blocks(
            HYDRUST_TOML,
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n\n[[context]]\nmain = \"launch:main\"\nconfig-dir = \"extra\"\noverrides = []\n",
        );

        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].config_names, ["config"]);
        assert_eq!(texts(&blocks[0].overrides), [Vec::<String>::new()]);
        assert_eq!(texts(&blocks[1].overrides), [Vec::<String>::new()]);
    }

    #[test]
    fn a_file_with_no_contexts_is_not_an_error() {
        assert_eq!(
            parse_blocks(PYPROJECT_TOML, "[tool.ruff]\nline-length = 100\n"),
            Ok(None)
        );
        assert_eq!(
            parse_blocks(PYPROJECT_TOML, "[tool.hydrust]\nfuture-key = 1\n"),
            Ok(Some(Vec::new()))
        );
        assert_eq!(parse_blocks(HYDRUST_TOML, ""), Ok(Some(Vec::new())));
    }

    #[test]
    fn a_tool_table_in_a_hydrust_toml_is_an_error() {
        let expected =
            "`hydrust.toml` takes `[[context]]` at the top level, not `[[tool.hydrust.context]]`";
        assert_eq!(error(HYDRUST_TOML, ISSUE_EXAMPLE), expected);
        assert_eq!(
            error(HYDRUST_TOML, "[tool.ruff]\nline-length = 100\n"),
            expected
        );
        assert_eq!(
            error(
                HYDRUST_TOML,
                "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\n\n[[tool.hydrust.context]]\nmain = \"launch:main\"\nconfig-path = \"b\"\n"
            ),
            expected
        );
        // The same text is right in a `pyproject.toml`, and other tools stay there.
        assert_eq!(blocks(PYPROJECT_TOML, ISSUE_EXAMPLE).len(), 2);
        assert_eq!(
            parse_blocks(PYPROJECT_TOML, "[tool.ruff]\nline-length = 100\n"),
            Ok(None)
        );
    }

    #[test]
    fn a_double_star_config_dir_matches_any_depth() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-dir = \"research/**/configs\"\noverrides = [\"+experiment=*\"]\n",
        );
        let runnable = |path: &str, root: &str| {
            assert_eq!(
                contexts(&fixture, path),
                (
                    FileStatus::Runnable,
                    vec![format!("- | {root} | +experiment=e")]
                ),
                "{path}"
            );
        };

        runnable("research/configs/experiment/e.yaml", "research/configs");
        runnable("research/a/configs/experiment/e.yaml", "research/a/configs");
        runnable(
            "research/x/y/a/configs/experiment/e.yaml",
            "research/x/y/a/configs",
        );
        assert_eq!(
            contexts(&fixture, "research/a/configs/model/m.yaml").0,
            FileStatus::Fragment
        );
        assert_eq!(
            contexts(&fixture, "other/a/configs/experiment/e.yaml").0,
            FileStatus::Unknown
        );
    }

    #[test]
    fn a_double_star_at_the_end_gives_each_ancestor_as_a_root() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-dir = \"research/**\"\noverrides = [\"+experiment=*\"]\n",
        );
        // Only the root two levels above the file makes `experiment/e` the config.
        assert_eq!(
            contexts(&fixture, "research/a/b/experiment/e.yaml"),
            (
                FileStatus::Runnable,
                vec!["- | research/a/b | +experiment=e".to_string()]
            )
        );
        assert_eq!(
            contexts(&fixture, "research/experiment/e.yaml").1,
            ["- | research | +experiment=e"]
        );
    }

    #[test]
    fn a_wildcard_group_takes_the_group_of_the_file() {
        let fixture = Fixture::with_launcher();
        for (pattern, path, expected) in [
            ("+*=*", "configs/experiment/e.yaml", "+experiment=e"),
            ("+exp*=*", "configs/experiment/e.yaml", "+experiment=e"),
            (
                "+**=*",
                "configs/experiment/sub/n.yaml",
                "+experiment/sub=n",
            ),
            ("+**=*", "configs/experiment/e.yaml", "+experiment=e"),
            (
                "+experiment=**",
                "configs/experiment/sub/n.yaml",
                "+experiment=sub/n",
            ),
        ] {
            fixture.write(
                "hydrust.toml",
                &format!("[[context]]\nmain = \"launch:main\"\nconfig-dir = \"configs\"\noverrides = [\"{pattern}\"]\n"),
            );
            assert_eq!(
                contexts(&fixture, path),
                (
                    FileStatus::Runnable,
                    vec![format!("- | configs | {expected}")]
                ),
                "{pattern} for {path}"
            );
        }

        // `**` matches no component, so `experiment/**` matches the root-level
        // `experiment.yaml`. It leaves no option, so the file is no selected config.
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-dir = \"configs\"\noverrides = [\"+experiment=**\"]\n",
        );
        assert_eq!(
            contexts(&fixture, "configs/experiment.yaml"),
            (FileStatus::Fragment, Vec::new())
        );
    }

    #[test]
    fn reports_bad_input() {
        assert!(error(HYDRUST_TOML, "[[context]\n").contains("TOML parse error"));
        assert_eq!(
            error(HYDRUST_TOML, "[context]\nconfig-path = \"conf\"\n"),
            "`context` must be an array of tables: write `[[context]]`"
        );
        assert_eq!(
            error(PYPROJECT_TOML, "[tool]\nhydrust = 1\n"),
            "`tool.hydrust` must be a table"
        );
        let unknown = error(HYDRUST_TOML, "[[context]]\nconfig_path = \"conf\"\n");
        assert!(
            unknown.starts_with("context 1: unknown field `config_path`"),
            "{unknown}"
        );
        assert!(
            error(
                HYDRUST_TOML,
                "[[context]]\nmain = \"launch:main\"\nconfig-path = 3\n"
            )
            .starts_with("context 1: "),
        );
        assert_eq!(
            error(
                HYDRUST_TOML,
                "[[context]]\nmain = \"launch:main\"\nconfig-path = \"a\"\n\n[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\noverrides = [\"db\"]\n"
            ),
            "context 2: invalid override `db`: expected `key=value`"
        );
        assert_eq!(
            error(
                HYDRUST_TOML,
                "[[context]]\nmain = \"launch:main\"\n\n[[context]]\nconfig-path = \"conf\"\n"
            ),
            "context 2: give the code that launches it, with `main` or `compose`"
        );
        assert_eq!(
            error(
                HYDRUST_TOML,
                "[[context]]\nmain = \"launch:main\"\ncompose = \"launch\"\n"
            ),
            "context 1: give only one of `main` and `compose`"
        );
        assert!(
            error(
                HYDRUST_TOML,
                "[[context]]\nmain = \"launch:main\"\nconfig-path = \"a\"\noverrides = [\"a=b\", [\"c=d\"]]\n"
            )
            .starts_with("context 1: ")
        );
    }

    fn env(fixture: &Fixture) -> (HydraDatabase, PythonConfig) {
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        (db, python)
    }

    fn load(fixture: &Fixture, db: &HydraDatabase) -> Result<Option<ProjectFile>, String> {
        load_project_file(db, &fixture.path("."))
    }

    #[test]
    fn hydrust_toml_wins_over_pyproject() {
        let fixture = Fixture::with_launcher();
        let (mut db, _) = env(&fixture);
        assert_eq!(load(&fixture, &db), Ok(None));

        let pyproject = fixture.write(
            "pyproject.toml",
            "[[tool.hydrust.context]]\nmain = \"launch:main\"\nconfig-path = \"from_pyproject\"\n",
        );
        File::sync_path(&mut db, &pyproject);
        let project = load(&fixture, &db).unwrap().unwrap();
        assert_eq!(project.path, pyproject);
        assert_eq!(*project.directory(), *fixture.path("."));
        assert_eq!(
            project.blocks[0].config_path.as_deref(),
            Some("from_pyproject")
        );

        let hydrust = fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"from_hydrust\"\n",
        );
        File::sync_path(&mut db, &hydrust);
        let project = load(&fixture, &db).unwrap().unwrap();
        assert_eq!(project.path, hydrust);
        assert_eq!(
            project.blocks[0].config_path.as_deref(),
            Some("from_hydrust")
        );
    }

    #[test]
    fn a_pyproject_with_no_hydrust_table_is_no_project_file() {
        let fixture = Fixture::new();
        fixture.write("pyproject.toml", "[project]\nname = \"app\"\n");
        let (db, _) = env(&fixture);
        assert_eq!(load(&fixture, &db), Ok(None));
    }

    #[test]
    fn the_search_goes_up_from_the_root() {
        let fixture = Fixture::with_launcher();
        let parent = fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\n",
        );
        fixture.write("app/main.py", "");
        let db = test_db();

        let project = load_project_file(&db, &fixture.path("app"))
            .unwrap()
            .unwrap();
        assert_eq!(project.path, parent);
        // Relative paths start at the directory of the file, not at the root.
        assert_eq!(*project.directory(), *fixture.path("."));
    }

    #[test]
    fn the_closest_project_file_wins() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"outer\"\n",
        );
        // A `pyproject.toml` closer to the root wins over a `hydrust.toml` above it.
        let inner = fixture.write(
            "app/pyproject.toml",
            "[[tool.hydrust.context]]\nmain = \"launch:main\"\nconfig-path = \"inner\"\n",
        );
        let db = test_db();

        let project = load_project_file(&db, &fixture.path("app"))
            .unwrap()
            .unwrap();
        assert_eq!(project.path, inner);
    }

    #[test]
    fn a_pyproject_with_no_hydrust_table_does_not_stop_the_search() {
        let fixture = Fixture::with_launcher();
        let outer = fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\n",
        );
        fixture.write("app/pyproject.toml", "[project]\nname = \"app\"\n");
        let db = test_db();

        let project = load_project_file(&db, &fixture.path("app"))
            .unwrap()
            .unwrap();
        assert_eq!(project.path, outer);
    }

    #[test]
    fn a_project_file_below_the_root_is_not_read() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "app/hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\n",
        );
        let (db, _) = env(&fixture);
        assert_eq!(load(&fixture, &db), Ok(None));
    }

    #[test]
    fn the_project_file_follows_the_disk() {
        let fixture = Fixture::with_launcher();
        let path = fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"one\"\n",
        );
        let (mut db, _) = env(&fixture);
        let config_path = |db: &HydraDatabase| {
            load(&fixture, db).map(|project| project.unwrap().blocks[0].config_path.clone())
        };
        assert_eq!(config_path(&db), Ok(Some("one".to_string())));

        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"two\"\n",
        );
        File::sync_path(&mut db, &path);
        assert_eq!(config_path(&db), Ok(Some("two".to_string())));

        fixture.write("hydrust.toml", "[[context]\n");
        File::sync_path(&mut db, &path);
        let error = load(&fixture, &db).unwrap_err();
        assert!(error.starts_with(path.as_str()), "{error}");

        std::fs::remove_file(path.as_std_path()).unwrap();
        File::sync_path(&mut db, &path);
        assert_eq!(load(&fixture, &db), Ok(None));
    }

    fn skipped_wildcards(
        project: &ProjectFile,
        db: &HydraDatabase,
        python: PythonConfig,
        path: &SystemPath,
    ) -> FileContexts {
        project.file_contexts(db, python, &NoOpenDocuments, WildcardOptions::Skip, path)
    }

    /// The status of `path` and its contexts as `primary | roots | overrides`, with paths
    /// from the fixture.
    fn contexts(fixture: &Fixture, path: &str) -> (FileStatus, Vec<String>) {
        let (db, python) = env(fixture);
        let project = load(fixture, &db).unwrap().unwrap();
        let found = skipped_wildcards(&project, &db, python, &fixture.path(path));
        let root = fixture.path(".");
        let described = found
            .contexts
            .iter()
            .map(|FileContext { context, .. }| {
                let roots: Vec<String> = context
                    .search_path
                    .roots()
                    .iter()
                    .map(|search_root| match search_root {
                        SearchPathRoot::Directory(directory) => relative_from(directory, &root),
                        SearchPathRoot::Package(package) => format!("pkg://{package}"),
                        SearchPathRoot::Unsupported(text) => format!("?{text}"),
                    })
                    .collect();
                let overrides: Vec<String> =
                    context.overrides.iter().map(Override::to_string).collect();
                format!(
                    "{} | {} | {}",
                    context.primary_config.as_deref().unwrap_or("-"),
                    roots.join(" "),
                    overrides.join(" ")
                )
            })
            .collect();
        (found.status, described)
    }

    fn issue_fixture() -> Fixture {
        let fixture = Fixture::with_launcher();
        fixture.write("pyproject.toml", ISSUE_EXAMPLE);
        fixture.write("my_app/__init__.py", "");
        fixture.write(
            "my_app/cli.py",
            "import hydra\n\n@hydra.main(config_path='conf', config_name='config')\ndef main(cfg): ...\n",
        );
        fixture.write("my_app/conf/__init__.py", "");
        fixture.write("my_app/conf/benchmark/__init__.py", "");
        fixture
    }

    /// A `.yml` file has a context only when the `version_base` of `main` keeps `.yml`.
    #[test]
    fn a_yml_file_is_runnable_only_below_version_base_1_2() {
        let described = |argument: &str| {
            let fixture = Fixture::new();
            fixture.write(
                "hydrust.toml",
                "[[context]]\nmain = \"app:main\"\noverrides = [\"model=*\"]\n",
            );
            fixture.write(
                "app.py",
                &format!(
                    "import hydra\n\n@hydra.main({argument}config_path='conf', config_name='config.yml')\ndef main(cfg): ...\n"
                ),
            );
            fixture.write("conf/config.yml", "a: 1\n");
            fixture.write("conf/model/resnet.yml", "depth: 50\n");
            fixture.write("conf/model/vit.yaml", "depth: 12\n");
            [
                "conf/config.yml",
                "conf/model/resnet.yml",
                "conf/model/vit.yaml",
            ]
            .map(|path| contexts(&fixture, path))
        };
        let runnable = |context: &str| (FileStatus::Runnable, vec![context.to_string()]);
        let fragment = (FileStatus::Fragment, Vec::new());

        for argument in ["", "version_base='1.1', "] {
            assert_eq!(
                described(argument),
                [
                    runnable("config.yml | conf | model=*"),
                    runnable("config.yml | conf | model=resnet.yml"),
                    runnable("config.yml | conf | model=vit"),
                ],
                "{argument}"
            );
        }
        for argument in [
            "version_base='1.2', ",
            "version_base='1.3', ",
            "version_base=None, ",
        ] {
            assert_eq!(
                described(argument),
                [
                    fragment.clone(),
                    fragment.clone(),
                    runnable("config.yml | conf | model=vit"),
                ],
                "{argument}"
            );
        }
    }

    #[test]
    fn a_primary_config_is_runnable() {
        let fixture = issue_fixture();
        let runnable = |contexts: &[&str]| {
            (
                FileStatus::Runnable,
                contexts
                    .iter()
                    .map(|context| context.to_string())
                    .collect::<Vec<_>>(),
            )
        };

        assert_eq!(
            contexts(&fixture, "my_app/conf/config.yaml"),
            runnable(&["config | my_app/conf ?experiments/*/configs | +experiment=*"])
        );
        // Through a package root and a glob, with one context per list of overrides.
        assert_eq!(
            contexts(&fixture, "my_app/conf/benchmark/sbc.yaml"),
            runnable(&[
                "sbc | pkg://my_app.conf.benchmark | ",
                "sbc | pkg://my_app.conf.benchmark | predictor=baseline",
            ])
        );
        // A name with `..`.
        assert_eq!(
            contexts(&fixture, "my_app/conf/full/benchmark/sbc.yaml"),
            runnable(&[
                "../full/benchmark/sbc | pkg://my_app.conf.benchmark | ",
                "../full/benchmark/sbc | pkg://my_app.conf.benchmark | predictor=baseline",
            ])
        );
    }

    /// With [`WildcardOptions::Skip`], the primary config does not get the launches of the
    /// files that a wildcard option matches.
    #[test]
    fn a_skipped_wildcard_option_gives_a_launch_only_to_the_config_it_matches() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [\"+experiment=*\", \"db=*\", \"data.glob=*.csv\"]\n",
        );
        fixture.write(
            "conf/config.yaml",
            "defaults:\n  - db: mysql\ndata:\n  glob: a\n",
        );
        fixture.write("conf/db/mysql.yaml", "port: 3306\n");
        fixture.write("conf/experiment/large.yaml", "# @package _global_\na: 2\n");
        for (path, expected) in [
            ("conf/config.yaml", "+experiment=* db=* data.glob=*.csv"),
            (
                "conf/experiment/large.yaml",
                "+experiment=large db=* data.glob=*.csv",
            ),
            (
                "conf/db/mysql.yaml",
                "+experiment=* db=mysql data.glob=*.csv",
            ),
        ] {
            assert_eq!(
                contexts(&fixture, path),
                (
                    FileStatus::Runnable,
                    vec![format!("config | conf | {expected}")]
                )
            );
        }

        let (db, python) = env(&fixture);
        let project = load(&fixture, &db).unwrap().unwrap();
        let primary = skipped_wildcards(&project, &db, python, &fixture.path("conf/config.yaml"));
        let composition = compose(&db, python, &primary.contexts[0].context);
        assert!(composition.is_composed());
        assert!(!composition.is_complete());
        assert_eq!(composition.errors, []);
        assert_eq!(
            composition
                .get_path(&["data", "glob"])
                .unwrap()
                .scalar()
                .unwrap()
                .text,
            "*.csv"
        );
    }

    /// `*` in the value of a dotted key is a value.
    #[test]
    fn only_the_option_of_a_config_group_is_a_pattern() {
        for (item, is_pattern) in [("data.glob=*.csv", false), ("db=*", true)] {
            let fixture = Fixture::with_launcher();
            fixture.write(
                "hydrust.toml",
                &format!("[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\noverrides = [\"{item}\"]\n"),
            );
            let (db, python) = env(&fixture);
            let project = load(&fixture, &db).unwrap().unwrap();
            let primary =
                skipped_wildcards(&project, &db, python, &fixture.path("conf/config.yaml"));
            assert_eq!(
                primary.contexts[0].context.unexpanded_wildcards, is_pattern,
                "{item}"
            );
        }
    }

    #[test]
    fn a_star_does_not_cross_a_directory() {
        let fixture = issue_fixture();
        assert_eq!(
            contexts(&fixture, "my_app/conf/benchmark/nested/sbc.yaml"),
            (FileStatus::Fragment, Vec::new())
        );
        assert_eq!(
            contexts(&fixture, "my_app/conf/full/other/sbc.yaml"),
            (FileStatus::Fragment, Vec::new())
        );
    }

    #[test]
    fn the_target_of_an_override_is_runnable() {
        let fixture = issue_fixture();
        assert_eq!(
            contexts(&fixture, "experiments/a/configs/experiment/baseline.yaml"),
            (
                FileStatus::Runnable,
                vec![
                    "config | my_app/conf experiments/a/configs | +experiment=baseline".to_string()
                ]
            )
        );
        // In the config path of the block, where the config directory is not known.
        assert_eq!(
            contexts(&fixture, "my_app/conf/experiment/local.yaml"),
            (
                FileStatus::Runnable,
                vec!["config | my_app/conf ?experiments/*/configs | +experiment=local".to_string()]
            )
        );
    }

    #[test]
    fn the_three_statuses() {
        let fixture = issue_fixture();
        let status = |path: &str| contexts(&fixture, path).0;

        assert_eq!(
            status("experiments/a/configs/experiment/baseline.yaml"),
            FileStatus::Runnable
        );
        // In a declared directory, and no launch names it.
        assert_eq!(
            status("experiments/a/configs/model/resnet.yaml"),
            FileStatus::Fragment
        );
        assert_eq!(status("my_app/conf/db/mysql.yaml"), FileStatus::Fragment);
        assert_eq!(
            status("experiments/a/configs/experiment/deep/x.yaml"),
            FileStatus::Fragment
        );
        // Outside every declared directory.
        assert_eq!(status("experiments/a/notes.yaml"), FileStatus::Unknown);
        assert_eq!(status("other/config.yaml"), FileStatus::Unknown);
        assert_eq!(
            status("experiments/configs/experiment/x.yaml"),
            FileStatus::Unknown
        );
    }

    #[test]
    fn every_block_that_matches_adds_its_contexts() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"train\"\noverrides = [\"db=mysql\"]\n\n[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"*\"\noverrides = [\"db=postgres,sqlite\"]\n\n[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"train\"\noverrides = [\"db=mysql\"]\n",
        );

        // The third block repeats the first, so its context is not added again.
        assert_eq!(
            contexts(&fixture, "conf/train.yaml").1,
            [
                "train | conf | db=mysql",
                "train | conf | db=postgres",
                "train | conf | db=sqlite"
            ]
        );
        // A comma list is one context per choice.
        assert_eq!(
            contexts(&fixture, "conf/eval.yaml").1,
            ["eval | conf | db=postgres", "eval | conf | db=sqlite"]
        );
    }

    /// `exclude` takes files out of a block: a specific block then acts as an exception
    /// to a broad one. A glob that matches a directory excludes the files under it.
    #[test]
    fn exclude_takes_files_out_of_a_block() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"train\"\noverrides = [\"db=mysql\"]\n\n[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"*\"\noverrides = [\"db=postgres\"]\nexclude = \"conf/train.yaml\"\n\n[[context]]\nmain = \"launch:main\"\nconfig-dir = \"extra\"\noverrides = [\"+experiment=*\"]\nexclude = [\"extra/experiment/old\", \"**/draft_*.yaml\"]\n",
        );

        assert_eq!(
            contexts(&fixture, "conf/train.yaml").1,
            ["train | conf | db=mysql"]
        );
        assert_eq!(
            contexts(&fixture, "conf/eval.yaml").1,
            ["eval | conf | db=postgres"]
        );
        assert_eq!(
            contexts(&fixture, "extra/experiment/a.yaml").1,
            ["- | extra | +experiment=a"]
        );
        // An excluded file is not a fragment of the block either.
        assert_eq!(
            contexts(&fixture, "extra/experiment/old/b.yaml"),
            (FileStatus::Unknown, Vec::new())
        );
        assert_eq!(
            contexts(&fixture, "extra/experiment/draft_c.yaml"),
            (FileStatus::Unknown, Vec::new())
        );
    }

    #[test]
    fn a_block_without_a_primary_name_still_gives_a_search_path() {
        let fixture = Fixture::with_launcher();
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"launch:main\"\nconfig-dir = \"extra\"\noverrides = [\"+experiment=*\", \"lr=0.1\"]\n",
        );
        assert_eq!(
            contexts(&fixture, "extra/experiment/a.yaml"),
            (
                FileStatus::Runnable,
                vec!["- | extra | +experiment=a lr=0.1".to_string()]
            )
        );
    }

    #[test]
    fn a_block_whose_main_cannot_be_read_gives_no_context() {
        let fixture = Fixture::new();
        fixture.write("app.py", "import hydra\n\n@hydra.main(config_path=PATH, config_name='config')\ndef main(cfg): ...\n");
        fixture.write(
            "hydrust.toml",
            "[[context]]\nmain = \"app:main\"\nconfig-dir = \"conf\"\noverrides = [\"+experiment=*\"]\n\n[[context]]\nmain = \"missing:main\"\nconfig-dir = \"conf\"\n",
        );
        assert_eq!(
            contexts(&fixture, "conf/experiment/a.yaml"),
            (FileStatus::Unknown, Vec::new())
        );
    }
}
