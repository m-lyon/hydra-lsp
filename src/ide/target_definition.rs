//! The Python definition that a `_target_` names.

use std::time::Instant;

use ruff_db::files::{File, FilePath};
use ruff_db::system::SystemPathBuf;

use crate::database::HydraDatabase;
use crate::ide::composed_calls::ComposedCall;
use crate::python::definition::{TargetString, resolved_definition};
use crate::python::environment::PythonConfig;
use crate::python::model::{ResolveError, ResolvedDefinition};
use crate::python::modules::module_file_for_config;
use crate::python::typeshed::cached_vendored_path;

/// Resolve `target_value`, and return what `project` takes from the
/// definition. `None` if Python can use another definition.
pub(crate) fn definition<T>(
    db: &HydraDatabase,
    python_config: PythonConfig,
    target_value: &str,
    project: impl FnOnce(&ResolvedDefinition) -> T,
) -> Result<Option<T>, ResolveError> {
    let start = Instant::now();
    let target = TargetString::new(db, target_value.to_owned());
    let cached = resolved_definition(db, python_config, target);
    let result = cached.get().map_err(Clone::clone);
    let result = result.map(|def| (!def.definition_info.is_uncertain()).then(|| project(def)));
    tracing::debug!(
        elapsed_us = start.elapsed().as_micros() as u64,
        target = target_value,
        ok = result.is_ok(),
        "definition lookup"
    );
    result
}

/// What `project` takes from the definition of each call, with the launch that gives it. A call
/// is left out if Python can use another definition of its target. A target that does not
/// resolve is an error only if no other target resolves.
pub(crate) fn call_definitions<T>(
    db: &HydraDatabase,
    python_config: PythonConfig,
    calls: &[ComposedCall],
    project: impl Fn(&ResolvedDefinition, &ComposedCall) -> T,
) -> Result<Vec<(String, T)>, ResolveError> {
    let mut found = Vec::new();
    let mut failure = None;
    for call in calls {
        let target = &call.object.target.value;
        match definition(db, python_config, target, |def| project(def, call)) {
            Ok(result) => found.extend(result.map(|result| (call.label.clone(), result))),
            Err(err) => failure = failure.or(Some(err)),
        }
    }
    match failure {
        Some(err) if found.is_empty() => Err(err),
        _ => Ok(found),
    }
}

/// The file to open for the module named `module`, or `None` when there is no
/// such module.
pub(crate) fn module_file(
    db: &HydraDatabase,
    python_config: PythonConfig,
    module: &str,
) -> Option<SystemPathBuf> {
    let start = Instant::now();
    let file = module_file_for_config(db, python_config, module);
    tracing::debug!(
        elapsed_us = start.elapsed().as_micros() as u64,
        module,
        found = file.is_some(),
        "module lookup"
    );
    file.and_then(|file| path_to_open(db, file))
}

/// A vendored typeshed stub opens as its cached copy.
pub(crate) fn path_to_open(db: &HydraDatabase, file: File) -> Option<SystemPathBuf> {
    match file.path(db) {
        FilePath::System(path) => Some(path.to_path_buf()),
        FilePath::Vendored(path) => cached_vendored_path(db, path),
        FilePath::SystemVirtual(_) => None,
    }
}
