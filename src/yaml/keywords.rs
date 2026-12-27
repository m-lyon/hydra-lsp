//! The Hydra keywords and the instantiate options they set.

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

impl fmt::Display for ConvertMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConvertMode::None => write!(f, "none"),
            ConvertMode::Partial => write!(f, "partial"),
            ConvertMode::All => write!(f, "all"),
            ConvertMode::Object => write!(f, "object"),
        }
    }
}

impl ConvertMode {
    pub fn variants() -> &'static [&'static str] {
        &["none", "partial", "all", "object"]
    }
}

impl std::str::FromStr for ConvertMode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(ConvertMode::None),
            "partial" => Ok(ConvertMode::Partial),
            "all" => Ok(ConvertMode::All),
            "object" => Ok(ConvertMode::Object),
            _ => Err(()),
        }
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
    /// `None` if the key is not valid: it has no `value` and is not `interpolated`.
    pub(crate) fn new(value: Option<T>, interpolated: bool) -> Option<Self> {
        match value {
            Some(value) => Some(Setting::Known(value)),
            None => interpolated.then_some(Setting::Unknown),
        }
    }

    pub(super) fn known(self) -> Option<T> {
        match self {
            Setting::Known(value) => Some(value),
            Setting::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InstantiateOptions {
    pub convert: Option<Setting<ConvertMode>>,
    pub recursive: Option<Setting<bool>>,
}

impl InstantiateOptions {
    /// These options, overridden by the valid `_convert_` and `_recursive_` keys of `map`.
    pub(super) fn with_keys_of(
        self,
        map: &LinkedHashMap<MarkedYamlOwned, MarkedYamlOwned>,
        scalars: &HashMap<usize, Scalar>,
    ) -> Self {
        let value = |key| find_entry(map, key).map(|(_, value)| value);
        InstantiateOptions {
            convert: value(CONVERT_KEY)
                .and_then(|value| Setting::new(convert_value(value), is_interpolated(value)))
                .or(self.convert),
            recursive: value(RECURSIVE_KEY)
                .and_then(|value| Setting::new(bool_of(value, scalars), is_interpolated(value)))
                .or(self.recursive),
        }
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

/// A `_convert_` value, or `None` if it is not one Hydra accepts.
fn convert_value(node: &MarkedYamlOwned) -> Option<ConvertMode> {
    node.data.as_str()?.parse().ok()
}
