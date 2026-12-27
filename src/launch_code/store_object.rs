//! Which expressions are the `ConfigStore` object, also through the names of other files.

use std::collections::BTreeMap;
use std::sync::Arc;

use ruff_db::files::{File, system_path_to_file};
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast as ast;
use ruff_python_ast::visitor::Visitor;
use ruff_python_ast::{Expr, Stmt, visitor};
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::python_names::module_binding;
use super::scope::Scope;
use crate::python::environment::PythonConfig;
use crate::python::modules::{ImportedModule, imported_module};
use crate::python::reachable::parsed_file_for_config;

const STORE_MODULE: &str = "hydra.core.config_store";
const STORE_CLASS: &str = "ConfigStore";

/// How many names and files one search follows.
const MAX_STEPS: usize = 256;

/// The parts of an expression that can give the store.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Object {
    None,
    Name(String),
    Attribute(Box<Object>, String),
    Call(Box<Object>),
    /// A module, or a member of it.
    Import {
        level: u32,
        module: String,
        member: Option<String>,
    },
    /// A name with a type annotation.
    Annotated {
        annotation: Box<Object>,
        value: Option<Box<Object>>,
    },
    /// The class of the file with this [`scope_key`], or an instance of it.
    Class(String),
}

impl Object {
    fn of(expr: &Expr) -> Option<Self> {
        Some(match expr {
            Expr::NoneLiteral(_) => Self::None,
            Expr::Name(name) => Self::Name(name.id.to_string()),
            Expr::Attribute(attribute) => Self::Attribute(
                Box::new(Self::of(&attribute.value)?),
                attribute.attr.to_string(),
            ),
            Expr::Call(call) => Self::Call(Box::new(Self::of(&call.func)?)),
            Expr::Named(named) => Self::of(&named.value)?,
            _ => return None,
        })
    }

    /// The class that a type annotation names, also as `Optional[Class]` or `Class | None`.
    fn of_annotation(annotation: &Expr) -> Option<Self> {
        match annotation {
            Expr::StringLiteral(text) => {
                let mut names = text.value.to_str().split('.').map(str::to_string);
                let first = Self::Name(names.next()?);
                Some(names.fold(first, |value, name| Self::Attribute(Box::new(value), name)))
            }
            Expr::Subscript(subscript) => {
                let name = match &*subscript.value {
                    Expr::Name(name) => name.id.as_str(),
                    Expr::Attribute(attribute) => attribute.attr.as_str(),
                    _ => return None,
                };
                matches!(name, "Optional" | "Final" | "ClassVar")
                    .then(|| Self::of_annotation(&subscript.slice))?
            }
            Expr::BinOp(union) if union.right.is_none_literal_expr() => {
                Self::of_annotation(&union.left)
            }
            Expr::BinOp(union) if union.left.is_none_literal_expr() => {
                Self::of_annotation(&union.right)
            }
            _ => Self::of(annotation),
        }
    }

    fn annotated(annotation: &Expr, value: Option<&Expr>) -> Option<Self> {
        let value = value.and_then(Self::of);
        match Self::of_annotation(annotation) {
            Some(annotation) => Some(Self::Annotated {
                annotation: Box::new(annotation),
                value: value.map(Box::new),
            }),
            None => value,
        }
    }
}

/// A statement that gives a value to a name or an attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Binding {
    /// `None` for a value that is not read.
    object: Option<Object>,
    /// The [`scope_key`] of the statement.
    scope: String,
    range: TextRange,
    /// The innermost block around the statement that does not always run.
    block: Option<TextRange>,
    loops: Vec<TextRange>,
}

type Bindings = BTreeMap<String, BTreeMap<String, Vec<Binding>>>;

/// The names of a file.
#[derive(Debug, Default, PartialEq, Eq)]
struct Names {
    /// The bindings of each name, by the [`scope_key`] of the scope that has the name.
    names: Bindings,
    /// The values that the methods of each class give to the attributes of `self`.
    attributes: Bindings,
    /// The bases of each class, with the start of the class.
    bases: BTreeMap<String, Vec<(TextSize, Object)>>,
    /// The modules of `from module import *`, with the end of the import.
    stars: Vec<(TextSize, u32, String)>,
}

/// The path of a scope, such as `Class.method()`. Empty for the module.
fn scope_key(scopes: &[Scope]) -> String {
    let names: Vec<String> = scopes
        .iter()
        .map(|scope| match scope.is_function {
            true => format!("{}()", scope.name),
            false => scope.name.to_string(),
        })
        .collect();
    names.join(".")
}

fn scope_around(scope: &str) -> &str {
    scope.rsplit_once('.').map_or("", |(around, _)| around)
}

/// The scopes where Python looks for a name that `scope` uses. A function does not see the names
/// of the class around it.
fn visible_scopes(scope: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(scope), |scope| {
        (!scope.is_empty()).then(|| scope_around(scope))
    })
    .filter(move |around| *around == scope || around.is_empty() || around.ends_with("()"))
}

/// The bindings that can give the value of a name at `position`. `is_later` is whether the code
/// there runs after the scope of the name.
fn reaching(bindings: &[Binding], position: TextSize, is_later: bool) -> Vec<&Binding> {
    let mut found = Vec::new();
    let mut last = None;
    for binding in bindings.iter().rev() {
        if !is_later && binding.range.end() > position {
            continue;
        }
        found.push(binding);
        if binding
            .block
            .is_none_or(|block| block.contains_inclusive(position))
        {
            last = Some(binding);
            break;
        }
    }
    if !is_later {
        // An earlier pass of a loop also gives a value.
        found.extend(bindings.iter().filter(|binding| {
            binding.range.end() > position
                && binding.loops.iter().any(|around| {
                    around.contains_inclusive(position)
                        && last.is_none_or(|last| !around.contains_range(last.range))
                })
        }));
    }
    found
}

#[salsa::tracked(returns(clone))]
fn file_names(db: &dyn ty_python_semantic::Db, python: PythonConfig, file: File) -> Arc<Names> {
    let parsed = parsed_file_for_config(db, python, file);
    let mut finder = NameFinder::default();
    finder.visit_body(parsed.suite());
    Arc::new(finder.names)
}

#[derive(Default)]
struct NameFinder<'a> {
    names: Names,
    scopes: Vec<Scope<'a>>,
    /// The `global` names of each function in `scopes`.
    globals: Vec<&'a str>,
    /// The name that a method gives to its object, with the class.
    receiver: Option<(&'a str, String)>,
    /// The statement that is read.
    range: TextRange,
    block: Option<TextRange>,
    loops: Vec<TextRange>,
    /// The value of the assignment that is read.
    value: Option<Object>,
}

impl<'a> NameFinder<'a> {
    fn binding(&self, object: Option<Object>) -> Binding {
        Binding {
            object,
            scope: scope_key(&self.scopes),
            range: self.range,
            block: self.block,
            loops: self.loops.clone(),
        }
    }

    fn bind(&mut self, name: &str, object: Option<Object>) {
        let mut binding = self.binding(object);
        let mut scope = binding.scope.clone();
        if self.globals.contains(&name) {
            scope.clear();
            // The function runs at an unknown time.
            binding.block = binding.block.or(Some(self.range));
        }
        let names = self.names.names.entry(scope).or_default();
        names.entry(name.to_string()).or_default().push(binding);
    }

    fn assign(&mut self, target: &'a Expr, value: Option<Object>) {
        if target.is_name_expr() || target.is_attribute_expr() {
            self.value = value;
        }
        self.visit_expr(target);
        self.value = None;
    }

    fn block(&mut self, body: &'a [Stmt]) {
        let (Some(first), Some(last)) = (body.first(), body.last()) else {
            return;
        };
        let range = TextRange::new(first.start(), last.end());
        let around = self.block.replace(range);
        self.visit_body(body);
        self.block = around;
    }

    fn class(&mut self, class: &'a ast::StmtClassDef, statement: &'a Stmt) {
        let scope = Scope {
            name: &class.name,
            is_function: false,
        };
        let key = scope_key(&[&self.scopes[..], &[scope]].concat());
        self.bind(&class.name, Some(Object::Class(key.clone())));
        let bases = class.bases().iter().filter_map(Object::of);
        let bases = bases.map(|base| (class.start(), base));
        self.names.bases.entry(key).or_default().extend(bases);
        self.scopes.push(scope);
        visitor::walk_stmt(self, statement);
        self.scopes.pop();
    }

    fn function(&mut self, function: &'a ast::StmtFunctionDef, statement: &'a Stmt) {
        self.bind(&function.name, None);
        let is_static = function.decorator_list.iter().any(
            |decorator| matches!(&decorator.expression, Expr::Name(name) if name.id.as_str() == "staticmethod"),
        );
        let first = function.parameters.iter_non_variadic_params().next();
        let receiver = match (self.scopes.last(), first) {
            (Some(class), Some(first)) if !class.is_function && !is_static => {
                Some((first.name().as_str(), scope_key(&self.scopes)))
            }
            _ => None,
        };
        self.scopes.push(Scope {
            name: &function.name,
            is_function: true,
        });
        // The parameters have their values at the start of the function.
        self.range = TextRange::empty(function.start());
        let around = (
            std::mem::take(&mut self.globals),
            std::mem::replace(&mut self.receiver, receiver),
            self.block.take(),
            std::mem::take(&mut self.loops),
        );
        visitor::walk_stmt(self, statement);
        (self.globals, self.receiver, self.block, self.loops) = around;
        self.scopes.pop();
    }
}

impl<'a> Visitor<'a> for NameFinder<'a> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        let around = std::mem::replace(&mut self.range, statement.range());
        match statement {
            Stmt::Import(import) => {
                for alias in &import.names {
                    let (bound, module) = module_binding(alias);
                    let module = Object::Import {
                        level: 0,
                        module: module.to_string(),
                        member: None,
                    };
                    self.bind(bound, Some(module));
                }
            }
            Stmt::ImportFrom(import) => {
                let module = import.module.as_ref().map_or("", |module| module.as_str());
                for alias in &import.names {
                    if alias.name.as_str() == "*" {
                        let star = (import.end(), import.level, module.to_string());
                        self.names.stars.push(star);
                        continue;
                    }
                    let member = Object::Import {
                        level: import.level,
                        module: module.to_string(),
                        member: Some(alias.name.to_string()),
                    };
                    self.bind(alias.asname.as_ref().unwrap_or(&alias.name), Some(member));
                }
            }
            Stmt::Assign(assign) => {
                self.visit_expr(&assign.value);
                for target in &assign.targets {
                    self.assign(target, Object::of(&assign.value));
                }
            }
            Stmt::AnnAssign(assign) => {
                if let Some(value) = &assign.value {
                    self.visit_expr(value);
                }
                let object = Object::annotated(&assign.annotation, assign.value.as_deref());
                self.assign(&assign.target, object);
            }
            Stmt::Global(global) => {
                self.globals
                    .extend(global.names.iter().map(|name| name.as_str()));
            }
            Stmt::FunctionDef(function) => self.function(function, statement),
            Stmt::ClassDef(class) => self.class(class, statement),
            Stmt::If(branch) => {
                self.visit_expr(&branch.test);
                self.block(&branch.body);
                for clause in &branch.elif_else_clauses {
                    if let Some(test) = &clause.test {
                        self.visit_expr(test);
                    }
                    self.block(&clause.body);
                }
            }
            Stmt::Try(attempt) => {
                self.visit_body(&attempt.body);
                for ast::ExceptHandler::ExceptHandler(handler) in &attempt.handlers {
                    self.block(&handler.body);
                }
                self.visit_body(&attempt.orelse);
                self.visit_body(&attempt.finalbody);
            }
            Stmt::Match(choice) => {
                self.visit_expr(&choice.subject);
                for case in &choice.cases {
                    self.block(&case.body);
                }
            }
            Stmt::With(with) => {
                for item in &with.items {
                    self.range = item.range();
                    self.visit_with_item(item);
                }
                self.visit_body(&with.body);
            }
            Stmt::For(_) | Stmt::While(_) => {
                let block = self.block.replace(statement.range());
                self.loops.push(statement.range());
                if let Stmt::For(each) = statement {
                    self.range = each.target.range();
                }
                visitor::walk_stmt(self, statement);
                self.loops.pop();
                self.block = block;
            }
            _ => visitor::walk_stmt(self, statement),
        }
        self.range = around;
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Name(name) if name.ctx.is_store() => {
                let object = self.value.take();
                self.bind(&name.id, object);
            }
            Expr::Attribute(attribute) if attribute.ctx.is_store() => {
                let object = self.value.take();
                if let Expr::Name(name) = &*attribute.value
                    && let Some((receiver, class)) = &self.receiver
                    && name.id.as_str() == *receiver
                {
                    let class = class.clone();
                    let binding = self.binding(object);
                    let attributes = self.names.attributes.entry(class).or_default();
                    let bindings = attributes.entry(attribute.attr.to_string()).or_default();
                    bindings.push(binding);
                }
                self.visit_expr(&attribute.value);
            }
            Expr::Named(named) => {
                self.visit_expr(&named.value);
                let around = std::mem::replace(&mut self.range, named.range());
                self.assign(&named.target, Object::of(&named.value));
                self.range = around;
            }
            // Its parameters are not names of the scope around it.
            Expr::Lambda(lambda) => self.visit_expr(&lambda.body),
            _ => visitor::walk_expr(self, expr),
        }
    }

    fn visit_comprehension(&mut self, comprehension: &'a ast::Comprehension) {
        // The target is not a name of the scope around it.
        self.visit_expr(&comprehension.iter);
        for test in &comprehension.ifs {
            self.visit_expr(test);
        }
    }

    fn visit_parameters(&mut self, parameters: &'a ast::Parameters) {
        visitor::walk_parameters(self, parameters);
        for parameter in parameters.iter_non_variadic_params() {
            let object = match (parameter.annotation(), parameter.default()) {
                (Some(annotation), default) => Object::annotated(annotation, default),
                (None, default) => default.and_then(Object::of),
            };
            let name = parameter.name().as_str();
            let object = match &self.receiver {
                Some((receiver, class)) if *receiver == name => Some(Object::Class(class.clone())),
                _ => object,
            };
            let mut binding = self.binding(object);
            let scope = std::mem::take(&mut binding.scope);
            // Python reads the annotation and the default outside the function.
            binding.scope = scope_around(&scope).to_string();
            let names = self.names.names.entry(scope).or_default();
            names.entry(name.to_string()).or_default().push(binding);
        }
    }
}

/// A module, as an import names it.
#[derive(Debug, Clone)]
struct Module {
    /// The file with the import.
    importer: SystemPathBuf,
    level: u32,
    names: Vec<String>,
}

#[derive(Debug, Clone)]
enum Value {
    Module(Module),
    /// The class `ConfigStore`.
    StoreClass,
    /// The method `ConfigStore.instance`.
    StoreInstance,
    /// The only object of the class `ConfigStore`.
    Store,
    /// Another class, or an instance of it.
    Class(File, String),
}

/// The value of a name that a file or a class binds.
enum Bound {
    Value(Value),
    NotRead,
}

impl Bound {
    fn of(value: Option<Value>) -> Self {
        value.map_or(Self::NotRead, Self::Value)
    }

    fn value(self) -> Option<Value> {
        match self {
            Self::Value(value) => Some(value),
            Self::NotRead => None,
        }
    }
}

/// Where a file uses a name.
#[derive(Clone, Copy)]
struct Place<'a> {
    file: File,
    scope: &'a str,
    position: TextSize,
}

/// Whether `callee`, in `scopes` of `file`, is the `store` method of the `ConfigStore`.
pub(super) fn is_store_call(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
    scopes: &[Scope],
    callee: &Expr,
) -> bool {
    let Expr::Attribute(callee) = callee else {
        return false;
    };
    if callee.attr.as_str() != "store" {
        return false;
    }
    let mut search = Search {
        db,
        python,
        steps: MAX_STEPS,
    };
    let place = Place {
        file,
        scope: &scope_key(scopes),
        position: callee.value.end(),
    };
    Object::of(&callee.value)
        .and_then(|object| search.value(place, &object))
        .is_some_and(|value| matches!(value, Value::Store))
}

struct Search<'db> {
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    /// How many steps are left.
    steps: usize,
}

impl Search<'_> {
    /// The value of `object` at `place`.
    fn value(&mut self, place: Place, object: &Object) -> Option<Value> {
        self.steps = self.steps.checked_sub(1)?;
        match object {
            Object::None => None,
            Object::Name(name) => self.name(place, name)?.value(),
            Object::Attribute(value, name) => match self.value(place, value)? {
                Value::Module(module) => self.member(module, name),
                Value::StoreClass | Value::Store if name == "instance" => {
                    Some(Value::StoreInstance)
                }
                Value::Class(file, class) => self.attribute(file, &class, name)?.value(),
                _ => None,
            },
            Object::Call(callee) => match self.value(place, callee)? {
                Value::StoreClass | Value::StoreInstance => Some(Value::Store),
                class @ Value::Class(..) => Some(class),
                _ => None,
            },
            Object::Import {
                level,
                module,
                member,
            } => {
                let mut module = module_of(self.db, place.file, *level, module)?;
                match member {
                    // A package that imports from itself gets its submodule.
                    Some(member) if self.file_of(&module) == Some(place.file) => {
                        module.names.push(member.clone());
                        Some(Value::Module(module))
                    }
                    Some(member) => self.member(module, member),
                    None => Some(Value::Module(module)),
                }
            }
            Object::Annotated { annotation, value } => match self.value(place, annotation) {
                Some(Value::StoreClass) => Some(Value::Store),
                Some(class @ Value::Class(..)) => Some(class),
                _ => self.value(place, value.as_deref()?),
            },
            Object::Class(class) => Some(Value::Class(place.file, class.clone())),
        }
    }

    /// The value that `bindings` of `file` give, if they agree.
    fn agreed<'a>(
        &mut self,
        file: File,
        bindings: impl IntoIterator<Item = &'a Binding>,
    ) -> Option<Value> {
        let values: Vec<Option<Value>> = bindings
            .into_iter()
            // `None` has no method `store`.
            .filter(|binding| binding.object != Some(Object::None))
            .map(|binding| {
                let place = Place {
                    file,
                    scope: &binding.scope,
                    position: binding.range.start(),
                };
                self.value(place, binding.object.as_ref()?)
            })
            .collect();
        let is_store = |value: &Option<Value>| matches!(value, Some(Value::Store));
        if values.iter().any(is_store) {
            return values.iter().all(is_store).then_some(Value::Store);
        }
        values.into_iter().flatten().next()
    }

    /// The value of `name` at `place`. `None` if the file does not bind it.
    fn name(&mut self, place: Place, name: &str) -> Option<Bound> {
        let names = file_names(self.db, self.python, place.file);
        let (scope, is_later, bindings) = visible_scopes(place.scope)
            .find_map(|scope| {
                let is_later = place.scope[scope.len()..].contains("()");
                let bindings = names.names.get(scope)?.get(name)?;
                let bindings = reaching(bindings, place.position, is_later);
                (!bindings.is_empty()).then_some((scope, is_later, bindings))
            })
            .unwrap_or_else(|| ("", place.scope.contains("()"), Vec::new()));
        let last = bindings.first().map(|binding| binding.range.end());
        let star = names.stars.iter().rev().find_map(|(end, level, module)| {
            let is_reaching = (is_later || *end <= place.position)
                && scope.is_empty()
                && last.is_none_or(|last| last < *end);
            if !is_reaching {
                return None;
            }
            self.steps = self.steps.checked_sub(1)?;
            let module = module_of(self.db, place.file, *level, module)?;
            self.exported(&module, name)
        });
        star.or_else(|| last.map(|_| Bound::of(self.agreed(place.file, bindings))))
    }

    /// The value of the attribute `name` of `class`, or of its bases. `None` if no class has it.
    fn attribute(&mut self, file: File, class: &str, name: &str) -> Option<Bound> {
        self.steps = self.steps.checked_sub(1)?;
        let names = file_names(self.db, self.python, file);
        let own: Vec<&Binding> = [&names.names, &names.attributes]
            .into_iter()
            .filter_map(|bindings| bindings.get(class)?.get(name))
            .flatten()
            .collect();
        if !own.is_empty() {
            return Some(Bound::of(self.agreed(file, own)));
        }
        names.bases.get(class)?.iter().find_map(|(start, base)| {
            let place = Place {
                file,
                scope: scope_around(class),
                position: *start,
            };
            match self.value(place, base)? {
                Value::Class(file, base) => self.attribute(file, &base, name),
                _ => None,
            }
        })
    }

    /// The name `name` of `module`, else its submodule.
    fn member(&mut self, mut module: Module, name: &str) -> Option<Value> {
        if let Some(bound) = self.exported(&module, name) {
            return bound.value();
        }
        module.names.push(name.to_string());
        Some(Value::Module(module))
    }

    fn exported(&mut self, module: &Module, name: &str) -> Option<Bound> {
        if module.level == 0 && name == STORE_CLASS && module.names.join(".") == STORE_MODULE {
            return Some(Bound::Value(Value::StoreClass));
        }
        let file = self.file_of(module)?;
        let end = Place {
            file,
            scope: "",
            position: TextSize::new(u32::MAX),
        };
        self.name(end, name)
    }

    fn file_of(&self, module: &Module) -> Option<File> {
        let names: Vec<&str> = module.names.iter().map(String::as_str).collect();
        if module.level > 0 {
            let base = module.importer.ancestors().nth(module.level as usize)?;
            return module_at(self.db, base, &names);
        }
        let directory = module.importer.parent()?;
        let package = top_package(self.db, directory);
        let find = |name: &str| imported_module(self.db, self.python, name, package);
        if find(names.first()?).is_some() {
            return match find(&names.join("."))? {
                ImportedModule::Own(file) | ImportedModule::Installed(file) => Some(file),
                ImportedModule::NotRead => None,
            };
        }
        // Python also imports from the directory of a script, which can be above the importer.
        let root = self.python.workspace_root(self.db);
        directory
            .ancestors()
            .take_while(|directory| directory.starts_with(root))
            .find_map(|directory| module_at(self.db, directory, &names))
    }
}

fn module_of(
    db: &dyn ty_python_semantic::Db,
    importer: File,
    level: u32,
    module: &str,
) -> Option<Module> {
    Some(Module {
        importer: importer.path(db).as_system_path()?.to_path_buf(),
        level,
        names: module
            .split('.')
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect(),
    })
}

/// The file of the module with the dotted name `names` in the directory `base`.
pub(super) fn module_at(db: &dyn ruff_db::Db, base: &SystemPath, names: &[&str]) -> Option<File> {
    let path = names
        .iter()
        .fold(base.to_path_buf(), |path, name| path.join(name));
    system_path_to_file(db, path.join("__init__.py"))
        .or_else(|_| system_path_to_file(db, format!("{path}.py")))
        .ok()
}

/// The packages around `directory`, from the inner one.
pub(super) fn packages<'a>(
    db: &'a dyn ruff_db::Db,
    directory: &'a SystemPath,
) -> impl Iterator<Item = &'a SystemPath> {
    directory
        .ancestors()
        .take_while(|directory| system_path_to_file(db, directory.join("__init__.py")).is_ok())
}

/// The name of the outer package around `directory`.
pub(super) fn top_package<'a>(
    db: &'a dyn ruff_db::Db,
    directory: &'a SystemPath,
) -> Option<&'a str> {
    packages(db, directory).last()?.file_name()
}
