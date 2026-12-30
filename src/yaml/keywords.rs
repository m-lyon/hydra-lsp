//! The names that Hydra reads in a config, and the instantiate options that the keywords set.

use hashlink::LinkedHashMap;
use saphyr::MarkedYamlOwned;
use std::collections::HashMap;
use std::fmt;

use super::load::{bool_of, find_entry, is_interpolated};
use super::scalar::Scalar;

pub const TARGET_KEY: &str = "_target_";
pub const PARTIAL_KEY: &str = "_partial_";
pub const ARGS_KEY: &str = "_args_";
pub const RECURSIVE_KEY: &str = "_recursive_";
pub const CONVERT_KEY: &str = "_convert_";
pub const HYDRA_KEYWORDS: &[&str] = &[
    TARGET_KEY,
    PARTIAL_KEY,
    ARGS_KEY,
    RECURSIVE_KEY,
    CONVERT_KEY,
];

pub const DEFAULTS_KEY: &str = "defaults";
/// The key of Hydra's own config. Its content comes from `pkg://hydra.conf`, plugins and
/// `ConfigStore`, which hydrust does not read, and Hydra takes it out of the job config.
pub(crate) const HYDRA_KEY: &str = "hydra";
/// The entry of a defaults list for the config that has the list.
pub(crate) const SELF_ENTRY: &str = "_self_";
pub(crate) const GLOBAL_PACKAGE: &str = "_global_";
pub(crate) const GROUP_PACKAGE: &str = "_group_";
pub(crate) const HERE_PACKAGE: &str = "_here_";
/// The part of a package for the name of the config, below `version_base="1.2"`.
pub(crate) const NAME_PACKAGE: &str = "_name_";

/// Whether Hydra gives `name` a meaning in a config, a package or a defaults list.
pub(crate) fn is_hydra_name(name: &str) -> bool {
    let others = [
        DEFAULTS_KEY,
        HYDRA_KEY,
        SELF_ENTRY,
        GLOBAL_PACKAGE,
        GROUP_PACKAGE,
        HERE_PACKAGE,
        NAME_PACKAGE,
    ];
    HYDRA_KEYWORDS.contains(&name) || others.contains(&name)
}

/// A Hydra keyword that sets how a node is instantiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstantiateFlag {
    Partial,
    Recursive,
    Convert,
}

impl InstantiateFlag {
    pub const ALL: [Self; 3] = [Self::Partial, Self::Recursive, Self::Convert];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Partial => PARTIAL_KEY,
            Self::Recursive => RECURSIVE_KEY,
            Self::Convert => CONVERT_KEY,
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|flag| flag.key() == key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConvertMode {
    None,
    Partial,
    All,
    Object,
}

impl ConvertMode {
    const ALL: [Self; 4] = [Self::None, Self::Partial, Self::All, Self::Object];
    /// The names of the modes, as they are written.
    pub const NAMES: [&'static str; 4] = [
        Self::None.name(),
        Self::Partial.name(),
        Self::All.name(),
        Self::Object.name(),
    ];

    const fn name(self) -> &'static str {
        match self {
            ConvertMode::None => "none",
            ConvertMode::Partial => "partial",
            ConvertMode::All => "all",
            ConvertMode::Object => "object",
        }
    }
}

impl fmt::Display for ConvertMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for ConvertMode {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.name() == text)
            .ok_or(())
    }
}

/// The value of a key that is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting<T> {
    Known(T),
    /// An interpolation.
    Unknown,
}

impl<T> Setting<T> {
    pub(super) fn known(self) -> Option<T> {
        match self {
            Setting::Known(value) => Some(value),
            Setting::Unknown => None,
        }
    }
}

/// The value of a Hydra keyword that is present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeywordValue<T> {
    Known(T),
    /// An interpolation.
    Unknown,
    /// A value that Hydra does not accept.
    Invalid,
}

impl<T> KeywordValue<T> {
    pub(crate) fn new(value: Option<T>, interpolated: bool) -> Self {
        match value {
            Some(value) => KeywordValue::Known(value),
            None if interpolated => KeywordValue::Unknown,
            None => KeywordValue::Invalid,
        }
    }

    /// `None` if the value is not valid.
    pub(super) fn setting(self) -> Option<Setting<T>> {
        match self {
            KeywordValue::Known(value) => Some(Setting::Known(value)),
            KeywordValue::Unknown => Some(Setting::Unknown),
            KeywordValue::Invalid => None,
        }
    }
}

impl KeywordValue<bool> {
    pub(super) fn bool_of(node: &MarkedYamlOwned, scalars: &HashMap<usize, Scalar>) -> Self {
        Self::new(bool_of(node, scalars), is_interpolated(node))
    }
}

impl KeywordValue<ConvertMode> {
    pub(super) fn convert_of(node: &MarkedYamlOwned) -> Self {
        let mode = node.data.as_str().and_then(|text| text.parse().ok());
        Self::new(mode, is_interpolated(node))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InstantiateOptions {
    pub convert: Option<Setting<ConvertMode>>,
    pub recursive: Option<Setting<bool>>,
}

impl InstantiateOptions {
    /// These options, overridden by the valid values of the keywords.
    pub(crate) fn overridden_by(
        self,
        convert: Option<KeywordValue<ConvertMode>>,
        recursive: Option<KeywordValue<bool>>,
    ) -> Self {
        InstantiateOptions {
            convert: convert.and_then(KeywordValue::setting),
            recursive: recursive.and_then(KeywordValue::setting),
        }
        .or(self)
    }

    /// These options, overridden by the valid `_convert_` and `_recursive_` keys of `map`.
    pub(super) fn with_keys_of(
        self,
        map: &LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
        scalars: &HashMap<usize, Scalar>,
    ) -> Self {
        let value = |key| find_entry(map, key).map(|(_, value)| value);
        self.overridden_by(
            value(CONVERT_KEY).map(KeywordValue::convert_of),
            value(RECURSIVE_KEY).map(|value| KeywordValue::bool_of(value, scalars)),
        )
    }

    /// Each option that is unset here, taken from `fallback`.
    pub(crate) fn or(self, fallback: InstantiateOptions) -> Self {
        InstantiateOptions {
            convert: self.convert.or(fallback.convert),
            recursive: self.recursive.or(fallback.recursive),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InstantiateDefaults {
    pub convert: ConvertMode,
    pub recursive: bool,
}

impl Default for InstantiateDefaults {
    fn default() -> Self {
        InstantiateDefaults {
            convert: ConvertMode::None,
            recursive: true,
        }
    }
}
