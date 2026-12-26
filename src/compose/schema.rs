//! The types that a structured config gives its values, and the conversion of a value to them. It follows OmegaConf.

use std::fmt;
use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::system::SystemPathBuf;
use saphyr::ScalarStyle;
use tower_lsp::lsp_types::Range;

use super::interpolation::Interpolation;
use super::tree::{ComposedKind, ComposedMapping, ComposedNode, Source};
use super::value::as_override_value;
use crate::yaml::{ConfigScalar, Scalar};

/// A class, by the file that defines it and its name there.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClassRef {
    pub file: File,
    pub name: String,
}

/// A place in a Python file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonLocation {
    pub file: File,
    pub path: SystemPathBuf,
    pub range: Range,
}

/// A dataclass as OmegaConf reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredClass {
    pub location: PythonLocation,
    /// A mapping with the default of each field. A field with no default is `???`.
    pub node: ComposedNode,
    /// The class itself and its base classes.
    pub ancestors: Vec<ClassRef>,
    /// Whether it is a `@dataclass(frozen=True)`. OmegaConf makes its configs read-only.
    pub is_frozen: bool,
}

/// The type that a dataclass field declares for its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeHint {
    pub value_type: ValueType,
    pub optional: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueType {
    Any,
    Str,
    Int,
    Float,
    Bool,
    Bytes,
    Path,
    Enum(Arc<EnumClass>),
    List(Arc<TypeHint>),
    Dict(Arc<TypeHint>),
    Class(Arc<ClassRef>),
    Union(Arc<[ValueType]>),
    /// An annotation that hydrust does not read.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumClass {
    pub name: String,
    /// The value is `None` if it is not a literal integer.
    pub members: Vec<(String, Option<i64>)>,
}

impl TypeHint {
    pub fn any() -> Self {
        Self::required(ValueType::Any)
    }

    pub fn required(value_type: ValueType) -> Self {
        Self {
            value_type,
            optional: false,
        }
    }

    /// The type of each value of a list or a dict.
    pub(super) fn element(&self) -> Option<&TypeHint> {
        match &self.value_type {
            ValueType::List(element) | ValueType::Dict(element) => Some(element),
            _ => None,
        }
    }

    pub(super) fn class(&self) -> Option<&Arc<ClassRef>> {
        match &self.value_type {
            ValueType::Class(class) => Some(class),
            _ => None,
        }
    }

    /// Whether any value fits, as it is.
    pub(super) fn is_open(&self) -> bool {
        matches!(self.value_type, ValueType::Any | ValueType::Unknown)
    }

    pub(super) fn is_scalar(&self) -> bool {
        self.is_primitive() && !matches!(self.value_type, ValueType::Union(_))
    }

    pub(super) fn is_primitive(&self) -> bool {
        !self.is_open() && !self.is_container()
    }

    pub(super) fn is_container(&self) -> bool {
        matches!(
            self.value_type,
            ValueType::List(_) | ValueType::Dict(_) | ValueType::Class(_)
        )
    }
}

impl fmt::Display for TypeHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.optional && !self.is_open() {
            write!(f, "Optional[{}]", self.value_type)
        } else {
            self.value_type.fmt(f)
        }
    }
}

impl fmt::Display for ValueType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any | Self::Unknown => f.write_str("Any"),
            Self::Str => f.write_str("str"),
            Self::Int => f.write_str("int"),
            Self::Float => f.write_str("float"),
            Self::Bool => f.write_str("bool"),
            Self::Bytes => f.write_str("bytes"),
            Self::Path => f.write_str("Path"),
            Self::Enum(class) => f.write_str(&class.name),
            Self::List(element) => write!(f, "List[{element}]"),
            Self::Dict(element) => write!(f, "Dict[str, {element}]"),
            Self::Class(class) => f.write_str(&class.name),
            Self::Union(types) => {
                let names: Vec<String> = types.iter().map(ToString::to_string).collect();
                write!(f, "Union[{}]", names.join(", "))
            }
        }
    }
}

/// A value that OmegaConf does not convert to its declared type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mismatch {
    /// The keys from the value that was assigned to this one.
    pub(crate) path: Vec<String>,
    pub(crate) source: Source,
    pub(crate) value: String,
    pub(crate) expected: String,
}

/// Assigns values to declared types and collects the mismatches.
pub(crate) struct Assignment<'a> {
    /// Whether the first class is the second one or a subclass of it.
    pub(crate) is_subclass: &'a dyn Fn(&ClassRef, &ClassRef) -> bool,
    pub(crate) mismatches: Vec<Mismatch>,
    path: Vec<String>,
}

impl<'a> Assignment<'a> {
    pub(crate) fn new(is_subclass: &'a dyn Fn(&ClassRef, &ClassRef) -> bool) -> Self {
        Self {
            is_subclass,
            mismatches: Vec::new(),
            path: Vec::new(),
        }
    }

    /// `value` as the value of a node of the type `hint`. A value that does not fit is kept as
    /// it is.
    pub(crate) fn assign(&mut self, hint: &TypeHint, value: ComposedNode) -> ComposedNode {
        if hint.value_type == ValueType::Any {
            return value;
        }
        let source = value.source;
        let kind = self.converted(hint, value);
        ComposedNode {
            source,
            kind,
            hint: Some(hint.clone()),
        }
    }

    fn converted(&mut self, hint: &TypeHint, value: ComposedNode) -> ComposedKind {
        let ComposedNode { source, kind, .. } = value;
        match (&hint.value_type, kind) {
            (_, ComposedKind::Scalar(scalar)) => {
                if scalar.is_missing() || Interpolation::parse(&scalar.text).is_some() {
                    return ComposedKind::Scalar(scalar);
                }
                if scalar.config_value() == ConfigScalar::Null {
                    if !hint.optional && hint.value_type != ValueType::Unknown {
                        self.mismatch(hint, source, described_scalar(&scalar));
                    }
                    return ComposedKind::Scalar(scalar);
                }
                hint.value_type.convert(&scalar).unwrap_or_else(|| {
                    self.mismatch(hint, source, described_scalar(&scalar));
                    ComposedKind::Scalar(scalar)
                })
            }
            (ValueType::Any | ValueType::Unknown, kind) | (_, kind @ ComposedKind::Other) => kind,
            (ValueType::List(element), ComposedKind::Sequence(items)) => ComposedKind::Sequence(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| self.child(index.to_string(), element, item))
                    .collect(),
            ),
            (
                ValueType::Dict(element),
                ComposedKind::Mapping(mut mapping @ ComposedMapping { class: None, .. }),
            ) => {
                for entry in &mut mapping.entries {
                    entry.value = self.child(entry.key.clone(), element, entry.value.clone());
                }
                ComposedKind::Mapping(mapping)
            }
            (ValueType::Class(expected), ComposedKind::Mapping(mapping)) => {
                let fits = mapping
                    .class
                    .as_ref()
                    .is_some_and(|class| (self.is_subclass)(class, expected));
                if !fits {
                    self.mismatch(hint, source, described_mapping(&mapping));
                }
                ComposedKind::Mapping(mapping)
            }
            (_, ComposedKind::Mapping(mapping)) => {
                self.mismatch(hint, source, described_mapping(&mapping));
                ComposedKind::Mapping(mapping)
            }
            (_, ComposedKind::Sequence(items)) => {
                self.mismatch(hint, source, "a list".to_string());
                ComposedKind::Sequence(items)
            }
        }
    }

    fn child(&mut self, key: String, element: &TypeHint, value: ComposedNode) -> ComposedNode {
        self.path.push(key);
        let value = self.assign(element, value);
        self.path.pop();
        value
    }

    fn mismatch(&mut self, hint: &TypeHint, source: Source, value: String) {
        self.mismatches.push(Mismatch {
            path: self.path.clone(),
            source,
            value,
            expected: hint.to_string(),
        });
    }
}

/// `node` as a message names it.
pub(super) fn described(node: &ComposedNode) -> String {
    match &node.kind {
        ComposedKind::Scalar(scalar) => described_scalar(scalar),
        ComposedKind::Sequence(_) => "a list".to_string(),
        ComposedKind::Mapping(mapping) => described_mapping(mapping),
        ComposedKind::Other => "this value".to_string(),
    }
}

fn described_mapping(mapping: &ComposedMapping) -> String {
    match &mapping.class {
        Some(class) => format!("`{}`", class.name),
        None => "a mapping".to_string(),
    }
}

fn described_scalar(scalar: &Scalar) -> String {
    format!("`{}`", as_override_value(scalar))
}

impl ValueType {
    /// `scalar`, which has a value, as OmegaConf converts it to this type. `None` if it does not.
    fn convert(&self, scalar: &Scalar) -> Option<ComposedKind> {
        use ConfigScalar::*;
        let value = scalar.config_value();
        let same = || Some(ComposedKind::Scalar(scalar.clone()));
        match self {
            Self::Any => same(),
            // The type can convert the value.
            Self::Unknown => Some(ComposedKind::Other),
            Self::Str => match value {
                Str(_) => same(),
                Bool(true) => Some(string("True")),
                Bool(false) => Some(string("False")),
                Int(Some(value)) => Some(string(&value.to_string())),
                Int(None) => Some(string(&scalar.text)),
                Float => Some(match python_float(scalar) {
                    Some(value) => string(&float_text(value)),
                    None => ComposedKind::Other,
                }),
                Null => None,
            },
            Self::Int => match value {
                Int(_) => same(),
                Str(text) => python_int(text).map(|digits| plain(&digits)),
                _ => None,
            },
            Self::Float => match value {
                Float => same(),
                Int(Some(value)) => Some(float(value as f64)),
                Int(None) => Some(ComposedKind::Other),
                Str(text) => parse_python_float(text).map(float),
                _ => None,
            },
            Self::Bool => match value {
                Bool(_) => same(),
                Int(value) => Some(boolean(value != Some(0))),
                Str(text) => match python_int(text) {
                    Some(digits) => Some(boolean(
                        digits.contains(|digit| ('1'..='9').contains(&digit)),
                    )),
                    None => match text.to_lowercase().as_str() {
                        "yes" | "y" | "on" | "true" => Some(boolean(true)),
                        "no" | "n" | "off" | "false" => Some(boolean(false)),
                        _ => None,
                    },
                },
                _ => None,
            },
            Self::Bytes => None,
            // Hydra passes a `Path`, or a member of the enum.
            Self::Path => matches!(value, Str(_)).then_some(ComposedKind::Other),
            Self::Enum(class) => {
                let has_member = match value {
                    Str(text) => {
                        let prefix = format!("{}.", class.name);
                        let name = text.strip_prefix(&prefix).unwrap_or(text);
                        class.members.iter().any(|(member, _)| member == name)
                    }
                    Int(value) => class
                        .members
                        .iter()
                        .any(|(_, member)| member.is_none() || *member == value),
                    _ => false,
                };
                has_member.then_some(ComposedKind::Other)
            }
            Self::List(_) | Self::Dict(_) | Self::Class(_) => None,
            Self::Union(types) => types
                .iter()
                .any(|member| match member {
                    Self::Str => matches!(value, Str(_)),
                    Self::Int => matches!(value, Int(_)),
                    Self::Float => value == Float,
                    Self::Bool => matches!(value, Bool(_)),
                    Self::Bytes | Self::Path => false,
                    _ => true,
                })
                .then(same)
                .flatten(),
        }
    }
}

fn plain(text: &str) -> ComposedKind {
    ComposedKind::Scalar(Scalar {
        text: text.to_string(),
        style: ScalarStyle::Plain,
    })
}

pub(crate) fn string(text: &str) -> ComposedKind {
    ComposedKind::Scalar(Scalar {
        text: text.to_string(),
        style: ScalarStyle::SingleQuoted,
    })
}

pub(crate) fn boolean(value: bool) -> ComposedKind {
    plain(if value { "true" } else { "false" })
}

pub(crate) fn null() -> ComposedKind {
    plain("null")
}

pub(crate) fn integer(digits: &str) -> ComposedKind {
    plain(digits)
}

/// `value` as a YAML float.
pub(crate) fn float(value: f64) -> ComposedKind {
    if value.is_nan() {
        plain(".nan")
    } else if value.is_infinite() {
        plain(if value > 0.0 { ".inf" } else { "-.inf" })
    } else {
        plain(&float_text(value))
    }
}

/// `value` as Python's `repr` writes it.
fn float_text(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let magnitude = value.abs();
    if value == 0.0 || (1e-4..1e16).contains(&magnitude) {
        let text = value.to_string();
        return if text.contains('.') {
            text
        } else {
            format!("{text}.0")
        };
    }
    let text = format!("{value:e}");
    let (digits, exponent) = text.split_once('e').expect("an exponent");
    let (sign, exponent) = match exponent.strip_prefix('-') {
        Some(exponent) => ('-', exponent),
        None => ('+', exponent),
    };
    format!("{digits}e{sign}{exponent:0>2}")
}

/// The value of a YAML float. `None` for a base-60 float.
fn python_float(scalar: &Scalar) -> Option<f64> {
    let text = scalar.text.replace('_', "").to_lowercase();
    let digits = text.trim_start_matches(['+', '-']);
    match digits {
        ".inf" if text.starts_with('-') => Some(f64::NEG_INFINITY),
        ".inf" => Some(f64::INFINITY),
        ".nan" => Some(f64::NAN),
        _ => text.parse().ok(),
    }
}

/// The digits of `int(text)`.
fn python_int(text: &str) -> Option<String> {
    let text = text.trim();
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let is_number = !digits.is_empty()
        && digits
            .split('_')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    if !is_number {
        return None;
    }
    let digits = digits.replace('_', "");
    // YAML reads a leading `0` as octal.
    let digits = digits.trim_start_matches('0');
    Some(match digits {
        "" => "0".to_string(),
        _ if text.starts_with('-') => format!("-{digits}"),
        _ => digits.to_string(),
    })
}

/// The value of `float(text)`.
fn parse_python_float(text: &str) -> Option<f64> {
    let text = text.trim();
    let between_digits = |index: usize| {
        let digit = |index: Option<usize>| {
            index
                .and_then(|index| text.as_bytes().get(index))
                .is_some_and(u8::is_ascii_digit)
        };
        digit(index.checked_sub(1)) && digit(Some(index + 1))
    };
    text.match_indices('_')
        .all(|(index, _)| between_digits(index))
        .then(|| text.replace('_', "").parse().ok())
        .flatten()
}
