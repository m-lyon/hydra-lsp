//! The names a Python module binds to the API of `hydra`, and its string constants.

use std::collections::HashMap;

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};

use crate::compose::VersionBase;

const HYDRA_MODULE: &str = "hydra";
const CONFIG_STORE: &str = "hydra.core.config_store.ConfigStore";
const VERSION_BASE: &str = "version_base";
pub(super) const OVERRIDES: &str = "overrides";

/// A string literal or `None`, written in place or through a constant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Literal<'a> {
    None,
    Text(&'a str),
}

impl<'a> Literal<'a> {
    fn of(expr: &'a Expr) -> Option<Self> {
        match expr {
            Expr::NoneLiteral(_) => Some(Self::None),
            Expr::StringLiteral(literal) => Some(Self::Text(literal.value.to_str())),
            _ => None,
        }
    }

    pub(super) fn text(self) -> Option<&'a str> {
        match self {
            Self::None => None,
            Self::Text(text) => Some(text),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Binding {
    Parameter,
    Import,
    Other,
}

/// What an import binds to a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Imported<'a> {
    Module(&'a str),
    /// A name in a module, from an absolute import.
    Member(&'a str, &'a str),
}

#[derive(Default)]
pub(super) struct PythonNames<'a> {
    imports: Vec<(&'a str, Imported<'a>)>,
    /// The names bound to `ConfigStore.instance()`, once for each time.
    stores: Vec<&'a str>,
    constants: HashMap<&'a str, Literal<'a>>,
    /// The module-level names that hold a list or a tuple, with its items.
    sequences: HashMap<&'a str, &'a [Expr]>,
    /// Every binding of each name, in any scope.
    bindings: HashMap<&'a str, Vec<Binding>>,
    /// How many times the file reads each name.
    reads: HashMap<&'a str, usize>,
    /// The names that a module-level assignment binds.
    top_level: Vec<&'a str>,
    /// The names given as the `overrides` of a call, with the callee.
    override_arguments: Vec<(&'a Expr, &'a str)>,
}

impl<'a> PythonNames<'a> {
    pub(super) fn of(suite: &'a [Stmt]) -> Self {
        let mut names = Self::default();
        names.visit_body(suite);
        for statement in suite {
            let (target, value) = match statement {
                Stmt::Assign(assign) => match assign.targets.as_slice() {
                    [target] => (target, &*assign.value),
                    _ => continue,
                },
                Stmt::AnnAssign(assign) => match &assign.value {
                    Some(value) => (&*assign.target, &**value),
                    None => continue,
                },
                _ => continue,
            };
            if let Expr::Name(name) = target {
                names.top_level.push(name.id.as_str());
            }
            // A name with a second binding, also in a function, can have another value.
            if let Expr::Name(name) = target
                && names
                    .bindings
                    .get(name.id.as_str())
                    .is_some_and(|bindings| bindings.len() == 1)
            {
                if let Some(literal) = Literal::of(value) {
                    names.constants.insert(name.id.as_str(), literal);
                } else if let Some(items) = sequence_items(value) {
                    names.sequences.insert(name.id.as_str(), items);
                }
            }
        }
        names
    }

    /// The attribute of `hydra` that `callee` names, such as `compose`.
    pub(super) fn hydra_attribute(&self, callee: &'a Expr) -> Option<&'a str> {
        match callee {
            Expr::Name(name) => self.imported(name).find_map(|imported| match imported {
                Imported::Member(HYDRA_MODULE, attribute) => Some(attribute),
                _ => None,
            }),
            Expr::Attribute(attribute) => match &*attribute.value {
                Expr::Name(name) => self
                    .imported(name)
                    .any(|imported| imported == Imported::Module(HYDRA_MODULE))
                    .then_some(attribute.attr.as_str()),
                _ => None,
            },
            _ => None,
        }
    }

    fn imported(&self, name: &'a ast::ExprName) -> impl Iterator<Item = Imported<'a>> + '_ {
        self.imports
            .iter()
            .filter(|(bound, _)| *bound == name.id.as_str())
            .map(|(_, imported)| *imported)
    }

    /// The absolute name of what `expr` names, such as `hydra.core.config_store.ConfigStore`.
    fn qualified(&self, expr: &'a Expr) -> Option<String> {
        match expr {
            Expr::Name(name) => self.imported(name).next().map(|imported| match imported {
                Imported::Module(module) => module.to_string(),
                Imported::Member(module, member) => format!("{module}.{member}"),
            }),
            Expr::Attribute(attribute) => Some(format!(
                "{}.{}",
                self.qualified(&attribute.value)?,
                attribute.attr
            )),
            _ => None,
        }
    }

    fn is_config_store(&self, class: &'a Expr) -> bool {
        self.qualified(class).as_deref() == Some(CONFIG_STORE)
    }

    /// Whether `expr` is `ConfigStore.instance()` or `ConfigStore()`, which are the same object.
    fn is_store_instance(&self, expr: &'a Expr) -> bool {
        let Expr::Call(call) = expr else {
            return false;
        };
        self.is_config_store(&call.func)
            || matches!(
                &*call.func,
                Expr::Attribute(callee)
                    if callee.attr.as_str() == "instance" && self.is_config_store(&callee.value)
            )
    }

    /// Whether `callee` is the `store` method of the `ConfigStore`, also through a name such as
    /// `cs`.
    pub(super) fn is_store_call(&self, callee: &'a Expr) -> bool {
        let Expr::Attribute(callee) = callee else {
            return false;
        };
        callee.attr.as_str() == "store"
            && match &*callee.value {
                Expr::Name(name) => {
                    let name = name.id.as_str();
                    let instances = self.stores.iter().filter(|store| **store == name).count();
                    instances > 0 && self.bindings.get(name).map(Vec::len) == Some(instances)
                }
                instance => self.is_store_instance(instance),
            }
    }

    /// The value of `expr`: a literal, or a name that the module binds once, to a literal.
    pub(super) fn literal(&self, expr: &'a Expr) -> Option<Literal<'a>> {
        match expr {
            Expr::Name(name) => self.constants.get(name.id.as_str()).copied(),
            _ => Literal::of(expr),
        }
    }

    /// The `version_base` argument of `call`. A value that is not a literal gives
    /// [`VersionBase::Unknown`].
    pub(super) fn version_base(&self, call: &'a ast::ExprCall, position: usize) -> VersionBase {
        match argument(call, VERSION_BASE, position) {
            None => VersionBase::from_argument(None),
            Some(value) => self.literal(value).map_or(VersionBase::Unknown, |literal| {
                VersionBase::from_argument(Some(literal.text()))
            }),
        }
    }

    /// The strings of `value`, a list or a tuple of strings, or a name that the module binds
    /// once to one. `Err` says why it cannot be read.
    pub(super) fn strings(&self, value: &'a Expr) -> Result<Vec<&'a str>, String> {
        let items = match value {
            Expr::Name(name) => self.sequence(name.id.as_str())?,
            _ => sequence_items(value).ok_or("they are not a list of plain strings")?,
        };
        items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                self.literal(item).and_then(Literal::text).ok_or_else(|| {
                    let reason = match item {
                        Expr::Name(name) => self.unknown_name(name.id.as_str()),
                        _ => None,
                    };
                    reason.unwrap_or_else(|| format!("item {} is not a plain string", index + 1))
                })
            })
            .collect()
    }

    fn sequence(&self, name: &str) -> Result<&'a [Expr], String> {
        let Some(items) = self.sequences.get(name) else {
            return Err(self
                .unknown_name(name)
                .unwrap_or_else(|| format!("`{name}` is not a list of plain strings")));
        };
        let as_overrides = self
            .override_arguments
            .iter()
            .filter(|(callee, argument)| {
                *argument == name && self.hydra_attribute(callee) == Some("compose")
            })
            .count();
        // Any other use, such as `name.append(...)`, can change the list.
        if self.reads.get(name) != Some(&as_overrides) {
            return Err(format!(
                "the file also uses `{name}` in another place, which can change it"
            ));
        }
        Ok(items)
    }

    /// Why the value of `name` is not known. `None` when the module binds it once, at the
    /// top level.
    fn unknown_name(&self, name: &str) -> Option<String> {
        let bindings = self.bindings.get(name).map_or(&[][..], Vec::as_slice);
        let reason = match bindings {
            [] => "is not assigned in the file",
            [Binding::Import] => "is imported",
            bindings if bindings.contains(&Binding::Parameter) => "is a function argument",
            [_] if self.top_level.contains(&name) => return None,
            [_] => "is not assigned at the top level of the file",
            _ => "is assigned more than once",
        };
        Some(format!("`{name}` {reason}"))
    }

    fn bind(&mut self, name: &'a str, binding: Binding) {
        self.bindings.entry(name).or_default().push(binding);
    }
}

fn sequence_items(value: &Expr) -> Option<&[Expr]> {
    match value {
        Expr::List(list) => Some(&list.elts),
        Expr::Tuple(tuple) => Some(&tuple.elts),
        _ => None,
    }
}

pub(super) fn argument<'a>(
    call: &'a ast::ExprCall,
    name: &str,
    position: usize,
) -> Option<&'a Expr> {
    call.arguments
        .find_keyword(name)
        .map(|keyword| &keyword.value)
        .or_else(|| call.arguments.find_positional(position))
}

/// Whether `*args` or `**kwargs` can set any argument of `call`.
pub(super) fn has_unpacking(call: &ast::ExprCall) -> bool {
    call.arguments
        .keywords
        .iter()
        .any(|keyword| keyword.arg.is_none())
        || call.arguments.args.iter().any(Expr::is_starred_expr)
}

impl<'a> Visitor<'a> for PythonNames<'a> {
    fn visit_stmt(&mut self, statement: &'a Stmt) {
        match statement {
            Stmt::Import(import) => {
                for alias in &import.names {
                    let name = alias.name.as_str();
                    let top_level = name.split('.').next().unwrap_or(name);
                    let bound = alias
                        .asname
                        .as_ref()
                        .map_or(top_level, |name| name.as_str());
                    let imported = if alias.asname.is_some() {
                        name
                    } else {
                        top_level
                    };
                    self.bind(bound, Binding::Import);
                    self.imports.push((bound, Imported::Module(imported)));
                }
            }
            Stmt::ImportFrom(import) => {
                let module = import.module.as_ref().filter(|_| import.level == 0);
                for alias in &import.names {
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
                    self.bind(bound, Binding::Import);
                    if let Some(module) = module {
                        let member = Imported::Member(module.as_str(), alias.name.as_str());
                        self.imports.push((bound, member));
                    }
                }
            }
            Stmt::Assign(assign) => {
                if let [Expr::Name(name)] = assign.targets.as_slice()
                    && self.is_store_instance(&assign.value)
                {
                    self.stores.push(name.id.as_str());
                }
            }
            Stmt::AnnAssign(assign) => {
                if let Expr::Name(name) = &*assign.target
                    && let Some(value) = &assign.value
                    && self.is_store_instance(value)
                {
                    self.stores.push(name.id.as_str());
                }
            }
            Stmt::FunctionDef(function) => self.bind(function.name.as_str(), Binding::Other),
            Stmt::ClassDef(class) => self.bind(class.name.as_str(), Binding::Other),
            _ => {}
        }
        visitor::walk_stmt(self, statement);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Name(name) if name.ctx.is_load() => {
                *self.reads.entry(name.id.as_str()).or_default() += 1;
            }
            Expr::Name(name) => self.bind(name.id.as_str(), Binding::Other),
            Expr::Call(call) => {
                if let Some(Expr::Name(name)) = argument(call, OVERRIDES, 1) {
                    self.override_arguments
                        .push((&*call.func, name.id.as_str()));
                }
            }
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }

    fn visit_parameter(&mut self, parameter: &'a ast::Parameter) {
        self.bind(parameter.name.as_str(), Binding::Parameter);
        if let Some(annotation) = &parameter.annotation
            && self.is_config_store(annotation)
        {
            self.stores.push(parameter.name.as_str());
        }
        visitor::walk_parameter(self, parameter);
    }

    fn visit_except_handler(&mut self, handler: &'a ast::ExceptHandler) {
        let ast::ExceptHandler::ExceptHandler(inner) = handler;
        if let Some(name) = &inner.name {
            self.bind(name.as_str(), Binding::Other);
        }
        visitor::walk_except_handler(self, handler);
    }

    fn visit_pattern(&mut self, pattern: &'a ast::Pattern) {
        let name = match pattern {
            ast::Pattern::MatchAs(pattern) => pattern.name.as_ref(),
            ast::Pattern::MatchStar(pattern) => pattern.name.as_ref(),
            ast::Pattern::MatchMapping(pattern) => pattern.rest.as_ref(),
            _ => None,
        };
        if let Some(name) = name {
            self.bind(name.as_str(), Binding::Other);
        }
        visitor::walk_pattern(self, pattern);
    }
}
