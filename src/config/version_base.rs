//! The `version_base` of a Hydra launch, as far as it changes how a config is found.
//!
//! Hydra adds `.yaml` to a config name that has no supported extension
//! (`ConfigSource._normalize_file_name`). `.yml` is a supported extension only below
//! `version_base="1.2"`: when `version_base` is not given, which selects 1.1
//! compatibility, or when it is `"1.1"`. Then Hydra loads `resnet.yml` and warns that
//! `.yml` is deprecated. From `"1.2"`, and for `None`, which selects the installed version,
//! Hydra looks for `resnet.yml.yaml`. A bare name always becomes `.yaml`.

use std::borrow::Cow;

/// The extension that Hydra accepts as written only below `version_base="1.2"`.
pub const YML_EXTENSION: &str = ".yml";

/// What the `version_base` of a launch is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VersionBase {
    /// Not known: no `@hydra.main` declares the launch, or its `version_base` is not a
    /// literal that hydrust can read. A `.yml` name is accepted, so that a config Hydra
    /// can load is not reported as missing.
    #[default]
    Unknown,
    /// Below 1.2: not given, or `"1.1"`. Hydra loads a `.yml` name, with a deprecation
    /// warning.
    Compat,
    /// `"1.2"` or later, or `None`. Hydra adds `.yaml` to a `.yml` name.
    Current,
}

impl VersionBase {
    /// What Hydra uses when a call has no `version_base` argument.
    pub const NOT_GIVEN: Self = Self::Compat;

    /// Read the string of a `version_base` argument, or `None` for the literal `None`.
    pub fn from_argument(argument: Option<&str>) -> Self {
        let Some(text) = argument else {
            return Self::Current;
        };
        match major_minor(text) {
            Some(version) if version < (1, 2) => Self::Compat,
            Some(_) => Self::Current,
            None => Self::Unknown,
        }
    }

    /// Whether Hydra keeps a `.yml` name as it is written.
    pub fn loads_yml(self) -> bool {
        self != Self::Current
    }

    /// The file name that Hydra looks for, for the config path `config_path`.
    pub fn file_name(self, config_path: &str) -> Cow<'_, str> {
        let supported = config_path.ends_with(CONFIG_EXTENSION)
            || (self.loads_yml() && config_path.ends_with(YML_EXTENSION));
        if supported {
            Cow::Borrowed(config_path)
        } else {
            Cow::Owned(format!("{config_path}{CONFIG_EXTENSION}"))
        }
    }

    /// Why Hydra does not find the config `config_path`, when its `.yml` name is the
    /// reason. `None` when it is not.
    pub fn yml_hint(self, config_path: &str) -> Option<&'static str> {
        (self == Self::Current && config_path.ends_with(YML_EXTENSION)).then_some(
            "Hydra adds `.yaml` to a `.yml` name from `version_base=\"1.2\"`: rename the file to `.yaml`",
        )
    }
}

/// The major and minor numbers of a version such as `1.3` or `1.2.0.dev2`. Hydra compares
/// only these.
fn major_minor(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map_or(Some(0), |minor| {
        let digits: String = minor.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    })?;
    Some((major, minor))
}

pub(crate) fn strip_extension(name: &str) -> &str {
    name.strip_suffix(CONFIG_EXTENSION).unwrap_or(name)
}

/// The name that a defaults list uses for the config file `file_name`: a `.yml` name is written
/// whole.
pub(crate) fn config_name(file_name: &str, loads_yml: bool) -> Option<&str> {
    match file_name.strip_suffix(CONFIG_EXTENSION) {
        Some(stem) => Some(stem),
        None => (loads_yml && file_name.ends_with(YML_EXTENSION)).then_some(file_name),
    }
}

pub(crate) const CONFIG_EXTENSION: &str = ".yaml";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_form_of_the_argument() {
        let cases = [
            (None, VersionBase::Current),
            (Some("1.1"), VersionBase::Compat),
            (Some("1.2"), VersionBase::Current),
            (Some("1.3"), VersionBase::Current),
            (Some("1.3.2"), VersionBase::Current),
            (Some("1.2.0.dev2"), VersionBase::Current),
            (Some("2"), VersionBase::Current),
            (Some("latest"), VersionBase::Unknown),
        ];
        for (argument, expected) in cases {
            assert_eq!(
                VersionBase::from_argument(argument),
                expected,
                "{argument:?}"
            );
        }
    }

    #[test]
    fn follows_the_extension_rule_of_hydra() {
        use VersionBase::{Compat, Current, Unknown};
        let cases = [
            (Compat, "resnet", "resnet.yaml"),
            (Compat, "resnet.yaml", "resnet.yaml"),
            (Compat, "resnet.yml", "resnet.yml"),
            (Unknown, "resnet.yml", "resnet.yml"),
            (Current, "resnet", "resnet.yaml"),
            (Current, "resnet.yaml", "resnet.yaml"),
            (Current, "resnet.yml", "resnet.yml.yaml"),
            // Hydra compares the extension with its case.
            (Compat, "resnet.YML", "resnet.YML.yaml"),
        ];
        for (version_base, config_path, expected) in cases {
            assert_eq!(
                version_base.file_name(config_path),
                expected,
                "{version_base:?} {config_path}"
            );
        }
    }

    #[test]
    fn gives_a_hint_only_for_a_yml_name_that_hydra_rejects() {
        assert!(VersionBase::Current.yml_hint("model/resnet.yml").is_some());
        assert_eq!(VersionBase::Current.yml_hint("model/resnet"), None);
        assert_eq!(VersionBase::Compat.yml_hint("model/resnet.yml"), None);
        assert_eq!(VersionBase::Unknown.yml_hint("model/resnet.yml"), None);
    }
}
