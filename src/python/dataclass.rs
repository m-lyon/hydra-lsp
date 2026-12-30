//! The `__init__` that `@dataclass` gives a class.

use std::sync::Arc;

use ruff_db::files::File;
use ruff_python_ast::statement_visitor::{StatementVisitor, walk_stmt};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ty_module_resolver::ResolverEnvironment;

use super::extract::{expr_to_string, has_unpacking};
use super::import_resolver::ImportResolver;
use super::location::ClassRef;
use super::model::{FunctionSignature, ParameterInfo, ParameterKind, SourceRange};
use super::modules::module_name;
use super::mro::{ClassKey, parent_keys};
use super::reachable::{FileDefinitions, Import};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Field {
    name: String,
    annotation: String,
    default: Option<String>,
    in_init: bool,
    keyword_only: bool,
}

/// A class: its file and its name.
type ClassId = (File, String);

/// What a class gives a dataclass that inherits from it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ClassFields {
    /// The method resolution order after the class itself.
    ancestors: Vec<ClassId>,
    /// The `__dataclass_fields__` of the class, which can be those of an ancestor.
    fields: Option<Vec<Field>>,
    /// The attributes in the body of the class. One is the default of a field that has none.
    attributes: Vec<(String, String)>,
    has_generated_init: bool,
}

impl ClassFields {
    fn remove_attribute(&mut self, name: &str) {
        self.attributes.retain(|(known, _)| known != name);
    }

    fn put_attribute(&mut self, name: &str, value: String) {
        self.remove_attribute(name);
        self.attributes.push((name.to_string(), value));
    }

    fn attribute(&self, name: &str) -> Option<&String> {
        let found = self.attributes.iter().find(|(known, _)| known == name);
        found.map(|(_, value)| value)
    }
}

fn put_field(fields: &mut Vec<Field>, field: Field) {
    match fields.iter_mut().find(|it| it.name == field.name) {
        Some(known) => *known = field,
        None => fields.push(field),
    }
}

/// The method resolution order that Python gives a class with the bases `bases`. `None` if
/// Python rejects them. Each of `orders` starts with the base itself.
fn merge_orders(mut orders: Vec<Vec<ClassId>>, bases: Vec<ClassId>) -> Option<Vec<ClassId>> {
    orders.push(bases);
    let mut merged = Vec::new();
    loop {
        orders.retain(|order| !order.is_empty());
        if orders.is_empty() {
            return Some(merged);
        }
        let next = orders
            .iter()
            .map(|order| &order[0])
            .find(|class| orders.iter().all(|order| !order[1..].contains(class)))?
            .clone();
        for order in &mut orders {
            order.retain(|class| *class != next);
        }
        merged.push(next);
    }
}

/// The `__init__` signature that `@dataclass` generates for the class of `key`.
///
/// `Ok(None)` if the class has no generated `__init__`, and `Err` if it has one that hydrust
/// cannot read, such as with a base class that does not resolve.
pub(super) fn generated_init<'db>(
    db: &'db dyn ty_python_semantic::Db,
    key: ClassKey<'db>,
    range: SourceRange,
    environment: ResolverEnvironment<'db>,
) -> Result<Option<FunctionSignature>, Unreadable> {
    let source = ClassSource::new(db, key.file(db), environment);
    if !source.is_dataclass(key.class(db)) {
        return Ok(None);
    }
    let class = class_fields(db, key, environment).ok_or(Unreadable)?;
    if !class.has_generated_init {
        return Ok(None);
    }
    let in_init = || class.fields.iter().flatten().filter(|field| field.in_init);
    let self_name = match in_init().any(|field| field.name == "self") {
        true => "__dataclass_self__",
        false => "self",
    };
    let parameter = |field: &Field, kind| ParameterInfo {
        name: field.name.clone(),
        kind,
        type_annotation: Some(field.annotation.clone()),
        default_value: field.default.clone(),
    };
    let mut parameters = vec![ParameterInfo {
        name: self_name.to_string(),
        kind: ParameterKind::PositionalOrKeyword,
        type_annotation: None,
        default_value: None,
    }];
    parameters.extend(
        in_init()
            .filter(|field| !field.keyword_only)
            .map(|field| parameter(field, ParameterKind::PositionalOrKeyword)),
    );
    parameters.extend(
        in_init()
            .filter(|field| field.keyword_only)
            .map(|field| parameter(field, ParameterKind::KeywordOnly)),
    );
    Ok(Some(FunctionSignature {
        name: "__init__".to_string(),
        parameters,
        return_type: None,
        docstring: None,
        is_overloaded: false,
        is_uncertain: false,
        overloads: Vec::new(),
        range,
    }))
}

pub(super) fn is_dataclass(
    db: &dyn ty_python_semantic::Db,
    class: &ClassRef,
    environment: ResolverEnvironment<'_>,
) -> bool {
    ClassSource::new(db, class.file, environment).is_dataclass(&class.name)
}

/// A dataclass that hydrust cannot read all the fields of.
pub(super) struct Unreadable;

/// The fields and attributes of the class of `key`. `None` if hydrust cannot read all of them.
#[salsa::tracked(returns(clone), lru = 512, cycle_result = class_fields_cycle)]
fn class_fields<'db>(
    db: &'db dyn ty_python_semantic::Db,
    key: ClassKey<'db>,
    environment: ResolverEnvironment<'db>,
) -> Option<Arc<ClassFields>> {
    let (file, name) = (key.file(db), key.class(db));
    let source = ClassSource::new(db, file, environment);
    let Some(class) = source.class(name) else {
        let found = ImportResolver::new(db, environment).resolve_symbol(file, name)?;
        if found.is_uncertain {
            return None;
        }
        let found = ClassKey::new(db, found.file, found.name);
        return (found != key)
            .then(|| class_fields(db, found, environment))
            .flatten();
    };

    let bases: Vec<String> = class.bases().iter().map(expr_to_string).collect();
    let mut base_ids = Vec::new();
    let mut orders = Vec::new();
    for base in parent_keys(db, file, &bases, environment) {
        let base = base?;
        let (base, is_uncertain) = (base.key, base.is_uncertain);
        let base_source = ClassSource::new(db, base.file(db), environment);
        if is_uncertain || base_source.definitions.is_class_uncertain(base.class(db)) {
            return None;
        }
        let id = (base.file(db), base.class(db).clone());
        let mut order = vec![id.clone()];
        order.extend(
            class_fields(db, base, environment)?
                .ancestors
                .iter()
                .cloned(),
        );
        base_ids.push(id);
        orders.push(order);
    }
    let mut result = ClassFields {
        ancestors: merge_orders(orders, base_ids)?,
        ..ClassFields::default()
    };
    let ancestors = result.ancestors.iter().map(|(file, name)| {
        let key = ClassKey::new(db, *file, name.clone());
        class_fields(db, key, environment)
    });
    let ancestors: Vec<Arc<ClassFields>> = ancestors.collect::<Option<_>>()?;
    source.read_class(class, &ancestors, &mut result)?;
    Some(Arc::new(result))
}

fn class_fields_cycle(
    _db: &dyn ty_python_semantic::Db,
    _id: salsa::Id,
    _key: ClassKey,
    _environment: ResolverEnvironment,
) -> Option<Arc<ClassFields>> {
    None
}

struct ClassSource<'db> {
    db: &'db dyn ty_python_semantic::Db,
    file: File,
    environment: ResolverEnvironment<'db>,
    definitions: FileDefinitions<'db>,
}

impl<'db> ClassSource<'db> {
    fn new(
        db: &'db dyn ty_python_semantic::Db,
        file: File,
        environment: ResolverEnvironment<'db>,
    ) -> Self {
        Self {
            db,
            file,
            environment,
            definitions: FileDefinitions::new(db, file, environment),
        }
    }

    fn class(&self, name: &str) -> Option<&ast::StmtClassDef> {
        self.definitions.class_statement(name)
    }

    fn is_dataclass(&self, name: &str) -> bool {
        self.class(name)
            .is_some_and(|class| self.decorator(class).is_some())
    }

    fn decorator<'a>(&self, class: &'a ast::StmtClassDef) -> Option<&'a Expr> {
        let decorators = class.decorator_list.iter().map(|it| &it.expression);
        decorators.into_iter().find(|decorator| {
            let function = match decorator {
                Expr::Call(call) => &call.func,
                name => *name,
            };
            self.is_in_dataclasses(function, "dataclass")
        })
    }

    /// Whether `expr` is `name` of the standard library's `dataclasses`.
    fn is_in_dataclasses(&self, expr: &Expr, name: &str) -> bool {
        match expr {
            Expr::Name(local) => ImportResolver::new(self.db, self.environment)
                .resolve_symbol(self.file, local.id.as_str())
                .is_some_and(|found| {
                    found.name == name
                        && module_name(self.db, found.file, self.environment)
                            .is_some_and(|module| module.as_str() == "dataclasses")
                }),
            Expr::Attribute(attribute) if attribute.attr.as_str() == name => {
                let Expr::Name(module) = attribute.value.as_ref() else {
                    return false;
                };
                let imports = self.definitions.runtime_imports(module.id.as_str());
                imports.iter().any(|import| {
                    matches!(import, Import::Module(alias) if alias.name.as_str() == "dataclasses")
                })
            }
            _ => false,
        }
    }

    /// Add what `class`, a class with the ancestors `ancestors`, declares to `result`.
    fn read_class(
        &self,
        class: &ast::StmtClassDef,
        ancestors: &[Arc<ClassFields>],
        result: &mut ClassFields,
    ) -> Option<()> {
        let Some(decorator) = self.decorator(class) else {
            for name in bound_names(&class.body) {
                result.put_attribute(name, "...".to_string());
            }
            for statement in &class.body {
                if let Some((name, value)) = plain_assignment(statement) {
                    result.put_attribute(name, expr_to_string(value));
                }
            }
            result.fields = ancestors.iter().find_map(|it| it.fields.clone());
            return Some(());
        };
        let mut fields = Vec::new();
        for ancestor in ancestors.iter().rev() {
            for field in ancestor.fields.iter().flatten() {
                put_field(&mut fields, field.clone());
            }
        }
        let mut keyword_only = false;
        result.has_generated_init = true;
        if let Expr::Call(call) = decorator {
            keyword_only = flag(call, "kw_only", false)?;
            result.has_generated_init = flag(call, "init", true)?;
        }
        if has_nested_field(&class.body) {
            return None;
        }

        // `@dataclass` runs after the whole body, so a later method or assignment of the same
        // name is the default of the field.
        let mut own: Vec<(&str, Option<&Expr>)> = Vec::new();
        for name in bound_names(&class.body) {
            own.push((name, None));
        }
        for statement in &class.body {
            if let Some((name, value)) = plain_assignment(statement) {
                own.retain(|(known, _)| *known != name);
                own.push((name, Some(value)));
            } else if let Some(name) = definition_name(statement) {
                own.retain(|(known, _)| *known != name);
                own.push((name, None));
            }
        }
        for (name, value) in &own {
            let value = value.map_or_else(|| "...".to_string(), expr_to_string);
            result.put_attribute(name, value);
        }

        // A second annotation of a name keeps its place and replaces its type.
        let mut annotated: Vec<(&str, &Expr)> = Vec::new();
        for statement in &class.body {
            let Stmt::AnnAssign(statement) = statement else {
                continue;
            };
            let Expr::Name(name) = &*statement.target else {
                continue;
            };
            let name = name.id.as_str();
            match annotated.iter_mut().find(|(known, _)| *known == name) {
                Some((_, annotation)) => *annotation = &statement.annotation,
                None => annotated.push((name, &statement.annotation)),
            }
        }
        for (name, annotation) in &annotated {
            let type_name = annotation_name(annotation);
            if type_name.as_deref() == Some("KW_ONLY") {
                keyword_only = true;
                continue;
            }
            // A `ClassVar` replaces a field of a base class, so it stays in the list.
            let is_class_var = type_name.as_deref() == Some("ClassVar");
            let own_value = own.iter().find(|(known, _)| known == name);
            let mut field = Field {
                name: name.to_string(),
                annotation: match annotation {
                    Expr::Subscript(init_var) if type_name.as_deref() == Some("InitVar") => {
                        expr_to_string(&init_var.slice)
                    }
                    annotation => expr_to_string(annotation),
                },
                default: result
                    .attribute(name)
                    .or_else(|| ancestors.iter().find_map(|it| it.attribute(name)))
                    .cloned(),
                in_init: !is_class_var,
                keyword_only,
            };
            if let Some((_, Some(Expr::Call(call)))) = own_value
                && self.is_in_dataclasses(&call.func, "field")
            {
                let argument = |name| {
                    let keyword = call.arguments.find_keyword(name);
                    keyword.map(|keyword| &keyword.value)
                };
                field.in_init &= flag(call, "init", true)?;
                field.keyword_only = flag(call, "kw_only", field.keyword_only)?;
                field.default = None;
                result.remove_attribute(name);
                if let Some(default) = argument("default") {
                    let default = expr_to_string(default);
                    result.put_attribute(name, default.clone());
                    field.default = Some(default);
                } else if let Some(factory) = argument("default_factory") {
                    field.default = Some(match factory {
                        Expr::Name(_) | Expr::Attribute(_) => {
                            format!("{}()", expr_to_string(factory))
                        }
                        _ => "...".to_string(),
                    });
                }
            }
            put_field(&mut fields, field);
        }
        result.fields = Some(fields);
        Some(())
    }
}

/// The value of the flag `name` of `call`. `None` if it is not a literal.
fn flag(call: &ast::ExprCall, name: &str, default: bool) -> Option<bool> {
    if has_unpacking(call) {
        return None;
    }
    match call.arguments.find_keyword(name) {
        Some(keyword) => Some(keyword.value.as_boolean_literal_expr()?.value),
        None => Some(default),
    }
}

/// `C` for `C`, `module.C` and `C[...]`, also in quotes.
fn annotation_name(annotation: &Expr) -> Option<String> {
    match annotation {
        Expr::Name(name) => Some(name.id.to_string()),
        Expr::Attribute(attribute) => Some(attribute.attr.to_string()),
        Expr::Subscript(subscript) => annotation_name(&subscript.value),
        Expr::StringLiteral(text) => {
            let name = text.value.to_str().split('[').next()?;
            Some(name.rsplit('.').next()?.trim().to_string())
        }
        _ => None,
    }
}

fn plain_assignment(statement: &Stmt) -> Option<(&str, &Expr)> {
    let (target, value) = match statement {
        Stmt::Assign(assign) => match assign.targets.as_slice() {
            [target] => (target, &*assign.value),
            _ => return None,
        },
        Stmt::AnnAssign(assign) => (&*assign.target, assign.value.as_deref()?),
        _ => return None,
    };
    Some((target.as_name_expr()?.id.as_str(), value))
}

fn definition_name(statement: &Stmt) -> Option<&str> {
    match statement {
        Stmt::FunctionDef(function) => Some(function.name.as_str()),
        Stmt::ClassDef(class) => Some(class.name.as_str()),
        _ => None,
    }
}

/// The names that statements of `body` bind, also under `if` and other compound statements.
fn bound_names(body: &[Stmt]) -> Vec<&str> {
    #[derive(Default)]
    struct Names<'a>(Vec<&'a str>);
    impl<'a> StatementVisitor<'a> for Names<'a> {
        fn visit_stmt(&mut self, statement: &'a Stmt) {
            if let Some(name) = definition_name(statement) {
                self.0.push(name);
                return;
            }
            match statement {
                Stmt::Assign(assign) => {
                    let targets = assign.targets.iter().filter_map(Expr::as_name_expr);
                    self.0.extend(targets.map(|name| name.id.as_str()));
                }
                Stmt::AnnAssign(_) => {
                    self.0
                        .extend(plain_assignment(statement).map(|(name, _)| name));
                }
                _ => walk_stmt(self, statement),
            }
        }
    }
    let mut names = Names::default();
    names.visit_body(body);
    names.0
}

/// Whether a compound statement of `body`, such as an `if`, can declare a field.
fn has_nested_field(body: &[Stmt]) -> bool {
    struct Annotations(bool);
    impl<'a> StatementVisitor<'a> for Annotations {
        fn visit_stmt(&mut self, statement: &'a Stmt) {
            match statement {
                Stmt::AnnAssign(_) => self.0 = true,
                Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {}
                _ => walk_stmt(self, statement),
            }
        }
    }
    let mut annotations = Annotations(false);
    for statement in body {
        if !statement.is_ann_assign_stmt() {
            annotations.visit_stmt(statement);
        }
    }
    annotations.0
}

#[cfg(test)]
mod tests {
    use crate::python::model::{DefaultStyle, DefinitionInfo, ParameterInfo};
    use crate::python::test_support::{expect_class, extract_definition_info, test_db, write_file};

    const HEADER: &str = "\
import dataclasses
import dataclasses as dc
from dataclasses import KW_ONLY, InitVar, dataclass, field
from dataclasses import dataclass as data
from typing import ClassVar, Generic, TypeVar
T = TypeVar('T')
";

    fn class_a(source: &str) -> DefinitionInfo {
        let tmp = tempfile::TempDir::new().unwrap();
        write_file(&tmp.path().join("m.py"), &format!("{HEADER}{source}"));
        extract_definition_info(&test_db(), "m.A", &[tmp.path().to_path_buf()])
            .unwrap()
            .definition_info
    }

    /// The parameters of the `__init__` of the class `A` of `source`, without `self`.
    fn init(source: &str) -> Option<String> {
        let info = class_a(source);
        let signature = info.call_signature()?;
        let params: Vec<&ParameterInfo> = signature.parameters.iter().skip(1).collect();
        let shown =
            crate::python::format::render_params(&params, |it| it.label(DefaultStyle::Value));
        Some(shown.join(", "))
    }

    #[test]
    fn a_dataclass_takes_its_fields() {
        for (source, expected) in [
            (
                "@dataclass\nclass A:\n    x: int\n    y: str = 'a'",
                "x: int, y: str = 'a'",
            ),
            ("@dataclass()\nclass A:\n    x: int", "x: int"),
            ("@dataclasses.dataclass\nclass A:\n    x: int", "x: int"),
            ("@dc.dataclass(frozen=True)\nclass A:\n    x: int", "x: int"),
            ("@data\nclass A:\n    x: int", "x: int"),
            ("@dataclass\nclass A(Generic[T]):\n    x: T", "x: T"),
            (
                "@dataclass\nclass A:\n    x: int = field(default=1)",
                "x: int = 1",
            ),
            (
                "@dataclass\nclass A:\n    x: list = field(default_factory=list)",
                "x: list = list()",
            ),
            (
                "@dataclass\nclass A:\n    x: list = dc.field(default_factory=lambda: [1])",
                "x: list = ...",
            ),
            (
                "@dataclass\nclass A:\n    x: int = field(repr=False)",
                "x: int",
            ),
            (
                "@dataclass\nclass A:\n    x: int = field(init=False)\n    y: int",
                "y: int",
            ),
            (
                "@dataclass\nclass A:\n    x: ClassVar[int] = 1\n    y: 'ClassVar[int]' = 1\n    z = 1",
                "",
            ),
            ("@dataclass\nclass A:\n    x: InitVar[int]", "x: int"),
            (
                "@dataclass(kw_only=True)\nclass A:\n    x: int\n    y: int = field(kw_only=False)",
                "y: int, *, x: int",
            ),
            (
                "@dataclass\nclass A:\n    x: int\n    _: KW_ONLY\n    y: int",
                "x: int, *, y: int",
            ),
            (
                "@dataclass\nclass A:\n    x: int\n    @property\n    def x(self): ...",
                "x: int = ...",
            ),
            (
                "@dataclass\nclass A:\n    x: int\n    def __init__(self, z): ...",
                "z",
            ),
        ] {
            assert_eq!(init(source).as_deref(), Some(expected), "{source}");
        }
    }

    #[test]
    fn a_dataclass_takes_the_fields_of_its_bases() {
        let bases = "\
@dataclass
class B:
    x: int
    y: int = 1
@dataclass
class C:
    y: str = 'c'
    z: list = field(default_factory=list)
class Plain:
    w: int = 5
    def __init__(self, other): ...
";
        for (class, expected) in [
            (
                "@dataclass\nclass A(B):\n    v: int = 2",
                "x: int, y: int = 1, v: int = 2",
            ),
            (
                "@dataclass\nclass A(B):\n    x: str = 'a'",
                "x: str = 'a', y: int = 1",
            ),
            ("@dataclass\nclass A(B):\n    y: str", "x: int, y: str = 1"),
            (
                "@dataclass\nclass A(C):\n    z: list",
                "y: str = 'c', z: list",
            ),
            (
                "@dataclass\nclass A(B, C): ...",
                "y: int = 1, z: list = list(), x: int",
            ),
            ("class A(B): ...", "x: int, y: int = 1"),
            (
                "@dataclass\nclass A(B):\n    x: ClassVar[int]",
                "y: int = 1",
            ),
            ("@dataclass\nclass A(Plain):\n    v: int", "v: int"),
            ("@dataclass\nclass A(Plain):\n    w: int", "w: int = 5"),
            (
                "@dataclass(init=False)\nclass A(Plain):\n    v: int",
                "other",
            ),
        ] {
            let source = format!("{bases}{class}");
            assert_eq!(init(&source).as_deref(), Some(expected), "{class}");
        }
    }

    #[test]
    fn a_dataclass_that_cannot_be_read_has_no_signature() {
        for source in [
            "@dataclass\nclass A(Unknown):\n    x: int",
            "@dataclass(**options)\nclass A:\n    x: int",
            "@dataclass\nclass A:\n    x: int = field(init=FLAG)",
            "@dataclass\nclass A:\n    if FLAG:\n        x: int",
        ] {
            assert_eq!(init(source), None, "{source}");
        }
    }

    #[test]
    fn another_decorator_named_dataclass_is_not_read() {
        let source = "def dataclass(cls): return cls\n@dataclass\nclass A:\n    x: int";
        assert!(expect_class(class_a(source)).init_signature.is_none());
    }

    #[test]
    fn a_field_named_self_does_not_replace_the_instance() {
        let info = class_a("@dataclass\nclass A:\n    self: int");
        assert_eq!(info.implicit_param(), Some("__dataclass_self__"));
        assert_eq!(info.call_signature().unwrap().parameters.len(), 2);
    }
}
