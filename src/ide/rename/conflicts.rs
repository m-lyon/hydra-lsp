//! Finds the Python code in which a new name already has a meaning.

use std::collections::{HashMap, HashSet};

use ruff_db::files::File;
use ruff_db::source::line_index;
use ruff_python_ast::visitor::{Visitor, walk_expr, walk_parameter, walk_stmt};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange};
use ty_python_core::scope::{FileScopeId, NodeWithScopeRef};
use ty_python_core::{SemanticIndex, semantic_index};
use ty_python_semantic::Db as _;

use crate::database::HydraDatabase;
use crate::ide::launches::shown_path;
use crate::ide::occurrences::python::members;
use crate::python::environment::PythonConfig;
use crate::python::names::{NameFinder, Symbol};
use crate::python::reachable::parsed_file_for_config;

/// Where the Python code already uses `new_name`, so that `places` cannot get it.
pub(super) fn conflict(
    db: &HydraDatabase,
    python: PythonConfig,
    places: &HashSet<Symbol>,
    old_name: &str,
    new_name: &str,
) -> Option<String> {
    let shown = |file: File, range: TextRange| {
        let line = line_index(db, file).line_index(range.start());
        let path = file.path(db).as_system_path();
        let path = path.map(|path| shown_path(db, python, path));
        format!("{}:{line}", path.unwrap_or_default())
    };
    let mut files: HashMap<File, HashSet<TextRange>> = HashMap::new();
    for place in places {
        files.entry(place.file).or_default().insert(place.range);
    }
    let found = files.iter().find_map(|(file, places)| {
        let parsed = parsed_file_for_config(db, python, *file);
        let mut finder = ConflictFinder {
            index: semantic_index(db, db.program_file(*file)),
            places,
            old_name,
            new_name,
            scopes: vec![FileScopeId::global()],
            found: None,
        };
        finder.visit_body(parsed.suite());
        Some(shown(*file, finder.found?))
    });
    found.or_else(|| {
        let names = NameFinder::new(db, python);
        let owners = members(db, python, old_name).into_iter();
        let owners: Vec<_> = owners.filter(|(_, own)| places.contains(own)).collect();
        if owners.is_empty() {
            return None;
        }
        let taken = members(db, python, new_name)
            .into_iter()
            .find(|(other, _)| {
                let bases = names.ancestors(other);
                owners.iter().any(|(owner, _)| {
                    bases.contains(owner) || names.ancestors(owner).contains(other)
                })
            });
        taken.map(|(_, symbol)| shown(symbol.file, symbol.range))
    })
}

struct ConflictFinder<'a> {
    index: &'a SemanticIndex<'a>,
    places: &'a HashSet<TextRange>,
    old_name: &'a str,
    new_name: &'a str,
    /// The scopes around the node that is visited, outermost first.
    scopes: Vec<FileScopeId>,
    found: Option<TextRange>,
}

impl ConflictFinder<'_> {
    fn binds(&self, scope: FileScopeId, name: &str) -> bool {
        let symbol = self.index.place_table(scope).symbol_by_name(name);
        symbol.is_some_and(|symbol| symbol.is_bound() || symbol.is_declared())
    }

    /// Check a statement that gives a value to the name at `range`.
    fn binding(&mut self, range: TextRange) {
        let scope = *self.scopes.last().expect("the module");
        if self.places.contains(&range) && self.binds(scope, self.new_name) {
            self.found.get_or_insert(range);
        }
    }

    /// Check an expression that reads the name at `range`.
    fn read(&mut self, range: TextRange) {
        if !self.places.contains(&range) {
            return;
        }
        let last = self.scopes.len() - 1;
        for (index, scope) in self.scopes.iter().enumerate().rev() {
            if index != last && self.index.scope(*scope).kind().is_class() {
                continue;
            }
            if self.binds(*scope, self.new_name) {
                self.found.get_or_insert(range);
                return;
            }
            // Python does not look for the name in the scopes around this one.
            if self.binds(*scope, self.old_name) {
                return;
            }
        }
    }
}

impl<'a> Visitor<'a> for ConflictFinder<'_> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        let scope = match statement {
            Stmt::FunctionDef(function) => {
                self.binding(function.name.range());
                NodeWithScopeRef::Function(function)
            }
            Stmt::ClassDef(class) => {
                self.binding(class.name.range());
                NodeWithScopeRef::Class(class)
            }
            Stmt::ImportFrom(import) => {
                for alias in &import.names {
                    self.binding(alias.asname.as_ref().unwrap_or(&alias.name).range());
                }
                return;
            }
            _ => return walk_stmt(self, statement),
        };
        let Some(scope) = self.index.try_node_scope(scope) else {
            return;
        };
        self.scopes.push(scope);
        if let Stmt::FunctionDef(function) = statement {
            let mut parameters = function.parameters.iter_non_variadic_params();
            // The parameter would hide a name that the function reads from outside.
            if parameters.any(|parameter| self.places.contains(&parameter.name().range())) {
                let mut reads = Reads {
                    name: self.new_name,
                    found: None,
                };
                reads.visit_body(&function.body);
                self.found = self.found.or(reads.found);
            }
        }
        walk_stmt(self, statement);
        self.scopes.pop();
    }

    fn visit_parameter(&mut self, parameter: &'a ast::Parameter) {
        self.binding(parameter.name.range());
        walk_parameter(self, parameter);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Name(name) = expr {
            match name.ctx {
                ast::ExprContext::Load => self.read(name.range()),
                _ => self.binding(name.range()),
            }
        }
        walk_expr(self, expr);
    }
}

struct Reads<'a> {
    name: &'a str,
    found: Option<TextRange>,
}

impl<'a> Visitor<'a> for Reads<'_> {
    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Name(name) if name.id.as_str() == self.name => {
                self.found.get_or_insert(name.range());
            }
            _ => walk_expr(self, expr),
        }
    }
}
