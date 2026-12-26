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
    /// The defaults that a subclass gets for a field that it declares again with no value.
    pub attributes: ComposedMapping,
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

// The results were checked against Hydra 1.3.2.
#[cfg(test)]
mod tests {
    use crate::compose::composition::test_support::{composed, context, json};
    use crate::compose::test_support::Fixture;

    const APP: &str = r#"from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import Any, Dict, List, Optional
from hydra.core.config_store import ConfigStore
from omegaconf import MISSING


class Color(Enum):
    RED = 1
    GREEN: int = 2
    PINK: int


@dataclass
class DB:
    port: int = 3306
    host: str = MISSING


@dataclass
class Replica(DB):
    lag: Optional[int] = None


@dataclass
class Main:
    n: int = 1
    x: float = 0.5
    flag: bool = False
    name: str = "a"
    color: Color = Color.RED
    out: Path = Path("a/b")
    opt: Optional[int] = None
    ns: List[int] = field(default_factory=lambda: [1])
    ports: Dict[str, int] = field(default_factory=dict)
    db: DB = field(default_factory=DB)
    dbs: Dict[str, DB] = field(default_factory=dict)
    free: Any = 1


cs = ConfigStore.instance()
cs.store(name="base", node=Main)
cs.store(group="db", name="replica", node=Replica)
cs.store(group="db", name="other", node=Main)
cs.store(name="plain", node={"a": 1, "b": {"c": [1, None]}, "color": Color.RED})
"#;

    const SELECTED: &str = "defaults:\n  - base\n  - _self_\n";

    /// The value of the top-level key `key`, or the errors of the launch.
    fn composed_value(config: &str, overrides: &[&str], key: &str) -> String {
        let fixture = Fixture::new();
        fixture.write("app.py", APP);
        fixture.write("conf/config.yaml", config);
        let composition = composed(&fixture, "config", overrides);
        assert_eq!(composition.unknown, [], "{config}");
        assert_eq!(composition.not_composed, None, "{config}");

        let launch = context(&fixture, "config", overrides);
        let errors: Vec<String> = composition
            .errors
            .iter()
            .map(|error| error.message(&launch.overrides))
            .collect();
        if errors.is_empty() {
            composition
                .get_path(&[key])
                .map_or("absent".to_string(), json)
        } else {
            errors.join("\n")
        }
    }

    #[test]
    fn a_yaml_value_is_converted_to_the_type_of_the_field() {
        for (yaml, key, expected) in [
            ("n: '2'", "n", "2"),
            (
                "n: 1.5",
                "n",
                "Hydra rejects this runtime context: `n` has the type `int`, which does not accept `1.5`",
            ),
            (
                "n: null",
                "n",
                "Hydra rejects this runtime context: `n` has the type `int`, which does not accept `null`",
            ),
            ("n: ???", "n", "1"),
            ("n: ${x}", "n", "\"${x}\""),
            ("x: 1", "x", "1.0"),
            ("flag: yes", "flag", "true"),
            ("flag: 2", "flag", "true"),
            ("name: 5", "name", "\"5\""),
            (
                "name: [a]",
                "name",
                "Hydra rejects this runtime context: `name` has the type `str`, which does not accept a list",
            ),
            ("color: 1", "color", "\"<other>\""),
            ("color: GREEN", "color", "\"<other>\""),
            ("color: 2", "color", "\"<other>\""),
            (
                "color: PINK",
                "color",
                "Hydra rejects this runtime context: `color` has the type `Color`, which does not accept `PINK`",
            ),
            (
                "color: BLUE",
                "color",
                "Hydra rejects this runtime context: `color` has the type `Color`, which does not accept `BLUE`",
            ),
            ("out: c", "out", "\"<other>\""),
            ("opt: null", "opt", "null"),
            (
                "opt: x",
                "opt",
                "Hydra rejects this runtime context: `opt` has the type `Optional[int]`, which does not accept `x`",
            ),
            ("free: {a: [1]}", "free", "{\"a\":[1]}"),
        ] {
            assert_eq!(
                composed_value(&format!("{SELECTED}{yaml}\n"), &[], key),
                expected,
                "{yaml}"
            );
        }
    }

    #[test]
    fn a_yaml_container_is_checked_against_the_type_of_the_field() {
        for (yaml, key, expected) in [
            ("ns: ['2', 3]", "ns", "[2,3]"),
            (
                "ns: [x]",
                "ns",
                "Hydra rejects this runtime context: `ns.0` has the type `int`, which does not accept `x`",
            ),
            (
                "ns: 3",
                "ns",
                "Hydra rejects this runtime context: `ns` has the type `List[int]`, which does not accept `3`",
            ),
            ("ports: {a: '1'}", "ports", "{\"a\":1}"),
            (
                "ports: {a: b}",
                "ports",
                "Hydra rejects this runtime context: `ports.a` has the type `int`, which does not accept `b`",
            ),
            (
                "db: {port: 1, host: h}",
                "db",
                "{\"port\":1,\"host\":\"h\"}",
            ),
            (
                "db: {prt: 1}",
                "db",
                "Hydra rejects this runtime context: `db.prt` is not in the structured config `DB`",
            ),
            (
                "db: 3",
                "db",
                "Hydra rejects this runtime context: `db` has the type `DB`, which does not accept `3`",
            ),
            (
                "db: null",
                "db",
                "Hydra rejects this runtime context: `db` has the type `DB`, which does not accept `null`",
            ),
            (
                "dbs: {a: {port: 1}}",
                "dbs",
                "{\"a\":{\"port\":1,\"host\":\"???\"}}",
            ),
            (
                "dbs: {a: {prt: 1}}",
                "dbs",
                "Hydra rejects this runtime context: `dbs.a.prt` is not in the structured config `DB`",
            ),
        ] {
            assert_eq!(
                composed_value(&format!("{SELECTED}{yaml}\n"), &[], key),
                expected,
                "{yaml}"
            );
        }
    }

    #[test]
    fn an_override_is_checked_against_the_dataclass() {
        for (text, key, expected) in [
            ("n=2", "n", "2"),
            (
                "n=x",
                "n",
                "Hydra rejects the override `n=x`: `n` has the type `int`, which does not accept `x`",
            ),
            (
                "++n=x",
                "n",
                "Hydra rejects the override `++n=x`: `n` has the type `int`, which does not accept `x`",
            ),
            ("+new=1", "new", "1"),
            ("~n", "n", "absent"),
            ("ns=[4]", "ns", "[4]"),
            (
                "ns=[x]",
                "ns",
                "Hydra rejects the override `ns=[x]`: `ns.0` has the type `int`, which does not accept `x`",
            ),
            ("db.port=1", "db", "{\"port\":1,\"host\":\"???\"}"),
            (
                "db.prt=1",
                "db",
                "Hydra rejects the override `db.prt=1`: Could not override `db.prt`: the config has no such key. To add the key, use `+db.prt=1`",
            ),
            (
                "+db.prt=1",
                "db",
                "{\"port\":3306,\"host\":\"???\",\"prt\":1}",
            ),
            (
                "~db.port",
                "db",
                "Hydra rejects the override `~db.port`: Could not delete `db.port`: it is in the structured config `DB`",
            ),
        ] {
            assert_eq!(composed_value(SELECTED, &[text], key), expected, "{text}");
        }
    }

    #[test]
    fn stored_configs_merge_with_each_other() {
        let replica = "defaults:\n  - base\n  - db: replica\n";
        assert_eq!(
            composed_value(replica, &["db.lag=1"], "db"),
            "{\"port\":3306,\"host\":\"???\",\"lag\":1}"
        );
        let other = "defaults:\n  - base\n  - db: other\n";
        assert_eq!(
            composed_value(other, &[], "db"),
            "Hydra rejects this runtime context: `db` has the type `DB`, which does not accept `Main`"
        );
        let plain = "defaults:\n  - plain\n  - _self_\nb: {d: 1}\na: x\n";
        assert_eq!(composed_value(plain, &[], "a"), "\"x\"");
        assert_eq!(composed_value(plain, &[], "b"), "{\"c\":[1,null],\"d\":1}");
    }

    #[test]
    fn a_field_declared_again_with_no_value_keeps_the_default_of_the_base_class() {
        const INHERITED: &str = r#"from dataclasses import dataclass, field
from typing import List
from hydra.core.config_store import ConfigStore


@dataclass
class Base:
    a: int = 1
    b: int = field(default=2)
    c: int = 3
    d: List[int] = field(default_factory=lambda: [4])
    e: int = 5


@dataclass
class Middle(Base):
    c: int = field(default_factory=lambda: 6)
    e: int = 7


@dataclass(kw_only=True)
class Main(Middle):
    a: float
    b: int
    c: int
    d: List[int]
    e: int
    f: int


ConfigStore.instance().store(name="base", node=Main)
"#;
        let fixture = Fixture::new();
        fixture.write("app.py", INHERITED);
        fixture.write("conf/config.yaml", SELECTED);
        let composition = composed(&fixture, "config", &[]);
        let value = |key: &str| composition.get_path(&[key]).map(json).unwrap();
        assert_eq!(
            ["a", "b", "c", "d", "e", "f"].map(value),
            ["1.0", "2", "3", "\"???\"", "7", "\"???\""]
        );
    }

    /// Hydra rejects each change to a frozen dataclass, also to the same value.
    #[test]
    fn a_frozen_dataclass_accepts_no_change() {
        const FROZEN: &str = r#"from dataclasses import dataclass, field
from typing import Dict, List, Optional
from hydra.core.config_store import ConfigStore


@dataclass
class Plain:
    x: int = 1


@dataclass(frozen=True)
class Frozen:
    lr: float = 0.1
    tags: List[int] = field(default_factory=lambda: [1])
    plain: Plain = field(default_factory=Plain)


@dataclass
class Main:
    epochs: int = 10
    inner: Frozen = field(default_factory=Frozen)
    opt: Optional[Frozen] = None
    each: Dict[str, Frozen] = field(default_factory=dict)
    items: List[Frozen] = field(default_factory=list)


cs = ConfigStore.instance()
cs.store(name="base", node=Main)
cs.store(name="frozen", node=Frozen)
cs.store(group="inner", name="other", node=Frozen)
cs.store(group="g", name="a", node=Frozen)
"#;
        let errors = |config: &str, overrides: &[&str]| -> Vec<String> {
            let fixture = Fixture::new();
            fixture.write("app.py", FROZEN);
            fixture.write("conf/config.yaml", config);
            fixture.write("conf/g/a.yaml", "lr: 5\n");
            let composition = composed(&fixture, "config", overrides);
            assert_eq!(composition.unknown, [], "{config}");
            let launch = context(&fixture, "config", overrides);
            let errors = composition.errors.iter();
            errors
                .map(|error| error.message(&launch.overrides))
                .collect()
        };
        let frozen = |key: &str| {
            format!("Could not change `{key}`: the structured config `Frozen` is frozen")
        };

        for (content, key) in [
            ("inner: {lr: 1}", "inner.lr"),
            ("inner: {lr: 0.1}", "inner.lr"),
            ("inner: {tags: [2]}", "inner.tags"),
            ("inner: {plain: {x: 2}}", "inner.plain.x"),
            ("opt: {lr: 1}", "opt.lr"),
            ("each: {k: {lr: 1}}", "each.k.lr"),
        ] {
            assert_eq!(
                errors(&format!("{SELECTED}{content}\n"), &[]),
                [format!(
                    "Hydra rejects this runtime context: {}",
                    frozen(key)
                )],
                "{content}"
            );
        }
        for accepted in [
            "epochs: 20",
            "inner: {}",
            "inner: {lr: ???}",
            "opt: {}",
            "each: {k: {}}",
            "items: [{lr: 1}]",
        ] {
            assert_eq!(
                errors(&format!("{SELECTED}{accepted}\n"), &[]),
                [""; 0],
                "{accepted}"
            );
        }
        for (item, key) in [
            ("inner.lr=1", "inner.lr"),
            ("++inner.new=1", "inner.new"),
            ("inner.tags=[2]", "inner.tags"),
            ("inner.plain.x=2", "inner.plain.x"),
            ("~inner.lr", "inner.lr"),
        ] {
            assert_eq!(
                errors(SELECTED, &[item]),
                [format!(
                    "Hydra rejects the override `{item}`: {}",
                    frozen(key)
                )]
            );
        }
        for accepted in ["epochs=20", "~epochs", "inner={}"] {
            assert_eq!(errors(SELECTED, &[accepted]), [""; 0], "{accepted}");
        }

        // The dataclass at the root, and one that merges onto itself.
        let root = "defaults:\n  - frozen\n  - _self_\nlr: 1\n";
        assert_eq!(errors(root, &[]).len(), 1);
        let twice = "defaults:\n  - base\n  - inner: other\n";
        assert_eq!(errors(twice, &[]).len(), 1);
        // A file fills the stored config with its path, and nothing changes it later.
        let filled = "defaults:\n  - g: a\n  - _self_\n";
        assert_eq!(errors(filled, &[]), [""; 0]);
        assert_eq!(errors(&format!("{filled}g: {{lr: 2}}\n"), &[]).len(), 1);
    }
}
