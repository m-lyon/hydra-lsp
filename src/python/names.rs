//! Where Python code writes the names that a config uses.

use std::collections::HashSet;

use ruff_db::files::File;
use ruff_python_ast::statement_visitor::{StatementVisitor, walk_body, walk_stmt};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_module_resolver::ResolverEnvironment;
use ty_python_semantic::types::TypeDefinition;
use ty_python_semantic::{HasType, ProgramEnvironment, SemanticModel};

use super::dataclass::is_dataclass;
use super::definition::{TargetString, resolved_definition};
use super::environment::{PythonConfig, resolver_environment};
use super::extract::expr_to_string;
use super::import_resolver::{ImportResolver, from_module};
use super::location::ClassRef;
use super::model::{DefinitionInfo, ResolvedDefinition, SourcePosition};
use super::modules::{module_exists, resolve_module_by_name};
use super::mro::parent_keys;
use super::reachable::FileDefinitions;
use super::stub_mapping::text_offset;

/// A name at a place in a Python file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Symbol {
    pub(crate) file: File,
    pub(crate) range: TextRange,
}

/// What a dotted path names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Named {
    Module,
    /// The statements that give the last part of the path its value.
    Symbols(Vec<Symbol>),
    Unknown,
}

/// The parameters of a call that have a name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Parameters {
    pub(crate) symbols: Vec<Symbol>,
    /// Whether the call takes the argument with its `**kwargs`. The symbols are then those of the
    /// base classes.
    pub(crate) is_variadic: bool,
}

/// The parameters that a search finds.
#[derive(Debug, Clone, Copy)]
enum Wanted<'a> {
    /// Those that a keyword argument of this name gives.
    Keyword(&'a str),
    /// Those that are written with this name, also `*args` and `**kwargs`.
    Written(&'a str),
}

pub(crate) struct NameFinder<'db> {
    db: &'db dyn ty_python_semantic::Db,
    config: PythonConfig,
    environment: ResolverEnvironment<'db>,
}

impl<'db> NameFinder<'db> {
    pub(crate) fn new(db: &'db dyn ty_python_semantic::Db, config: PythonConfig) -> Self {
        Self {
            db,
            config,
            environment: resolver_environment(db, config),
        }
    }

    fn definitions(&self, file: File) -> FileDefinitions<'db> {
        FileDefinitions::new(self.db, file, self.environment)
    }

    /// What `path`, the start of a `_target_`, names.
    pub(crate) fn named(&self, path: &str) -> Named {
        let Some((owner, name)) = path.rsplit_once('.') else {
            return match module_exists(self.db, path, self.environment) {
                true => Named::Module,
                false => Named::Unknown,
            };
        };
        if let Some(file) = resolve_module_by_name(self.db, owner, self.environment) {
            let symbols = self.module_symbols(file, name);
            if !symbols.is_empty() {
                return Named::Symbols(symbols);
            }
        }
        if module_exists(self.db, path, self.environment) {
            return Named::Module;
        }
        let mut symbols = Vec::new();
        if let Some(class) = self.class(owner) {
            symbols = self.member(&class, name, &mut HashSet::new());
        }
        if symbols.is_empty()
            && let Some((file, own_name)) = self.resolved(path)
            && own_name == name
        {
            symbols = self.module_symbols(file, name);
        }
        match symbols.is_empty() {
            true => Named::Unknown,
            false => Named::Symbols(symbols),
        }
    }

    /// The class that `target` names.
    fn class(&self, target: &str) -> Option<ClassRef> {
        let target = TargetString::new(self.db, target.to_string());
        let found = resolved_definition(self.db, self.config, target);
        let definition = found.get().ok()?;
        match &definition.definition_info {
            DefinitionInfo::Class(class) => Some(ClassRef {
                file: definition.file,
                name: class.name.clone(),
            }),
            _ => None,
        }
    }

    /// The file and the name of the class or the function that `target` names.
    fn resolved(&self, target: &str) -> Option<(File, String)> {
        let target = TargetString::new(self.db, target.to_string());
        let found = resolved_definition(self.db, self.config, target);
        let definition = found.get().ok()?;
        let name = match &definition.definition_info {
            DefinitionInfo::Class(class) => &class.name,
            DefinitionInfo::Function(function) => &function.name,
            DefinitionInfo::Method(_) => return None,
        };
        Some((definition.file, name.clone()))
    }

    /// The statements of the module `file` that give `name` its value.
    pub(crate) fn module_symbols(&self, file: File, name: &str) -> Vec<Symbol> {
        let definitions = self.definitions(file);
        let scope = definitions.module_scope();
        let found = definitions.name_ranges(scope, name);
        if found.is_empty() && !definitions.star_imports(name).is_empty() {
            let resolved =
                ImportResolver::new(self.db, self.environment).resolve_symbol(file, name);
            return match resolved {
                Some(found) if found.file != file && found.name == name => {
                    self.module_symbols(found.file, name)
                }
                _ => Vec::new(),
            };
        }
        let symbol = |range| Symbol { file, range };
        let own = found
            .into_iter()
            .filter(|range| !self.imports_submodule(file, *range));
        own.map(symbol).collect()
    }

    /// Whether `range` is a name in `from . import models`, in the package `file`.
    fn imports_submodule(&self, file: File, range: TextRange) -> bool {
        let definitions = self.definitions(file);
        let mut finder = ImportFinder { range, found: None };
        finder.visit_body(definitions.parsed().suite());
        finder.found.is_some_and(|(import, alias)| {
            let resolver = ImportResolver::new(self.db, self.environment);
            alias
                .asname
                .as_ref()
                .is_none_or(|it| it.id == alias.name.id)
                && resolver.module_file(file, &from_module(import), import.level) == Some(file)
        })
    }

    /// The statements that give `name` its value in the module of `import`, a statement of `file`.
    pub(crate) fn imported(
        &self,
        file: File,
        import: &ast::StmtImportFrom,
        name: &str,
    ) -> Vec<Symbol> {
        let resolver = ImportResolver::new(self.db, self.environment);
        let module = resolver.module_file(file, &from_module(import), import.level);
        module.map_or_else(Vec::new, |module| self.module_symbols(module, name))
    }

    /// The member `name` of `class`, in the class or in the first base class that has it.
    fn member(&self, class: &ClassRef, name: &str, seen: &mut HashSet<ClassRef>) -> Vec<Symbol> {
        if !seen.insert(class.clone()) {
            return Vec::new();
        }
        let own = self.own_member(class, name);
        if !own.is_empty() {
            return own;
        }
        let bases = self.bases(class);
        let mut found = bases.iter().map(|base| self.member(base, name, seen));
        found.find(|found| !found.is_empty()).unwrap_or_default()
    }

    fn own_member(&self, class: &ClassRef, name: &str) -> Vec<Symbol> {
        let definitions = self.definitions(class.file);
        let statements = definitions.class_statements(&class.name).into_iter();
        let ranges =
            statements.flat_map(|it| definitions.name_ranges(definitions.class_scope(it), name));
        let symbol = |range| Symbol {
            file: class.file,
            range,
        };
        ranges.map(symbol).collect()
    }

    fn bases(&self, class: &ClassRef) -> Vec<ClassRef> {
        let definitions = self.definitions(class.file);
        let statements = definitions.class_statements(&class.name).into_iter();
        let bases: Vec<&Expr> = statements.flat_map(|it| it.bases()).collect();
        let written: Vec<String> = bases.iter().map(|it| expr_to_string(it)).collect();
        let found = |(base, written): (&Expr, &String)| {
            let mut own = parent_keys(
                self.db,
                class.file,
                std::slice::from_ref(written),
                self.environment,
            );
            match own.next()? {
                Some(base) => Some(ClassRef {
                    file: base.key.file(self.db),
                    name: base.key.class(self.db).clone(),
                }),
                None => self.class_of(class.file, base),
            }
        };
        let bases = bases.into_iter().zip(&written);
        bases.filter_map(found).collect()
    }

    /// The class that `expr`, an expression of `file`, names.
    pub(crate) fn class_of(&self, file: File, expr: &Expr) -> Option<ClassRef> {
        let model = SemanticModel::new(self.db, self.db.program_file(file));
        let environment = ProgramEnvironment::from_program(model.program());
        let ty = expr.inferred_type(&model)?;
        let definition = match ty.definition(self.db, &environment)? {
            TypeDefinition::StaticClass(definition) if ty.is_class_literal() => definition,
            _ => return None,
        };
        Some(ClassRef {
            file: definition.file(self.db),
            name: definition.name(self.db)?.to_string(),
        })
    }

    /// `class` and every class that it inherits from.
    pub(crate) fn ancestors(&self, class: &ClassRef) -> Vec<ClassRef> {
        let mut found = vec![class.clone()];
        let mut next = 0;
        while next < found.len() {
            for base in self.bases(&found[next].clone()) {
                if !found.contains(&base) {
                    found.push(base);
                }
            }
            next += 1;
        }
        found
    }

    /// The field `name` in `class` and in its base classes.
    pub(crate) fn fields(&self, class: &ClassRef, name: &str) -> Vec<Symbol> {
        let mut found = Vec::new();
        for class in self.ancestors(class) {
            let definitions = self.definitions(class.file);
            let statements = definitions.class_statements(&class.name).into_iter();
            let body = statements.flat_map(|it| &it.body);
            let fields = body.filter_map(Stmt::as_ann_assign_stmt);
            found.extend(fields.filter_map(|field| match &*field.target {
                Expr::Name(own) if own.id.as_str() == name => Some(Symbol {
                    file: class.file,
                    range: own.range(),
                }),
                _ => None,
            }));
        }
        found
    }

    /// The parameters `name` of the call of `target`.
    pub(crate) fn parameters(&self, target: &str, name: &str) -> Parameters {
        let key = TargetString::new(self.db, target.to_string());
        let found = resolved_definition(self.db, self.config, key);
        let Ok(definition) = found.get() else {
            return Parameters::default();
        };
        let info = &definition.definition_info;
        self.parameters_in(
            definition.file,
            info,
            info.range().start,
            Wanted::Keyword(name),
        )
    }

    /// Where the code that `definition` runs writes its parameter `name`. This is in the stub if
    /// the runtime implementation does not have it.
    pub(crate) fn written_parameters(
        &self,
        definition: &ResolvedDefinition,
        name: &str,
    ) -> Vec<Symbol> {
        let info = &definition.definition_info;
        let parameters = |file, start| {
            self.parameters_in(file, info, start, Wanted::Written(name))
                .symbols
        };
        // The implementation is after its overloads.
        let in_source = definition.source.as_ref().and_then(|source| {
            let mut ranges = source.ranges.iter().rev();
            ranges.find_map(|range| parameters(source.file, range.start).pop())
        });
        match in_source {
            Some(symbol) => vec![symbol],
            None => parameters(definition.file, info.range().start),
        }
    }

    /// The parameters of the class `info`, or of the function `info` at `start`, in `file`.
    fn parameters_in(
        &self,
        file: File,
        info: &DefinitionInfo,
        start: SourcePosition,
        wanted: Wanted<'_>,
    ) -> Parameters {
        match info {
            DefinitionInfo::Class(class) => {
                let class = ClassRef {
                    file,
                    name: class.name.clone(),
                };
                let constructor =
                    |method| self.constructor(&class, method, wanted, &mut HashSet::new());
                constructor("__init__")
                    .or_else(|| constructor("__new__"))
                    .unwrap_or_default()
            }
            DefinitionInfo::Function(_) | DefinitionInfo::Method(_) => {
                let definitions = self.definitions(file);
                let mut finder = FunctionFinder {
                    start: text_offset(self.db, file, start),
                    found: Vec::new(),
                };
                finder.visit_body(definitions.parsed().suite());
                parameters_of(file, &finder.found, wanted)
            }
        }
    }

    /// The parameters of the constructor `method` of `class`. `None` if it has none.
    fn constructor(
        &self,
        class: &ClassRef,
        method: &str,
        wanted: Wanted<'_>,
        seen: &mut HashSet<ClassRef>,
    ) -> Option<Parameters> {
        if !seen.insert(class.clone()) {
            return None;
        }
        let definitions = self.definitions(class.file);
        let statements = definitions.class_statements(&class.name).into_iter();
        let functions: Vec<_> = statements
            .flat_map(|it| definitions.functions(definitions.class_scope(it), method))
            .collect();
        let inherited = |seen: &mut HashSet<ClassRef>| {
            let bases = self.bases(class);
            bases
                .iter()
                .find_map(|base| self.constructor(base, method, wanted, seen))
        };
        if !functions.is_empty() {
            let mut found = parameters_of(class.file, &functions, wanted);
            if found.symbols.is_empty() && found.is_variadic {
                found.symbols = inherited(seen).unwrap_or_default().symbols;
            }
            return Some(found);
        }
        if method == "__init__" && is_dataclass(self.db, class, self.environment) {
            let (Wanted::Keyword(name) | Wanted::Written(name)) = wanted;
            return Some(Parameters {
                symbols: self.fields(class, name),
                is_variadic: false,
            });
        }
        inherited(seen)
    }
}

fn parameters_of(
    file: File,
    functions: &[&ast::StmtFunctionDef],
    wanted: Wanted<'_>,
) -> Parameters {
    let symbol = |parameter: &ast::Parameter| Symbol {
        file,
        range: parameter.name.range(),
    };
    let name = match wanted {
        Wanted::Keyword(name) => name,
        Wanted::Written(name) => {
            let written = functions.iter().flat_map(|it| it.parameters.iter());
            let written = written.map(|parameter| parameter.as_parameter());
            let written = written.filter(|parameter| parameter.name.as_str() == name);
            return Parameters {
                symbols: written.map(symbol).collect(),
                is_variadic: false,
            };
        }
    };
    let mut found = Parameters::default();
    for function in functions {
        let parameters = &function.parameters;
        found.is_variadic |= parameters.kwarg.is_some();
        // A call cannot name a parameter before `/`.
        let named = parameters.args.iter().chain(&parameters.kwonlyargs);
        let named = named.filter(|parameter| parameter.name().as_str() == name);
        found
            .symbols
            .extend(named.map(|parameter| symbol(&parameter.parameter)));
    }
    found.is_variadic &= found.symbols.is_empty();
    found
}

/// Finds the `from` import that has `range` in one of its names.
struct ImportFinder<'a> {
    range: TextRange,
    found: Option<(&'a ast::StmtImportFrom, &'a ast::Alias)>,
}

impl<'a> StatementVisitor<'a> for ImportFinder<'a> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        if let Stmt::ImportFrom(import) = statement {
            let mut names = import.names.iter();
            let found = names.find(|alias| alias.range().contains_range(self.range));
            self.found = self.found.or(found.map(|alias| (import, alias)));
        }
        walk_stmt(self, statement);
    }
}

/// Finds the function at `start`, with the other functions of its name in the same block.
struct FunctionFinder<'a> {
    start: TextSize,
    found: Vec<&'a ast::StmtFunctionDef>,
}

impl<'a> StatementVisitor<'a> for FunctionFinder<'a> {
    fn visit_body(&mut self, body: &'a [Stmt]) {
        let functions = || body.iter().filter_map(Stmt::as_function_def_stmt);
        let found = functions().find(|function| function.start() == self.start);
        if let Some(found) = found {
            self.found = functions()
                .filter(|function| function.name.id == found.name.id)
                .collect();
        } else {
            walk_body(self, body);
        }
    }

    fn visit_stmt(&mut self, statement: &'a Stmt) {
        if self.found.is_empty() {
            walk_stmt(self, statement);
        }
    }
}
