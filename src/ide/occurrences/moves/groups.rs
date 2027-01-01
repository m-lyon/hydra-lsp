//! The new text of each place that selects a config that moves.

use std::collections::{BTreeSet, HashMap, HashSet};

use tower_lsp::lsp_types::Range;

use super::MoveChanges;
use super::selections::{
    Choice, Form, Header, Key, NewPath, Selection, Selections, canonical_key, split_key,
};
use crate::compose::{in_hydra_group, override_key};
use crate::config::{CONFIG_EXTENSION, YML_EXTENSION, parent_group, strip_extension};
use crate::ide::occurrences::mentions::Name;
use crate::ide::occurrences::written::Site;
use crate::yaml::{
    DefaultOptions, GLOBAL_PACKAGE, GROUP_PACKAGE, GroupDefault, HERE_PACKAGE, RangedText,
    is_yaml_path, normalize_config_path, resolve_config_path,
};

pub(super) fn change_selections(
    selections: Selections<'_>,
    changes: &mut MoveChanges,
) -> Result<(), String> {
    for connected in selections.connected() {
        let is_changed = connected.iter().any(|selection| {
            let mut choices = selection.choices.iter();
            choices.any(Choice::moves)
                || selection.holder.0 != selection.holder.1
                || selection.moves_group()
        });
        if !is_changed {
            for selection in connected {
                let choices = &selection.choices;
                let mut found = choices.iter().filter(|it| it.new != NewPath::Missing);
                if choices.is_empty() || found.clone().next().is_some() {
                    changes.keep(&selection.key)?;
                }
                found.try_for_each(|choice| changes.keep(&choice.text))?;
            }
            continue;
        }
        for selection in &connected {
            if selection.is_unclear {
                let label = &selection.label;
                return Err(format!("{label} selects a different file in each launch"));
            }
            let mut choices = selection.choices.iter();
            if choices.any(|choice| choice.new == NewPath::Lost) {
                let label = &selection.label;
                return Err(format!(
                    "{label} selects a file that no launch can load at its new path"
                ));
            }
        }
        match connected.as_slice() {
            [one] if matches!(one.form, Form::Config | Form::Name) => change_config(one, changes)?,
            _ => Group::new(connected)?.change(changes)?,
        }
    }
    changes.dependents.extend(selections.dependents);
    changes.packages = selections.packages;
    Ok(())
}

/// Change the path of one config, and keep its package.
fn change_config(selection: &Selection, changes: &mut MoveChanges) -> Result<(), String> {
    let [choice] = selection.choices.as_slice() else {
        return Ok(());
    };
    let Some(new) = choice.new_path() else {
        return Ok(());
    };
    let holder = &selection.holder.1;
    let (path, package) = split_key(&selection.key.text);
    if resolve_config_path(holder, strip_extension(path)) == new {
        return changes.keep(&selection.key);
    }
    let text = relative_path(path, holder, new);
    if selection.form == Form::Name
        && is_in_yaml(&selection.key.site)
        && text.contains(char::is_whitespace)
    {
        let label = &selection.label;
        return Err(format!(
            "hydrust cannot write `{text}` in place of the config name {label}"
        ));
    }
    let old_package = written_package(parent_group(path));
    let new_package = written_package(parent_group(&text));
    let has_header = choice.header != Header::None;
    let package = match package {
        _ if selection.form == Form::Name => None,
        Some(package) if has_header || package != or_here(&new_package) => {
            Some(package.to_string())
        }
        Some(_) => None,
        None if old_package == new_package || choice.header == Header::Own => None,
        None => Some(or_here(&checked_package(old_package, choice.header, selection)?).to_string()),
    };
    let extension = written_extension(path);
    let is_new_name = new.rsplit('/').next() != choice.config_path.rsplit('/').next();
    // `2024` is a number in YAML, and `exp/2024` is a string.
    if is_new_name || !text.contains('/') {
        add_name(new, changes);
    }
    let text = join(&format!("{text}{extension}"), package.as_deref());
    changes.change(&selection.key.site, &selection.key.text, text)
}

/// The selections of one group that share an override key.
struct Group<'a> {
    selections: Vec<&'a Selection>,
    /// The path of the group before and after the moves.
    old: &'a str,
    new: String,
}

impl<'a> Group<'a> {
    fn new(selections: Vec<&'a Selection>) -> Result<Self, String> {
        let old = selections[0].group.as_str();
        let groups: Vec<(&Selection, String)> = selections
            .iter()
            .flat_map(|selection| {
                let paths = selection.choices.iter();
                let paths = paths.filter_map(|choice| Some((choice, choice.new_path()?)));
                paths.map(|(choice, path)| (*selection, new_group(choice, path, old)))
            })
            .collect();
        let directories = selections.iter().flat_map(|it| &it.new_groups);
        let mut directories: BTreeSet<&str> = directories.map(String::as_str).collect();
        if directories.is_empty() {
            directories.insert(old);
        }
        let open = selections.iter().find(|selection| selection.is_open);
        if directories.len() > 1
            && let Some(unknown) = open.or(groups.is_empty().then_some(&selections[0]))
        {
            let label = &unknown.label;
            return Err(format!(
                "{label} selects from the group `{old}` of several config directories, and only some of them move"
            ));
        }
        let new = match groups.iter().find(|(_, group)| group != old) {
            Some((_, group)) => group.clone(),
            None if groups.is_empty() => directories.iter().copied().collect(),
            None => old.to_string(),
        };
        if new.is_empty() {
            let label = &selections[0].label;
            return Err(format!(
                "{label} selects from a group, and the moved config is in no group"
            ));
        }
        if let Some((selection, group)) = groups.iter().find(|(_, group)| *group != new) {
            let label = &selection.label;
            return Err(format!(
                "One entry selects from one group only. {label} selects from `{group}`, and the moved config is in `{new}`"
            ));
        }
        if new != old && in_hydra_group(old) {
            let label = &selections[0].label;
            return Err(format!(
                "Hydra reads the group `{old}` only at this path. {label} selects from it, and the moved config is in `{new}`"
            ));
        }
        if new != old
            && !directories.contains(new.as_str())
            && let Some(open) = open
        {
            let label = &open.label;
            return Err(format!(
                "hydrust cannot list the configs that {label} selects"
            ));
        }
        Ok(Self {
            selections,
            old,
            new,
        })
    }

    fn change(&self, changes: &mut MoveChanges) -> Result<(), String> {
        let mut keys: HashMap<String, String> = HashMap::new();
        let entries = self.selections.iter().filter(|it| it.form == Form::Group);
        for selection in entries {
            let text = self.entry(selection)?;
            for key in &selection.keys {
                let new = key_of(&text, &selection.holder.1, key);
                if let Some(known) = keys.insert(key.key.clone(), new.clone())
                    && known != new
                {
                    let label = &selection.label;
                    return Err(format!(
                        "{label} has a different override key in each launch"
                    ));
                }
            }
            changes.change(&selection.key.site, &selection.key.text, text)?;
        }
        for selection in &self.selections {
            if selection.form != Form::Group {
                self.change_key(selection, &keys, changes)?;
            }
            for choice in &selection.choices {
                self.change_option(selection, choice, changes)?;
            }
            let is_read = selection.form == Form::Reference;
            if is_read && self.changes_options() {
                changes.dependents.insert(selection.label.clone());
            }
        }
        if self.new != self.old {
            let mut path = String::new();
            for part in self.new.split('/') {
                path.push_str(part);
                if !self.old.split('/').any(|old| old == part) {
                    let names = HashSet::from([Name::Group(path.clone())]);
                    changes.names.push((part.to_string(), names));
                }
                path.push('/');
            }
        }
        Ok(())
    }

    /// The text of a defaults-list entry, which gives the config the same package as before.
    fn entry(&self, selection: &Selection) -> Result<String, String> {
        let holder = &selection.holder.1;
        let (group, package) = split_key(&selection.key.text);
        if resolve_config_path(holder, group) == self.new {
            return Ok(selection.key.text.clone());
        }
        let text = relative_path(group, holder, &self.new);
        let package = match package {
            Some(package) if package.contains(GROUP_PACKAGE) => {
                let label = &selection.label;
                return Err(format!("The package of {label} has the name of the group"));
            }
            Some(package) => Some(package.to_string()),
            None => match self.header()? {
                Header::Own => None,
                header => Some(checked_package(written_package(group), header, selection)?),
            },
        };
        let is_default = package == Some(written_package(&text)) && self.header()? == Header::None;
        Ok(join(&text, package.filter(|_| !is_default).as_deref()))
    }

    /// Whether the headers of the configs give their packages.
    fn header(&self) -> Result<Header, String> {
        let of_group = |selection: &&'a Selection| {
            let (selection, headers) = (*selection, selection.group_headers.iter());
            headers.map(move |header| (selection, *header))
        };
        let selections = self.selections.iter();
        let mut headers: Vec<_> = selections
            .flat_map(|selection| {
                let found = selection.choices.iter();
                let found = found.filter(|choice| choice.new != NewPath::Missing);
                found.map(move |choice| (*selection, choice.header))
            })
            .collect();
        let open = self.selections.iter().filter(|it| it.is_open);
        headers.extend(open.flat_map(of_group));
        if headers.is_empty() {
            headers.extend(self.selections.iter().flat_map(of_group));
        }
        let Some((_, first)) = headers.first().copied() else {
            return Ok(Header::None);
        };
        match headers.into_iter().find(|(_, header)| *header != first) {
            Some((selection, _)) => Err(format!(
                "Only some of the configs of `{}` have a `# @package` header, and {} selects one of them",
                self.old, selection.label
            )),
            None => Ok(first),
        }
    }

    /// Change the override key that `selection` writes.
    fn change_key(
        &self,
        selection: &Selection,
        keys: &HashMap<String, String>,
        changes: &mut MoveChanges,
    ) -> Result<(), String> {
        let mut new_keys: Vec<String> = Vec::new();
        for key in &selection.keys {
            let new = match keys.get(&key.key) {
                Some(new) => new.clone(),
                None => self.added_key(selection, key)?,
            };
            if !new_keys.contains(&new) {
                new_keys.push(new);
            }
        }
        let [new] = new_keys.as_slice() else {
            let label = &selection.label;
            return Err(format!(
                "{label} has a different override key in each launch"
            ));
        };
        let holder = &selection.holder.1;
        let text = &selection.key.text;
        let is_same = match selection.form {
            Form::OverrideEntry => {
                let mut keys = selection.keys.iter();
                let (group, _) = split_key(text);
                resolve_config_path(holder, group) == self.new
                    && keys.all(|key| key_of(text, holder, key) == *new)
            }
            _ => selection.keys.iter().all(|key| key.key == *new),
        };
        if is_same {
            return changes.keep(&selection.key);
        }
        // OmegaConf splits the key of an interpolation at each `.`.
        if selection.form == Form::Reference && new.contains('.') {
            changes.references.insert(selection.label.clone());
            return changes.keep(&selection.key);
        }
        let new = match selection.form {
            Form::OverrideEntry => {
                let (group, package) = split_key(new);
                let slash = match holder.is_empty() && !text.starts_with('/') {
                    true => "",
                    false => "/",
                };
                let mut parents = selection.keys.iter();
                let package = match parents.all(|key| key.parent_package.is_empty()) {
                    true => package.map(str::to_string),
                    false => {
                        let package =
                            package.map_or_else(|| written_package(group), str::to_string);
                        Some(format!("{GLOBAL_PACKAGE}.{package}"))
                    }
                };
                join(&format!("{slash}{group}"), package.as_deref())
            }
            _ => new.clone(),
        };
        changes.change(&selection.key.site, text, new)
    }

    /// The new key of `selection`, if no defaults list has an entry with the key.
    fn added_key(&self, selection: &Selection, key: &Key) -> Result<String, String> {
        if self.new == self.old {
            return Ok(key.key.clone());
        }
        let (group, package) = split_key(&key.key);
        let package = match package {
            Some(package) => package.to_string(),
            None => match self.header()? {
                Header::Own => return Ok(self.new.clone()),
                header => checked_package(written_package(group), header, selection)?,
            },
        };
        Ok(canonical_key(&self.new, Some(&package)))
    }

    fn change_option(
        &self,
        selection: &Selection,
        choice: &Choice,
        changes: &mut MoveChanges,
    ) -> Result<(), String> {
        let Some(new) = choice.new_path() else {
            return Ok(());
        };
        let text = &choice.text.text;
        let written = format!("{}/{}", self.new, strip_extension(text));
        if normalize_config_path(&written) == new {
            return changes.keep(&choice.text);
        }
        let option = new.strip_prefix(&self.new).unwrap_or(new);
        let option = option.trim_start_matches('/');
        // These split an override, and a space splits a `run` directive.
        let is_special = |character: char| {
            ",=$*?'\"\\()[]{}".contains(character)
                || character.is_whitespace() && is_in_yaml(&choice.text.site)
        };
        if selection.form == Form::Override && option.contains(is_special) {
            let label = &selection.label;
            return Err(format!(
                "hydrust cannot write `{option}` in place of `{text}` in {label}"
            ));
        }
        add_name(new, changes);
        let option = format!("{option}{}", written_extension(text));
        changes.change(&choice.text.site, text, option)
    }

    fn changes_options(&self) -> bool {
        let mut choices = self.selections.iter().flat_map(|it| &it.choices);
        choices.any(|choice| {
            let new = choice.new_path();
            new.is_some_and(|new| {
                let option = |path: &str, group: &str| path.strip_prefix(group).map(str::to_string);
                option(new, &self.new) != option(&choice.config_path, self.old)
            })
        })
    }
}

/// The group of `path`, the new path of `choice`, which was an option of the group `old`.
fn new_group(choice: &Choice, path: &str, old: &str) -> String {
    let inner = path.strip_prefix(old);
    if inner.is_some_and(|inner| inner.starts_with('/')) {
        return old.to_string();
    }
    let option = choice.config_path.strip_prefix(old);
    let depth = option.map_or(1, |option| option.matches('/').count());
    let mut group = path;
    for _ in 0..depth {
        group = parent_group(group);
    }
    match group {
        "" => parent_group(path).to_string(),
        group => group.to_string(),
    }
}

/// The override key of the entry `text` in a config of the group `holder`.
fn key_of(text: &str, holder: &str, key: &Key) -> String {
    let (group, package) = split_key(text);
    let text = |text: &str| RangedText {
        text: text.to_string(),
        range: Range::default(),
    };
    let entry = GroupDefault {
        group: text(group),
        package: package.map(text),
        options: DefaultOptions::Null(Range::default()),
        optional: None,
        override_keyword: None,
    };
    override_key(&entry, holder, &key.parent_package, key.legacy)
}

/// `path`, a path from the root, as a config of the group `holder` writes it. It starts with `/`
/// if `old` does.
fn relative_path(old: &str, holder: &str, path: &str) -> String {
    if old.starts_with('/') {
        return format!("/{path}");
    }
    if holder.is_empty() {
        return path.to_string();
    }
    let inner = path.strip_prefix(holder);
    match inner.and_then(|inner| inner.strip_prefix('/')) {
        Some(inner) => inner.to_string(),
        None => format!("/{path}"),
    }
}

/// The package that Hydra gives the configs of the group `group`, as an entry writes it.
fn written_package(group: &str) -> String {
    group.trim_matches('/').replace('/', ".")
}

/// `package`, if an entry can write it after its `@`.
fn checked_package(
    package: String,
    header: Header,
    selection: &Selection,
) -> Result<String, String> {
    if header == Header::WithGroup || package.starts_with('.') {
        let label = &selection.label;
        return Err(format!("hydrust cannot write the package of {label}"));
    }
    Ok(package)
}

fn or_here(package: &str) -> &str {
    match package {
        "" => HERE_PACKAGE,
        package => package,
    }
}

fn join(path: &str, package: Option<&str>) -> String {
    match package {
        Some(package) => format!("{path}@{package}"),
        None => path.to_string(),
    }
}

fn is_in_yaml(site: &Site) -> bool {
    matches!(site, Site::Text { path, .. } if is_yaml_path(path.as_std_path()))
}

fn written_extension(path: &str) -> &str {
    match path.ends_with(CONFIG_EXTENSION) {
        true => CONFIG_EXTENSION,
        false => "",
    }
}

/// Add the name of the config `path` and those of its groups.
fn add_name(path: &str, changes: &mut MoveChanges) {
    let name = path.rsplit('/').next().unwrap_or(path);
    let name = name.strip_suffix(YML_EXTENSION).unwrap_or(name);
    let names = HashSet::from([Name::Option(path.to_string())]);
    changes.names.push((name.to_string(), names));
}
