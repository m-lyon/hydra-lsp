//! Tests for the merge of stored configs. The results were checked against Hydra 1.3.2.

use super::composition::test_support::{composed, context, json};
use super::test_support::Fixture;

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
    let frozen =
        |key: &str| format!("Could not change `{key}`: the structured config `Frozen` is frozen");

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
