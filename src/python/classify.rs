//! Reading decorators through ty: whether a method is a class or static method,
//! which declarations of an `@overload` set describe the call, and whether a
//! stub's symbol exists at runtime.
//!
//! ty recognises a decorator by its type, so this covers a decorator imported
//! under another name, assigned to a variable or re-exported from another
//! module, and a local function named `staticmethod` is not taken for the
//! builtin. Signatures are still rendered from the source, by `extract`.

use ruff_db::files::File;
use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_db::source::source_text;
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextSize};
use ty_module_resolver::ResolverEnvironment;
use ty_python_core::definition::{Definition, DefinitionKind};
use ty_python_core::platform::PythonPlatform;
use ty_python_core::{Program, ProgramFile, global_scope, semantic_index};
use ty_python_semantic::embed::{
    FunctionInfo, MethodKind, declared_function, function_info, may_exist_at_runtime,
    reachable_definitions,
};

use super::extract::extract_function_signature_from_def;
use super::model::{DefinitionInfo, FunctionSignature, ResolvedDefinition};
use super::stub_mapping::text_offset;

/// The `Program` hydrust's semantic queries run in for `environment`, the one
/// `environment::program` builds for the session.
pub(super) fn program<'db>(
    db: &'db dyn ty_python_semantic::Db,
    environment: ResolverEnvironment<'db>,
) -> Program<'db> {
    Program::new(db, PythonPlatform::default(), environment)
}

/// Read the decorators of every signature in `definition` through ty, picking
/// the declaration of an `@overload` set that describes the call and setting a
/// method's kind.
pub(super) fn classify_definition(
    db: &dyn ty_python_semantic::Db,
    definition: &mut ResolvedDefinition,
    environment: ResolverEnvironment<'_>,
) {
    let program = program(db, environment);
    match &mut definition.definition_info {
        DefinitionInfo::Function(signature) => {
            classify_signature(db, program, signature);
        }
        DefinitionInfo::Method(method) => {
            let kind = classify_signature(db, program, &mut method.signature);
            method.is_classmethod = kind == MethodKind::Class;
            method.is_staticmethod = kind == MethodKind::Static;
        }
        DefinitionInfo::Class(class) => {
            for signature in [&mut class.init_signature, &mut class.new_signature]
                .into_iter()
                .flatten()
            {
                classify_signature(db, program, signature);
            }
        }
    }
}

/// Replace `signature`, which extraction read from the first `def` of its name
/// in its body, with the declaration that describes the call, and fill in its
/// overloads. Returns how the function binds as a method.
///
/// A `.py` overload set is called through its implementation. A stub's has
/// none, so the first overload stands in and the signature is marked
/// overloaded. Anything else keeps the first `def`, as for a property and its
/// setter.
pub(super) fn classify_signature(
    db: &dyn ty_python_semantic::Db,
    program: Program<'_>,
    signature: &mut FunctionSignature,
) -> MethodKind {
    let Some(file) = signature.file else {
        return MethodKind::Instance;
    };
    let program_file = ProgramFile::new(db, file, program);
    let parsed = parsed_module(db, program_file.python_file(db)).load(db);
    let declarations = declarations_at(&parsed, text_offset(db, file, signature.range.start));
    let (Some(&first), Some(&last)) = (declarations.first(), declarations.last()) else {
        return MethodKind::Instance;
    };
    // Without decorators there is no overload set and nothing that changes how
    // the function binds, so ty is not needed.
    if declarations
        .iter()
        .all(|function| function.decorator_list.is_empty())
    {
        return MethodKind::Instance;
    }

    let index = semantic_index(db, program_file);
    let info = |function: &ast::StmtFunctionDef| -> Option<FunctionInfo<'_>> {
        function_info(
            db,
            declared_function(db, index.expect_single_definition(function))?,
        )
    };
    let declaration = |definition: Definition<'_>| {
        declarations
            .iter()
            .copied()
            .find(|function| index.expect_single_definition(*function) == definition)
    };
    // ty links each `@overload` to the ones before it, so the last `def`
    // carries the whole set.
    let Some(last_info) = info(last) else {
        return MethodKind::Instance;
    };
    let overloads: Vec<_> = last_info
        .overloads
        .iter()
        .filter_map(|overload| declaration(*overload))
        .collect();
    let (chosen, kind, is_overloaded) = match overloads.first() {
        None if std::ptr::eq(first, last) => (first, Some(last_info.kind), false),
        None => (first, info(first).map(|info| info.kind), false),
        Some(&first_overload) => match last_info.implementation.and_then(declaration) {
            Some(implementation) => (implementation, Some(last_info.kind), false),
            None => (first_overload, Some(last_info.kind), true),
        },
    };

    let source = source_text(db, file);
    let render = |function| extract_function_signature_from_def(function, source.as_str(), file);
    let mut classified = render(chosen);
    classified.is_overloaded = is_overloaded;
    classified.overloads = overloads.into_iter().map(render).collect();
    *signature = classified;

    match kind {
        Some(MethodKind::Instance) | None => {
            abc_method_kind(&chosen.decorator_list).unwrap_or(MethodKind::Instance)
        }
        Some(kind) => kind,
    }
}

/// The kind `abc.abstractclassmethod` or `abc.abstractstaticmethod` gives a
/// method.
///
/// They are deprecated subclasses of `classmethod` and `staticmethod`, and ty
/// recognises only the classes themselves, so they are matched by name: bare,
/// or as an attribute of `abc`.
fn abc_method_kind(decorators: &[ast::Decorator]) -> Option<MethodKind> {
    decorators.iter().find_map(|decorator| {
        let name = match &decorator.expression {
            Expr::Name(name) => name.id.as_str(),
            Expr::Attribute(attribute)
                if matches!(attribute.value.as_ref(), Expr::Name(module) if module.id.as_str() == "abc") =>
            {
                attribute.attr.as_str()
            }
            _ => return None,
        };
        match name {
            "abstractclassmethod" => Some(MethodKind::Class),
            "abstractstaticmethod" => Some(MethodKind::Static),
            _ => None,
        }
    })
}

/// The `def` statements in the body that holds the `def` starting at `start`,
/// with the same name as it, in source order.
fn declarations_at(parsed: &ParsedModuleRef, start: TextSize) -> Vec<&ast::StmtFunctionDef> {
    struct Finder<'a> {
        start: TextSize,
        found: Vec<&'a ast::StmtFunctionDef>,
    }

    impl<'a> Visitor<'a> for Finder<'a> {
        fn visit_body(&mut self, body: &'a [Stmt]) {
            if !self.found.is_empty() {
                return;
            }
            let functions = body.iter().filter_map(Stmt::as_function_def_stmt);
            if let Some(name) = functions
                .clone()
                .find(|function| function.start() == self.start)
                .map(|function| &function.name)
            {
                self.found = functions
                    .filter(|function| function.name.id == name.id)
                    .collect();
                return;
            }
            visitor::walk_body(self, body);
        }
    }

    let mut finder = Finder {
        start,
        found: Vec::new(),
    };
    finder.visit_body(parsed.suite());
    finder.found
}

/// Whether `file` defines `name` at module scope at runtime: as a class,
/// function or variable, not decorated with `@type_check_only`, and not only
/// under a condition the configured Python version rules out. An import is not
/// a definition.
pub(super) fn module_defines_top_level(
    db: &dyn ty_python_semantic::Db,
    file: File,
    name: &str,
    environment: ResolverEnvironment<'_>,
) -> bool {
    let scope = global_scope(db, ProgramFile::new(db, file, program(db, environment)));
    reachable_definitions(db, scope, name)
        .into_iter()
        .any(|definition| {
            matches!(
                definition.kind(db),
                DefinitionKind::Function(_)
                    | DefinitionKind::Class(_)
                    | DefinitionKind::Assignment(_)
                    | DefinitionKind::AnnotatedAssignment(_)
            ) && may_exist_at_runtime(db, definition)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::python::environment::resolver_environment_for_roots;
    use crate::python::model::MethodInfo;
    use crate::python::test_support::{
        extract_definition_info, get_simple_test_dir, system_file, test_db,
    };

    fn resolve(target: &str) -> DefinitionInfo {
        extract_definition_info(&test_db(), target, &[get_simple_test_dir()])
            .unwrap_or_else(|e| panic!("{target} should resolve: {e:?}"))
            .definition_info
    }

    fn method(target: &str) -> MethodInfo {
        match resolve(target) {
            DefinitionInfo::Method(method) => method,
            other => panic!("expected a method, got {other:?}"),
        }
    }

    fn function(target: &str) -> FunctionSignature {
        match resolve(target) {
            DefinitionInfo::Function(signature) => signature,
            other => panic!("expected a function, got {other:?}"),
        }
    }

    /// The classmethod and staticmethod flags of each method of `class`.
    fn kinds<const N: usize>(class: &str, names: [&str; N]) -> [(bool, bool); N] {
        names.map(|name| {
            let method = method(&format!("{class}.{name}"));
            (method.is_classmethod, method.is_staticmethod)
        })
    }

    #[test]
    fn test_qualified_method_decorators() {
        assert_eq!(
            kinds(
                "class_methods.QualifiedFactory",
                ["make", "from_value", "custom"]
            ),
            [(false, true), (true, false), (false, false)]
        );
    }

    #[test]
    fn test_abc_abstract_method_decorators() {
        assert_eq!(
            kinds(
                "class_methods.AbstractFactory",
                ["make", "from_config", "make_bare", "from_config_bare"]
            ),
            [(false, true), (true, false), (false, true), (true, false)]
        );
    }

    #[test]
    fn test_aliased_method_decorators() {
        assert_eq!(
            kinds(
                "aliased_decorators.AliasedFactory",
                [
                    "module_static",
                    "module_class",
                    "imported_static",
                    "imported_class",
                    "assigned_static",
                    "other_module_static",
                ]
            ),
            [
                (false, true),
                (true, false),
                (false, true),
                (true, false),
                (false, true),
                (false, false),
            ]
        );
    }

    /// `sm` is `staticmethod`, imported from a module that re-exports it.
    #[test]
    fn test_reexported_staticmethod() {
        assert_eq!(
            kinds("reexported_decorators.models.Factory", ["make"]),
            [(false, true)]
        );
    }

    /// A module-level `def staticmethod` shadows the builtin, so the method it
    /// decorates is an instance method.
    #[test]
    fn test_shadowed_staticmethod_is_not_static() {
        assert_eq!(
            kinds("shadowed_decorators.Shadowed", ["method"]),
            [(false, false)]
        );
    }

    /// An overload set in a `.py` file is called through its implementation,
    /// however `overload` was imported.
    #[test]
    fn test_aliased_and_reexported_overload() {
        for target in [
            "aliased_decorators.load",
            "aliased_decorators.save",
            "reexported_decorators.models.load",
        ] {
            let signature = function(target);
            assert!(!signature.is_overloaded, "{target}");
            assert_eq!(signature.overloads.len(), 2, "{target}");
            assert!(signature.parameters[1].has_default(), "{target}");
        }
    }

    /// `other.overload` is an attribute of a `SimpleNamespace`, not
    /// `typing.overload`.
    #[test]
    fn test_overload_from_other_object_is_not_an_overload() {
        let signature = function("aliased_decorators.not_overloaded");
        assert!(!signature.is_overloaded);
        assert!(signature.overloads.is_empty());
    }

    #[test]
    fn test_module_defines_top_level_ignores_aliased_type_check_only() {
        let db = test_db();
        let environment = resolver_environment_for_roots(&db, &[get_simple_test_dir()]);
        let file = system_file(&db, &get_simple_test_dir().join("aliased_decorators.py"));

        assert!(!module_defines_top_level(
            &db,
            file,
            "stub_only",
            environment
        ));
        assert!(module_defines_top_level(&db, file, "load", environment));
        assert!(module_defines_top_level(&db, file, "static", environment));
        // Imported, not defined.
        assert!(!module_defines_top_level(&db, file, "sm", environment));
    }
}
