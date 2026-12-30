use super::extract::assigned_value;
use super::modules::{find_module_file, resolve_module_by_name};
use super::reachable::{FileDefinitions, Import, parsed_file};
use ruff_db::files::File;
use ruff_db::parsed::ParsedModuleRef;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::{self as ast, Expr, Stmt, visitor::Visitor};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashSet;
use std::cell::OnceCell;
use std::path::{Component, Path};
use ty_module_resolver::{
    ImportingFile, ModuleName, ResolverEnvironment, system_module_search_paths,
};

const MAX_IMPORT_DEPTH: usize = 10;

/// Append a dotted module name to a directory, one path segment per part.
/// Empty parts are skipped, so an empty module name gives back `base`.
/// Returns `None` if a part is not a plain name. Module strings can come from
/// user YAML (a `_target_` value), where `"/etc/x"` or `"../x"` would otherwise
/// escape `base` — an absolute part would even replace it outright.
fn join_module_parts(base: &SystemPath, module: &str) -> Option<SystemPathBuf> {
    let mut path = base.to_path_buf();
    for part in module.split('.') {
        if part.is_empty() {
            continue;
        }
        let mut components = Path::new(part).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(name)), None) => path.push(name.to_str()?),
            _ => return None,
        }
    }
    Some(path)
}

/// Information about an import statement
#[derive(Debug, Clone)]
enum ImportInfo {
    /// `from module import name` or `from module import name as alias`
    FromImport {
        module: String,
        name: String,
        level: u32, // For relative imports: 0 = absolute, 1 = '.', 2 = '..', etc.
    },
    /// `import module` or `import module as alias`
    Import { module: String },
}

impl ImportInfo {
    /// The import through which `import` binds `symbol_name`.
    fn new(import: Import<'_>, symbol_name: &str) -> Self {
        match import {
            Import::From(import_from, alias) => ImportInfo::FromImport {
                module: from_module(import_from),
                name: alias.name.to_string(),
                level: import_from.level,
            },
            // `import a.b` binds `a`, to the top-level module.
            Import::Module(alias) => ImportInfo::Import {
                module: match alias.asname {
                    Some(_) => alias.name.to_string(),
                    None => symbol_name.to_string(),
                },
            },
        }
    }
}

/// Context for import resolution operations
pub(super) struct ImportResolver<'db> {
    db: &'db dyn ty_python_semantic::Db,
    environment: ResolverEnvironment<'db>,
}

/// Where a symbol is defined: the file, and the symbol's name there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSymbol {
    pub(crate) file: File,
    pub(crate) name: String,
    /// Whether another import can give the symbol another definition, such as in the other branch
    /// of an `if`.
    pub(crate) is_uncertain: bool,
}

/// Where an import leads. The name is `None` when it leads to a module.
#[derive(Clone)]
struct Found {
    file: File,
    name: Option<String>,
    is_uncertain: bool,
}

impl Found {
    fn new(file: File, name: Option<String>) -> Self {
        Self {
            file,
            name,
            is_uncertain: false,
        }
    }
}

/// The cycle and depth state of one [`ImportResolver::resolve_symbol`] call.
#[derive(Clone, Default)]
struct ImportWalk {
    visited_files: FxHashSet<File>,
    depth: usize,
}

impl<'db> ImportResolver<'db> {
    pub(super) fn new(
        db: &'db dyn ty_python_semantic::Db,
        environment: ResolverEnvironment<'db>,
    ) -> Self {
        Self { db, environment }
    }

    fn parsed(&self, file: File) -> ParsedModuleRef {
        parsed_file(self.db, file, self.environment)
    }

    fn definitions(&self, file: File) -> FileDefinitions<'db> {
        FileDefinitions::new(self.db, file, self.environment)
    }

    /// Resolve an absolute module name to its file, through the memoised
    /// `resolved_module_file`.
    pub(super) fn resolve_module_file(&self, module_path: &str) -> Option<File> {
        resolve_module_by_name(self.db, module_path, self.environment)
    }

    /// The directory a relative import is resolved against: the importing
    /// file's own directory for level 1, one directory up for each extra level.
    fn relative_import_dir(current_file: &SystemPath, level: u32) -> Option<&SystemPath> {
        // level 1 = current package (.)
        // level 2 = parent package (..)
        // etc.
        let mut current_dir = current_file.parent()?;
        for _ in 1..level {
            current_dir = current_dir.parent()?;
        }
        Some(current_dir)
    }

    /// Resolve a relative import (`from .module import name`) to the file it names.
    fn resolve_relative_module_file(
        &self,
        current_file: File,
        module: Option<&str>,
        level: u32,
    ) -> Option<File> {
        // A vendored stub has no directory on disk, so resolve its import by
        // the absolute module name it stands for.
        let Some(current_path) = current_file.path(self.db).as_system_path() else {
            let name = ModuleName::from_identifier_parts(
                self.db,
                ImportingFile::File(current_file, self.environment),
                module,
                level,
            )
            .ok()?;
            return self.resolve_module_file(&name);
        };
        let current_dir = Self::relative_import_dir(current_path, level)?;

        // Resolve against the importing file's own directory, but only when
        // that directory is inside a search root. Otherwise the import reached
        // past the top-level package, which Python rejects, so there is nothing
        // valid left to resolve against.
        if !system_module_search_paths(self.db, self.environment)
            .any(|search_path| current_dir.starts_with(search_path))
        {
            return None;
        }

        let candidate = join_module_parts(current_dir, module.unwrap_or_default())?;
        find_module_file(self.db, &candidate)
    }

    /// The file an import of `module` at `level` names, as seen from `from`:
    /// relative to `from` when `level > 0`, else through the search paths.
    pub(super) fn module_file(&self, from: File, module: &str, level: u32) -> Option<File> {
        if level > 0 {
            self.resolve_relative_module_file(from, Some(module), level)
        } else {
            self.resolve_module_file(module)
        }
    }

    /// The imports through which the file of `definitions` binds
    /// `symbol_name` at runtime, in source order.
    fn find_imports_for_symbol(
        definitions: &FileDefinitions<'_>,
        symbol_name: &str,
    ) -> Vec<(TextRange, ImportInfo)> {
        let imports = definitions.runtime_imports(symbol_name);
        if imports.is_empty() {
            return Vec::new();
        }
        // ty's check in `runtime_imports` misses a guard spelled through an
        // alias, such as `if TC:`, so filter those here as well.
        // `test_aliased_type_checking_import_is_not_a_runtime_import` fails
        // without this.
        let type_only = type_checking_bodies(definitions.parsed().suite());
        imports
            .into_iter()
            .map(|import| (import.alias().range(), ImportInfo::new(import, symbol_name)))
            .filter(|(range, _)| !is_within(&type_only, *range))
            .collect()
    }

    /// Whether a module defines `__getattr__` at module level (PEP 562).
    /// Packages use this to lazily resolve attributes that were not bound at
    /// import time, which is how a name can be a valid runtime export
    /// without being assigned anywhere in the module body.
    fn has_module_level_getattr(definitions: &FileDefinitions<'_>) -> bool {
        definitions.parsed().suite().iter().any(|stmt| {
            matches!(stmt, Stmt::FunctionDef(func_def) if func_def.name.as_str() == "__getattr__")
        })
    }

    /// The imports of `symbol_name` that only type checkers see, in source order.
    fn find_type_checking_imports_for_symbol(
        definitions: &FileDefinitions<'_>,
        symbol_name: &str,
    ) -> Vec<ImportInfo> {
        let type_only = type_checking_bodies(definitions.parsed().suite());
        if type_only.is_empty() {
            return Vec::new();
        }
        definitions
            .imports(symbol_name)
            .into_iter()
            .filter(|import| is_within(&type_only, import.alias().range()))
            .map(|import| ImportInfo::new(import, symbol_name))
            .collect()
    }

    /// Whether the file of `definitions` can have `symbol_name` at runtime although ty sees only
    /// a `TYPE_CHECKING` import of it.
    fn provides_type_checking_import(definitions: &FileDefinitions<'_>, symbol_name: &str) -> bool {
        let suite = definitions.parsed().suite();
        // A lazy export: `__all__` must list the name, because other names can be type-only.
        let is_lazy_export = Self::has_module_level_getattr(definitions)
            && dunder_all(suite).is_some_and(|names| names.contains(symbol_name));
        is_lazy_export || {
            let mut bindings = RuntimeBindings {
                symbol_name,
                type_only: type_checking_bodies(suite),
                found: false,
            };
            bindings.visit_body(suite);
            bindings.found
        }
    }

    /// The star imports through which the file of `definitions` may bind
    /// `symbol_name`, as `(module, level)` pairs with their ranges.
    fn find_star_imports(
        definitions: &FileDefinitions<'_>,
        symbol_name: &str,
    ) -> Vec<(TextRange, (String, u32))> {
        let unconditional = definitions
            .parsed()
            .suite()
            .iter()
            .filter_map(Stmt::as_import_from_stmt)
            .filter(|import| import.names.iter().any(|alias| alias.name.as_str() == "*"));
        let mut star_imports: Vec<(TextRange, (String, u32))> = Vec::new();
        for import in definitions
            .star_imports(symbol_name)
            .into_iter()
            .chain(unconditional)
        {
            if !star_imports
                .iter()
                .any(|(range, _)| *range == import.range())
            {
                star_imports.push((import.range(), (from_module(import), import.level)));
            }
        }
        star_imports.sort_by_key(|(range, _)| range.start());
        star_imports
    }

    /// Resolve a symbol by following import chains.
    ///
    /// Returns the file the symbol is defined in and its name there. When the
    /// chain ends on a module rather than a symbol (`import pkg.mod as Name`),
    /// the name returned is `symbol_name` itself, so callers look it up in
    /// that module's file.
    pub(super) fn resolve_symbol(
        &self,
        starting_file: File,
        symbol_name: &str,
    ) -> Option<ResolvedSymbol> {
        let found = self.resolve(&mut ImportWalk::default(), starting_file, symbol_name)?;
        Some(ResolvedSymbol {
            file: found.file,
            name: found.name.unwrap_or_else(|| symbol_name.to_string()),
            is_uncertain: found.is_uncertain,
        })
    }

    /// Where the first of `imports` that `follow` resolves leads. `imports` are those of
    /// `symbol_name` in `file`. One that a later import replaces is used only if no other resolves.
    fn choose<T>(
        &self,
        file: File,
        definitions: &FileDefinitions<'_>,
        symbol_name: &str,
        imports: Vec<(TextRange, T)>,
        mut follow: impl FnMut(&T) -> Option<Found>,
    ) -> Option<Found> {
        let last = definitions.last_imports(symbol_name);
        let (last, replaced): (Vec<_>, Vec<_>) = imports
            .into_iter()
            .partition(|(range, _)| last.contains(range));
        let mut found = last
            .iter()
            .filter_map(|(range, import)| Some((*range, follow(import)?)));
        let Some((used, mut first)) = found.next() else {
            return replaced.iter().find_map(|(_, import)| follow(import));
        };
        let suite = definitions.parsed().suite();
        first.is_uncertain |= found.any(|(range, other)| {
            (other.file, &other.name) != (first.file, &first.name)
                && !self.is_unused_fallback(file, suite, used, range)
        });
        Some(first)
    }

    /// Whether `fallback` is in an `except` clause that does not run, because each import in the
    /// body of its `try`, with `used`, resolves.
    fn is_unused_fallback(
        &self,
        file: File,
        suite: &[Stmt],
        used: TextRange,
        fallback: TextRange,
    ) -> bool {
        let mut finder = TryFinder {
            used,
            fallback,
            body: None,
        };
        finder.visit_body(suite);
        let resolves = |module: &str, level| self.module_file(file, module, level).is_some();
        finder.body.is_some_and(|body| {
            body.iter().all(|statement| match statement {
                Stmt::Import(import) => import.names.iter().all(|it| resolves(&it.name, 0)),
                Stmt::ImportFrom(import) => resolves(&from_module(import), import.level),
                Stmt::Assign(assign) => assign.value.is_literal_expr(),
                Stmt::Pass(_) => true,
                _ => false,
            })
        })
    }

    /// Resolve `path`, such as `nn.Module`, whose first part names a module that `file` imports.
    pub(super) fn resolve_attribute(&self, file: File, path: &str) -> Option<ResolvedSymbol> {
        let (owner, symbol) = path.rsplit_once('.')?;
        let (name, rest) = owner.split_once('.').unwrap_or((owner, ""));
        let definitions = self.definitions(file);
        let imports = Self::find_imports_for_symbol(&definitions, name);
        let module = self.choose(file, &definitions, name, imports, |import| {
            let (mut module, level) = match import {
                ImportInfo::FromImport {
                    module,
                    name,
                    level,
                } => match module.is_empty() {
                    true => (name.clone(), *level),
                    false => (format!("{module}.{name}"), *level),
                },
                ImportInfo::Import { module } => (module.clone(), 0),
            };
            if !rest.is_empty() {
                module = format!("{module}.{rest}");
            }
            Some(Found::new(self.module_file(file, &module, level)?, None))
        })?;
        let mut found = self.resolve_symbol(module.file, symbol)?;
        found.is_uncertain |= module.is_uncertain;
        Some(found)
    }

    /// One hop of [`Self::resolve_symbol`], with the depth limit and cycle
    /// check around it.
    ///
    /// A file is entered at most once per walk. See also [`Self::resolve_branch`].
    fn resolve(
        &self,
        walk: &mut ImportWalk,
        starting_file: File,
        symbol_name: &str,
    ) -> Option<Found> {
        // Check for cycles and depth limit
        if walk.depth >= MAX_IMPORT_DEPTH || !walk.visited_files.insert(starting_file) {
            return None;
        }

        walk.depth += 1;
        let result = self.resolve_in_file(walk, starting_file, symbol_name);
        walk.depth -= 1;
        result
    }

    /// [`Self::resolve`] for one of several imports. An import that resolves does not stop another
    /// one from entering the same files, because both can lead to the same definition.
    fn resolve_branch(&self, walk: &mut ImportWalk, file: File, name: &str) -> Option<Found> {
        let mut own = walk.clone();
        let found = self.resolve(&mut own, file, name);
        if found.is_none() {
            *walk = own;
        }
        found
    }

    /// Look for `symbol_name` in `starting_file`: defined there at module
    /// level, imported explicitly, exported lazily, or re-exported through a
    /// star import. A method or nested class of the same name does not count,
    /// since it does not bind the name at module level.
    fn resolve_in_file(
        &self,
        walk: &mut ImportWalk,
        starting_file: File,
        symbol_name: &str,
    ) -> Option<Found> {
        let definitions = self.definitions(starting_file);
        if definitions.defines_class_or_function(symbol_name) {
            return Some(Found::new(starting_file, Some(symbol_name.to_string())));
        }

        let imports = Self::find_imports_for_symbol(&definitions, symbol_name);
        let found = self.choose(
            starting_file,
            &definitions,
            symbol_name,
            imports,
            |import| self.follow_import(walk, starting_file, import),
        );
        if found.is_some() {
            return found;
        }

        // A type-only import that the module does not have at runtime stays unresolved.
        let type_only_imports =
            Self::find_type_checking_imports_for_symbol(&definitions, symbol_name);
        if !type_only_imports.is_empty()
            && Self::provides_type_checking_import(&definitions, symbol_name)
        {
            for import_info in type_only_imports {
                if let Some(result) = self.follow_import(walk, starting_file, &import_info) {
                    return Some(result);
                }
            }
        }

        // Check star imports to see if the symbol is re-exported from another module
        let imports = Self::find_star_imports(&definitions, symbol_name);
        let mut follow = |(module, level): &(String, u32)| {
            let module_file = self.module_file(starting_file, module, *level)?;

            // Check if this symbol is exported from the star-imported module.
            // If __all__ is defined, check if symbol is in it;
            // if not defined, check if symbol doesn't start with _
            let is_exported = match dunder_all(self.parsed(module_file).suite()) {
                Some(all_names) => all_names.contains(symbol_name),
                None => !symbol_name.starts_with('_'),
            };

            is_exported
                .then(|| self.resolve_branch(walk, module_file, symbol_name))
                .flatten()
        };
        let suite = definitions.parsed().suite();
        let mut found = Vec::new();
        for (range, import) in imports.into_iter().rev() {
            let Some(result) = follow(&import) else {
                continue;
            };
            found.push((range, result));
            // ty does not know that a star import outside a branch replaces the earlier ones.
            if suite.iter().any(|statement| statement.range() == range) {
                break;
            }
        }
        found.reverse();
        let follow = |found: &Found| Some(found.clone());
        self.choose(starting_file, &definitions, symbol_name, found, follow)
    }

    /// Follow an import to find where a symbol is defined
    fn follow_import(
        &self,
        walk: &mut ImportWalk,
        current_file: File,
        import: &ImportInfo,
    ) -> Option<Found> {
        match import {
            ImportInfo::FromImport {
                module,
                name,
                level,
            } => {
                let module_file = self.module_file(current_file, module, *level)?;

                // Recursively resolve the symbol in the imported module
                self.resolve_branch(walk, module_file, name)
            }
            ImportInfo::Import { module } => {
                let module_file = self.resolve_module_file(module)?;
                Some(Found::new(module_file, None))
            }
        }
    }
}

/// Reads the tests of a module for `TYPE_CHECKING`.
pub(crate) struct TypeCheckingTests<'a> {
    suite: &'a [Stmt],
    aliases: OnceCell<TypingAliases>,
}

impl<'a> TypeCheckingTests<'a> {
    pub(crate) fn of(suite: &'a [Stmt]) -> Self {
        Self {
            suite,
            aliases: OnceCell::new(),
        }
    }

    /// The value of `test` for a type checker: true for `TYPE_CHECKING`, false for
    /// `not TYPE_CHECKING`, and `None` for any other test.
    pub(crate) fn value(&self, test: &Expr) -> Option<bool> {
        match test {
            Expr::UnaryOp(not) if not.op == ast::UnaryOp::Not => {
                self.is_name(&not.operand).then_some(false)
            }
            _ => self.is_name(test).then_some(true),
        }
    }

    fn is_name(&self, test: &Expr) -> bool {
        let aliases = || {
            self.aliases
                .get_or_init(|| collect_typing_aliases(self.suite))
        };
        match test {
            Expr::Name(name) => {
                name.id.as_str() == "TYPE_CHECKING"
                    || aliases().type_checking.contains(name.id.as_str())
            }
            Expr::Attribute(attr) => {
                attr.attr.as_str() == "TYPE_CHECKING"
                    && matches!(
                        attr.value.as_ref(),
                        Expr::Name(base) if aliases().modules.contains(base.id.as_str())
                    )
            }
            _ => false,
        }
    }
}

/// The module-level statement lists in `suite` that only type checkers read: the body of
/// `if TYPE_CHECKING:`, and the `else` of `if not TYPE_CHECKING:`.
fn type_checking_bodies(suite: &[Stmt]) -> Vec<&[Stmt]> {
    let tests = TypeCheckingTests::of(suite);
    suite
        .iter()
        .filter_map(Stmt::as_if_stmt)
        .filter_map(|if_stmt| {
            if tests.value(&if_stmt.test)? {
                return Some(if_stmt.body.as_slice());
            }
            match if_stmt.elif_else_clauses.as_slice() {
                [clause] if clause.test.is_none() => Some(clause.body.as_slice()),
                _ => None,
            }
        })
        .collect()
}

/// Whether `range` is in one of `bodies`.
fn is_within(bodies: &[&[Stmt]], range: TextRange) -> bool {
    bodies.iter().any(|body| {
        body.iter()
            .any(|statement| statement.range().contains_range(range))
    })
}

/// Finds the body of the `try` that has `used` in its body and `fallback` in an `except` clause.
struct TryFinder<'a> {
    used: TextRange,
    fallback: TextRange,
    body: Option<&'a [Stmt]>,
}

impl<'a> Visitor<'a> for TryFinder<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if let Stmt::Try(statement) = stmt {
            let mut handlers = statement.handlers.iter();
            if is_within(&[&statement.body], self.used)
                && handlers.any(|handler| handler.range().contains_range(self.fallback))
            {
                self.body = Some(&statement.body);
            }
        }
        ast::visitor::walk_stmt(self, stmt);
    }
}

/// Finds a statement that gives a module `symbol_name` at runtime, outside the statement lists
/// `type_only`: one that binds the name, or `sys.modules[__name__] = ...`, with which a package
/// such as `transformers` loads all its names lazily.
struct RuntimeBindings<'a> {
    symbol_name: &'a str,
    type_only: Vec<&'a [Stmt]>,
    found: bool,
}

impl<'a> Visitor<'a> for RuntimeBindings<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.found || is_within(&self.type_only, stmt.range()) {
            return;
        }
        match stmt {
            Stmt::FunctionDef(function) => self.found = function.name.as_str() == self.symbol_name,
            Stmt::ClassDef(class) => self.found = class.name.as_str() == self.symbol_name,
            Stmt::Import(import) => {
                self.found = import
                    .names
                    .iter()
                    .any(|alias| local_name(alias) == self.symbol_name);
            }
            Stmt::ImportFrom(import) => {
                self.found = import
                    .names
                    .iter()
                    .any(|alias| local_name(alias) == self.symbol_name);
            }
            // `name: Type` with no value binds nothing.
            Stmt::AnnAssign(assign) if assign.value.is_none() => {}
            _ => ast::visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Name(name) if name.ctx.is_store() => {
                self.found |= name.id.as_str() == self.symbol_name;
            }
            Expr::Subscript(subscript) if subscript.ctx.is_store() => {
                self.found |= is_module_replacement(subscript);
            }
            // The names in these are local to them.
            Expr::Lambda(_)
            | Expr::ListComp(_)
            | Expr::SetComp(_)
            | Expr::DictComp(_)
            | Expr::Generator(_) => {}
            _ => ast::visitor::walk_expr(self, expr),
        }
    }
}

/// Whether `target` is `sys.modules[__name__]`.
fn is_module_replacement(target: &ast::ExprSubscript) -> bool {
    matches!(target.slice.as_ref(), Expr::Name(name) if name.id.as_str() == "__name__")
        && matches!(target.value.as_ref(), Expr::Attribute(attribute)
            if attribute.attr.as_str() == "modules"
                && matches!(attribute.value.as_ref(), Expr::Name(module) if module.id.as_str() == "sys"))
}

/// The names a module lists in `__all__`, if it assigns one.
fn dunder_all(suite: &[Stmt]) -> Option<FxHashSet<String>> {
    let mut dunder_all_finder = DunderAllFinder::default();
    dunder_all_finder.visit_body(suite);
    dunder_all_finder.names
}

/// Visitor to find __all__ definition
#[derive(Default)]
struct DunderAllFinder {
    names: Option<FxHashSet<String>>,
}

impl<'a> Visitor<'a> for DunderAllFinder {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.names.is_some() {
            return; // Already found
        }

        if let Stmt::Assign(_) = stmt
            && let Some(Some(value)) = assigned_value(stmt, "__all__")
            && let Some(names) = extract_list_of_strings(value)
        {
            self.names = Some(names);
            return;
        }

        ast::visitor::walk_stmt(self, stmt);
    }
}

/// The name an import alias binds: the `as` name, else the imported name.
fn local_name(alias: &ast::Alias) -> &str {
    alias.asname.as_ref().unwrap_or(&alias.name).as_str()
}

/// The module of `from <module> import ...`, empty for `from . import ...`.
pub(super) fn from_module(import_from: &ast::StmtImportFrom) -> String {
    import_from
        .module
        .as_ref()
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

const TYPING_MODULES: &[&str] = &["typing", "typing_extensions"];

/// The module-level names bound to `typing` and to its `TYPE_CHECKING`.
#[derive(Default)]
struct TypingAliases {
    /// Names bound to the module, such as `t` for `import typing as t`.
    modules: FxHashSet<String>,
    /// Names bound to `TYPE_CHECKING`, such as `TC` for
    /// `from typing import TYPE_CHECKING as TC`.
    type_checking: FxHashSet<String>,
}

impl<'a> Visitor<'a> for TypingAliases {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {}
            Stmt::Import(import) => {
                for alias in &import.names {
                    if TYPING_MODULES.contains(&alias.name.as_str()) {
                        self.modules.insert(local_name(alias).to_string());
                    }
                }
            }
            Stmt::ImportFrom(import_from)
                if import_from.level == 0
                    && TYPING_MODULES.contains(&from_module(import_from).as_str()) =>
            {
                for alias in &import_from.names {
                    if alias.name.as_str() == "TYPE_CHECKING" {
                        self.type_checking.insert(local_name(alias).to_string());
                    }
                }
            }
            _ => ast::visitor::walk_stmt(self, stmt),
        }
    }
}

/// The names `suite` binds to `typing`, `typing_extensions` and their
/// `TYPE_CHECKING`, outside function and class bodies.
fn collect_typing_aliases(suite: &[Stmt]) -> TypingAliases {
    let mut aliases = TypingAliases::default();
    aliases.visit_body(suite);
    aliases
}

/// Extract a list of strings from an expression (for __all__)
fn extract_list_of_strings(expr: &Expr) -> Option<FxHashSet<String>> {
    let elements = match expr {
        Expr::List(list) => &list.elts,
        Expr::Tuple(tuple) => &tuple.elts,
        Expr::Set(set) => &set.elts,
        _ => return None,
    };

    let mut names = FxHashSet::default();
    for element in elements {
        if let Expr::StringLiteral(string_lit) = element {
            names.insert(string_lit.value.to_string());
        } else {
            // If any element is not a string literal, we can't reliably parse __all__
            return None;
        }
    }
    Some(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::python::environment::resolver_environment_for_roots;
    use crate::python::model::DefinitionInfo;
    use crate::python::model::ResolvedDefinition;
    use crate::python::test_support::{
        disk_path, extract_definition_info, system_file, test_db, write_file,
    };
    use std::path::PathBuf;
    use tempfile::TempDir;

    /// Build a workspace whose interpreter search root lives inside the
    /// workspace itself:
    ///
    /// ```text
    /// workspace/.venv/lib/python3.12/site-packages/example/nested/
    /// ```
    ///
    /// `nested/__init__.py` re-exports `ExportedClass` with the given relative
    /// import statement, so resolving it has to pick the site-packages root
    /// (not the workspace root) when working out what `.implementation` means.
    fn overlapping_roots_fixture(reexport: &str) -> (TempDir, PathBuf, PathBuf) {
        let temp = TempDir::new().expect("tempdir");
        let workspace = temp.path().join("workspace");
        let site_packages = workspace
            .join(".venv")
            .join("lib")
            .join("python3.12")
            .join("site-packages");
        let nested = site_packages.join("example").join("nested");

        write_file(&nested.join("__init__.py"), reexport);
        write_file(
            &nested.join("implementation.py"),
            "class ExportedClass:\n    pass\n",
        );

        (temp, workspace, site_packages)
    }

    /// Resolve `symbol_path` with the workspace root ahead of the nested
    /// site-packages root, which is the order production builds them in.
    fn resolve_in_overlapping_roots(
        workspace: &Path,
        site_packages: &Path,
        symbol_path: &str,
    ) -> (DefinitionInfo, PathBuf, String) {
        let db = test_db();
        let search_paths = vec![workspace.to_path_buf(), site_packages.to_path_buf()];

        let def = extract_definition_info(&db, symbol_path, &search_paths).unwrap_or_else(|_| {
            panic!("{symbol_path} should resolve when site-packages is nested inside the workspace")
        });

        (
            def.definition_info,
            disk_path(&db, def.file),
            def.symbol_name,
        )
    }

    /// `resolve_relative_module_file` for an import in the file at `importer`.
    fn resolve_relative(
        resolver: &ImportResolver,
        importer: &Path,
        module: &str,
        level: u32,
    ) -> Option<PathBuf> {
        let importer = system_file(resolver.db, importer);
        resolver
            .resolve_relative_module_file(importer, Some(module), level)
            .map(|file| disk_path(resolver.db, file))
    }

    fn resolver_for<'db>(
        db: &'db dyn ty_python_semantic::Db,
        roots: &[PathBuf],
    ) -> ImportResolver<'db> {
        ImportResolver::new(db, resolver_environment_for_roots(db, roots))
    }

    /// Assert the definition is `ExportedClass`, found in a file named `file_name`.
    fn assert_exported_class(definition_info: &DefinitionInfo, file_path: &Path, file_name: &str) {
        assert!(
            file_path.ends_with(file_name),
            "expected the defining module, got {}",
            file_path.display()
        );
        match definition_info {
            DefinitionInfo::Class(class_info) => assert_eq!(class_info.name, "ExportedClass"),
            other => panic!("expected a class definition, got {other:?}"),
        }
    }

    #[test]
    fn test_relative_reexport_with_nested_search_roots() {
        let (_temp, workspace, site_packages) =
            overlapping_roots_fixture("from .implementation import ExportedClass\n");

        let (definition_info, file_path, symbol_name) = resolve_in_overlapping_roots(
            &workspace,
            &site_packages,
            "example.nested.ExportedClass",
        );

        assert_eq!(symbol_name, "ExportedClass");
        assert_exported_class(&definition_info, &file_path, "implementation.py");
    }

    #[test]
    fn test_relative_star_reexport_with_nested_search_roots() {
        let (_temp, workspace, site_packages) =
            overlapping_roots_fixture("from .implementation import *\n");

        let (definition_info, file_path, symbol_name) = resolve_in_overlapping_roots(
            &workspace,
            &site_packages,
            "example.nested.ExportedClass",
        );

        assert_eq!(symbol_name, "ExportedClass");
        assert_exported_class(&definition_info, &file_path, "implementation.py");
    }

    // ==================== lazy `TYPE_CHECKING` export fallback ====================
    //
    // Packages sometimes only expose a name through a statically declared
    // `if TYPE_CHECKING:` import backed by a module-level `__getattr__`
    // (PEP 562), so type checkers see the import but nothing imports it at
    // runtime. The tests below build such a package and resolve it directly
    // through `ImportResolver::resolve_symbol`.

    /// Build a package `example_pkg` whose `__init__.py` is `package_init`
    /// and whose `_implementation.py` defines `class_name`.
    fn lazy_export_fixture(package_init: &str, class_name: &str) -> (TempDir, PathBuf) {
        let temp = TempDir::new().expect("tempdir");
        let root = temp.path().join("root");
        let package = root.join("example_pkg");

        write_file(&package.join("__init__.py"), package_init);
        write_file(
            &package.join("_implementation.py"),
            &format!("class {class_name}:\n    pass\n"),
        );

        (temp, root)
    }

    /// Resolve `symbol_name` starting from `example_pkg/__init__.py` under `root`.
    fn resolve_lazy_export(root: &Path, symbol_name: &str) -> Option<(PathBuf, String)> {
        let db = test_db();
        let search_paths = vec![root.to_path_buf()];
        let resolver = resolver_for(&db, &search_paths);
        let init_file = system_file(&db, &root.join("example_pkg").join("__init__.py"));
        resolver
            .resolve_symbol(init_file, symbol_name)
            .map(|resolved| (disk_path(&db, resolved.file), resolved.name))
    }

    #[test]
    fn test_chain_ending_on_a_module_returns_the_requested_name() {
        // `X` -> `shim.Y` -> `import example_pkg._implementation as Y`: the
        // chain ends on a module, so the name is the one first asked for.
        let (_temp, root) = lazy_export_fixture("from .shim import Y as X\n", "Unused");
        write_file(
            &root.join("example_pkg").join("shim.py"),
            "import example_pkg._implementation as Y\n",
        );

        let (file_path, symbol_name) =
            resolve_lazy_export(&root, "X").expect("the module import should resolve");

        assert!(
            file_path.ends_with("_implementation.py"),
            "got {file_path:?}"
        );
        assert_eq!(symbol_name, "X");
    }

    #[test]
    fn an_attribute_of_an_imported_module_resolves() {
        let (_temp, root) = lazy_export_fixture("", "ExportedClass");
        let user = root.join("example_pkg").join("user.py");
        for (import, path) in [
            (
                "import example_pkg._implementation as impl",
                "impl.ExportedClass",
            ),
            (
                "import example_pkg as pkg",
                "pkg._implementation.ExportedClass",
            ),
            (
                "from example_pkg import _implementation",
                "_implementation.ExportedClass",
            ),
            (
                "from . import _implementation as impl",
                "impl.ExportedClass",
            ),
        ] {
            write_file(&user, &format!("{import}\n"));
            let db = test_db();
            let resolver = resolver_for(&db, std::slice::from_ref(&root));
            let found = resolver.resolve_attribute(system_file(&db, &user), path);
            let found = found.expect(import);
            assert_eq!(found.name, "ExportedClass");
            assert!(
                disk_path(&db, found.file).ends_with("_implementation.py"),
                "{import}"
            );
        }
    }

    #[test]
    fn test_lazy_export_via_type_checking_import_and_getattr() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             from typing import TYPE_CHECKING\n\
             \n\
             if TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 if name not in __all__:\n        \
                     raise AttributeError(name)\n    \
                 module = import_module(\"example_pkg._implementation\")\n    \
                 return getattr(module, name)\n",
            "ExportedClass",
        );

        let (file_path, symbol_name) =
            resolve_lazy_export(&root, "ExportedClass").expect("lazy export should resolve");

        assert!(file_path.ends_with("_implementation.py"));
        assert_eq!(symbol_name, "ExportedClass");
    }

    #[test]
    fn test_lazy_export_with_qualified_type_checking_guard() {
        let (_temp, root) = lazy_export_fixture(
            "import typing\n\
             from importlib import import_module\n\
             \n\
             if typing.TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 if name not in __all__:\n        \
                     raise AttributeError(name)\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        let (file_path, symbol_name) = resolve_lazy_export(&root, "ExportedClass")
            .expect("`typing.TYPE_CHECKING` guard should resolve");

        assert!(file_path.ends_with("_implementation.py"));
        assert_eq!(symbol_name, "ExportedClass");
    }

    #[test]
    fn test_lazy_export_resolves_aliased_type_checking_import() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             from typing import TYPE_CHECKING\n\
             \n\
             if TYPE_CHECKING:\n    \
                 from ._implementation import InternalName as ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 if name not in __all__:\n        \
                     raise AttributeError(name)\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), \"InternalName\")\n",
            "InternalName",
        );

        let (file_path, symbol_name) = resolve_lazy_export(&root, "ExportedClass")
            .expect("aliased import should resolve by its public alias");

        assert!(file_path.ends_with("_implementation.py"));
        assert_eq!(symbol_name, "InternalName");
    }

    /// Without a module-level `__getattr__`, the `TYPE_CHECKING` import is
    /// exactly what it looks like: type-only. Nothing serves the name at
    /// runtime, so it must stay unresolved rather than false-negative.
    #[test]
    fn test_type_checking_import_without_getattr_remains_unresolved() {
        let (_temp, root) = lazy_export_fixture(
            "from typing import TYPE_CHECKING\n\
             \n\
             if TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n",
            "ExportedClass",
        );

        assert_eq!(resolve_lazy_export(&root, "ExportedClass"), None);
    }

    /// The fallback only looks at the direct body of a module-level `if`
    /// whose test is `TYPE_CHECKING`. An import nested inside a function or
    /// class must not be mistaken for a package export even when `__all__` and
    /// `__getattr__` line up.
    #[test]
    fn test_type_checking_fallback_ignores_non_module_level_imports() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             \n\
             def _lazy():\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             class _Wrapper:\n    \
                 from typing import TYPE_CHECKING\n    \
                 if TYPE_CHECKING:\n        \
                     from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 if name not in __all__:\n        \
                     raise AttributeError(name)\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        assert_eq!(resolve_lazy_export(&root, "ExportedClass"), None);
    }

    /// `__all__` is the guard that proves the module means to re-export the
    /// name. With a module-level `__getattr__` and a `TYPE_CHECKING` import
    /// present but the name absent from `__all__`, the fallback must decline.
    #[test]
    fn test_type_checking_fallback_requires_name_in_dunder_all() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             from typing import TYPE_CHECKING\n\
             \n\
             if TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"SomethingElse\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 if name not in __all__:\n        \
                     raise AttributeError(name)\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        assert_eq!(resolve_lazy_export(&root, "ExportedClass"), None);
    }

    /// A dynamically built `__all__` cannot be read statically, so the
    /// membership guard cannot be satisfied and the fallback must decline.
    #[test]
    fn test_type_checking_fallback_requires_static_dunder_all() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             from typing import TYPE_CHECKING\n\
             \n\
             if TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"Exported\" + \"Class\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        assert_eq!(resolve_lazy_export(&root, "ExportedClass"), None);
    }

    /// The attribute form of the guard must name the `typing` module. An
    /// unrelated object that happens to carry a `TYPE_CHECKING` attribute is
    /// a runtime flag, not a typing guard.
    #[test]
    fn test_type_checking_fallback_ignores_non_typing_attribute_guard() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             import settings\n\
             \n\
             if settings.TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        assert_eq!(resolve_lazy_export(&root, "ExportedClass"), None);
    }

    /// `import typing as t` is still a typing guard, so the aliased attribute
    /// form must resolve.
    #[test]
    fn test_lazy_export_with_aliased_typing_module_guard() {
        let (_temp, root) = lazy_export_fixture(
            "import typing as t\n\
             from importlib import import_module\n\
             \n\
             if t.TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        let (file_path, symbol_name) = resolve_lazy_export(&root, "ExportedClass")
            .expect("an aliased `typing` guard should resolve");

        assert!(file_path.ends_with("_implementation.py"));
        assert_eq!(symbol_name, "ExportedClass");
    }

    #[test]
    fn test_lazy_export_with_aliased_type_checking_guard() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             from typing import TYPE_CHECKING as TC\n\
             \n\
             if TC:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        let (file_path, symbol_name) = resolve_lazy_export(&root, "ExportedClass")
            .expect("an aliased `TYPE_CHECKING` guard should resolve");

        assert!(file_path.ends_with("_implementation.py"));
        assert_eq!(symbol_name, "ExportedClass");
    }

    /// The type of the `TYPE_CHECKING` import describes the runtime value.
    #[test]
    fn test_type_checking_import_with_a_runtime_fallback_resolves() {
        let guarded = |runtime: &str| {
            format!(
                "if TYPE_CHECKING:\n    from ._implementation import ExportedClass\n\
                 else:\n    {runtime}\n"
            )
        };
        for body in [
            guarded("class ExportedClass: ..."),
            guarded("def ExportedClass(): ..."),
            guarded("ExportedClass = object"),
            guarded("from ._missing import ExportedClass"),
            guarded("import sys\n    sys.modules[__name__] = make_lazy_module()"),
            "if not TYPE_CHECKING:\n    class ExportedClass: ...\n\
             else:\n    from ._implementation import ExportedClass\n"
                .to_string(),
            "if TYPE_CHECKING:\n    from ._implementation import ExportedClass\n\
             if not TYPE_CHECKING:\n    class ExportedClass: ...\n"
                .to_string(),
            "import sys\n\nif TYPE_CHECKING:\n    try:\n        import torch\n    \
             except ImportError:\n        pass\n    \
             else:\n        from ._implementation import ExportedClass\n\
             else:\n    sys.modules[__name__] = make_lazy_module()\n"
                .to_string(),
        ] {
            let init = format!("from typing import TYPE_CHECKING\n\n{body}");
            let (_temp, root) = lazy_export_fixture(&init, "ExportedClass");
            let (file_path, _) = resolve_lazy_export(&root, "ExportedClass")
                .unwrap_or_else(|| panic!("should resolve with {body}"));
            assert!(file_path.ends_with("_implementation.py"), "with {body}");
        }
    }

    #[test]
    fn test_type_checking_import_without_a_runtime_binding_remains_unresolved() {
        for runtime in [
            "Other = object",
            "ExportedClass: type",
            "def helper():\n        ExportedClass = object",
            "names = [ExportedClass for ExportedClass in ()]",
            "print(ExportedClass)",
        ] {
            let init = format!(
                "from typing import TYPE_CHECKING\n\n\
                 if TYPE_CHECKING:\n    from ._implementation import ExportedClass\n\
                 else:\n    {runtime}\n"
            );
            let (_temp, root) = lazy_export_fixture(&init, "ExportedClass");
            assert_eq!(
                resolve_lazy_export(&root, "ExportedClass"),
                None,
                "{runtime}"
            );
        }
    }

    #[test]
    fn test_type_checking_import_in_a_nested_scope_remains_unresolved() {
        for scope in ["def helper():", "class Helper:"] {
            let init = format!(
                "from typing import TYPE_CHECKING\n\n\
                 if TYPE_CHECKING:\n    {scope}\n        \
                 from ._implementation import ExportedClass\n\
                 else:\n    ExportedClass = object\n"
            );
            let (_temp, root) = lazy_export_fixture(&init, "ExportedClass");
            assert_eq!(resolve_lazy_export(&root, "ExportedClass"), None, "{scope}");
        }
    }

    /// An import that cannot be followed gives way to a later one.
    #[test]
    fn test_unfollowable_import_falls_through_to_the_next_one() {
        let (_temp, root) = lazy_export_fixture(
            "try:\n    from ._speedups import ExportedClass\n\
             except ImportError:\n    from ._implementation import ExportedClass\n",
            "ExportedClass",
        );
        let (file_path, _) = resolve_lazy_export(&root, "ExportedClass")
            .expect("the fallback import should resolve");
        assert!(file_path.ends_with("_implementation.py"));
    }

    /// Only a module-level `def` or `class` defines a name in the file. A
    /// method or nested class of the same name must not hide the import that
    /// binds it at module level.
    #[test]
    fn test_nested_definition_does_not_hide_a_module_level_import() {
        for nested in [
            "class Holder:\n    def ExportedClass(self): ...\n",
            "class Holder:\n    class ExportedClass: ...\n",
            "def helper():\n    def ExportedClass(): ...\n",
        ] {
            let (_temp, root) = lazy_export_fixture(
                &format!("from ._implementation import ExportedClass\n\n{nested}"),
                "ExportedClass",
            );
            let (file_path, symbol_name) = resolve_lazy_export(&root, "ExportedClass")
                .unwrap_or_else(|| panic!("the import should resolve with {nested:?}"));
            assert!(
                file_path.ends_with("_implementation.py"),
                "with {nested:?}, got {file_path:?}"
            );
            assert_eq!(symbol_name, "ExportedClass");
        }
    }

    /// An import under an aliased `TYPE_CHECKING` guard is type-only, so it is
    /// not followed without `__getattr__` and `__all__`.
    #[test]
    fn test_aliased_type_checking_import_is_not_a_runtime_import() {
        let (_temp, root) = lazy_export_fixture(
            "from typing import TYPE_CHECKING as TC\n\
             if TC:\n    from ._implementation import ExportedClass\n",
            "ExportedClass",
        );
        assert!(resolve_lazy_export(&root, "ExportedClass").is_none());
    }

    /// Write `pkg/__init__.py` as `init`, with `win.py` and `posix.py` each
    /// defining `join`, and return which of the two `pkg.join` resolves to.
    fn platform_reexport(init: &str) -> String {
        let temp = TempDir::new().expect("tempdir");
        let pkg = temp.path().join("pkg");
        write_file(&pkg.join("__init__.py"), init);
        write_file(&pkg.join("win.py"), "def join(a, b):\n    pass\n");
        write_file(&pkg.join("posix.py"), "def join(a, b):\n    pass\n");

        let db = test_db();
        let def = extract_definition_info(&db, "pkg.join", &[temp.path().to_path_buf()])
            .expect("pkg.join should resolve");
        let path = disk_path(&db, def.file);
        path.file_stem().unwrap().to_string_lossy().into_owned()
    }

    fn host_module() -> &'static str {
        if cfg!(windows) { "win" } else { "posix" }
    }

    /// `os/path.pyi` picks `ntpath` or `posixpath` by `sys.platform`; the
    /// branch Hydra would take on this machine is the one followed.
    #[test]
    fn test_star_import_follows_the_host_platform_branch() {
        let init = "import sys\n\
                    if sys.platform == \"win32\":\n    from .win import *\n\
                    else:\n    from .posix import *\n";
        assert_eq!(platform_reexport(init), host_module());
    }

    #[test]
    fn test_star_import_platform_branch_negated_and_startswith() {
        let negated = "import sys\n\
                       if sys.platform != \"win32\":\n    from .posix import *\n\
                       else:\n    from .win import *\n";
        assert_eq!(platform_reexport(negated), host_module());

        let startswith = "import sys\n\
                          if sys.platform.startswith(\"win\"):\n    from .win import *\n\
                          else:\n    from .posix import *\n";
        assert_eq!(platform_reexport(startswith), host_module());
    }

    /// A condition ty cannot decide could hold, so its body is still searched.
    #[test]
    fn test_star_import_under_an_undecided_condition_is_followed() {
        let init = "if FLAG:\n    from .posix import *\n";
        assert_eq!(platform_reexport(init), "posix");
    }

    /// The default Python version is the latest, so a branch for older
    /// versions is skipped.
    #[test]
    fn test_star_import_follows_the_python_version_branch() {
        let init = "import sys\n\
                    if sys.version_info < (3, 10):\n    from .win import *\n\
                    else:\n    from .posix import *\n";
        assert_eq!(platform_reexport(init), "posix");
    }

    /// A `TYPE_CHECKING` import that cannot be followed must not short-circuit
    /// the remaining resolution paths. Here the name is a genuine re-export
    /// that the star import serves, so the fallback has to fall through
    /// instead of returning `None`.
    #[test]
    fn test_unfollowable_type_checking_import_falls_through_to_star_import() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             from typing import TYPE_CHECKING\n\
             from ._implementation import *\n\
             \n\
             if TYPE_CHECKING:\n    \
                 from ._missing import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        let (file_path, symbol_name) = resolve_lazy_export(&root, "ExportedClass")
            .expect("an unfollowable `TYPE_CHECKING` import should fall through");

        assert!(file_path.ends_with("_implementation.py"));
        assert_eq!(symbol_name, "ExportedClass");
    }

    /// `typing` may be bound by a version-conditional import. The guard is
    /// still a typing guard, so the alias scan must look past the top-level
    /// statement list.
    #[test]
    fn test_lazy_export_with_version_conditional_typing_import() {
        let (_temp, root) = lazy_export_fixture(
            "import sys\n\
             from importlib import import_module\n\
             \n\
             if sys.version_info >= (3, 11):\n    \
                 import typing\n\
             else:\n    \
                 import typing_extensions as typing\n\
             \n\
             if typing.TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        let (file_path, symbol_name) = resolve_lazy_export(&root, "ExportedClass")
            .expect("a conditionally imported `typing` should still guard the export");

        assert!(file_path.ends_with("_implementation.py"));
        assert_eq!(symbol_name, "ExportedClass");
    }

    /// `typing_extensions` re-exports `TYPE_CHECKING`, so it licenses a guard
    /// on its own. The module is bound under its own name, so the accepted
    /// module name and the accepted base name cannot stand in for each other.
    #[test]
    fn test_lazy_export_with_typing_extensions_only_guard() {
        let (_temp, root) = lazy_export_fixture(
            "import typing_extensions\n\
             from importlib import import_module\n\
             \n\
             if typing_extensions.TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        let (file_path, symbol_name) = resolve_lazy_export(&root, "ExportedClass")
            .expect("`typing_extensions` alone should license the guard");

        assert!(file_path.ends_with("_implementation.py"));
        assert_eq!(symbol_name, "ExportedClass");
    }

    /// A `typing` name bound inside a function is local to it and cannot be
    /// the base of a module-level guard, so it must not license one.
    #[test]
    fn test_type_checking_fallback_ignores_function_local_typing_import() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             \n\
             def _uses_typing():\n    \
                 import typing as settings\n\
             \n\
             if settings.TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 return getattr(import_module(\"example_pkg._implementation\"), name)\n",
            "ExportedClass",
        );

        assert_eq!(resolve_lazy_export(&root, "ExportedClass"), None);
    }

    /// End-to-end: the same lazy-export pattern resolves through
    /// `extract_definition_info`, the entry point diagnostics,
    /// hover, and go-to-definition all share.
    #[test]
    fn test_extract_definition_info_resolves_lazy_export() {
        let (_temp, root) = lazy_export_fixture(
            "from importlib import import_module\n\
             from typing import TYPE_CHECKING\n\
             \n\
             if TYPE_CHECKING:\n    \
                 from ._implementation import ExportedClass\n\
             \n\
             __all__ = [\"ExportedClass\"]\n\
             \n\
             \n\
             def __getattr__(name):\n    \
                 if name not in __all__:\n        \
                     raise AttributeError(name)\n    \
                 module = import_module(\"example_pkg._implementation\")\n    \
                 return getattr(module, name)\n",
            "ExportedClass",
        );

        let db = test_db();
        let search_paths = vec![root.clone()];

        let ResolvedDefinition {
            definition_info,
            file,
            symbol_name,
            ..
        } = extract_definition_info(&db, "example_pkg.ExportedClass", &search_paths)
            .expect("the lazy export should resolve end-to-end");
        let file_path = disk_path(&db, file);

        assert_eq!(symbol_name, "ExportedClass");
        assert_exported_class(&definition_info, &file_path, "_implementation.py");
    }

    // ==================== PEP 810 `lazy` imports ====================
    //
    // `lazy import x` and `lazy from x import y` bind the same names as their
    // eager forms and only defer loading, so re-exports through them resolve
    // like ordinary imports. They are unrelated to the `__getattr__` lazy
    // exports above.

    /// Whether `example_pkg/__init__.py` under `root` parses to at least one
    /// import with `is_lazy` set, so the tests below can't pass by accident
    /// if the parser stops recognising the syntax.
    fn package_init_has_lazy_import(root: &Path) -> bool {
        let db = test_db();
        let init_file = system_file(&db, &root.join("example_pkg").join("__init__.py"));
        let parsed = parsed_file(&db, init_file, resolver_environment_for_roots(&db, &[]));
        parsed.suite().iter().any(|stmt| match stmt {
            Stmt::Import(import) => import.is_lazy,
            Stmt::ImportFrom(import_from) => import_from.is_lazy,
            _ => false,
        })
    }

    #[test]
    fn test_lazy_from_import_reexport_resolves() {
        let (_temp, root) = lazy_export_fixture(
            "lazy from ._implementation import ExportedClass\n",
            "ExportedClass",
        );
        assert!(package_init_has_lazy_import(&root));

        let (file_path, symbol_name) =
            resolve_lazy_export(&root, "ExportedClass").expect("lazy re-export should resolve");

        assert!(
            file_path.ends_with("_implementation.py"),
            "got {file_path:?}"
        );
        assert_eq!(symbol_name, "ExportedClass");
    }

    #[test]
    fn test_aliased_lazy_from_import_reexport_resolves() {
        let (_temp, root) = lazy_export_fixture(
            "lazy from ._implementation import _Hidden as ExportedClass\n",
            "_Hidden",
        );
        assert!(package_init_has_lazy_import(&root));

        let (file_path, symbol_name) =
            resolve_lazy_export(&root, "ExportedClass").expect("aliased lazy re-export");

        assert!(
            file_path.ends_with("_implementation.py"),
            "got {file_path:?}"
        );
        assert_eq!(symbol_name, "_Hidden");
    }

    #[test]
    fn test_lazy_module_import_resolves_to_the_module() {
        let (_temp, root) = lazy_export_fixture(
            "lazy import example_pkg._implementation as impl\n",
            "Unused",
        );
        assert!(package_init_has_lazy_import(&root));

        let (file_path, symbol_name) =
            resolve_lazy_export(&root, "impl").expect("lazy module import should resolve");

        assert!(
            file_path.ends_with("_implementation.py"),
            "got {file_path:?}"
        );
        assert_eq!(symbol_name, "impl");
    }

    /// End-to-end through `extract_definition_info`, with the lazy import
    /// in the middle of a two-hop chain.
    #[test]
    fn test_extract_definition_info_follows_lazy_reexport_chain() {
        let (_temp, root) =
            lazy_export_fixture("lazy from .shim import ExportedClass\n", "ExportedClass");
        write_file(
            &root.join("example_pkg").join("shim.py"),
            "lazy from ._implementation import ExportedClass\n",
        );
        assert!(package_init_has_lazy_import(&root));

        let db = test_db();
        let search_paths = vec![root.clone()];

        let ResolvedDefinition {
            definition_info,
            file,
            symbol_name,
            ..
        } = extract_definition_info(&db, "example_pkg.ExportedClass", &search_paths)
            .expect("the lazy re-export chain should resolve end-to-end");
        let file_path = disk_path(&db, file);

        assert_eq!(symbol_name, "ExportedClass");
        assert_exported_class(&definition_info, &file_path, "_implementation.py");
    }

    /// A file that only the workspace root contains still has to resolve
    /// against it once the nested site-packages root is preferred elsewhere.
    #[test]
    fn test_relative_reexport_under_workspace_root_only() {
        let (_temp, workspace, site_packages) =
            overlapping_roots_fixture("from .implementation import ExportedClass\n");

        let first_party = workspace.join("firstparty");
        write_file(
            &first_party.join("__init__.py"),
            "from .implementation import ExportedClass\n",
        );
        write_file(
            &first_party.join("implementation.py"),
            "class ExportedClass:\n    pass\n",
        );

        let (definition_info, file_path, symbol_name) =
            resolve_in_overlapping_roots(&workspace, &site_packages, "firstparty.ExportedClass");

        assert_eq!(symbol_name, "ExportedClass");
        assert!(
            file_path.starts_with(&first_party),
            "expected the workspace copy, got {}",
            file_path.display()
        );
        assert_exported_class(&definition_info, &file_path, "implementation.py");
    }

    /// A relative import names a sibling of the importing file, so it must not
    /// be answered by a same-named module sitting under an earlier search root.
    #[test]
    fn test_relative_import_prefers_sibling_over_shadowing_root() {
        let temp = TempDir::new().expect("tempdir");
        let repo = temp.path().join("repo");
        let package = repo.join("src").join("pkg");

        write_file(
            &package.join("__init__.py"),
            "from .implementation import ExportedClass\n",
        );
        write_file(
            &package.join("implementation.py"),
            "class ExportedClass:\n    pass\n",
        );

        // A decoy `pkg.implementation` directly under the repo root: reachable
        // first if the relative import round-trips through a module name. It is
        // a namespace package so that `pkg` itself still resolves to src/pkg.
        write_file(
            &repo.join("pkg").join("implementation.py"),
            "class ExportedClass:\n    pass\n",
        );

        let db = test_db();
        let search_paths = vec![repo.clone(), repo.join("src")];

        let ResolvedDefinition {
            definition_info,
            file,
            symbol_name,
            ..
        } = extract_definition_info(&db, "pkg.ExportedClass", &search_paths)
            .expect("ExportedClass should resolve through the sibling module");
        let file_path = disk_path(&db, file);

        assert_eq!(symbol_name, "ExportedClass");
        assert!(
            file_path.starts_with(&package),
            "expected the sibling module under src/pkg, got {}",
            file_path.display()
        );
        assert_exported_class(&definition_info, &file_path, "implementation.py");
    }

    /// The mirror of the test above: when the named sibling does not exist, the
    /// import must fail rather than fall through to the shadowing root.
    #[test]
    fn test_relative_import_does_not_fall_back_to_shadowing_root() {
        let temp = TempDir::new().expect("tempdir");
        let repo = temp.path().join("repo");

        write_file(
            &repo.join("src").join("pkg").join("__init__.py"),
            "from .missing import ExportedClass\n",
        );
        // `pkg.missing` exists under the earlier root, but it is not a sibling
        // of the importing file, so it must not answer `.missing`.
        write_file(
            &repo.join("pkg").join("missing.py"),
            "class ExportedClass:\n    pass\n",
        );

        let db = test_db();
        let search_paths = vec![repo.clone(), repo.join("src")];

        let result = extract_definition_info(&db, "pkg.ExportedClass", &search_paths);

        assert!(
            result.is_err(),
            "expected no resolution, got {:?}",
            result.map(|def| disk_path(&db, def.file))
        );
    }

    /// A relative import is resolved from the importing file's own directory,
    /// so a same-named module under an earlier search root never answers it —
    /// whether or not the sibling itself exists.
    #[test]
    fn test_resolve_relative_module_file_walks_from_the_importing_file() {
        let temp = TempDir::new().expect("tempdir");
        let repo = temp.path().join("repo");
        let package = repo.join("src").join("pkg");

        write_file(&package.join("__init__.py"), "");
        write_file(&package.join("implementation.py"), "");
        write_file(&repo.join("pkg").join("implementation.py"), "");
        write_file(&repo.join("pkg").join("missing.py"), "");

        let db = test_db();
        let search_paths = vec![repo.clone(), repo.join("src")];
        let resolver = resolver_for(&db, &search_paths);
        let importer = package.join("__init__.py");

        assert_eq!(
            resolve_relative(&resolver, &importer, "implementation", 1),
            Some(package.join("implementation.py")),
        );
        assert_eq!(resolve_relative(&resolver, &importer, "missing", 1), None,);
    }

    /// `from ..module import X` climbs one package per extra dot, and an empty
    /// module name (`from . import x`) names the package directory itself.
    #[test]
    fn test_resolve_relative_module_file_handles_levels_and_empty_module() {
        let temp = TempDir::new().expect("tempdir");
        let repo = temp.path().join("repo");
        let package = repo.join("pkg");
        let sub_package = package.join("sub");

        write_file(&package.join("__init__.py"), "");
        write_file(&package.join("implementation.py"), "");
        write_file(&sub_package.join("__init__.py"), "");

        let db = test_db();
        let search_paths = vec![repo.clone()];
        let resolver = resolver_for(&db, &search_paths);
        let importer = sub_package.join("__init__.py");

        assert_eq!(
            resolve_relative(&resolver, &importer, "implementation", 2),
            Some(package.join("implementation.py")),
        );
        assert_eq!(
            resolve_relative(&resolver, &importer, "", 1),
            Some(sub_package.join("__init__.py")),
        );
        assert_eq!(
            resolve_relative(&resolver, &importer, "", 2),
            Some(package.join("__init__.py")),
        );
    }

    /// A relative import with more dots than there are packages walks out of
    /// the project; it must not match whatever happens to sit out there.
    #[test]
    fn test_relative_import_does_not_escape_the_search_roots() {
        let temp = TempDir::new().expect("tempdir");
        let repo = temp.path().join("repo");

        write_file(&repo.join("pkg").join("__init__.py"), "");
        // A sibling of the repo, outside every search root.
        write_file(
            &temp.path().join("outside.py"),
            "class ExportedClass:\n    pass\n",
        );
        // A module inside the root: it must not answer the escaping import
        // either, since the import is invalid rather than absolute.
        write_file(&repo.join("inside.py"), "class ExportedClass:\n    pass\n");

        let db = test_db();
        let search_paths = vec![repo.clone()];
        let resolver = resolver_for(&db, &search_paths);
        let importer = repo.join("pkg").join("__init__.py");

        // `from ...outside import ExportedClass` reaches above the root.
        assert_eq!(resolve_relative(&resolver, &importer, "outside", 3), None,);
        assert_eq!(resolve_relative(&resolver, &importer, "inside", 3), None,);
    }

    /// `join_module_parts` is tested directly because at the resolver level a
    /// rejected part usually names a file that does not exist anyway, so the
    /// assertion would hold with or without the guard.
    #[test]
    fn test_join_module_parts_rejects_parts_that_are_not_plain_names() {
        let base = SystemPath::new("/root");

        assert_eq!(
            join_module_parts(base, "a.b"),
            Some(base.join("a").join("b"))
        );
        // Landing back on `base` only means something for a relative import
        // (`from . import x` passes ""). `resolved_module_file` rejects these
        // rather than resolving a malformed `_target_` to a search root.
        assert_eq!(join_module_parts(base, ""), Some(base.to_path_buf()));
        // Empty parts are skipped, so a bare `..` contributes nothing.
        assert_eq!(join_module_parts(base, ".."), Some(base.to_path_buf()));

        // An absolute part would replace `base` outright.
        assert_eq!(join_module_parts(base, "/etc/passwd"), None);
        // A part carrying its own separators would descend past one segment.
        assert_eq!(join_module_parts(base, "pkg/sub"), None);
        // `../outside` splits to a leading `/outside`, which is absolute.
        assert_eq!(join_module_parts(base, "../outside"), None);
        assert_eq!(join_module_parts(base, "a./b"), None);
    }

    /// `resolve_module_file` delegates to `resolved_module_file`, whose escape
    /// guard is covered in `modules`. This only checks the delegation is
    /// wired up, plus the same guard on the relative path, which resolves
    /// without going through that query.
    #[test]
    fn test_resolve_module_path_delegates_to_the_cached_query() {
        use crate::database::tests::TestDb;
        use ruff_db::system::DbWithWritableSystem;

        let mut db = TestDb::new();
        db.write_file("/root/pkg/__init__.py", "")
            .expect("write pkg init");
        db.write_file("/root/pkg/inside.py", "")
            .expect("write inside");
        db.write_file("/outside.py", "").expect("write outside");

        let search_paths = vec![PathBuf::from("/root")];
        let resolver = resolver_for(&db, &search_paths);

        // Positive control: a guard that rejected everything would fail here.
        assert_eq!(
            resolver
                .resolve_module_file("pkg.inside")
                .map(|file| disk_path(&db, file)),
            Some(PathBuf::from("/root/pkg/inside.py")),
        );

        // `/outside.py` exists, so both of these fail without the guard.
        assert_eq!(
            resolver.resolve_module_file("/outside"),
            None,
            "an absolute name must not replace the search root",
        );
        assert_eq!(
            resolve_relative(&resolver, Path::new("/root/pkg/__init__.py"), "/outside", 1),
            None,
        );
    }

    #[test]
    fn test_relative_imports_inside_vendored_stubs_resolve() {
        let db = test_db();
        let resolver = resolver_for(&db, &[]);
        for (module, symbol, expected) in [
            ("json", "JSONDecoder", "stdlib/json/decoder.pyi"),
            ("asyncio", "Queue", "stdlib/asyncio/queues.pyi"),
        ] {
            let init = resolver.resolve_module_file(module).expect("vendored stub");
            let resolved = resolver
                .resolve_symbol(init, symbol)
                .unwrap_or_else(|| panic!("{module}.{symbol} should resolve"));
            // ty joins vendored path components with the OS separator, so
            // compare paths, not strings.
            assert_eq!(
                resolved.file.path(&db).as_vendored_path(),
                Some(ruff_db::vendored::VendoredPath::new(expected))
            );
            assert_eq!(resolved.name, symbol);
        }
    }
}
