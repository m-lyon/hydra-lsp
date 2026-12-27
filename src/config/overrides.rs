//! Hydra command-line overrides, parsed into typed form.

use std::fmt;

use super::glob::has_wildcard;
use super::tree::HYDRA_KEY;
use super::value::{nesting, split_top_level};
use crate::yaml::MAX_DEPTH;

/// What the prefix of an override asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OverrideKind {
    /// `key=value`: change a value, or select another option of a group.
    Change,
    /// `+key=value`: add a value, or add a group to the defaults list.
    Add,
    /// `++key=value`: add or change.
    ForceAdd,
    /// `~key` or `~key=value`: delete.
    Delete,
}

/// Whether `key` can name a config group. A group path has no `.`, so `data.glob=*.csv`
/// sets a value.
pub(crate) fn is_group_key(key: &str) -> bool {
    !key.contains('.')
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Override {
    pub kind: OverrideKind,
    /// The config group or the dotted key, as written.
    pub key: String,
    /// The package of `group@package=option`.
    pub package: Option<String>,
    /// The text after `=`. `None` for `~key`.
    pub value: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverrideError {
    pub text: String,
    pub reason: &'static str,
}

impl std::error::Error for OverrideError {}

impl fmt::Display for OverrideError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid override `{}`: {}", self.text, self.reason)
    }
}

impl Override {
    /// Whether this can select an option of a config group, with a pattern as the option.
    pub(crate) fn has_wildcard_option(&self) -> bool {
        is_group_key(&self.key) && self.value.as_deref().is_some_and(has_wildcard)
    }

    pub fn parse(text: &str) -> Result<Self, OverrideError> {
        let error = |reason| OverrideError {
            text: text.to_string(),
            reason,
        };
        let (kind, rest) = if let Some(rest) = text.strip_prefix("++") {
            (OverrideKind::ForceAdd, rest)
        } else if let Some(rest) = text.strip_prefix('+') {
            (OverrideKind::Add, rest)
        } else if let Some(rest) = text.strip_prefix('~') {
            (OverrideKind::Delete, rest)
        } else {
            (OverrideKind::Change, text)
        };
        let (key, value) = match rest.split_once('=') {
            Some((key, value)) => (key, Some(value.to_string())),
            None => (rest, None),
        };
        if value.is_none() && kind != OverrideKind::Delete {
            return Err(error("expected `key=value`"));
        }
        let (key, package) = match key.split_once('@') {
            Some((key, package)) => (key, Some(package.to_string())),
            None => (key, None),
        };
        let keys = key.matches('.').count();
        let packages = package.as_deref().map_or(0, |it| it.matches('.').count());
        let brackets = value.as_deref().map_or(0, nesting);
        if keys.max(packages).max(brackets) >= MAX_DEPTH {
            return Err(error("it is nested more than 128 levels deep"));
        }
        if key.is_empty() || key.contains(char::is_whitespace) {
            return Err(error("expected a key before `=`"));
        }
        Ok(Self {
            kind,
            key: key.to_string(),
            package,
            value,
        })
    }

    /// The choices of a comma list, such as `mysql,postgres`. One item when the value is
    /// not a list. A comma inside brackets or quotes does not split the value.
    pub fn choices(&self) -> Vec<&str> {
        let Some(value) = &self.value else {
            return Vec::new();
        };
        split_top_level(value, ',')
    }

    pub fn is_sweep(&self) -> bool {
        self.choices().len() > 1
    }

    /// This override with `value` in place of its value.
    pub fn with_value(&self, value: &str) -> Self {
        Self {
            value: Some(value.to_string()),
            ..self.clone()
        }
    }

    /// The config this override selects when its key is a config group: `group/option`,
    /// from the root of the search path. `None` for a deletion, a comma list, and a value
    /// that cannot be a config name.
    pub fn config_path(&self) -> Option<String> {
        if self.kind == OverrideKind::Delete || self.is_sweep() {
            return None;
        }
        let value = self.value.as_deref()?;
        let group = self.key.trim_matches('/');
        let is_name = !value.is_empty()
            && !value.contains(['[', '{', '(', '\'', '"', '$', ' '])
            && value != "null";
        (is_name && !group.is_empty()).then(|| format!("{group}/{value}"))
    }

    /// As [`Self::config_path`], with one path for each option of `group=[a,b]`.
    pub fn config_paths(&self) -> Vec<String> {
        let group = self.key.trim_matches('/');
        match self.value.as_deref().and_then(option_list) {
            Some(options) if self.kind != OverrideKind::Delete && !group.is_empty() => options
                .iter()
                .map(|option| format!("{group}/{option}"))
                .collect(),
            _ => self.config_path().into_iter().collect(),
        }
    }
}

impl fmt::Display for Override {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.kind {
            OverrideKind::Change => "",
            OverrideKind::Add => "+",
            OverrideKind::ForceAdd => "++",
            OverrideKind::Delete => "~",
        })?;
        f.write_str(&self.key)?;
        if let Some(package) = &self.package {
            write!(f, "@{package}")?;
        }
        if let Some(value) = &self.value {
            write!(f, "={value}")?;
        }
        Ok(())
    }
}

/// The launches of `overrides`: one list per combination of the choices of its comma
/// lists.
pub fn expand_sweeps(overrides: &[Override]) -> Vec<Vec<Override>> {
    let mut launches: Vec<Vec<Override>> = vec![Vec::new()];
    for item in overrides {
        let choices = item.choices();
        if choices.len() < 2 {
            for launch in &mut launches {
                launch.push(item.clone());
            }
            continue;
        }
        launches = launches
            .into_iter()
            .flat_map(|launch| {
                choices.iter().map(move |choice| {
                    let mut launch = launch.clone();
                    launch.push(item.with_value(choice));
                    launch
                })
            })
            .collect();
    }
    launches
}

/// The options of a `group=[option, ...]` override. `None` when `value` is not a list.
pub(crate) fn option_list(value: &str) -> Option<Vec<String>> {
    let items = value.trim().strip_prefix('[')?.strip_suffix(']')?;
    Some(
        split_top_level(items, ',')
            .into_iter()
            .map(|item| unquote(item.trim()).to_string())
            .filter(|item| !item.is_empty())
            .collect(),
    )
}

pub(crate) fn unquote(text: &str) -> &str {
    for quote in ['\'', '"'] {
        if let Some(inner) = text
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    text
}

/// Whether `key` is in the `hydra` group or the `hydra` package, which hydrust does not
/// read.
pub(crate) fn is_hydra_key(key: &str) -> bool {
    key.split(['/', '.', '@']).next() == Some(HYDRA_KEY)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> (OverrideKind, String, Option<String>, Option<String>) {
        let item = Override::parse(text).unwrap();
        assert_eq!(item.to_string(), text, "round trip");
        (item.kind, item.key, item.package, item.value)
    }

    #[test]
    fn parses_each_override_form() {
        use OverrideKind::*;
        let text = |text: &str| Some(text.to_string());
        assert_eq!(
            parsed("db=mysql"),
            (Change, "db".into(), None, text("mysql"))
        );
        assert_eq!(
            parsed("+experiment=baseline"),
            (Add, "experiment".into(), None, text("baseline"))
        );
        assert_eq!(parsed("~db"), (Delete, "db".into(), None, None));
        assert_eq!(
            parsed("~db=mysql"),
            (Delete, "db".into(), None, text("mysql"))
        );
        assert_eq!(
            parsed("db@backup.db=postgres"),
            (Change, "db".into(), text("backup.db"), text("postgres"))
        );
        assert_eq!(
            parsed("model.lr=0.1"),
            (Change, "model.lr".into(), None, text("0.1"))
        );
        assert_eq!(
            parsed("+model.depth=3"),
            (Add, "model.depth".into(), None, text("3"))
        );
        assert_eq!(
            parsed("++model.depth=3"),
            (ForceAdd, "model.depth".into(), None, text("3"))
        );
        assert_eq!(parsed("name="), (Change, "name".into(), None, text("")));
    }

    #[test]
    fn rejects_text_that_is_not_an_override() {
        for text in ["db", "+db", "=mysql", "+=x", "a b=c"] {
            assert!(Override::parse(text).is_err(), "{text}");
        }
        assert_eq!(
            Override::parse("db").unwrap_err().to_string(),
            "invalid override `db`: expected `key=value`"
        );
    }

    #[test]
    fn rejects_deep_nesting() {
        let key = |keys: usize| vec!["a"; keys].join(".");
        let list = |levels: usize| format!("{}{}", "[".repeat(levels), "]".repeat(levels));
        for (text, is_accepted) in [
            (format!("{}=1", key(128)), true),
            (format!("{}=1", key(129)), false),
            (format!("db@{}=x", key(129)), false),
            (format!("a={}", list(127)), true),
            (format!("a={}", list(128)), false),
        ] {
            assert_eq!(Override::parse(&text).is_ok(), is_accepted, "{text}");
        }
    }

    #[test]
    fn a_comma_list_is_several_choices() {
        let sweep = Override::parse("db=mysql,postgres").unwrap();
        assert_eq!(sweep.choices(), ["mysql", "postgres"]);
        assert!(sweep.is_sweep());
        assert_eq!(sweep.config_path(), None);

        for single in [
            "dims=[1,2]",
            "name='a,b'",
            r"msg='it\'s, ok'",
            r"name=a\,b",
            "opt={a:1,b:2}",
            "db=mysql",
        ] {
            assert!(!Override::parse(single).unwrap().is_sweep(), "{single}");
        }
    }

    #[test]
    fn expands_comma_lists_into_launches() {
        let overrides: Vec<Override> = ["db=mysql,postgres", "lr=0.1", "+exp=a,b"]
            .iter()
            .map(|text| Override::parse(text).unwrap())
            .collect();

        let launches: Vec<String> = expand_sweeps(&overrides)
            .iter()
            .map(|launch| {
                let items: Vec<String> = launch.iter().map(Override::to_string).collect();
                items.join(" ")
            })
            .collect();

        assert_eq!(
            launches,
            [
                "db=mysql lr=0.1 +exp=a",
                "db=mysql lr=0.1 +exp=b",
                "db=postgres lr=0.1 +exp=a",
                "db=postgres lr=0.1 +exp=b",
            ]
        );
        assert_eq!(expand_sweeps(&[]), [Vec::new()]);
    }

    #[test]
    fn reads_an_override_as_a_config_path() {
        let path = |text: &str| Override::parse(text).unwrap().config_path();
        assert_eq!(path("db=mysql"), Some("db/mysql".to_string()));
        assert_eq!(path("+experiment=*"), Some("experiment/*".to_string()));
        assert_eq!(
            path("/db/engine=innodb"),
            Some("db/engine/innodb".to_string())
        );
        assert_eq!(path("db@backup=mysql"), Some("db/mysql".to_string()));
        assert_eq!(path("~db"), None);
        assert_eq!(path("dims=[1,2]"), None);
        assert_eq!(path("db=null"), None);
    }
}
