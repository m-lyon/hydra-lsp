//! Finds the text in Python code that can name a part of a config.

use std::collections::HashSet;
use std::ops::Range as Span;

use ruff_db::files::File;
use ruff_db::source::{SourceText, source_text};
use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};
use ruff_python_ast::{self as ast, Expr, InterpolatedStringElement, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_python_semantic::{Db as _, HasType, ProgramEnvironment, SemanticModel};

use super::written::span_in;
use crate::database::HydraDatabase;
use crate::launch::workspace_python_files;
use crate::python::environment::PythonConfig;
use crate::python::location::ClassRef;
use crate::python::names::{NameFinder, Named, Symbol};
use crate::python::reachable::parsed_file_for_config;
use crate::yaml::TARGET_KEY;

/// The types of a config, and of a value that ty knows nothing about.
const CONFIG_TYPES: [&str; 5] = ["Unknown", "Any", "DictConfig", "ListConfig", "@Todo"];
/// The methods and the functions that take a key.
const KEY_METHODS: [&str; 4] = ["get", "pop", "setdefault", "__contains__"];
const KEY_FUNCTIONS: [&str; 7] = [
    "getattr",
    "setattr",
    "hasattr",
    "select",
    "update",
    "is_missing",
    "is_interpolation",
];
/// The functions that take a config as a dictionary.
const DICT_FUNCTIONS: [&str; 4] = ["store", "create", "merge", "update"];
/// The functions that give their arguments to another function.
const FORWARDERS: [&str; 4] = ["instantiate", "call", "partial", "replace"];

/// The names that change.
#[derive(Debug, Default)]
pub(super) struct Changed {
    /// The paths of the keys.
    pub(super) keys: HashSet<Vec<String>>,
    pub(super) groups: HashSet<String>,
    pub(super) options: HashSet<String>,
    /// The places of the Python names.
    pub(super) places: HashSet<Symbol>,
    /// The starts of the `_target_` values that name nothing.
    pub(super) unresolved: HashSet<String>,
    /// The keys above another key with the same name, which does not change.
    pub(super) other_parents: HashSet<String>,
}

/// The places in the Python code that can name something in `changed`.
#[derive(Debug, Default)]
pub(super) struct Uses {
    /// The values of `_target_`.
    pub(super) certain: Vec<Symbol>,
    pub(super) uncertain: Vec<Symbol>,
}

pub(super) fn uses(
    db: &HydraDatabase,
    python: PythonConfig,
    wanted: &str,
    changed: &Changed,
) -> Uses {
    let mut found = Uses::default();
    let names = NameFinder::new(db, python);
    let owned = owned(db, python, changed);
    for file in workspace_python_files(db, python).iter() {
        let text = source_text(db, *file);
        if !text.as_str().contains(wanted) {
            continue;
        }
        let parsed = parsed_file_for_config(db, python, *file);
        let mut finder = UseFinder {
            db,
            names: &names,
            model: SemanticModel::new(db, db.program_file(*file)),
            file: *file,
            text,
            wanted,
            changed,
            owned: &owned,
            class: None,
            found: &mut found,
        };
        finder.visit_body(parsed.suite());
    }
    found
}

/// The classes that define a name which changes.
#[derive(Debug, Default)]
struct Owned {
    /// As a parameter or as a field.
    parameters: Vec<ClassRef>,
    /// Also true for a parameter of a function outside a class.
    has_parameters: bool,
    members: Vec<ClassRef>,
}

fn owned(db: &HydraDatabase, python: PythonConfig, changed: &Changed) -> Owned {
    let files: HashSet<File> = changed.places.iter().map(|place| place.file).collect();
    let mut owners = Owners {
        places: &changed.places,
        file: None,
        class: None,
        found: Owned::default(),
    };
    for file in files {
        owners.file = Some(file);
        owners.visit_body(parsed_file_for_config(db, python, file).suite());
    }
    owners.found
}

struct Owners<'a> {
    places: &'a HashSet<Symbol>,
    file: Option<File>,
    class: Option<ClassRef>,
    found: Owned,
}

impl<'a> Visitor<'a> for Owners<'_> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        let file = self.file.expect("a file");
        let around = self.class.clone();
        let mut defined = Vec::new();
        let mut member = None;
        match statement {
            Stmt::ClassDef(class) => {
                let name = class.name.to_string();
                self.class = Some(ClassRef { file, name });
            }
            Stmt::FunctionDef(function) => {
                member = Some(function.name.range());
                let parameters = function.parameters.iter_non_variadic_params();
                defined.extend(parameters.map(|parameter| parameter.name().range()));
            }
            Stmt::AnnAssign(field) => {
                defined.push(field.target.range());
                member = Some(field.target.range());
            }
            _ => {}
        }
        let is_place = |range: TextRange| self.places.contains(&Symbol { file, range });
        if defined.into_iter().any(is_place) {
            self.found.has_parameters |= self.class.is_some() || statement.is_function_def_stmt();
            self.found.parameters.extend(self.class.clone());
        }
        if member.is_some_and(is_place) {
            self.found.members.extend(self.class.clone());
        }
        walk_stmt(self, statement);
        self.class = around;
    }

    fn visit_expr(&mut self, _: &'a Expr) {}
}

struct UseFinder<'a> {
    db: &'a HydraDatabase,
    names: &'a NameFinder<'a>,
    model: SemanticModel<'a>,
    file: File,
    text: SourceText,
    wanted: &'a str,
    changed: &'a Changed,
    owned: &'a Owned,
    /// The class around the statement.
    class: Option<ClassRef>,
    found: &'a mut Uses,
}

impl UseFinder<'_> {
    fn add(&mut self, range: TextRange, is_certain: bool) {
        let symbol = Symbol {
            file: self.file,
            range,
        };
        if self.changed.places.contains(&symbol) {
            return;
        }
        match is_certain {
            true => self.found.certain.push(symbol),
            false => self.found.uncertain.push(symbol),
        }
    }

    /// Whether `expr` has the name of a key which has another key `wanted`.
    fn is_other_parent(&self, expr: &Expr) -> bool {
        let parent = match expr {
            Expr::Name(name) => Some(name.id.as_str()),
            Expr::Attribute(attribute) => Some(attribute.attr.as_str()),
            Expr::Subscript(subscript) => string(&subscript.slice),
            _ => None,
        };
        let is_above = |path: &Vec<String>| match path.as_slice() {
            [.., above, _] => Some(above.as_str()) == parent,
            _ => false,
        };
        parent.is_some_and(|parent| self.changed.other_parents.contains(parent))
            && !self.changed.keys.iter().any(is_above)
    }

    /// Whether `expr` can be a config that has the wanted key.
    fn can_have_key(&self, expr: &Expr) -> bool {
        if self.changed.keys.is_empty() || self.is_other_parent(expr) {
            return false;
        }
        let Some(names) = self.type_names(expr) else {
            return true;
        };
        names
            .iter()
            .any(|name| CONFIG_TYPES.contains(&name.as_str()))
    }

    fn inherits(&self, class: &ClassRef, owners: &[ClassRef]) -> bool {
        let bases = self.names.ancestors(class);
        owners.iter().any(|owner| bases.contains(owner))
    }

    /// Whether the member of `expr` changes. `None` if only the running code knows.
    fn changes_member(&self, expr: &Expr) -> Option<bool> {
        if self.owned.members.is_empty() {
            return Some(false);
        }
        // ty does not find the members of `super()`.
        if let Expr::Call(call) = expr
            && matches!(&*call.func, Expr::Name(name) if name.id.as_str() == "super")
        {
            let class = self.class.as_ref();
            return Some(class.is_some_and(|class| {
                let mut bases = self.names.ancestors(class).into_iter().skip(1);
                bases.any(|base| self.owned.members.contains(&base))
            }));
        }
        (!self.is_unknown(expr) || self.is_other_parent(expr)).then_some(false)
    }

    fn is_unknown(&self, expr: &Expr) -> bool {
        let names = self.type_names(expr).unwrap_or_default();
        let first = names.first().map(String::as_str);
        matches!(first, None | Some("Unknown" | "Any" | "@Todo"))
    }

    fn type_names(&self, expr: &Expr) -> Option<Vec<String>> {
        let ty = expr.inferred_type(&self.model)?;
        let environment = ProgramEnvironment::from_program(self.model.program());
        let shown = ty.display(self.db, &environment).to_string();
        let names = shown.split(|character: char| !character.is_alphanumeric() && character != '@');
        Some(names.map(str::to_string).collect())
    }

    /// The names in `text`, a string that starts at `start`. With `is_key`, the code uses it as
    /// the key of a config.
    fn string(&mut self, text: &str, start: TextSize, is_key: bool, is_target: bool) {
        let range = TextRange::at(start, TextSize::of(text));
        // An escape moves the text after it.
        if !text.contains(self.wanted)
            || self
                .text
                .as_str()
                .get(std::ops::Range::<usize>::from(range))
                != Some(text)
        {
            return;
        }
        let changed = self.changed;
        let mut found: Vec<Span<usize>> = Vec::new();
        let last = |end: usize| end - self.wanted.len()..end;
        let (name, value) = match text.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (text, None),
        };
        let key = name.trim_start_matches(['+', '~', '/']);
        let key = key.split('@').next().unwrap_or(key);
        let key_start = span_in(text, key).start;
        let starts = |path: &str, separator: char| {
            let rest = key.strip_prefix(path)?;
            (rest.is_empty() || rest.starts_with(separator)).then_some(key_start + path.len())
        };
        for path in &changed.keys {
            if value.is_some() || path.len() > 1 || is_key {
                found.extend(starts(&path.join("."), '.').map(last));
            }
            let path = format!("${{{}", path.join("."));
            let interpolated = text.match_indices(&path);
            let ends = interpolated.map(|(at, _)| at + path.len());
            found.extend(
                ends.filter(|end| text[*end..].starts_with(['}', '.']))
                    .map(last),
            );
        }
        if is_key && key == self.wanted {
            found.push(last(key_start + key.len()));
        }
        for group in &changed.groups {
            if value.is_some() || group.contains('/') {
                found.extend(starts(group, '/').map(last));
            }
        }
        for option in &changed.options {
            let (group, option_name) = option.rsplit_once('/').unwrap_or(("", option));
            if let Some(value) = value.filter(|_| key == group) {
                let values = value.split([',', '[', ']', '(', ')', '\'', '"', ' ']);
                let named = values.filter(|value| *value == option_name);
                found.extend(named.map(|value| span_in(text, value)));
            } else if key == option && option.contains('/') {
                found.push(last(key_start + key.len()));
            }
        }
        for range in found {
            self.add(part_of(start, range), false);
        }
        self.dotted_paths(text, start, is_target);
    }

    /// The paths of Python names in `text`, a string that starts at `start`.
    fn dotted_paths(&mut self, text: &str, start: TextSize, is_target: bool) {
        if self.changed.places.is_empty() && self.changed.unresolved.is_empty() {
            return;
        }
        let is_separator =
            |character: char| !character.is_alphanumeric() && character != '_' && character != '.';
        for path in text.split(is_separator).filter(|path| path.contains('.')) {
            for part in path.split('.') {
                if part != self.wanted {
                    continue;
                }
                let span = span_in(path, part);
                let named = &path[..span.end];
                let is_changed = self.changed.unresolved.contains(named)
                    || match self.names.named(named) {
                        Named::Symbols(symbols) => {
                            let mut symbols = symbols.iter();
                            symbols.any(|symbol| self.changed.places.contains(symbol))
                        }
                        Named::Module | Named::Unknown => false,
                    };
                if is_changed {
                    let range = part_of(start, span_in(text, part));
                    self.add(range, is_target && path == text);
                }
            }
        }
    }

    fn literal(&mut self, expr: &Expr, is_key: bool, is_target: bool) {
        match expr {
            Expr::StringLiteral(literal) => {
                for part in &literal.value {
                    let start = part.content_range().start();
                    self.string(&part.value, start, is_key, is_target);
                }
            }
            Expr::FString(literal) => {
                for element in literal.value.elements() {
                    if let InterpolatedStringElement::Literal(part) = element {
                        self.string(&part.value, part.range.start(), false, false);
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether the call of `callee` can give an argument to a parameter that changes.
    fn forwards(&self, callee: &Expr) -> bool {
        let name = match callee {
            Expr::Name(name) => name.id.as_str(),
            Expr::Attribute(attribute) => attribute.attr.as_str(),
            _ => "",
        };
        let owners = &self.owned.parameters;
        self.owned.has_parameters
            && (FORWARDERS.contains(&name)
                // The arguments of `ConfigStore.store` go to Hydra, also if Hydra is not installed.
                || (name != "store" && self.is_unknown(callee))
                || self
                    .names
                    .class_of(self.file, callee)
                    .is_some_and(|class| self.inherits(&class, owners)))
    }

    fn dict_keys(&mut self, expr: &Expr) {
        let Expr::Dict(dict) = expr else {
            return;
        };
        for item in &dict.items {
            if let Some(key) = &item.key
                && string(key) == Some(self.wanted)
            {
                self.literal(key, true, false);
            }
            self.dict_keys(&item.value);
        }
    }

    fn call(&mut self, call: &ast::ExprCall) {
        let arguments = &call.arguments.args;
        let function = match &*call.func {
            Expr::Name(name) => name.id.as_str(),
            Expr::Attribute(attribute) => attribute.attr.as_str(),
            _ => "",
        };
        let key = match &*call.func {
            Expr::Attribute(method)
                if KEY_METHODS.contains(&method.attr.as_str())
                    && self.can_have_key(&method.value) =>
            {
                arguments.first()
            }
            _ => {
                let takes_key = KEY_FUNCTIONS.contains(&function)
                    && arguments.first().is_some_and(|it| self.can_have_key(it));
                arguments.get(1).filter(|_| takes_key)
            }
        };
        if let Some(key) = key {
            self.literal(key, true, false);
        }
        if DICT_FUNCTIONS.contains(&function) && !self.changed.keys.is_empty() {
            for argument in call.arguments.iter_source_order() {
                self.dict_keys(argument.value());
            }
        }
        let has_target = call.arguments.find_keyword(TARGET_KEY).is_some();
        let gives_argument = has_target && self.owned.has_parameters || self.forwards(&call.func);
        for keyword in &call.arguments.keywords {
            let Some(name) = &keyword.arg else {
                continue;
            };
            if name.as_str() == TARGET_KEY {
                self.literal(&keyword.value, false, true);
            }
            if name.as_str() == self.wanted && gives_argument {
                self.add(name.range(), false);
            }
        }
    }
}

impl<'a> Visitor<'a> for UseFinder<'_> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        if let Stmt::AnnAssign(field) = statement
            && let Some(value) = &field.value
            && matches!(&*field.target, Expr::Name(name) if name.id.as_str() == TARGET_KEY)
        {
            self.literal(value, false, true);
        }
        let around = self.class.clone();
        if let Stmt::ClassDef(class) = statement {
            self.class = Some(ClassRef {
                file: self.file,
                name: class.name.to_string(),
            });
        }
        walk_stmt(self, statement);
        self.class = around;
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Attribute(attribute) if attribute.attr.as_str() == self.wanted => {
                let changes = self.changes_member(&attribute.value);
                if changes != Some(false) || self.can_have_key(&attribute.value) {
                    self.add(attribute.attr.range(), changes == Some(true));
                }
            }
            Expr::Subscript(subscript)
                if string(&subscript.slice).is_some_and(|key| key.contains(self.wanted))
                    && self.can_have_key(&subscript.value) =>
            {
                self.literal(&subscript.slice, true, false);
            }
            Expr::Dict(dict) => {
                let mut has_target = false;
                for item in &dict.items {
                    if item.key.as_ref().and_then(string) == Some(TARGET_KEY) {
                        has_target = true;
                        self.literal(&item.value, false, true);
                    }
                }
                if has_target && self.owned.has_parameters {
                    for key in dict.items.iter().filter_map(|item| item.key.as_ref()) {
                        if string(key) == Some(self.wanted) {
                            self.literal(key, true, false);
                        }
                    }
                }
            }
            Expr::Call(call) => self.call(call),
            Expr::StringLiteral(_) | Expr::FString(_) => self.literal(expr, false, false),
            _ => {}
        }
        walk_expr(self, expr);
    }
}

fn part_of(start: TextSize, span: Span<usize>) -> TextRange {
    let offset = |at: usize| start + TextSize::try_from(at).unwrap_or_default();
    TextRange::new(offset(span.start), offset(span.end))
}

fn string(expr: &Expr) -> Option<&str> {
    let literal = expr.as_string_literal_expr()?;
    Some(literal.value.to_str())
}
