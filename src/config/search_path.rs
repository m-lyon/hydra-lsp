//! The config search path as a launch declares it.

use ruff_db::system::{SystemPath, SystemPathBuf};

use super::glob::normalize;
use super::overrides::{Override, OverrideKind};
use super::tree::Source;
use super::value::parse_value;
use crate::yaml::ConfigNode;

/// One root of a config search path, as it is declared.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SearchPathRoot {
    /// A directory, from `file://` or a plain path. It can be relative.
    Directory(SystemPathBuf),
    /// A Python package, from `pkg://`: `a.b.c`, or `a.b/dir` for a directory in a package.
    Package(String),
    /// A root hydrust cannot read: another scheme such as `structured://`, or an
    /// interpolation.
    Unsupported(String),
}

impl SearchPathRoot {
    /// Read a root as Hydra writes it: `pkg://a.b.c`, `file://dir`, or a plain path.
    pub fn parse(text: &str) -> Self {
        if text.contains("${") {
            return Self::Unsupported(text.to_string());
        }
        match text.split_once("://") {
            None => Self::Directory(SystemPathBuf::from(text)),
            Some(("file", path)) => Self::Directory(SystemPathBuf::from(path)),
            Some(("pkg", package)) => Self::Package(package.to_string()),
            Some(_) => Self::Unsupported(text.to_string()),
        }
    }
}

/// The roots of the `hydra.searchpath` key of the config `tree`, in order.
pub fn hydra_searchpath(tree: &ConfigNode) -> Vec<SearchPathRoot> {
    let Some(items) = tree
        .get_path(&["hydra", "searchpath"])
        .and_then(ConfigNode::items)
    else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| match item.scalar() {
            Some(scalar) => SearchPathRoot::parse(&scalar.text),
            None => SearchPathRoot::Unsupported(String::new()),
        })
        .collect()
}

/// The roots of the `hydra.searchpath=[...]` override, which Hydra uses in place of the key
/// in the primary config. Hydra reads the first one, and only with no `+` or `++`. `None`
/// when there is no such override, or when it is `null`.
pub(crate) fn searchpath_override(overrides: &[Override]) -> Option<Vec<SearchPathRoot>> {
    let (index, item) = overrides.iter().enumerate().find(|(_, item)| {
        item.kind == OverrideKind::Change
            && item.package.is_none()
            && item.key == "hydra.searchpath"
    })?;
    let text = item.value.as_deref()?;
    let value = parse_value(text, Source::Override(index));
    if value.is_null() {
        return None;
    }
    let Some(items) = value.items() else {
        return Some(vec![SearchPathRoot::Unsupported(text.to_string())]);
    };
    Some(
        items
            .iter()
            .map(|item| match item.scalar() {
                Some(scalar) => SearchPathRoot::parse(&scalar.text),
                None => SearchPathRoot::Unsupported(text.to_string()),
            })
            .collect(),
    )
}

/// A config search path as it is declared: an ordered list of roots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ConfigSearchPath {
    pub(crate) roots: Vec<SearchPathRoot>,
}

impl ConfigSearchPath {
    pub fn new(roots: Vec<SearchPathRoot>) -> Self {
        Self { roots }
    }

    pub fn roots(&self) -> &[SearchPathRoot] {
        &self.roots
    }

    pub fn push(&mut self, root: SearchPathRoot) {
        self.roots.push(root);
    }

    pub fn extend(&mut self, roots: Vec<SearchPathRoot>) {
        self.roots.extend(roots);
    }

    /// Append the roots of the `hydra.searchpath` key of the primary config `tree`.
    pub fn extend_from_config(&mut self, tree: &ConfigNode) {
        self.roots.extend(hydra_searchpath(tree));
    }
}

/// The search path root that `text` names. A relative directory starts at `base`.
pub(crate) fn search_path_root(text: &str, base: &SystemPath) -> SearchPathRoot {
    match SearchPathRoot::parse(text) {
        SearchPathRoot::Directory(directory) => {
            SearchPathRoot::Directory(normalize(&SystemPath::absolute(directory, base)))
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::yaml::parse;

    fn tree(content: &str) -> ConfigNode {
        parse(content).unwrap().tree.unwrap()
    }

    #[test]
    fn parses_each_root_form() {
        assert_eq!(
            SearchPathRoot::parse("pkg://my_app.conf"),
            SearchPathRoot::Package("my_app.conf".to_string())
        );
        assert_eq!(
            SearchPathRoot::parse("file:///abs/conf"),
            SearchPathRoot::Directory("/abs/conf".into())
        );
        assert_eq!(
            SearchPathRoot::parse("file://relative/conf"),
            SearchPathRoot::Directory("relative/conf".into())
        );
        assert_eq!(
            SearchPathRoot::parse("../conf"),
            SearchPathRoot::Directory("../conf".into())
        );
        assert_eq!(
            SearchPathRoot::parse("structured://"),
            SearchPathRoot::Unsupported("structured://".to_string())
        );
        assert_eq!(
            SearchPathRoot::parse("${oc.env:CONF_DIR}"),
            SearchPathRoot::Unsupported("${oc.env:CONF_DIR}".to_string())
        );
    }

    #[test]
    fn reads_hydra_searchpath_in_order() {
        let config = tree(
            "defaults:\n  - base\nhydra:\n  searchpath:\n    - pkg://shared.conf\n    - file://extra\n    - /abs/dir\n",
        );
        let expected = [
            SearchPathRoot::Package("shared.conf".to_string()),
            SearchPathRoot::Directory("extra".into()),
            SearchPathRoot::Directory("/abs/dir".into()),
        ];
        assert_eq!(hydra_searchpath(&config), expected);

        let mut search_path = ConfigSearchPath::new(vec![SearchPathRoot::parse("conf")]);
        search_path.extend_from_config(&config);
        assert_eq!(search_path.roots()[0], SearchPathRoot::parse("conf"));
        assert_eq!(search_path.roots()[1..], expected);
    }

    #[test]
    fn a_config_without_hydra_searchpath_adds_no_root() {
        for content in [
            "a: 1\n",
            "hydra:\n  job:\n    name: x\n",
            "hydra:\n  searchpath: pkg://not.a.list\n",
            "nested:\n  hydra:\n    searchpath: [conf]\n",
        ] {
            assert_eq!(hydra_searchpath(&tree(content)), [], "{content:?}");
        }
    }

    #[test]
    fn reads_the_first_hydra_searchpath_override() {
        let read = |texts: &[&str]| {
            let overrides: Vec<Override> = texts
                .iter()
                .map(|text| Override::parse(text).unwrap())
                .collect();
            searchpath_override(&overrides)
        };
        assert_eq!(
            read(&[
                "db=mysql",
                "hydra.searchpath=[file://extra, 'pkg://shared.conf']",
                "hydra.searchpath=[other]",
            ]),
            Some(vec![
                SearchPathRoot::Directory("extra".into()),
                SearchPathRoot::Package("shared.conf".to_string()),
            ])
        );
        assert_eq!(read(&["hydra.searchpath=[]"]), Some(Vec::new()));
        assert_eq!(
            read(&["hydra.searchpath=file://extra"]),
            Some(vec![SearchPathRoot::Unsupported(
                "file://extra".to_string()
            )])
        );
        for text in [
            "db=mysql",
            "hydra.searchpath=null",
            "+hydra.searchpath=[extra]",
            "~hydra.searchpath",
        ] {
            assert_eq!(read(&[text]), None, "{text}");
        }
    }
}
