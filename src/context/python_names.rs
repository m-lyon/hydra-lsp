//! The names a Python module binds to the API of `hydra`, and its string constants.

use std::collections::HashMap;

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};

use crate::compose::VersionBase;

const HYDRA_MODULE: &str = "hydra";
const VERSION_BASE: &str = "version_base";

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

#[derive(Default)]
pub(super) struct PythonNames<'a> {
    /// The names bound to the `hydra` module.
    modules: Vec<&'a str>,
    /// The names bound to an attribute of `hydra`, with the attribute.
    attributes: Vec<(&'a str, &'a str)>,
    constants: HashMap<&'a str, Literal<'a>>,
    /// How many times the file binds each name, in any scope.
    bindings: HashMap<&'a str, usize>,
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
            // A name with a second binding, also in a function, can have another value.
            if let Expr::Name(name) = target
                && names.bindings.get(name.id.as_str()) == Some(&1)
                && let Some(literal) = Literal::of(value)
            {
                names.constants.insert(name.id.as_str(), literal);
            }
        }
        names
    }

    /// The attribute of `hydra` that `callee` names, such as `compose`.
    pub(super) fn hydra_attribute(&self, callee: &'a Expr) -> Option<&'a str> {
        match callee {
            Expr::Name(name) => self
                .attributes
                .iter()
                .find(|(bound, _)| *bound == name.id.as_str())
                .map(|(_, attribute)| *attribute),
            Expr::Attribute(attribute) => match &*attribute.value {
                Expr::Name(name) if self.modules.contains(&name.id.as_str()) => {
                    Some(attribute.attr.as_str())
                }
                _ => None,
            },
            _ => None,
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

    fn bind(&mut self, name: &'a str) {
        *self.bindings.entry(name).or_default() += 1;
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
                    self.bind(bound);
                    if imported == HYDRA_MODULE {
                        self.modules.push(bound);
                    }
                }
            }
            Stmt::ImportFrom(import) => {
                let from_hydra = import.level == 0
                    && import.module.as_ref().map(ast::Identifier::as_str) == Some(HYDRA_MODULE);
                for alias in &import.names {
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
                    self.bind(bound);
                    if from_hydra {
                        self.attributes.push((bound, alias.name.as_str()));
                    }
                }
            }
            Stmt::FunctionDef(function) => self.bind(function.name.as_str()),
            Stmt::ClassDef(class) => self.bind(class.name.as_str()),
            _ => {}
        }
        visitor::walk_stmt(self, statement);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Name(name) = expr
            && !name.ctx.is_load()
        {
            self.bind(name.id.as_str());
        }
        visitor::walk_expr(self, expr);
    }

    fn visit_parameter(&mut self, parameter: &'a ast::Parameter) {
        self.bind(parameter.name.as_str());
        visitor::walk_parameter(self, parameter);
    }

    fn visit_except_handler(&mut self, handler: &'a ast::ExceptHandler) {
        let ast::ExceptHandler::ExceptHandler(inner) = handler;
        if let Some(name) = &inner.name {
            self.bind(name.as_str());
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
            self.bind(name.as_str());
        }
        visitor::walk_pattern(self, pattern);
    }
}
