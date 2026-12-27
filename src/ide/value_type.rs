//! The ty types of the values Hydra passes for a node's arguments.

use ty_module_resolver::ModuleName;
use ty_python_semantic::ProgramEnvironment;
use ty_python_semantic::embed::{
    ArgValue, dict_of_str_unknown, float_instance, instance_of, int_literal, list_of_unknown,
    module_member, str_instance, str_literal,
};
use ty_python_semantic::types::{Type, UnionType};

use crate::config::{ResolverType, resolver_type};
use crate::python::environment::{PythonConfig, resolver_environment};
use crate::python::location::ClassRef;
use crate::python::modules::module_name;
use crate::yaml::{ConfigScalar, ConfigValue, ConvertMode, MISSING, whole_interpolation};

/// The OmegaConf containers a list or mapping is passed as under `_convert_: none`.
pub(super) struct ContainerTypes<'db> {
    /// `omegaconf.ListConfig` and `omegaconf.DictConfig`, or `Unknown` when omegaconf does not
    /// resolve.
    list_config: Type<'db>,
    dict_config: Type<'db>,
    python: PythonConfig,
}

/// A container Hydra passes as an OmegaConf config rather than a plain `list` or `dict`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigContainer {
    ListConfig,
    DictConfig,
    /// A structured config. This `_convert_` mode passes a value that fits.
    Structured(ConvertMode),
}

impl<'db> ContainerTypes<'db> {
    pub(super) fn new(
        db: &'db dyn ty_python_semantic::Db,
        env: &ProgramEnvironment<'db>,
        python: PythonConfig,
    ) -> Self {
        let config = |class| {
            let omegaconf = ModuleName::new_static("omegaconf")?;
            instance_of(db, env, module_member(db, env, &omegaconf, &[class])?)
        };
        ContainerTypes {
            list_config: config("ListConfig").unwrap_or_else(Type::unknown),
            dict_config: config("DictConfig").unwrap_or_else(Type::unknown),
            python,
        }
    }

    /// An instance of the dataclass `class`.
    fn instance(
        &self,
        db: &'db dyn ty_python_semantic::Db,
        env: &ProgramEnvironment<'db>,
        class: &ClassRef,
    ) -> Option<Type<'db>> {
        let module = module_name(db, class.file, resolver_environment(db, self.python))?;
        instance_of(db, env, module_member(db, env, &module, &[&class.name])?)
    }

    pub(super) fn config_container(&self, ty: Type<'db>) -> Option<ConfigContainer> {
        if ty.is_unknown() {
            None
        } else if ty == self.list_config {
            Some(ConfigContainer::ListConfig)
        } else if ty == self.dict_config {
            Some(ConfigContainer::DictConfig)
        } else {
            None
        }
    }
}

/// The value Hydra passes for `value`, as ty types it: a type, or a list or dict whose type ty
/// infers in the context of the parameter it is passed to.
///
/// `child` gives the type a nested `_target_` node instantiates to, by its index in
/// `ParsedContent::hydra_objects`. A `convert` or `recursive` of `None` is not known.
pub(super) fn argument_value<'db>(
    db: &'db dyn ty_python_semantic::Db,
    env: &ProgramEnvironment<'db>,
    containers: &ContainerTypes<'db>,
    value: &ConfigValue,
    convert: Option<ConvertMode>,
    recursive: Option<bool>,
    child: &impl Fn(usize) -> Type<'db>,
) -> ArgValue<'db> {
    let nested = |value| argument_value(db, env, containers, value, convert, recursive, child);
    match value {
        ConfigValue::Mapping { .. } if recursive.is_none() && value.has_target() => {
            ArgValue::Type(Type::unknown())
        }
        ConfigValue::Mapping { node, .. } if recursive == Some(true) && value.has_target() => {
            // A `_target_` that is not a string is not parsed as a node.
            ArgValue::Type(node.map_or_else(Type::unknown, child))
        }
        ConfigValue::Mapping { .. } | ConfigValue::Sequence(_) if convert.is_none() => {
            ArgValue::Type(Type::unknown())
        }
        ConfigValue::Mapping {
            dataclass: Some(class),
            ..
        } if convert == Some(ConvertMode::Object) => {
            let instance = containers.instance(db, env, class);
            ArgValue::Type(instance.unwrap_or_else(Type::unknown))
        }
        ConfigValue::Mapping {
            dataclass: Some(_), ..
        } if convert == Some(ConvertMode::Partial) => ArgValue::Type(containers.dict_config),
        ConfigValue::Mapping { .. } if convert == Some(ConvertMode::None) => {
            ArgValue::Type(containers.dict_config)
        }
        ConfigValue::Sequence(_) if convert == Some(ConvertMode::None) => {
            ArgValue::Type(containers.list_config)
        }
        ConfigValue::Mapping { entries, .. } => ArgValue::Dict(
            entries
                .iter()
                .map(|(key, value)| (str_literal(db, key), nested(value)))
                .collect(),
        ),
        ConfigValue::Sequence(items) => ArgValue::List(items.iter().map(nested).collect()),
        ConfigValue::Scalar(scalar) => ArgValue::Type(match resolver_type(&scalar.text) {
            Some(resolved) => type_of_resolved(db, env, containers, resolved, convert),
            None => scalar_type(db, env, scalar.config_value()),
        }),
        ConfigValue::Other => ArgValue::Type(Type::unknown()),
    }
}

fn type_of_resolved<'db>(
    db: &'db dyn ty_python_semantic::Db,
    env: &ProgramEnvironment<'db>,
    containers: &ContainerTypes<'db>,
    resolved: ResolverType,
    convert: Option<ConvertMode>,
) -> Type<'db> {
    let text = str_instance(db, env);
    match (resolved, convert) {
        (ResolverType::Str, _) => text,
        (ResolverType::OptionalStr, _) => {
            UnionType::from_two_elements(db, env, text, Type::none(db, env))
        }
        (_, None) => Type::unknown(),
        (ResolverType::List, Some(ConvertMode::None)) => containers.list_config,
        (ResolverType::List, _) => list_of_unknown(db, env),
        (ResolverType::Mapping, Some(ConvertMode::None)) => containers.dict_config,
        (ResolverType::Mapping, _) => dict_of_str_unknown(db, env),
    }
}

fn scalar_type<'db>(
    db: &'db dyn ty_python_semantic::Db,
    env: &ProgramEnvironment<'db>,
    scalar: ConfigScalar<'_>,
) -> Type<'db> {
    match scalar {
        ConfigScalar::Null => Type::none(db, env),
        ConfigScalar::Bool(value) => Type::bool_literal(value),
        ConfigScalar::Int(Some(value)) => int_literal(value),
        ConfigScalar::Int(None) => ModuleName::new_static("builtins")
            .and_then(|builtins| module_member(db, env, &builtins, &["int"]))
            .and_then(|int| instance_of(db, env, int))
            .unwrap_or_else(Type::unknown),
        ConfigScalar::Float => float_instance(db, env),
        ConfigScalar::Str(text) if text == MISSING || whole_interpolation(text).is_some() => {
            Type::unknown()
        }
        ConfigScalar::Str(text) if text.contains("${") => str_instance(db, env),
        ConfigScalar::Str(text) => str_literal(db, text),
    }
}
#[cfg(test)]
mod tests {
    use saphyr::ScalarStyle;
    use ty_python_semantic::embed::literal_type;

    use super::*;
    use crate::database::HydraDatabase;
    use crate::python::environment::program;
    use crate::python::test_support::{canonicalize, system_path, test_db, write_file};
    use crate::yaml::{Scalar, TARGET_KEY};

    fn database(workspace: &std::path::Path) -> (HydraDatabase, PythonConfig) {
        let mut db = test_db();
        let config = PythonConfig::frozen(
            &db,
            system_path(workspace),
            Some("/nonexistent/python".into()),
        );
        db.set_python_config(config);
        (db, config)
    }

    fn scalar(text: &str, style: ScalarStyle) -> ConfigValue {
        ConfigValue::Scalar(Scalar {
            text: text.to_string(),
            style,
        })
    }

    fn plain(text: &str) -> ConfigValue {
        scalar(text, ScalarStyle::Plain)
    }

    fn sequence(items: Vec<ConfigValue>) -> ConfigValue {
        ConfigValue::Sequence(items.into())
    }

    fn mapping(entries: Vec<(&str, ConfigValue)>, node: Option<usize>) -> ConfigValue {
        ConfigValue::Mapping {
            entries: entries
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
            node,
            dataclass: None,
        }
    }

    fn target(node: Option<usize>) -> ConfigValue {
        mapping(vec![(TARGET_KEY, plain("pkg.f")), ("x", plain("1"))], node)
    }

    /// The displayed type of `value` under `convert` and `recursive`, with a nested node
    /// typed as `float`, as ty infers it with no parameter type to fit.
    fn display(
        (db, config): &(HydraDatabase, PythonConfig),
        value: &ConfigValue,
        convert: ConvertMode,
        recursive: bool,
    ) -> String {
        let env = ProgramEnvironment::from_program(program(db, *config));
        let containers = ContainerTypes::new(db, &env, *config);
        let child = |_| float_instance(db, &env);
        let (convert, recursive) = (Some(convert), Some(recursive));
        let value = argument_value(db, &env, &containers, value, convert, recursive, &child);
        literal_type(db, &env, &value, None)
            .display(db, &env)
            .to_string()
    }

    fn omegaconf_workspace() -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        write_file(
            &tmp.path().join("omegaconf/__init__.py"),
            "class ListConfig: ...\nclass DictConfig: ...\n",
        );
        tmp
    }

    #[test]
    fn scalars() {
        let tmp = omegaconf_workspace();
        let db = database(&canonicalize(tmp.path()));
        let none = ConvertMode::None;
        for (value, expected) in [
            (plain("~"), "None"),
            (plain(""), "None"),
            (plain("yes"), "Literal[True]"),
            (plain("off"), "Literal[False]"),
            (plain("017"), "Literal[15]"),
            (plain("99999999999999999999"), "int"),
            (plain("1e5"), "float*"),
            (plain("0o17"), "Literal[\"0o17\"]"),
            (plain("adam"), "Literal[\"adam\"]"),
            (scalar("yes", ScalarStyle::DoubleQuoted), "Literal[\"yes\"]"),
            (scalar("017", ScalarStyle::SingleQuoted), "Literal[\"017\"]"),
            (plain("${model.width}"), "Unknown"),
            (plain("${oc.env:HOME,${x}}"), "str"),
            (plain("${oc.env:HOME,null}"), "str | None"),
            (plain("${oc.dict.keys:x}"), "ListConfig"),
            (plain("${oc.create:{a: 1}}"), "DictConfig"),
            (plain("${gpus:}"), "Unknown"),
            (scalar("${x}", ScalarStyle::DoubleQuoted), "Unknown"),
            (plain("run_${x}"), "str"),
            (plain("${x}_${y}"), "str"),
            (plain("???"), "Unknown"),
            // A tagged scalar.
            (ConfigValue::Other, "Unknown"),
        ] {
            assert_eq!(display(&db, &value, none, true), expected, "{value:?}");
        }
    }

    #[test]
    fn containers_follow_convert() {
        let tmp = omegaconf_workspace();
        let db = database(&canonicalize(tmp.path()));
        let list = sequence(vec![plain("1"), plain("2")]);
        let map = mapping(vec![("a", plain("1"))], None);
        for (convert, expected_list, expected_map) in [
            (ConvertMode::None, "ListConfig", "DictConfig"),
            (ConvertMode::Partial, "list[int]", "dict[str, int]"),
            (ConvertMode::Object, "list[int]", "dict[str, int]"),
            (ConvertMode::All, "list[int]", "dict[str, int]"),
        ] {
            assert_eq!(display(&db, &list, convert, true), expected_list);
            assert_eq!(display(&db, &map, convert, true), expected_map);
        }
    }

    #[test]
    fn container_elements() {
        let tmp = omegaconf_workspace();
        let db = database(&canonicalize(tmp.path()));
        let all = ConvertMode::All;
        for (value, expected) in [
            (sequence(vec![]), "list[Unknown]"),
            (
                sequence(vec![plain("1"), plain("a"), plain("~")]),
                "list[int | str | None]",
            ),
            (
                sequence(vec![plain("1"), plain("${x}"), plain("???")]),
                "list[int | Unknown]",
            ),
            (
                sequence(vec![sequence(vec![plain("1")])]),
                "list[list[int]]",
            ),
            (
                mapping(vec![("a", sequence(vec![plain("1.5")]))], None),
                "dict[str, list[float]]",
            ),
            // Nested `_target_` mappings are built.
            (
                sequence(vec![target(Some(1)), target(Some(2))]),
                "list[float]",
            ),
        ] {
            assert_eq!(display(&db, &value, all, true), expected, "{value:?}");
        }
        // Under `_convert_: none`, nested lists are `ListConfig`s too, but the outer one is
        // all that is passed.
        let nested = sequence(vec![sequence(vec![plain("1")])]);
        assert_eq!(display(&db, &nested, ConvertMode::None, true), "ListConfig");
    }

    #[test]
    fn containers_without_omegaconf_are_unknown() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let db = database(&canonicalize(tmp.path()));
        let list = sequence(vec![plain("1")]);
        assert_eq!(display(&db, &list, ConvertMode::None, true), "Unknown");
        assert_eq!(
            display(&db, &mapping(vec![], None), ConvertMode::None, true),
            "Unknown"
        );
        assert_eq!(display(&db, &list, ConvertMode::All, true), "list[int]");
    }

    #[test]
    fn nested_targets() {
        let tmp = omegaconf_workspace();
        let db = database(&canonicalize(tmp.path()));
        let nested = target(Some(1));
        assert_eq!(display(&db, &nested, ConvertMode::None, true), "float*");
        // Not instantiated under `_recursive_: false`, in a list either.
        assert_eq!(
            display(&db, &nested, ConvertMode::None, false),
            "DictConfig"
        );
        assert_eq!(
            display(&db, &nested, ConvertMode::All, false),
            "dict[str, str | int]"
        );
        assert_eq!(
            display(&db, &sequence(vec![nested]), ConvertMode::All, false),
            "list[dict[str, str | int]]"
        );
        // A `_target_` mapping hydrust did not parse as a node.
        assert_eq!(
            display(&db, &target(None), ConvertMode::None, true),
            "Unknown"
        );
    }

    #[test]
    fn config_containers() {
        let tmp = omegaconf_workspace();
        let (db, config) = database(&canonicalize(tmp.path()));
        let env = ProgramEnvironment::from_program(program(&db, config));
        let containers = ContainerTypes::new(&db, &env, config);
        assert_eq!(
            containers.config_container(containers.list_config),
            Some(ConfigContainer::ListConfig)
        );
        assert_eq!(
            containers.config_container(containers.dict_config),
            Some(ConfigContainer::DictConfig)
        );
        assert_eq!(containers.config_container(str_instance(&db, &env)), None);

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let (db, config) = database(&canonicalize(tmp.path()));
        let env = ProgramEnvironment::from_program(program(&db, config));
        let containers = ContainerTypes::new(&db, &env, config);
        assert_eq!(containers.config_container(Type::unknown()), None);
    }
}
