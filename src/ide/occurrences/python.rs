//! The places of a name in the Python code of the workspace.

use std::collections::{BTreeSet, HashMap, HashSet};

use ruff_db::files::File;
use ruff_db::parsed::ParsedModuleRef;
use ruff_db::source::{is_notebook, line_index, source_text};
use ruff_db::system::SystemPath;
use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_ide::{NavigationTarget, ReferenceTarget};
use ty_python_semantic::Db as _;

use super::Goal;
use super::mentions::{Mentions, Name};
use super::written::{Site, Written};
use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::launch::{stub_files, workspace_python_files};
use crate::python::environment::{PythonConfig, site_packages};
use crate::python::location::{ClassRef, lsp_range};
use crate::python::names::{NameFinder, Symbol};
use crate::python::reachable::parsed_file_for_config;
use crate::yaml::RangedText;

/// The ranges of a name in each file.
type Places = HashMap<File, HashSet<TextRange>>;

/// Whether `path` is a file of the workspace, and not of an installed package.
pub(crate) fn is_own(db: &HydraDatabase, python: PythonConfig, path: &SystemPath) -> bool {
    let packages = site_packages(db, python);
    path.starts_with(python.workspace_root(db))
        && !packages.iter().any(|root| path.starts_with(root))
}

/// `from .models import Net`, or `from .models import Net as Net`.
struct KeptImport {
    /// The two ranges of the name in `Net as Net`, or the only one.
    places: Vec<Symbol>,
    /// The statements of the module that give the name its value.
    sources: Vec<Symbol>,
    module: String,
}

/// Finds the places of Python names that have the text `wanted`.
pub(super) struct PythonPlaces<'a> {
    db: &'a HydraDatabase,
    python: PythonConfig,
    wanted: &'a str,
    /// The members `wanted` of the classes of the workspace.
    members: Option<Vec<(ClassRef, Symbol)>>,
    /// The imports of `wanted` that keep the name.
    imports: Option<Vec<KeptImport>>,
    known: HashSet<Symbol>,
    /// The place of each text site.
    pub(super) places: HashMap<Site, Symbol>,
    /// The notebooks that use a name. The ranges of ty are not those of the JSON on disk.
    pub(super) notebooks: BTreeSet<String>,
}

impl<'a> PythonPlaces<'a> {
    pub(super) fn new(db: &'a HydraDatabase, python: PythonConfig, wanted: &'a str) -> Self {
        Self {
            db,
            python,
            wanted,
            members: None,
            imports: None,
            known: HashSet::new(),
            places: HashMap::new(),
            notebooks: BTreeSet::new(),
        }
    }

    /// Why hydrust does not rename `symbol`.
    fn blocked(&self, symbol: Symbol) -> Option<String> {
        let outside = |file: File| {
            let path = file.path(self.db);
            let own = path.as_system_path();
            if own.is_some_and(|path| is_own(self.db, self.python, path)) {
                return None;
            }
            let shown = match own {
                Some(path) => shown_path(self.db, self.python, path),
                None => path.to_string(),
            };
            let wanted = self.wanted;
            Some(format!(
                "`{shown}` defines `{wanted}`, and it is not a file of the workspace"
            ))
        };
        if let Some(reason) = outside(symbol.file) {
            return Some(reason);
        }
        if symbol.file.is_stub(self.db) && !self.is_kept_import(symbol) {
            let path = symbol.file.path(self.db).as_system_path()?;
            let shown = shown_path(self.db, self.python, path);
            return Some(format!(
                "`{shown}` is a stub, and hydrust does not rename the names of stubs"
            ));
        }
        let file = self.db.program_file(symbol.file);
        let found = ty_ide::goto_declaration(self.db, file, symbol.range.start())?;
        let mut targets = found.value.into_iter();
        targets.find_map(|target| outside(target.file()))
    }

    /// Whether `symbol` is in `from .models import Net`, or in `from .models import Net as Net`.
    pub(super) fn is_kept_import(&self, symbol: Symbol) -> bool {
        let parsed = parsed_file_for_config(self.db, self.python, symbol.file);
        let mut imports = Imports(Vec::new());
        imports.visit_body(parsed.suite());
        let mut aliases = imports.0.iter().flat_map(|import| &import.names);
        aliases.any(|alias| {
            alias.range().contains_range(symbol.range)
                && alias
                    .asname
                    .as_ref()
                    .is_none_or(|it| it.as_str() == alias.name.as_str())
        })
    }

    /// Add what `goal` needs of `symbol` to `mentions`: its places, and what keeps it from getting
    /// a new name. Returns whether `symbol` is new.
    pub(super) fn expand(
        &mut self,
        mentions: &mut Mentions<'_>,
        symbol: Symbol,
        goal: Goal<'_>,
    ) -> bool {
        if !self.known.insert(symbol) {
            return false;
        }
        if goal == Goal::ConfigReferences {
            self.overrides(mentions, symbol);
            return true;
        }
        if let Some(reason) = self.blocked(symbol) {
            mentions.add_python(symbol, Site::Blocked(reason));
            if goal.is_rename() {
                return true;
            }
        }
        if goal == Goal::PrepareRename {
            return true;
        }
        let found = self.references(symbol);
        let mut places = Places::new();
        places.entry(symbol.file).or_default().insert(symbol.range);
        for target in found {
            if is_notebook(self.db, target.file()) {
                if let Some(path) = target.file().path(self.db).as_system_path() {
                    let shown = shown_path(self.db, self.python, path);
                    self.notebooks.insert(format!("`{shown}`"));
                }
                continue;
            }
            places
                .entry(target.file())
                .or_default()
                .insert(target.range());
        }
        self.imports(mentions, symbol, &places);
        for (file, ranges) in &places {
            for range in ranges {
                self.add(mentions, symbol, *file, *range);
            }
        }
        self.exports(mentions, symbol, &places);
        self.overrides(mentions, symbol);
        true
    }

    fn has_name(&self, Symbol { file, range }: Symbol) -> bool {
        let range = std::ops::Range::<usize>::from(range);
        source_text(self.db, file).as_str().get(range) == Some(self.wanted)
    }

    fn references(&self, symbol: Symbol) -> Vec<ReferenceTarget> {
        let (db, start) = (self.db, symbol.range.start());
        let file = db.program_file(symbol.file);
        db.index_python_files();
        let is_own_file = |file: File| {
            let path = file.path(db).as_system_path();
            path.is_some_and(|path| is_own(db, self.python, path))
        };
        if is_own_file(symbol.file) {
            // ty does not check the new name.
            return ty_ide::rename(db, file, start, self.wanted).unwrap_or_default();
        }
        // The rename of a name of a package stays in its file. This search also gives other names,
        // those of `import Net as Other`.
        let mut found = ty_ide::find_references(db, file, start, true).unwrap_or_default();
        found.retain(|target| {
            let (file, range) = (target.file(), target.range());
            is_own_file(file) && self.has_name(Symbol { file, range })
        });
        found
    }

    /// Link each Python name in `mentions` to its definition, which is in another module for
    /// `my_app.Net` if `my_app` imports `Net`.
    pub(super) fn link_definitions(&self, mentions: &mut Mentions<'_>) {
        let names = mentions
            .found
            .iter()
            .filter_map(|mention| match mention.name {
                Some(Name::Python(symbol)) => Some(symbol),
                _ => None,
            });
        let symbols: HashSet<Symbol> = names.collect();
        for symbol in symbols {
            let found = definitions_at(self.db, symbol.file, symbol.range.start());
            let found = found.map(|(_, found)| found).unwrap_or_default();
            // The definition of `Other` in `import Net as Other` has another name.
            for definition in found.into_iter().filter(|it| self.has_name(*it)) {
                link(mentions, symbol, definition);
            }
        }
    }

    fn add(&mut self, mentions: &mut Mentions<'_>, symbol: Symbol, file: File, range: TextRange) {
        let site = self.site(file, range);
        self.places.insert(site.clone(), Symbol { file, range });
        mentions.add_python(symbol, site);
    }

    pub(super) fn site(&self, file: File, range: TextRange) -> Site {
        let text = source_text(self.db, file);
        let lines = line_index(self.db, file);
        let written = RangedText {
            text: self.wanted.to_string(),
            range: lsp_range(range, &lines, text.as_str()),
        };
        Written::in_python(self.db, self.python, file, &written).site(0..self.wanted.len())
    }

    /// Link `symbol`, which is at `places`, to the other side of each import that keeps its name.
    /// ty takes `Net as Net` for a new name.
    fn imports(&mut self, mentions: &mut Mentions<'_>, symbol: Symbol, places: &Places) {
        let imports = self
            .imports
            .get_or_insert_with(|| kept_imports(self.db, self.python, self.wanted));
        let is_place = |it: &Symbol| has_place(places, it);
        for import in imports {
            let mut sides = import.places.iter().chain(&import.sources);
            if !sides.any(is_place) {
                continue;
            }
            if import.sources.is_empty() {
                let (module, wanted) = (&import.module, self.wanted);
                let reason = format!("hydrust cannot find `{wanted}` in the module `{module}`");
                mentions.add_python(symbol, Site::Blocked(reason));
            }
            let sides = import.places.iter().chain(&import.sources);
            // A place in a stub needs the check of `blocked`.
            for other in sides.filter(|it| !is_place(it) || it.file.is_stub(self.db)) {
                link(mentions, symbol, *other);
            }
        }
    }

    /// Add the strings in the `__all__` of each module that has `symbol`, which is at `places`.
    fn exports(&mut self, mentions: &mut Mentions<'_>, symbol: Symbol, places: &Places) {
        // ty finds no place in a module that has the name only from a star import.
        let mut files: HashSet<File> = places.keys().copied().collect();
        files.extend(workspace_python_files(self.db, self.python).iter());
        for file in files {
            let Some(parsed) = parsed_with(self.db, self.python, file, self.wanted) else {
                continue;
            };
            let mut exports = Exports {
                wanted: self.wanted,
                in_all: false,
                strings: Vec::new(),
            };
            exports.visit_body(parsed.suite());
            if exports.strings.is_empty() {
                continue;
            }
            let bound = NameFinder::new(self.db, self.python).module_symbols(file, self.wanted);
            let is_place = |it: &Symbol| has_place(places, it);
            if bound.iter().any(is_place) {
                for range in exports.strings {
                    self.add(mentions, symbol, file, range);
                }
            }
        }
    }

    /// If `symbol` is a member of a class, link the same member of its base classes and of its
    /// subclasses.
    fn overrides(&mut self, mentions: &mut Mentions<'_>, symbol: Symbol) {
        let members = self
            .members
            .take()
            .unwrap_or_else(|| members(self.db, self.python, self.wanted));
        let names = NameFinder::new(self.db, self.python);
        if let Some((class, _)) = members.iter().find(|(_, member)| *member == symbol) {
            let bases = names.ancestors(class);
            for (other, member) in &members {
                if *member != symbol
                    && (bases.contains(other) || names.ancestors(other).contains(class))
                {
                    link(mentions, symbol, *member);
                }
            }
        }
        self.members = Some(members);
    }
}

/// The name at `offset` of `file`, with the statements that define it. They can have another name.
pub(crate) fn definitions_at(
    db: &HydraDatabase,
    file: File,
    offset: TextSize,
) -> Option<(TextRange, Vec<Symbol>)> {
    let found = ty_ide::goto_definition(db, db.program_file(file), offset)?;
    let symbol = |target: NavigationTarget| Symbol {
        file: target.file(),
        range: target.focus_range(),
    };
    let symbols = found.value.into_iter().map(symbol).collect();
    Some((found.range.range(), symbols))
}

fn has_place(places: &Places, symbol: &Symbol) -> bool {
    let ranges = places.get(&symbol.file);
    ranges.is_some_and(|ranges| ranges.contains(&symbol.range))
}

/// The code of `file`, if its text has `name`.
pub(super) fn parsed_with(
    db: &HydraDatabase,
    python: PythonConfig,
    file: File,
    name: &str,
) -> Option<ParsedModuleRef> {
    let has_name = source_text(db, file).as_str().contains(name);
    has_name.then(|| parsed_file_for_config(db, python, file))
}

pub(super) fn link(mentions: &mut Mentions<'_>, symbol: Symbol, other: Symbol) {
    mentions.add_python(symbol, Site::Symbol(other));
    mentions.add_python(other, Site::Symbol(other));
}

/// The classes of the workspace that define the member `name` in their body.
pub(crate) fn members(
    db: &HydraDatabase,
    python: PythonConfig,
    name: &str,
) -> Vec<(ClassRef, Symbol)> {
    let mut found = Vec::new();
    for file in workspace_python_files(db, python).iter() {
        let Some(parsed) = parsed_with(db, python, *file, name) else {
            continue;
        };
        let mut classes = Classes(Vec::new());
        classes.visit_body(parsed.suite());
        for class in classes.0 {
            let members = class.body.iter().filter_map(|statement| match statement {
                Stmt::FunctionDef(function) => {
                    (function.name.as_str() == name).then(|| function.name.range())
                }
                Stmt::AnnAssign(field) => match &*field.target {
                    Expr::Name(own) if own.id.as_str() == name => Some(own.range()),
                    _ => None,
                },
                _ => None,
            });
            let owner = ClassRef {
                file: *file,
                name: class.name.to_string(),
            };
            found.extend(members.map(|range| (owner.clone(), Symbol { file: *file, range })));
        }
    }
    found
}

fn kept_imports(db: &HydraDatabase, python: PythonConfig, name: &str) -> Vec<KeptImport> {
    let names = NameFinder::new(db, python);
    let mut found = Vec::new();
    let (files, stubs) = (workspace_python_files(db, python), stub_files(db, python));
    for file in files.iter().chain(stubs.iter()) {
        let Some(parsed) = parsed_with(db, python, *file, name) else {
            continue;
        };
        let mut imports = Imports(Vec::new());
        imports.visit_body(parsed.suite());
        for import in imports.0 {
            for alias in &import.names {
                let written: Vec<_> = [Some(&alias.name), alias.asname.as_ref()]
                    .into_iter()
                    .flatten()
                    .collect();
                if written.iter().any(|it| it.as_str() != name) {
                    continue;
                }
                let place = |it: &&ast::Identifier| Symbol {
                    file: *file,
                    range: it.range(),
                };
                let module = import.module.as_deref().unwrap_or_default();
                found.push(KeptImport {
                    places: written.iter().map(place).collect(),
                    sources: names.imported(*file, import, name),
                    module: ".".repeat(import.level as usize) + module,
                });
            }
        }
    }
    found
}

struct Imports<'a>(Vec<&'a ast::StmtImportFrom>);

impl<'a> Visitor<'a> for Imports<'a> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        if let Stmt::ImportFrom(import) = statement {
            self.0.push(import);
        }
        walk_stmt(self, statement);
    }

    fn visit_expr(&mut self, _: &'a Expr) {}
}

struct Classes<'a>(Vec<&'a ast::StmtClassDef>);

impl<'a> Visitor<'a> for Classes<'a> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        if let Stmt::ClassDef(class) = statement {
            self.0.push(class);
        }
        walk_stmt(self, statement);
    }

    fn visit_expr(&mut self, _: &'a Expr) {}
}

struct Exports<'a> {
    wanted: &'a str,
    in_all: bool,
    strings: Vec<TextRange>,
}

impl<'a> Visitor<'a> for Exports<'_> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        let is_all =
            |expr: &Expr| matches!(expr, Expr::Name(name) if name.id.as_str() == "__all__");
        match statement {
            Stmt::Assign(assign) => self.in_all = assign.targets.iter().any(is_all),
            Stmt::AugAssign(assign) => self.in_all = is_all(&assign.target),
            Stmt::AnnAssign(assign) => self.in_all = is_all(&assign.target),
            Stmt::Expr(expr) => {
                let callee = expr.value.as_call_expr().map(|call| &*call.func);
                let method = callee.and_then(Expr::as_attribute_expr);
                self.in_all = method.is_some_and(|method| is_all(&method.value));
            }
            _ => {}
        }
        walk_stmt(self, statement);
        self.in_all = false;
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if self.in_all
            && let Expr::StringLiteral(literal) = expr
            && let [part] = literal.value.as_slice()
            && part.value.as_ref() == self.wanted
        {
            self.strings.push(part.content_range());
        }
        walk_expr(self, expr);
    }
}
