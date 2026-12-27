//! Reads dataclasses and literal values of Python files as the configs that OmegaConf makes of them.

use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::source::{SourceText, line_index, source_text};
use ruff_python_ast as ast;
use ruff_python_ast::{Expr, Number, Stmt, UnaryOp};
use ruff_source_file::{LineIndex, PositionEncoding};
use ruff_text_size::{Ranged, TextRange, TextSize};
use tower_lsp::lsp_types::{Position, Range};
use ty_module_resolver::ResolverEnvironment;
use ty_python_core::definition::DefinitionKind;

use super::environment::{PythonConfig, resolver_environment};
use super::mro::resolve_base_class;
use super::reachable::FileDefinitions;
use crate::config::{
    Assignment, ComposedEntry, ComposedKind, ComposedMapping, ComposedNode, EnumClass, Source,
    StructuredClass, TypeHint, ValueType, schema,
};
use crate::python_location::{ClassRef, PythonLocation};
use crate::yaml::MISSING;

/// A value or an annotation that goes through more names or calls than this is not read.
const MAX_DEPTH: usize = 20;

/// Base classes that add no field.
const FIELDLESS_BASES: [&str; 5] = ["object", "ABC", "Protocol", "Generic", "NamedTuple"];

#[salsa::interned]
struct StructuredKey {
    #[returns(copy)]
    file: File,
    #[returns(ref)]
    name: String,
}

/// What a class is to OmegaConf.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClassKind {
    Dataclass,
    Enum(Arc<EnumClass>),
    Other,
}

/// The dataclass `class`. `None` if it is not a dataclass, or if hydrust cannot read one of its
/// base classes.
pub(crate) fn structured_class(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    class: &ClassRef,
) -> Option<Arc<StructuredClass>> {
    read_class(
        db,
        python,
        StructuredKey::new(db, class.file, class.name.clone()),
    )
}

/// Whether `class` is `other` or a subclass of it. `true` if hydrust cannot read `class`.
pub(crate) fn is_subclass(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    class: &ClassRef,
    other: &ClassRef,
) -> bool {
    structured_class(db, python, class).is_none_or(|class| class.ancestors.contains(other))
}

#[salsa::tracked(returns(clone), lru = 512, cycle_result = no_class)]
fn read_class<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: StructuredKey<'db>,
) -> Option<Arc<StructuredClass>> {
    let class = ClassRef {
        file: key.file(db),
        name: key.name(db).clone(),
    };
    if class_kind(db, python, key) != ClassKind::Dataclass {
        return None;
    }
    let module = PythonModule::new(db, python, class.file)?;
    let definition = module.class_definition(&class.name)?;
    let source = module.source(definition.name.range());
    let mut fields = ComposedMapping {
        entries: Vec::new(),
        sources: vec![source],
        class: None,
    };
    let mut attributes = fields.clone();
    let mut ancestors = vec![class.clone()];
    let mut is_frozen = is_frozen_dataclass(definition);
    // The first base class wins, so its fields are added last.
    for base in definition.bases().iter().rev() {
        if module.is_fieldless(base) {
            continue;
        }
        let base = module.class(base)?;
        match module.kind_of(&base) {
            ClassKind::Dataclass => {}
            ClassKind::Enum(_) => return None,
            ClassKind::Other => {
                ancestors.push(base);
                continue;
            }
        }
        let base = structured_class(db, python, &base)?;
        for entry in base.node.entries() {
            fields.put(entry.clone());
        }
        for entry in &base.attributes.entries {
            attributes.put(entry.clone());
        }
        ancestors.extend(base.ancestors.iter().cloned());
        is_frozen |= base.is_frozen;
    }
    if is_decorated(definition) {
        for statement in &definition.body {
            let Stmt::AnnAssign(field) = statement else {
                continue;
            };
            module.read_field(field, &mut fields, &mut attributes);
        }
    }
    fields.class = Some(Arc::new(class));
    Some(Arc::new(StructuredClass {
        location: PythonLocation {
            file: module.file,
            path: module.file.path(db).as_system_path()?.to_path_buf(),
            range: module.range(definition.name.range()),
        },
        node: ComposedNode::untyped(source, ComposedKind::Mapping(fields)),
        attributes,
        ancestors,
        is_frozen,
    }))
}

fn no_class(
    _db: &dyn ty_python_semantic::Db,
    _id: salsa::Id,
    _python: PythonConfig,
    _key: StructuredKey,
) -> Option<Arc<StructuredClass>> {
    None
}

/// Read from the header of the class only, so a field can have the type of its own class.
#[salsa::tracked(returns(clone), lru = 512, cycle_result = other_class)]
fn class_kind<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: StructuredKey<'db>,
) -> ClassKind {
    let Some(module) = PythonModule::new(db, python, key.file(db)) else {
        return ClassKind::Other;
    };
    let Some(definition) = module.class_definition(key.name(db)) else {
        return ClassKind::Other;
    };
    if is_decorated(definition) {
        return ClassKind::Dataclass;
    }
    for base in definition.bases() {
        if matches!(
            last_name(base),
            Some("Enum" | "IntEnum" | "StrEnum" | "Flag" | "IntFlag")
        ) {
            return ClassKind::Enum(Arc::new(EnumClass {
                name: definition.name.to_string(),
                members: enum_members(definition),
            }));
        }
        if !module.is_fieldless(base)
            && let Some(base) = module.class(base)
            && module.kind_of(&base) == ClassKind::Dataclass
        {
            return ClassKind::Dataclass;
        }
    }
    ClassKind::Other
}

fn other_class(
    _db: &dyn ty_python_semantic::Db,
    _id: salsa::Id,
    _python: PythonConfig,
    _key: StructuredKey,
) -> ClassKind {
    ClassKind::Other
}

fn is_decorated(class: &ast::StmtClassDef) -> bool {
    class.decorator_list.iter().any(|decorator| {
        let name = match &decorator.expression {
            Expr::Call(call) => last_name(&call.func),
            name => last_name(name),
        };
        name == Some("dataclass")
    })
}

fn is_frozen_dataclass(class: &ast::StmtClassDef) -> bool {
    class
        .decorator_list
        .iter()
        .filter_map(|decorator| decorator.expression.as_call_expr())
        .filter(|call| last_name(&call.func) == Some("dataclass"))
        .filter_map(|call| call.arguments.find_keyword("frozen"))
        .any(|keyword| {
            keyword
                .value
                .as_boolean_literal_expr()
                .is_some_and(|literal| literal.value)
        })
}

fn enum_members(class: &ast::StmtClassDef) -> Vec<(String, Option<i64>)> {
    class
        .body
        .iter()
        .filter_map(|statement| match statement {
            Stmt::Assign(assign) => match assign.targets.as_slice() {
                [Expr::Name(name)] => Some((name.id.to_string(), integer_value(&assign.value))),
                _ => None,
            },
            Stmt::AnnAssign(assign) => {
                let name = assign.target.as_name_expr()?;
                let value = assign.value.as_deref()?;
                Some((name.id.to_string(), integer_value(value)))
            }
            _ => None,
        })
        .collect()
}

fn integer_value(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::NumberLiteral(ast::ExprNumberLiteral {
            value: Number::Int(value),
            ..
        }) => value.as_i64(),
        Expr::UnaryOp(unary) if unary.op == UnaryOp::USub => {
            integer_value(&unary.operand).map(|value| -value)
        }
        _ => None,
    }
}

/// `C` for `C` and for `module.C`.
fn last_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(name) => Some(name.id.as_str()),
        Expr::Attribute(attribute) => Some(attribute.attr.as_str()),
        Expr::Subscript(subscript) => last_name(&subscript.value),
        _ => None,
    }
}

fn dotted_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(name) => Some(name.id.to_string()),
        Expr::Attribute(attribute) => Some(format!(
            "{}.{}",
            dotted_name(&attribute.value)?,
            attribute.attr
        )),
        Expr::Subscript(subscript) => dotted_name(&subscript.value),
        _ => None,
    }
}

/// A Python file whose values are read.
pub(crate) struct PythonModule<'db> {
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    environment: ResolverEnvironment<'db>,
    file: File,
    definitions: FileDefinitions<'db>,
    text: SourceText,
    lines: LineIndex,
}

impl<'db> PythonModule<'db> {
    pub(crate) fn new(
        db: &'db dyn ty_python_semantic::Db,
        python: PythonConfig,
        file: File,
    ) -> Option<Self> {
        let text = source_text(db, file);
        if text.read_error().is_some() {
            return None;
        }
        let environment = resolver_environment(db, python);
        Some(Self {
            db,
            python,
            environment,
            file,
            definitions: FileDefinitions::new(db, file, environment),
            text,
            lines: line_index(db, file),
        })
    }

    pub(crate) fn range(&self, range: TextRange) -> Range {
        let position = |offset: TextSize| {
            let location =
                self.lines
                    .source_location(offset, self.text.as_str(), PositionEncoding::Utf16);
            Position::new(
                location.line.to_zero_indexed() as u32,
                location.character_offset.to_zero_indexed() as u32,
            )
        };
        Range::new(position(range.start()), position(range.end()))
    }

    fn source(&self, range: TextRange) -> Source {
        Source::Python {
            file: self.file,
            range: self.range(range),
        }
    }

    fn class_definition(&self, name: &str) -> Option<&ast::StmtClassDef> {
        self.definitions
            .find_for_name(name, |scope| self.definitions.classes(scope, name).pop())
    }

    fn is_fieldless(&self, base: &Expr) -> bool {
        last_name(base).is_some_and(|name| FIELDLESS_BASES.contains(&name))
    }

    /// The class that `expr` names.
    pub(crate) fn class(&self, expr: &Expr) -> Option<ClassRef> {
        let found = resolve_base_class(self.db, self.file, &dotted_name(expr)?, self.environment)?;
        let class = ClassRef {
            file: found.file,
            name: found.name,
        };
        // An import can also end on a function or a module.
        PythonModule::new(self.db, self.python, class.file)?.class_definition(&class.name)?;
        Some(class)
    }

    fn kind_of(&self, class: &ClassRef) -> ClassKind {
        let key = StructuredKey::new(self.db, class.file, class.name.clone());
        class_kind(self.db, self.python, key)
    }

    /// Add the field that `statement` declares to `fields`, and its default to `attributes`.
    ///
    /// `dataclass` reads a default as an attribute of the class, so a field with no value has the
    /// default of a base class. It removes the attribute of a field with a `default_factory`.
    fn read_field(
        &self,
        statement: &ast::StmtAnnAssign,
        fields: &mut ComposedMapping,
        attributes: &mut ComposedMapping,
    ) {
        let Expr::Name(name) = &*statement.target else {
            return;
        };
        if matches!(
            last_name(&statement.annotation),
            Some("ClassVar" | "InitVar" | "KW_ONLY")
        ) {
            return;
        }
        let key_source = self.source(name.range());
        let missing = || ComposedNode::untyped(key_source, schema::string(MISSING));
        let mut is_attribute = true;
        let value = match statement.value.as_deref() {
            None => {
                is_attribute = false;
                let inherited = attributes
                    .entries
                    .iter()
                    .find(|entry| entry.key == *name.id);
                inherited.map_or_else(missing, |entry| entry.value.clone())
            }
            Some(Expr::Call(call)) if last_name(&call.func) == Some("field") => {
                let argument = |name| {
                    let keyword = call.arguments.find_keyword(name);
                    keyword.map(|keyword| &keyword.value)
                };
                if argument("metadata").is_some_and(is_ignored) {
                    return;
                }
                if let Some(default) = argument("default") {
                    self.value(default)
                } else if let Some(factory) = argument("default_factory") {
                    is_attribute = false;
                    self.produced(factory)
                } else {
                    is_attribute = false;
                    missing()
                }
            }
            Some(value) => self.value(value),
        };
        if is_attribute {
            attributes.put(ComposedEntry {
                key: name.id.to_string(),
                key_source,
                value: value.clone(),
            });
        }
        let hint = self.hint(&statement.annotation);
        fields.put(ComposedEntry {
            key: name.id.to_string(),
            key_source,
            value: self.assigned(&hint, value),
        });
    }

    fn assigned(&self, hint: &TypeHint, value: ComposedNode) -> ComposedNode {
        let is_subclass =
            |class: &ClassRef, other: &ClassRef| is_subclass(self.db, self.python, class, other);
        Assignment::new(&is_subclass).assign(hint, value)
    }

    /// What the `default_factory` `factory` returns.
    fn produced(&self, factory: &Expr) -> ComposedNode {
        let source = self.source(factory.range());
        match factory {
            Expr::Lambda(lambda) => self.value(&lambda.body),
            Expr::Name(name) if name.id.as_str() == "list" => {
                ComposedNode::untyped(source, ComposedKind::Sequence(Vec::new()))
            }
            Expr::Name(name) if name.id.as_str() == "dict" => ComposedNode::empty_mapping(source),
            _ => match self.class(factory) {
                Some(class) => self.instance(&class, source),
                None => ComposedNode::untyped(source, ComposedKind::Other),
            },
        }
    }

    /// The config of the dataclass `class` with its defaults, for a use at `source`.
    fn instance(&self, class: &ClassRef, source: Source) -> ComposedNode {
        match structured_class(self.db, self.python, class) {
            Some(class) => class.node.clone(),
            None => ComposedNode::untyped(source, ComposedKind::Other),
        }
    }

    /// The dataclass that `node`, the argument of `ConfigStore.store`, is or is made of.
    pub(crate) fn node_class(&self, node: &Expr) -> Option<Arc<StructuredClass>> {
        let class = match node {
            Expr::Call(call) if last_name(&call.func) == Some("structured") => {
                return self.node_class(call.arguments.args.first()?);
            }
            Expr::Call(call) => self.class(&call.func)?,
            _ => self.class(node)?,
        };
        structured_class(self.db, self.python, &class)
    }

    /// The config that OmegaConf makes of the value of `expr`, with [`ComposedKind::Other`] for
    /// each part that hydrust does not read.
    pub(crate) fn value(&self, expr: &Expr) -> ComposedNode {
        self.value_at(expr, 0)
    }

    fn value_at(&self, expr: &Expr, depth: usize) -> ComposedNode {
        let source = self.source(expr.range());
        let node = |kind| ComposedNode::untyped(source, kind);
        if depth > MAX_DEPTH {
            return node(ComposedKind::Other);
        }
        let nested = |expr| self.value_at(expr, depth + 1);
        let kind = match expr {
            Expr::NoneLiteral(_) => schema::null(),
            Expr::BooleanLiteral(literal) => schema::boolean(literal.value),
            Expr::StringLiteral(literal) => schema::string(literal.value.to_str()),
            Expr::NumberLiteral(literal) => match &literal.value {
                Number::Int(value) => schema::integer(&value.to_string()),
                Number::Float(value) => schema::float(*value),
                Number::Complex { .. } => ComposedKind::Other,
            },
            Expr::UnaryOp(unary) if unary.op == UnaryOp::USub => match &*unary.operand {
                Expr::NumberLiteral(literal) => match &literal.value {
                    Number::Int(value) => schema::integer(&format!("-{value}")),
                    Number::Float(value) => schema::float(-value),
                    Number::Complex { .. } => ComposedKind::Other,
                },
                _ => ComposedKind::Other,
            },
            Expr::List(ast::ExprList { elts, .. }) | Expr::Tuple(ast::ExprTuple { elts, .. }) => {
                if elts.iter().any(Expr::is_starred_expr) {
                    ComposedKind::Other
                } else {
                    ComposedKind::Sequence(elts.iter().map(nested).collect())
                }
            }
            Expr::Dict(dict) => {
                let mut mapping = ComposedMapping {
                    entries: Vec::new(),
                    sources: vec![source],
                    class: None,
                };
                for item in &dict.items {
                    let Some((key, key_source)) = item.key.as_ref().and_then(|key| {
                        let node = nested(key);
                        Some((node.scalar()?.text.clone(), node.source))
                    }) else {
                        return node(ComposedKind::Other);
                    };
                    mapping.put(ComposedEntry {
                        key,
                        key_source,
                        value: nested(&item.value),
                    });
                }
                ComposedKind::Mapping(mapping)
            }
            Expr::Name(_) | Expr::Attribute(_) if last_name(expr) == Some("MISSING") => {
                schema::string(MISSING)
            }
            Expr::Name(name) => {
                if let Some(value) = self.constant(name.id.as_str()) {
                    return nested(value);
                }
                return self.class_value(expr, source);
            }
            Expr::Attribute(_) => return self.class_value(expr, source),
            Expr::Call(call) => return self.call_value(call, source, depth),
            _ => ComposedKind::Other,
        };
        node(kind)
    }

    /// The value of the module-level name `name`, if the module assigns it once.
    fn constant(&self, name: &str) -> Option<&Expr> {
        let definitions = self
            .definitions
            .definitions(self.definitions.module_scope(), name);
        let [definition] = definitions.as_slice() else {
            return None;
        };
        let parsed = self.definitions.parsed();
        let value = match definition.kind(self.db) {
            DefinitionKind::Assignment(assignment)
                if assignment.unpack().is_none() && assignment.target(parsed).is_name_expr() =>
            {
                assignment.value(parsed)
            }
            DefinitionKind::AnnotatedAssignment(assignment) => assignment.value(parsed)?,
            _ => return None,
        };
        // Such as `CONFIG["a"] = 1` or `CONFIG.update(...)`.
        let can_change = matches!(value, Expr::Dict(_) | Expr::List(_) | Expr::Call(_))
            && has_use_of_member(self.text.as_str(), name);
        (!can_change).then_some(value)
    }

    fn class_value(&self, expr: &Expr, source: Source) -> ComposedNode {
        match self.class(expr) {
            Some(class) => self.instance(&class, source),
            None => ComposedNode::untyped(source, ComposedKind::Other),
        }
    }

    fn call_value(&self, call: &ast::ExprCall, source: Source, depth: usize) -> ComposedNode {
        let unread = || ComposedNode::untyped(source, ComposedKind::Other);
        let arguments = &call.arguments;
        let is_unpacked = arguments.args.iter().any(Expr::is_starred_expr)
            || arguments
                .keywords
                .iter()
                .any(|keyword| keyword.arg.is_none());
        if is_unpacked {
            return unread();
        }
        let text = |expr: &Expr| {
            self.value_at(expr, depth + 1)
                .scalar()
                .map(|s| s.text.clone())
        };
        match (last_name(&call.func), &*arguments.args) {
            (Some("structured" | "create" | "DictConfig"), [value, ..]) => {
                let value = self.value_at(value, depth + 1);
                // `OmegaConf.create` parses a string as YAML.
                return if value.scalar().is_some() {
                    unread()
                } else {
                    value
                };
            }
            (Some("II"), [path]) => {
                return text(path).map_or_else(unread, |path| {
                    ComposedNode::untyped(source, schema::string(&format!("${{{path}}}")))
                });
            }
            (Some("SI"), [value]) => return self.value_at(value, depth + 1),
            _ => {}
        }
        if let Expr::Name(name) = &*call.func
            && arguments.args.is_empty()
        {
            match name.id.as_str() {
                "list" => return ComposedNode::untyped(source, ComposedKind::Sequence(Vec::new())),
                "dict" => {
                    let mut node = ComposedNode::empty_mapping(source);
                    let mapping = node.mapping_mut().expect("a mapping");
                    for keyword in &arguments.keywords {
                        let name = keyword.arg.as_ref().expect("no unpacking");
                        mapping.put(ComposedEntry {
                            key: name.to_string(),
                            key_source: self.source(name.range()),
                            value: self.value_at(&keyword.value, depth + 1),
                        });
                    }
                    return node;
                }
                _ => {}
            }
        }
        let Some(class) = self.class(&call.func) else {
            return unread();
        };
        let mut instance = self.instance(&class, source);
        let Some(fields) = instance.mapping_mut() else {
            return unread();
        };
        let names: Vec<String> = fields
            .entries
            .iter()
            .map(|field| field.key.clone())
            .collect();
        let positional = arguments
            .args
            .iter()
            .enumerate()
            .map(|(index, value)| (names.get(index).cloned(), value.range(), value));
        let keywords = arguments.keywords.iter().map(|keyword| {
            let name = keyword.arg.as_ref().expect("no unpacking");
            (Some(name.to_string()), name.range(), &keyword.value)
        });
        for (name, name_range, value) in positional.chain(keywords) {
            let Some(field) = name.and_then(|name| fields.entry_mut(&name)) else {
                return unread();
            };
            let value = self.value_at(value, depth + 1);
            field.key_source = self.source(name_range);
            field.value = match field.value.hint.clone() {
                Some(hint) => self.assigned(&hint, value),
                None => value,
            };
        }
        instance
    }

    fn hint(&self, annotation: &Expr) -> TypeHint {
        self.hint_at(annotation, 0)
    }

    fn hint_at(&self, annotation: &Expr, depth: usize) -> TypeHint {
        let unknown = TypeHint::required(ValueType::Unknown);
        if depth > MAX_DEPTH {
            return unknown;
        }
        let nested = |expr| self.hint_at(expr, depth + 1);
        let value_type = match annotation {
            Expr::StringLiteral(literal) => {
                return match ruff_python_parser::parse_expression(literal.value.to_str()) {
                    Ok(parsed) => nested(parsed.expr()),
                    Err(_) => unknown,
                };
            }
            Expr::BinOp(union) if union.op == ast::Operator::BitOr => {
                return self.union(&[&union.left, &union.right], depth);
            }
            Expr::Subscript(subscript) => {
                let arguments: Vec<&Expr> = match &*subscript.slice {
                    Expr::Tuple(tuple) => tuple.elts.iter().collect(),
                    argument => vec![argument],
                };
                match (last_name(&subscript.value), arguments.as_slice()) {
                    (Some("Optional"), [argument]) => {
                        return TypeHint {
                            optional: true,
                            ..nested(argument)
                        };
                    }
                    (Some("Union"), arguments) => return self.union(arguments, depth),
                    (Some("List" | "list" | "Tuple" | "tuple" | "Sequence"), [element, ..]) => {
                        ValueType::List(Arc::new(nested(element)))
                    }
                    (Some("Dict" | "dict" | "Mapping"), [_, element]) => {
                        ValueType::Dict(Arc::new(nested(element)))
                    }
                    (Some("Annotated"), [argument, ..]) => return nested(argument),
                    _ => ValueType::Unknown,
                }
            }
            Expr::Name(_) | Expr::Attribute(_) => match last_name(annotation) {
                Some("Any") => ValueType::Any,
                Some("str") => ValueType::Str,
                Some("int") => ValueType::Int,
                Some("float") => ValueType::Float,
                Some("bool") => ValueType::Bool,
                Some("bytes") => ValueType::Bytes,
                Some("Path") => ValueType::Path,
                Some("List" | "list" | "Tuple" | "tuple") => {
                    ValueType::List(Arc::new(TypeHint::any()))
                }
                Some("Dict" | "dict") => ValueType::Dict(Arc::new(TypeHint::any())),
                _ => {
                    if let Expr::Name(name) = annotation
                        && let Some(alias) = self.constant(name.id.as_str())
                    {
                        return nested(alias);
                    }
                    self.class_type(annotation)
                }
            },
            _ => ValueType::Unknown,
        };
        TypeHint::required(value_type)
    }

    fn class_type(&self, annotation: &Expr) -> ValueType {
        let Some(class) = self.class(annotation) else {
            return ValueType::Unknown;
        };
        match self.kind_of(&class) {
            ClassKind::Dataclass => ValueType::Class(Arc::new(class)),
            ClassKind::Enum(class) => ValueType::Enum(class),
            ClassKind::Other => ValueType::Unknown,
        }
    }

    fn union(&self, members: &[&Expr], depth: usize) -> TypeHint {
        let mut optional = false;
        let mut types: Vec<ValueType> = Vec::new();
        for member in members {
            if member.is_none_literal_expr() {
                optional = true;
                continue;
            }
            let member = self.hint_at(member, depth + 1);
            optional |= member.optional;
            match member.value_type {
                ValueType::Union(nested) => types.extend(nested.iter().cloned()),
                value_type => types.push(value_type),
            }
        }
        let value_type = match types.len() {
            1 => types.remove(0),
            _ if types.contains(&ValueType::Any) => ValueType::Any,
            _ => ValueType::Union(types.into()),
        };
        TypeHint {
            value_type,
            optional,
        }
    }
}

/// Whether the `metadata` of a field tells OmegaConf to leave the field out.
fn is_ignored(metadata: &Expr) -> bool {
    let Expr::Dict(metadata) = metadata else {
        return false;
    };
    metadata.items.iter().any(|item| {
        let is_key = |key: &Expr| {
            matches!(key, Expr::StringLiteral(key) if key.value.to_str() == "omegaconf_ignore")
        };
        item.key.as_ref().is_some_and(is_key)
            && matches!(&item.value, Expr::BooleanLiteral(value) if value.value)
    })
}

/// Whether `text` has `name` with a `.` or a `[` after it.
fn has_use_of_member(text: &str, name: &str) -> bool {
    text.match_indices(name).any(|(start, _)| {
        let is_inside_name = text[..start]
            .chars()
            .next_back()
            .is_some_and(|before| before.is_alphanumeric() || before == '_');
        !is_inside_name && text[start + name.len()..].starts_with(['.', '['])
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_use_of_a_member_needs_the_whole_name() {
        for text in ["CFG.update(b=2)", "x = 1\nCFG[\"b\"] = 2"] {
            assert!(has_use_of_member(text, "CFG"), "{text}");
        }
        for text in ["MY_CFG.update(b=2)", "store(node=CFG)", "CFG_2[\"b\"] = 2"] {
            assert!(!has_use_of_member(text, "CFG"), "{text}");
        }
    }
}
