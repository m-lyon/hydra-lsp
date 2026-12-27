//! Type-checking the call each `_target_` node makes, with ty.

use std::sync::Arc;

use tracing::debug;
use ty_module_resolver::ModuleName;
use ty_python_semantic::ProgramEnvironment;
use ty_python_semantic::embed::{
    Arg, ArgValue, ArgumentTypeError, check_call, check_partial_call, literal_type, module_member,
};
use ty_python_semantic::types::Type;

use super::definition::{TargetString, resolved_definition};
use super::environment::{PythonConfig, program};
use super::model::DefinitionInfo;
use super::value_type::{ContainerTypes, argument_value};
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{ConfigValue, ConvertMode, HydraObject, InstantiateDefaults};

pub use super::value_type::ConfigContainer;

/// An argument whose value does not have a type its parameter accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgumentTypeMismatch {
    /// The index of the argument in `HydraObject::parameters`.
    pub argument: usize,
    pub parameter: Option<String>,
    pub expected: String,
    pub found: String,
    /// The OmegaConf config the value is passed as, when another `_convert_` mode passes a
    /// value that fits the parameter.
    pub config_container: Option<ConfigContainer>,
}

/// The result of type-checking one node's call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetCallCheck {
    pub callable: String,
    pub mismatches: Vec<ArgumentTypeMismatch>,
    pub no_matching_overload: bool,
}

/// The call checks of a document's nodes, by their index in `ParsedContent::hydra_objects`.
///
/// Uses `Arc` + pointer equality, like `DefinitionResult`.
#[derive(Clone)]
pub struct DocumentCallChecks {
    inner: Arc<Vec<Option<TargetCallCheck>>>,
}

impl DocumentCallChecks {
    /// The check of the node at `index`, or `None` if its target did not resolve.
    pub fn get(&self, index: usize) -> Option<&TargetCallCheck> {
        self.inner.get(index)?.as_ref()
    }
}

impl PartialEq for DocumentCallChecks {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for DocumentCallChecks {}

/// Type-check the call of every node in `doc` whose `_target_` resolves.
///
/// Nested nodes are checked before the nodes they are arguments of, so a parent sees the
/// type each child builds. `defaults` gives the `_convert_` and `_recursive_` of nodes the
/// file does not set them for.
#[salsa::tracked(returns(clone), no_eq, lru = 512)]
pub fn call_checks(
    db: &dyn ty_python_semantic::Db,
    doc: Document,
    config: PythonConfig,
    defaults: InstantiateDefaults,
) -> DocumentCallChecks {
    debug!("call_checks: executing (cache miss)");
    let parsed = parsed_yaml(db, doc);
    let objects = match parsed.result() {
        Ok(content) => content.hydra_objects.as_slice(),
        Err(_) => &[],
    };
    check_calls(db, config, defaults, objects)
}

/// [`call_checks`] for the nodes `objects`, with each node's children after it.
pub(crate) fn check_calls(
    db: &dyn ty_python_semantic::Db,
    config: PythonConfig,
    defaults: InstantiateDefaults,
    objects: &[HydraObject],
) -> DocumentCallChecks {
    let env = ProgramEnvironment::from_program(program(db, config));
    let checker = CallChecker {
        db,
        env: &env,
        containers: ContainerTypes::new(db, &env, config),
        config,
        defaults,
    };

    // A node's own index is always lower than its children's.
    let mut built = vec![Type::unknown(); objects.len()];
    let mut checks = vec![None; objects.len()];
    for (index, object) in objects.iter().enumerate().rev() {
        let Some((check, return_type)) = checker.check(object, &built) else {
            continue;
        };
        if !object.args_are_unknown() && !object.partial_is_unknown() {
            built[index] = return_type;
        }
        checks[index] = Some(check);
    }

    DocumentCallChecks {
        inner: Arc::new(checks),
    }
}

struct CallChecker<'a, 'db> {
    db: &'db dyn ty_python_semantic::Db,
    env: &'a ProgramEnvironment<'db>,
    containers: ContainerTypes<'db>,
    config: PythonConfig,
    defaults: InstantiateDefaults,
}

impl<'db> CallChecker<'_, 'db> {
    /// Check the call of `object`, and give the type that it returns. `built` has the type that
    /// each node after `object` builds. `None` if the target does not resolve.
    fn check(
        &self,
        object: &HydraObject,
        built: &[Type<'db>],
    ) -> Option<(TargetCallCheck, Type<'db>)> {
        let (db, env) = (self.db, self.env);
        let (callable, name) = target_callable(db, env, self.config, object)?;
        let convert = object.convert_mode(self.defaults);
        let order = argument_order(object);
        let args: Vec<_> = order
            .iter()
            .map(|&i| {
                let parameter = &object.parameters[i];
                let arg = parameter.key().map_or(Arg::Positional, Arg::Keyword);
                (arg, self.value(object, &parameter.config, convert, built))
            })
            .collect();

        // Unknown positional arguments leave parameters unbound, as `_partial_` does.
        let check = if object.may_be_partial() || object.args_are_unknown() {
            check_partial_call(db, env, callable, &args)
        } else {
            check_call(db, env, callable, &args)
        };
        let mismatches = check
            .errors
            .iter()
            .map(|error| self.mismatch(object, order[error.argument_index], error, built))
            .collect();
        let target_check = TargetCallCheck {
            callable: name,
            mismatches,
            no_matching_overload: check.no_matching_overload,
        };
        Some((target_check, check.return_type))
    }

    /// `value`, an argument of `object`, as the `_convert_` mode `convert` passes it.
    fn value(
        &self,
        object: &HydraObject,
        value: &ConfigValue,
        convert: Option<ConvertMode>,
        built: &[Type<'db>],
    ) -> ArgValue<'db> {
        argument_value(
            self.db,
            self.env,
            &self.containers,
            value,
            convert,
            object.is_recursive(self.defaults),
            &|child: usize| built[child],
        )
    }

    fn mismatch(
        &self,
        object: &HydraObject,
        argument: usize,
        error: &ArgumentTypeError<'db>,
        built: &[Type<'db>],
    ) -> ArgumentTypeMismatch {
        let (db, env) = (self.db, self.env);
        let value = &object.parameters[argument].config;
        // Whether what this `_convert_` mode passes instead would fit.
        let fits = |mode: &ConvertMode| {
            let value = self.value(object, value, Some(*mode), built);
            literal_type(db, env, &value, Some(error.expected)).is_assignable_to(
                db,
                env,
                error.expected,
            )
        };
        let container = self.containers.config_container(error.found);
        let config_container = match value {
            ConfigValue::Mapping {
                dataclass: Some(_), ..
            } => container
                .and(
                    [ConvertMode::Object, ConvertMode::All]
                        .into_iter()
                        .find(fits),
                )
                .map(ConfigContainer::Structured),
            _ => container.filter(|_| fits(&ConvertMode::All)),
        };
        ArgumentTypeMismatch {
            argument,
            parameter: error.parameter.clone(),
            expected: display(db, env, error.expected),
            found: display(db, env, error.found),
            config_container,
        }
    }
}

/// The indices of the parameters of `object` in the order that Hydra passes them: `_args_`
/// comes before the keywords.
fn argument_order(object: &HydraObject) -> Vec<usize> {
    let (mut order, mut keywords): (Vec<usize>, Vec<usize>) =
        (0..object.parameters.len()).partition(|&i| object.parameters[i].is_positional());
    if object.may_be_partial() {
        keywords.retain(|&i| !object.parameters[i].is_missing());
    }
    order.extend(keywords);
    order
}

/// The type of the callable `object`'s `_target_` names, and the name diagnostics give it.
/// `None` unless hydrust resolves the target and ty finds it too, or when hydrust cannot
/// tell which constructor Hydra calls.
fn target_callable<'db>(
    db: &'db dyn ty_python_semantic::Db,
    env: &ProgramEnvironment<'db>,
    config: PythonConfig,
    object: &HydraObject,
) -> Option<(Type<'db>, String)> {
    let target = TargetString::new(db, object.target.value.clone());
    let resolved = resolved_definition(db, config, target);
    let definition = resolved.get().ok()?;
    let info = &definition.definition_info;
    if let DefinitionInfo::Class(class) = info
        && class.constructor_is_uncertain()
    {
        return None;
    }
    let name = info
        .checked_call()
        .map_or_else(|| definition.symbol_name.clone(), |(_, name)| name);
    let path = &definition.target_path;
    let attributes: Vec<&str> = path.attributes.iter().map(String::as_str).collect();
    let callable = module_member(db, env, &ModuleName::new(&path.module)?, &attributes)?;
    Some((callable, name))
}

/// `ty` as a YAML user reads it. ty marks an instance of `float` itself, which a YAML float
/// is, as `float*`; to them that is just a `float`.
fn display<'db>(
    db: &'db dyn ty_python_semantic::Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
) -> String {
    ty.display(db, env).to_string().replace("float*", "float")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::HydraDatabase;
    use crate::python::test_support::{
        canonicalize, fixture_dir, system_path, test_db, write_file,
    };
    use crate::yaml::{ConvertMode, parse};

    /// The `reexport` and `simple` fixtures, plus `shapes.py` and a minimal `omegaconf`.
    fn workspace() -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        for fixture in ["reexport", "simple"] {
            let options = fs_extra::dir::CopyOptions::new()
                .content_only(true)
                .overwrite(true);
            fs_extra::dir::copy(fixture_dir(fixture), tmp.path(), &options).expect("copy fixture");
        }
        write_file(
            &tmp.path().join("omegaconf/__init__.py"),
            "class ListConfig: ...\nclass DictConfig: ...\n",
        );
        write_file(
            &tmp.path().join("shapes.py"),
            "\
from dataclasses import dataclass
from typing import Any, Callable, Sequence

from omegaconf import DictConfig

class WithNew:
    def __new__(cls, size: int) -> 'WithNew': ...

class WithBoth:
    def __new__(cls, size: int) -> 'WithBoth': ...
    def __init__(self, size: int) -> None: ...

@dataclass
class Point:
    x: float
    y: float = 0.0

class Model:
    def __init__(self, width: int, layers: list[int] | None = None) -> None: ...

def make_model(width: int) -> Model: ...
def make_point(x: float) -> Point: ...
def build(factory: Callable[[], Model], scale: float = 1.0) -> Model: ...
def train(model: Model, lr: float) -> None: ...
def configure(model: DictConfig, options: dict[str, int] | None = None) -> None: ...
def floats(xs: list[float]) -> None: ...
def ints(xs: list[int]) -> None: ...
def optional_ints(xs: list[int | None]) -> None: ...
def anything(xs: list[Any]) -> None: ...
def sequence(xs: Sequence[float]) -> None: ...
def objects(d: dict[str, object]) -> None: ...
def int_values(d: dict[str, int]) -> None: ...
def nested(xs: list[list[float]]) -> None: ...
def stack(layers: list[Model]) -> None: ...
",
        );
        tmp
    }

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

    /// `target:line argument: expected <- found` for each mismatch in `yaml`, with
    /// ` [ListConfig]`/` [DictConfig]` where a plain container would fit, and
    /// `target: no matching overload`.
    fn check(
        (db, config): &(HydraDatabase, PythonConfig),
        yaml: &str,
        defaults: InstantiateDefaults,
    ) -> Vec<String> {
        let doc = Document::new(db, yaml.to_string(), 0, None);
        let checks = call_checks(db, doc, *config, defaults);
        let parsed = parse(yaml).expect("valid YAML");
        let mut reports = Vec::new();
        for (index, object) in parsed.hydra_objects.iter().enumerate() {
            let Some(check) = checks.get(index) else {
                reports.push(format!("{}: unchecked", object.target.value));
                continue;
            };
            for mismatch in &check.mismatches {
                let parameter = &object.parameters[mismatch.argument];
                let container = mismatch
                    .config_container
                    .map(|container| format!(" [{container:?}]"))
                    .unwrap_or_default();
                reports.push(format!(
                    "{}:{} {}: {} <- {}{container}",
                    object.target.value,
                    parameter.line + 1,
                    mismatch.parameter.as_deref().unwrap_or("?"),
                    mismatch.expected,
                    mismatch.found,
                ));
            }
            if check.no_matching_overload {
                reports.push(format!("{}: no matching overload", object.target.value));
            }
        }
        reports
    }

    #[test]
    fn checks_argument_types_end_to_end() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
model:
  _target_: mylib.Linear
  in_features: 128
  out_features: \"64\"
  bias: yes
aliased:
  _target_: mylib.AliasedClass
  param: 3
new:
  _target_: shapes.WithNew
  size: 1.5
both:
  _target_: shapes.WithBoth
  size: 1.5
point:
  _target_: shapes.Point
  y: 2
  _args_: [\"a\"]
reader:
  _target_: overloaded.Reader
  path: 3
method:
  _target_: class_methods.ModelFactory.from_config
  config: [1]
missing:
  _target_: nowhere.Thing
  value: 1
interpolated:
  _target_: shapes.make_point
  x: ${other.x}
star:
  _target_: mylib.StarExportedClass
  size: big
stdlib:
  _target_: os.path.join
  _args_: [1]
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            [
                "mylib.Linear:4 out_features: int <- Literal[\"64\"]",
                "mylib.AliasedClass:8 param: str <- Literal[3]",
                "shapes.WithNew:11 size: int <- float",
                // Reported once, although both `__new__` and `__init__` take `size`.
                "shapes.WithBoth:14 size: int <- float",
                "shapes.Point:18 x: float <- Literal[\"a\"]",
                "overloaded.Reader: no matching overload",
                "class_methods.ModelFactory.from_config:24 config: dict[Unknown, Unknown] <- ListConfig",
                "nowhere.Thing: unchecked",
                "mylib.StarExportedClass:33 size: int <- Literal[\"big\"]",
                "os.path.join: no matching overload",
            ]
        );
    }

    /// `subprocess.Popen` declares every `__init__` overload under
    /// `if sys.version_info`.
    #[test]
    fn constructor_under_a_version_branch_is_checked() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
popen:
  _target_: subprocess.Popen
  args: [ls]
  bufsize: big
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            ["subprocess.Popen: no matching overload"]
        );
    }

    #[test]
    fn keywords_are_checked_when_args_is_an_interpolation() {
        let tmp = workspace();
        write_file(
            &tmp.path().join("over.py"),
            "\
from typing import overload

@overload
def f(x: int, *, k: int) -> int: ...
@overload
def f(x: str, y: str, *, k: str) -> str: ...
def f(*args, k): ...

@overload
def g(*, k: int) -> int: ...
@overload
def g(x: int, *, k: str) -> str: ...
def g(*args, k): ...
",
        );
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
f: {_target_: over.f, _args_: '${a}', k: s}
g: {_target_: over.g, _args_: '${a}', k: s}
model: {_target_: shapes.Model, _args_: '${a}', layers: 1}
parent:
  _target_: shapes.build
  factory: {_target_: shapes.Model, _partial_: true, _args_: '${a}'}
  scale: {_target_: over.g, _args_: '${a}', k: s}
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            ["shapes.Model:3 layers: list[int] | None <- Literal[1]"]
        );
    }

    #[test]
    fn an_interpolated_partial_is_checked_as_a_partial_of_unknown_type() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
bad: {_target_: shapes.Model, _partial_: '${f}', layers: 1}
factory:
  _target_: shapes.build
  factory: {_target_: shapes.Model, _partial_: '${f}', width: 1}
model:
  _target_: shapes.train
  model: {_target_: shapes.Model, _partial_: '${f}', width: 1}
  lr: 1
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            ["shapes.Model:1 layers: list[int] | None <- Literal[1]"]
        );
    }

    #[test]
    fn nested_targets_are_checked_before_their_parents() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
nested:
  _target_: shapes.build
  factory:
    _target_: shapes.Model
    _partial_: true
    width: 3
  scale: 2
bad_partial:
  _target_: shapes.build
  factory:
    _target_: shapes.Model
    _partial_: true
    width: wide
nested_fn:
  _target_: shapes.build
  factory:
    _target_: shapes.make_model
    _partial_: true
    width: 3
wrong_partial:
  _target_: shapes.build
  factory:
    _target_: shapes.make_point
    _partial_: true
    x: 1
wrong_return:
  _target_: shapes.train
  model:
    _target_: shapes.Point
    x: 1
  lr: 0.1
unresolved_child:
  _target_: shapes.train
  model:
    _target_: nowhere.Model
  lr: 0.1
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            [
                "shapes.Model:13 width: int <- Literal[\"wide\"]",
                "shapes.build:22 factory: () -> Model <- partial[(*, x: float = 1) -> Point]",
                "shapes.train:28 model: Model <- Point",
                "nowhere.Model: unchecked",
            ]
        );
    }

    /// Hydra leaves a MISSING keyword of a partial node unbound, so the partial still needs
    /// it. Anywhere else, `???` stands for a value of any type.
    #[test]
    fn partial_leaves_missing_keywords_unbound() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
unbound:
  _target_: shapes.build
  factory:
    _target_: shapes.make_model
    _partial_: true
    width: ???
bound:
  _target_: shapes.build
  factory:
    _target_: shapes.make_model
    _partial_: true
    width: 3
not_partial:
  _target_: shapes.train
  model:
    _target_: shapes.Model
    width: ???
  lr: ???
positional:
  _target_: shapes.make_model
  _partial_: true
  _args_: [???]
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            ["shapes.build:3 factory: () -> Model <- partial[(width: int) -> Model]"]
        );
    }

    #[test]
    fn convert_and_recursive_decide_container_types() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
plain:
  _target_: shapes.Model
  width: 1
  layers: [1, 2]
converted:
  _target_: shapes.Model
  _convert_: all
  width: 1
  layers: [1, 2]
not_recursive:
  _target_: shapes.configure
  _recursive_: false
  model:
    _target_: shapes.Model
    width: 1
  options:
    a: 1
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            [
                "shapes.Model:4 layers: list[int] | None <- ListConfig [ListConfig]",
                "shapes.configure:16 options: dict[str, int] | None <- DictConfig [DictConfig]",
            ]
        );

        let all = InstantiateDefaults {
            convert: ConvertMode::All,
            recursive: false,
        };
        assert_eq!(
            check(&db, yaml, all),
            ["shapes.configure:13 model: DictConfig <- dict[str, str | int]"]
        );

        let directive = format!("# hydrust: convert[partial]\n{yaml}");
        assert_eq!(
            check(&db, &directive, InstantiateDefaults::default()),
            ["shapes.configure:14 model: DictConfig <- dict[str, str | int]"]
        );
    }

    #[test]
    fn interpolated_convert_and_recursive_leave_container_types_unknown() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
convert: {_target_: shapes.Model, _convert_: '${c}', width: x, layers: [1, 2]}
recursive:
  _target_: shapes.configure
  _recursive_: '${f}'
  model: {_target_: shapes.Model, width: 1}
  options: {a: 1}
nested:
  _target_: shapes.stack
  _convert_: all
  _recursive_: '${f}'
  layers: [{_target_: shapes.make_point, x: 1}]
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            [
                "shapes.Model:1 width: int <- Literal[\"x\"]",
                "shapes.configure:6 options: dict[str, int] | None <- DictConfig [DictConfig]",
            ]
        );
    }

    #[test]
    fn convert_hint_needs_the_plain_container_to_fit() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
fits:
  _target_: shapes.floats
  xs: [1, 2]
does_not_fit:
  _target_: shapes.floats
  xs: [1, a]
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            [
                "shapes.floats:3 xs: list[float] <- ListConfig [ListConfig]",
                "shapes.floats:6 xs: list[float] <- ListConfig",
            ]
        );
    }

    #[test]
    fn plain_containers_are_typed_like_python_literals() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        // Each is accepted, as ty accepts the same literal in Python, despite `list` and `dict`
        // being invariant.
        let accepted = "\
# hydrust: convert[all]
a: {_target_: shapes.floats, xs: [1, 2.5]}
b: {_target_: shapes.floats, xs: []}
c: {_target_: shapes.ints, xs: [1, 2]}
d: {_target_: shapes.optional_ints, xs: [1, null]}
e: {_target_: shapes.anything, xs: [1, a, null]}
f: {_target_: shapes.sequence, xs: [1, 2.5]}
g: {_target_: shapes.objects, d: {a: 1, b: [x]}}
h: {_target_: shapes.int_values, d: {a: 1}}
i: {_target_: shapes.nested, xs: [[1], [2.5]]}
j: {_target_: shapes.Model, width: 1, layers: [1, 2]}
k: {_target_: shapes.Model, width: 1, layers: [1, '${x}', ???]}
l:
  _target_: shapes.stack
  layers:
    - _target_: shapes.Model
      width: 1
    - {_target_: shapes.make_model, width: 2}
";
        assert_eq!(
            check(&db, accepted, InstantiateDefaults::default()),
            Vec::<String>::new()
        );

        let rejected = "\
# hydrust: convert[all]
a: {_target_: shapes.ints, xs: [1, a]}
b: {_target_: shapes.ints, xs: [1, 2.5]}
c: {_target_: shapes.int_values, d: {a: x}}
d: {_target_: shapes.nested, xs: [[a]]}
e: {_target_: shapes.Model, width: 1, layers: [yes, '1']}
f:
  _target_: shapes.stack
  layers:
    - _target_: shapes.Point
      x: 1
";
        assert_eq!(
            check(&db, rejected, InstantiateDefaults::default()),
            [
                "shapes.ints:2 xs: list[int] <- list[int | str]",
                "shapes.ints:3 xs: list[int] <- list[float]",
                "shapes.int_values:4 d: dict[str, int] <- dict[str, int | str]",
                "shapes.nested:5 xs: list[list[float]] <- list[list[float] | list[float | str]]",
                "shapes.Model:6 layers: list[int] | None <- list[int | str]",
                "shapes.stack:9 layers: list[Model] <- list[Model | Point]",
            ]
        );
    }

    #[test]
    fn nested_targets_in_args() {
        let tmp = workspace();
        let db = database(&canonicalize(tmp.path()));
        let yaml = "\
flow:
  _target_: shapes.train
  _args_: [{_target_: shapes.Point, x: 1}, 0.1]
block:
  _target_: shapes.train
  _args_:
    - _target_: shapes.Model
      width: wide
    - 0.1
good:
  _target_: shapes.train
  _args_:
    - _target_: shapes.make_model
      width: 3
  lr: 0.1
";
        assert_eq!(
            check(&db, yaml, InstantiateDefaults::default()),
            [
                "shapes.train:3 model: Model <- Point",
                "shapes.Model:8 width: int <- Literal[\"wide\"]",
            ]
        );
    }
}
