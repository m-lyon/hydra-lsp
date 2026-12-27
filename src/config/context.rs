//! One Hydra launch.

use ruff_db::system::SystemPathBuf;

use super::overrides::Override;
use super::search_path::ConfigSearchPath;
use super::version_base::VersionBase;

/// One Hydra launch.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Context {
    pub primary_config: Option<String>,
    pub search_path: ConfigSearchPath,
    pub overrides: Vec<Override>,
    pub base_directory: SystemPathBuf,
    /// The code that launches it.
    pub entry: EntryPoint,
    pub version_base: VersionBase,
    /// Whether a `*` or `?` in the option of an override is a pattern. The composition
    /// skips that override, because its option is not known.
    pub unexpanded_wildcards: bool,
}

/// Where a launch starts. `ConfigStore` has the configs that this code and its imports store.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntryPoint {
    pub path: SystemPathBuf,
    pub code: EntryCode,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EntryCode {
    Main,
    /// The function that calls `compose`, such as `TestModel.test_fit`. `None` for a call at
    /// the module level.
    Compose(Option<String>),
}
