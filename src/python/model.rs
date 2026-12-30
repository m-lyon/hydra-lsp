//! What the Python analysis produces: signatures, classes, methods, and why a
//! `_target_` could not be resolved.

use ruff_db::files::File;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSignature {
    pub name: String,
    pub parameters: Vec<ParameterInfo>,
    pub return_type: Option<String>,
    pub docstring: Option<String>,
    /// Set when the symbol is `@overload`ed and has no implementation. `parameters` then
    /// describes only the first declaration, so check arguments against `overloads`.
    pub is_overloaded: bool,
    /// Every `@overload` declaration, in source order; empty if not overloaded.
    pub overloads: Vec<FunctionSignature>,
    /// Whether another definition can be the one that Python calls, such as in the other branch of
    /// an `if`.
    pub is_uncertain: bool,
    pub range: SourceRange,
}

/// A zero-based line and UTF-16 column in a source file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourcePosition {
    pub line: u32,
    pub column: u32,
}

/// The span of a definition in its source file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceRange {
    pub start: SourcePosition,
    pub end: SourcePosition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterKind {
    /// Declared before `/`.
    PositionalOnly,
    /// An ordinary parameter, passable either way.
    PositionalOrKeyword,
    /// `*args`.
    VarPositional,
    /// Declared after `*` or `*args`.
    KeywordOnly,
    /// `**kwargs`.
    VarKeyword,
}

impl ParameterKind {
    /// `*args` or `**kwargs`.
    pub fn is_variadic(self) -> bool {
        matches!(
            self,
            ParameterKind::VarPositional | ParameterKind::VarKeyword
        )
    }

    /// A single named parameter that a positional argument can fill:
    /// positional-only or positional-or-keyword. `*args` is excluded; it only
    /// takes the overflow.
    pub fn binds_positionally(self) -> bool {
        matches!(
            self,
            ParameterKind::PositionalOnly | ParameterKind::PositionalOrKeyword
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterInfo {
    pub name: String,
    pub kind: ParameterKind,
    pub type_annotation: Option<String>,
    pub default_value: Option<String>,
}

/// How [`ParameterInfo::label`] shows a parameter's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultStyle {
    /// No default, as in signature-help labels (`x: int`).
    Omit,
    /// The default's source text, as in hover (`x: int = 3`).
    Value,
    /// A placeholder, as in the CLI's brief signatures (`x: int = ...`).
    Ellipsis,
}

impl ParameterInfo {
    pub fn has_default(&self) -> bool {
        self.default_value.is_some()
    }

    pub fn is_required(&self) -> bool {
        !self.has_default() && !self.is_variadic()
    }

    /// See [`ParameterKind::is_variadic`].
    pub fn is_variadic(&self) -> bool {
        self.kind.is_variadic()
    }

    /// See [`ParameterKind::binds_positionally`].
    pub fn binds_positionally(&self) -> bool {
        self.kind.binds_positionally()
    }

    /// The parameter as it reads in a signature: the `*`/`**` prefix, the
    /// name, the annotation, then the default as `defaults` asks.
    pub fn label(&self, defaults: DefaultStyle) -> String {
        let mut s = String::new();
        match self.kind {
            ParameterKind::VarPositional => s.push('*'),
            ParameterKind::VarKeyword => s.push_str("**"),
            _ => {}
        }
        s.push_str(&self.name);
        if let Some(type_ann) = &self.type_annotation {
            s.push_str(": ");
            s.push_str(type_ann);
        }
        match defaults {
            DefaultStyle::Omit => {}
            DefaultStyle::Value => {
                if let Some(default) = &self.default_value {
                    s.push_str(" = ");
                    s.push_str(default);
                }
            }
            DefaultStyle::Ellipsis => {
                if self.has_default() {
                    s.push_str(" = ...");
                }
            }
        }
        s
    }
}

#[derive(Debug, Clone)]
pub struct ClassInfo {
    pub name: String,
    pub base_classes: Vec<String>,
    pub docstring: Option<String>,
    /// The signature Hydra calls when instantiating the class.
    pub init_signature: Option<FunctionSignature>,
    /// The class's own `__new__`, when it declares one.
    pub new_signature: Option<FunctionSignature>,
    pub all_bases_resolved: bool,
    /// Whether another definition of the class can be the one that Python uses.
    pub is_uncertain: bool,
    /// Whether another constructor can be the one that Python calls, such as with a base class
    /// that is uncertain. `init_signature` is then `None`.
    pub has_uncertain_constructor: bool,
    pub range: SourceRange,
}

impl ClassInfo {
    /// Whether `init_signature` might not be the signature Hydra actually calls.
    ///
    /// True only when `__new__` stood in for a missing `__init__` *and* part of
    /// the MRO could not be resolved.
    pub fn constructor_is_uncertain(&self) -> bool {
        !self.all_bases_resolved
            && self
                .init_signature
                .as_ref()
                .is_some_and(|sig| sig.name == "__new__")
    }
}

/// Represents a method within a class
#[derive(Debug, Clone)]
pub struct MethodInfo {
    pub class_name: String,
    pub method_name: String,
    pub signature: FunctionSignature,
    pub is_classmethod: bool,
    pub is_staticmethod: bool,
}

#[derive(Debug, Clone)]
pub enum DefinitionInfo {
    Function(FunctionSignature),
    Class(ClassInfo),
    Method(MethodInfo),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetSymbolKind {
    Class,
    Function,
    Method,
}

/// How a resolved `_target_` splits into its module path and the symbol it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetShape {
    /// Number of dotted segments that form the module path.
    pub module_segments: usize,
    pub kind: TargetSymbolKind,
}

/// Why a `_target_` string could not be resolved to a Python definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// The target has no `.` separating a module from a symbol. Holds the
    /// target as written.
    InvalidFormat(String),
    /// No search path contains this module, which the target starts with. The package before its
    /// last dot, if any, does resolve.
    UnresolvedModule(String),
    /// The module resolved, but `symbol` is not defined or exported there.
    UnresolvedSymbol { module: String, symbol: String },
    /// `owner`, a dotted path that the target starts with, resolved, but not `attribute` on it.
    UnresolvedAttribute {
        owner: String,
        kind: TargetSymbolKind,
        attribute: String,
    },
    /// The whole target is the path of a module.
    TargetIsModule(String),
}

impl ResolveError {
    /// The index of the first dotted part of the target that does not resolve.
    pub fn unresolved_part(&self) -> Option<usize> {
        let count = |path: &str| path.split('.').count();
        match self {
            Self::InvalidFormat(_) => None,
            Self::UnresolvedModule(path) | Self::TargetIsModule(path) => Some(count(path) - 1),
            Self::UnresolvedSymbol { module: path, .. }
            | Self::UnresolvedAttribute { owner: path, .. } => Some(count(path)),
        }
    }
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidFormat(target) => write!(f, "Invalid _target_ format: '{target}'"),
            Self::UnresolvedModule(module) => match module.rsplit_once('.') {
                Some((package, name)) => {
                    write!(f, "No module or symbol '{name}' in package '{package}'")
                }
                None => write!(f, "Could not resolve module: '{module}'"),
            },
            Self::UnresolvedSymbol { module, symbol } => {
                write!(f, "Symbol '{symbol}' not found in module '{module}'")
            }
            Self::UnresolvedAttribute {
                owner,
                kind,
                attribute,
            } => match kind {
                TargetSymbolKind::Class => {
                    write!(f, "Could not resolve '{attribute}' in class '{owner}'")
                }
                TargetSymbolKind::Function => {
                    write!(f, "'{attribute}' not found: '{owner}' is a function")
                }
                TargetSymbolKind::Method => {
                    write!(f, "'{attribute}' not found: '{owner}' is a method")
                }
            },
            Self::TargetIsModule(module) => {
                write!(f, "'{module}' is a module, not a class or function")
            }
        }
    }
}

impl std::error::Error for ResolveError {}

impl DefinitionInfo {
    /// Give the definition `docstring` when it has none of its own. A stub's
    /// definition takes it from the implementation behind the stub.
    pub(crate) fn fill_missing_docstring(&mut self, docstring: String) {
        let own = match self {
            DefinitionInfo::Function(sig) => {
                if sig.overloads.iter().any(|o| o.docstring.is_some()) {
                    return;
                }
                &mut sig.docstring
            }
            DefinitionInfo::Class(class) => &mut class.docstring,
            DefinitionInfo::Method(method) => &mut method.signature.docstring,
        };
        own.get_or_insert(docstring);
    }

    /// Where the definition sits in its file.
    pub fn range(&self) -> SourceRange {
        match self {
            DefinitionInfo::Function(sig) => sig.range,
            DefinitionInfo::Class(info) => info.range,
            DefinitionInfo::Method(info) => info.signature.range,
        }
    }

    /// Return the name of the implicit first parameter (e.g. `self` or `cls`) that
    /// should be excluded from user-facing parameter lists, or `None` when no
    /// implicit parameter exists.
    ///
    /// Rather than hard-coding `"self"` and `"cls"`, this inspects the method
    /// kind and returns the *actual* name of the first parameter:
    ///
    /// * `__init__` of a class target → first parameter (conventionally `self`)
    /// * `@classmethod` → first parameter (conventionally `cls`)
    /// * Instance methods, `@staticmethod` and plain functions → `None`
    pub fn implicit_param(&self) -> Option<&str> {
        match self {
            DefinitionInfo::Function(_) => None,
            DefinitionInfo::Class(class_info) => class_info
                .init_signature
                .as_ref()
                .and_then(|sig| sig.parameters.first())
                .map(|p| p.name.as_str()),
            DefinitionInfo::Method(method_info) => {
                if method_info.is_classmethod {
                    method_info
                        .signature
                        .parameters
                        .first()
                        .map(|p| p.name.as_str())
                } else {
                    None
                }
            }
        }
    }

    /// The signature Hydra calls for this target: the function or method
    /// itself, or a class's constructor.
    pub fn call_signature(&self) -> Option<&FunctionSignature> {
        match self {
            DefinitionInfo::Function(sig) => Some(sig),
            DefinitionInfo::Class(class_info) => class_info.init_signature.as_ref(),
            DefinitionInfo::Method(method_info) => Some(&method_info.signature),
        }
    }

    /// The name of the target as a call shows it, such as `Model` or `Model.from_config`.
    pub(crate) fn call_name(&self) -> String {
        match self {
            DefinitionInfo::Function(sig) => sig.name.clone(),
            DefinitionInfo::Class(class_info) => class_info.name.clone(),
            DefinitionInfo::Method(method_info) => {
                format!("{}.{}", method_info.class_name, method_info.signature.name)
            }
        }
    }

    /// Whether Python can use another definition of the target.
    pub fn is_uncertain(&self) -> bool {
        match self {
            DefinitionInfo::Function(signature) => signature.is_uncertain,
            DefinitionInfo::Class(class_info) => class_info.is_uncertain,
            DefinitionInfo::Method(method_info) => method_info.signature.is_uncertain,
        }
    }

    /// See [`ClassInfo::has_uncertain_constructor`].
    pub fn has_uncertain_constructor(&self) -> bool {
        matches!(self, DefinitionInfo::Class(class_info) if class_info.has_uncertain_constructor)
    }

    /// Whether hydrust cannot tell which signature Hydra calls.
    pub fn has_uncertain_call(&self) -> bool {
        self.is_uncertain()
            || self.has_uncertain_constructor()
            || matches!(self, DefinitionInfo::Class(class_info) if class_info.constructor_is_uncertain())
    }

    /// The signature to check a call's arguments against, and the name diagnostics give
    /// it, such as `Model.__init__`. `None` when no signature is ok to check against.
    pub fn checked_call(&self) -> Option<(&FunctionSignature, String)> {
        if self.has_uncertain_call() {
            return None;
        }
        let signature = self.call_signature()?;
        let name = match self {
            DefinitionInfo::Class(class_info) => format!("{}.{}", class_info.name, signature.name),
            DefinitionInfo::Function(_) | DefinitionInfo::Method(_) => signature.name.clone(),
        };
        Some((signature, name))
    }

    /// Mutable access to [`DefinitionInfo::call_signature`].
    pub fn call_signature_mut(&mut self) -> Option<&mut FunctionSignature> {
        match self {
            DefinitionInfo::Function(sig) => Some(sig),
            DefinitionInfo::Class(class_info) => class_info.init_signature.as_mut(),
            DefinitionInfo::Method(method_info) => Some(&mut method_info.signature),
        }
    }
}

/// Represents a class attribute assignment (e.g., `nested_class = ModelFactory`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassAttributeInfo {
    pub name: String,
    /// The value as a string (e.g., "ModelFactory", "SomeModule.SomeClass")
    pub value: String,
}

/// Successfully resolved Python definition data.
#[derive(Clone)]
pub struct ResolvedDefinition {
    pub definition_info: DefinitionInfo,
    pub file: File,
    // The runtime implementation of the definition, if the definition was found in a
    // stub.
    pub source: Option<SourceDefinition>,
    pub module_name: String,
    pub symbol_name: String,
    pub target_path: TargetPath,
}

/// A `_target_` split into its module and attribute path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetPath {
    pub module: String,
    pub attributes: Vec<String>,
}

impl TargetPath {
    /// Split `target` so that its first `module_end` dotted parts are the
    /// module and the rest are the attributes.
    ///
    /// Panics if `module_end` is greater than the number of dotted parts.
    pub fn split(target: &str, module_end: usize) -> Self {
        let parts: Vec<&str> = target.split('.').collect();
        Self {
            module: parts[..module_end].join("."),
            attributes: parts[module_end..]
                .iter()
                .map(ToString::to_string)
                .collect(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SourceDefinition {
    pub file: File,
    pub ranges: Vec<SourceRange>,
}

/// Split a dotted path at its last dot, into module path and symbol name.
/// Example: "myproject.models.MyClass" -> ("myproject.models", "MyClass")
pub(super) fn split_target(target: &str) -> Option<(&str, &str)> {
    target.rsplit_once('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    // ==================== ParameterInfo::label tests ====================

    fn label_param(name: &str) -> ParameterInfo {
        ParameterInfo {
            name: name.to_string(),
            kind: ParameterKind::PositionalOrKeyword,
            type_annotation: None,
            default_value: None,
        }
    }

    #[test]
    fn test_label_plain_and_annotated() {
        let plain = label_param("x");
        let annotated = ParameterInfo {
            type_annotation: Some("int".to_string()),
            ..label_param("x")
        };
        for style in [
            DefaultStyle::Omit,
            DefaultStyle::Value,
            DefaultStyle::Ellipsis,
        ] {
            assert_eq!(plain.label(style), "x");
            assert_eq!(annotated.label(style), "x: int");
        }
    }

    #[test]
    fn test_label_default_styles() {
        let p = ParameterInfo {
            type_annotation: Some("int".to_string()),
            default_value: Some("3".to_string()),
            ..label_param("x")
        };
        assert_eq!(p.label(DefaultStyle::Omit), "x: int");
        assert_eq!(p.label(DefaultStyle::Value), "x: int = 3");
        assert_eq!(p.label(DefaultStyle::Ellipsis), "x: int = ...");
    }

    #[test]
    fn test_label_variadic_prefixes() {
        let args = ParameterInfo {
            kind: ParameterKind::VarPositional,
            ..label_param("args")
        };
        let kwargs = ParameterInfo {
            kind: ParameterKind::VarKeyword,
            type_annotation: Some("Any".to_string()),
            ..label_param("kwargs")
        };
        for style in [
            DefaultStyle::Omit,
            DefaultStyle::Value,
            DefaultStyle::Ellipsis,
        ] {
            assert_eq!(args.label(style), "*args");
            assert_eq!(kwargs.label(style), "**kwargs: Any");
        }
    }

    #[test]
    fn test_label_keyword_and_positional_only_have_no_marker() {
        // The `/` and `*` separators are `render_params`' job, not the label's.
        let kw = ParameterInfo {
            kind: ParameterKind::KeywordOnly,
            ..label_param("k")
        };
        let pos = ParameterInfo {
            kind: ParameterKind::PositionalOnly,
            ..label_param("p")
        };
        assert_eq!(kw.label(DefaultStyle::Value), "k");
        assert_eq!(pos.label(DefaultStyle::Value), "p");
    }

    // ==================== ResolveError tests ====================

    // Diagnostic messages, CLI output and snapshots depend on this text, so
    // each variant is checked against the format string it replaced.

    #[test]
    fn test_resolve_error_display_invalid_format() {
        let target = "InvalidTarget";
        assert_eq!(
            ResolveError::InvalidFormat(target.to_string()).to_string(),
            format!("Invalid _target_ format: '{}'", target)
        );
    }

    #[test]
    fn test_resolve_error_display_unresolved_module() {
        let message = |module: &str| ResolveError::UnresolvedModule(module.to_string()).to_string();
        assert_eq!(message("no_such"), "Could not resolve module: 'no_such'");
        assert_eq!(
            message("package.no_such"),
            "No module or symbol 'no_such' in package 'package'"
        );
    }

    #[test]
    fn test_resolve_error_display_unresolved_symbol() {
        let error = ResolveError::UnresolvedSymbol {
            module: "my_module".to_string(),
            symbol: "Missing".to_string(),
        };
        assert_eq!(
            error.to_string(),
            format!(
                "Symbol '{}' not found in module '{}'",
                "Missing", "my_module"
            )
        );
    }

    // ==================== implicit_param tests ====================

    #[test]
    fn test_implicit_param_function() {
        let def = DefinitionInfo::Function(FunctionSignature {
            name: "my_func".to_string(),
            parameters: vec![ParameterInfo {
                name: "x".to_string(),
                kind: ParameterKind::PositionalOrKeyword,
                type_annotation: None,
                default_value: None,
            }],
            return_type: None,
            docstring: None,
            is_overloaded: false,
            is_uncertain: false,
            overloads: Vec::new(),
            range: SourceRange::default(),
        });
        assert_eq!(def.implicit_param(), None);
    }

    #[test]
    fn test_implicit_param_class_init() {
        let def = DefinitionInfo::Class(ClassInfo {
            name: "MyClass".to_string(),
            base_classes: vec![],
            docstring: None,
            init_signature: Some(FunctionSignature {
                name: "__init__".to_string(),
                parameters: vec![
                    ParameterInfo {
                        name: "self".to_string(),
                        kind: ParameterKind::PositionalOrKeyword,
                        type_annotation: None,
                        default_value: None,
                    },
                    ParameterInfo {
                        name: "value".to_string(),
                        kind: ParameterKind::PositionalOrKeyword,
                        type_annotation: None,
                        default_value: None,
                    },
                ],
                return_type: None,
                docstring: None,
                is_overloaded: false,
                is_uncertain: false,
                overloads: Vec::new(),
                range: SourceRange::default(),
            }),
            new_signature: None,
            all_bases_resolved: true,
            is_uncertain: false,
            has_uncertain_constructor: false,
            range: SourceRange::default(),
        });
        assert_eq!(def.implicit_param(), Some("self"));
    }

    #[test]
    fn test_implicit_param_class_init_non_conventional() {
        let def = DefinitionInfo::Class(ClassInfo {
            name: "MyClass".to_string(),
            base_classes: vec![],
            docstring: None,
            init_signature: Some(FunctionSignature {
                name: "__init__".to_string(),
                parameters: vec![ParameterInfo {
                    name: "this".to_string(),
                    kind: ParameterKind::PositionalOrKeyword,
                    type_annotation: None,
                    default_value: None,
                }],
                return_type: None,
                docstring: None,
                is_overloaded: false,
                is_uncertain: false,
                overloads: Vec::new(),
                range: SourceRange::default(),
            }),
            new_signature: None,
            all_bases_resolved: true,
            is_uncertain: false,
            has_uncertain_constructor: false,
            range: SourceRange::default(),
        });
        assert_eq!(def.implicit_param(), Some("this"));
    }

    #[test]
    fn test_implicit_param_class_no_init() {
        let def = DefinitionInfo::Class(ClassInfo {
            name: "MyClass".to_string(),
            base_classes: vec![],
            docstring: None,
            init_signature: None,
            new_signature: None,
            all_bases_resolved: true,
            is_uncertain: false,
            has_uncertain_constructor: false,
            range: SourceRange::default(),
        });
        assert_eq!(def.implicit_param(), None);
    }

    #[test]
    fn test_implicit_param_instance_method() {
        let def = DefinitionInfo::Method(MethodInfo {
            class_name: "MyClass".to_string(),
            method_name: "do_thing".to_string(),
            signature: FunctionSignature {
                name: "do_thing".to_string(),
                parameters: vec![ParameterInfo {
                    name: "self".to_string(),
                    kind: ParameterKind::PositionalOrKeyword,
                    type_annotation: None,
                    default_value: None,
                }],
                return_type: None,
                docstring: None,
                is_overloaded: false,
                is_uncertain: false,
                overloads: Vec::new(),
                range: SourceRange::default(),
            },
            is_classmethod: false,
            is_staticmethod: false,
        });
        assert_eq!(def.implicit_param(), None);
    }

    #[test]
    fn test_implicit_param_classmethod() {
        let def = DefinitionInfo::Method(MethodInfo {
            class_name: "MyClass".to_string(),
            method_name: "from_config".to_string(),
            signature: FunctionSignature {
                name: "from_config".to_string(),
                parameters: vec![ParameterInfo {
                    name: "cls".to_string(),
                    kind: ParameterKind::PositionalOrKeyword,
                    type_annotation: None,
                    default_value: None,
                }],
                return_type: None,
                docstring: None,
                is_overloaded: false,
                is_uncertain: false,
                overloads: Vec::new(),
                range: SourceRange::default(),
            },
            is_classmethod: true,
            is_staticmethod: false,
        });
        assert_eq!(def.implicit_param(), Some("cls"));
    }

    #[test]
    fn test_implicit_param_classmethod_non_conventional() {
        let def = DefinitionInfo::Method(MethodInfo {
            class_name: "MyClass".to_string(),
            method_name: "from_config".to_string(),
            signature: FunctionSignature {
                name: "from_config".to_string(),
                parameters: vec![ParameterInfo {
                    name: "klass".to_string(),
                    kind: ParameterKind::PositionalOrKeyword,
                    type_annotation: None,
                    default_value: None,
                }],
                return_type: None,
                docstring: None,
                is_overloaded: false,
                is_uncertain: false,
                overloads: Vec::new(),
                range: SourceRange::default(),
            },
            is_classmethod: true,
            is_staticmethod: false,
        });
        assert_eq!(def.implicit_param(), Some("klass"));
    }

    #[test]
    fn test_implicit_param_staticmethod() {
        let def = DefinitionInfo::Method(MethodInfo {
            class_name: "MyClass".to_string(),
            method_name: "helper".to_string(),
            signature: FunctionSignature {
                name: "helper".to_string(),
                parameters: vec![ParameterInfo {
                    name: "value".to_string(),
                    kind: ParameterKind::PositionalOrKeyword,
                    type_annotation: None,
                    default_value: None,
                }],
                return_type: None,
                docstring: None,
                is_overloaded: false,
                is_uncertain: false,
                overloads: Vec::new(),
                range: SourceRange::default(),
            },
            is_classmethod: false,
            is_staticmethod: true,
        });
        assert_eq!(def.implicit_param(), None);
    }

    #[test]
    fn test_implicit_param_abstractclassmethod() {
        use crate::python::test_support::{extract_definition_info, get_simple_test_dir, test_db};

        let definition = extract_definition_info(
            &test_db(),
            "class_methods.AbstractFactory.from_config",
            &[get_simple_test_dir()],
        )
        .unwrap();
        assert_eq!(definition.definition_info.implicit_param(), Some("cls"));
    }

    #[test]
    fn test_split_target() {
        assert_eq!(
            split_target("myproject.models.MyClass"),
            Some(("myproject.models", "MyClass"))
        );
    }

    #[test]
    fn test_split_target_short() {
        assert_eq!(split_target("module.Class"), Some(("module", "Class")));
    }

    #[test]
    fn test_split_target_invalid() {
        assert_eq!(split_target("InvalidTarget"), None);
    }

    #[test]
    fn test_split_target_deeply_nested() {
        assert_eq!(
            split_target("a.b.c.d.e.FinalClass"),
            Some(("a.b.c.d.e", "FinalClass"))
        );
    }
}
