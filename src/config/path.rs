//! The paths of config files and of config groups.

use ruff_db::system::SystemPath;

pub(crate) fn parent_group(config_path: &str) -> &str {
    config_path.rsplit_once('/').map_or("", |(group, _)| group)
}

/// Whether `a` and `b` name one file.
pub(crate) fn same_path(a: &SystemPath, b: &SystemPath) -> bool {
    path_key(a) == path_key(b)
}

/// The text of `path`, which all forms of one path share.
pub(crate) fn path_key(path: &SystemPath) -> String {
    path_text_key(path.as_str(), cfg!(windows))
}

pub(super) fn path_text_key(path: &str, windows: bool) -> String {
    if !windows {
        return path.to_string();
    }
    let mut key = path.replace('/', "\\");
    if key.as_bytes().get(1) == Some(&b':') {
        key[..1].make_ascii_uppercase();
    }
    key
}
