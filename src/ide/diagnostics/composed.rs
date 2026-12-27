//! The `_target_` and argument rules on the `_target_` nodes of a composed config.

use std::collections::HashSet;
use std::sync::Arc;

use tower_lsp::lsp_types::Diagnostic;

use super::arguments::argument_diagnostics;
use super::interpolations::interpolation_diagnostics;
use super::launch_diagnostic::{LaunchDiagnostic, Place};
use super::missing_values::missing_value_diagnostics;
use super::target::validate_target;
use crate::compose::compose;
use crate::config::Context;
use crate::ide::composed_objects::ComposedObjects;
use crate::python::call_check::check_calls;
use crate::python::environment::PythonConfig;
use crate::rules::DiagnosticRule;
use crate::yaml::{HydraObject, InstantiateDefaults};

/// The rules whose result the schema of a config file can change for the keys of that file: it
/// adds keys, and converts values.
const CHANGED_BY_SCHEMA: [DiagnosticRule; 3] = [
    DiagnosticRule::MissingArgument,
    DiagnosticRule::MissingValue,
    DiagnosticRule::InvalidArgumentType,
];

#[salsa::interned(debug)]
struct LaunchKey<'db> {
    #[returns(ref)]
    context: Context,
    defaults: InstantiateDefaults,
    check_types: bool,
}

/// The `_target_`, argument and interpolation diagnostics of the composed config of `context`, each in the
/// file that supplied what it reports. Inline `ignore` comments are applied, the file headers not.
pub(crate) fn composed_diagnostics(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    context: &Context,
    defaults: InstantiateDefaults,
    check_types: bool,
) -> Arc<Vec<LaunchDiagnostic>> {
    let key = LaunchKey::new(db, context.clone(), defaults, check_types);
    launch_argument_diagnostics(db, python, key)
}

#[salsa::tracked(returns(clone), lru = 128)]
fn launch_argument_diagnostics<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: LaunchKey<'db>,
) -> Arc<Vec<LaunchDiagnostic>> {
    let composition = compose(db, python, key.context(db));
    let overrides = &key.context(db).overrides;
    let interpolations = interpolation_diagnostics(db, &composition, overrides).into_iter();
    if !composition.is_checked() {
        // A resolver hint does not depend on the rest of the config.
        let hints = interpolations.filter(|found| !found.argument);
        return Arc::new(hints.collect());
    }
    let objects = ComposedObjects::of(db, &composition, &composition.known_root());
    let checks = key
        .check_types(db)
        .then(|| check_calls(db, python, *key.defaults(db), &objects.objects));
    let none = HashSet::new();
    let mut found = Vec::new();
    for (index, object) in objects.objects.iter().enumerate() {
        let (target_diagnostics, definition_info) = validate_target(db, object, &none, python);
        let diagnostics = argument_diagnostics(
            &objects.objects,
            index,
            definition_info.as_ref(),
            checks.as_ref(),
            &none,
        )
        .into_iter()
        .chain(missing_value_diagnostics(object, &none));
        let targets = target_diagnostics.into_iter().map(|found| (found, false));
        let arguments = diagnostics.map(|found| (found, true));
        let is_known = |(diagnostic, _): &(Diagnostic, bool)| {
            !composition.can_change || is_final(&objects, object, diagnostic)
        };
        found.extend(
            targets
                .chain(arguments)
                .filter(is_known)
                .map(|(diagnostic, argument)| {
                    let (place, diagnostic) = placed(&objects, diagnostic);
                    LaunchDiagnostic {
                        place,
                        diagnostic,
                        argument,
                    }
                }),
        );
    }
    found.extend(interpolations);
    Arc::new(found)
}

/// Whether no schema that a package stores can change `diagnostic` about `object`. The schema of
/// a config replaces the values of the configs before it, so only the last one is safe.
fn is_final(objects: &ComposedObjects<'_>, object: &HydraObject, diagnostic: &Diagnostic) -> bool {
    objects.is_in_last_config(object.target.line)
        && objects.is_in_last_config(diagnostic.range.start.line)
        && !DiagnosticRule::of(diagnostic).is_some_and(|rule| CHANGED_BY_SCHEMA.contains(&rule))
}

/// `diagnostic`, which has a made-up range, in the file that supplied what it reports.
fn placed(objects: &ComposedObjects<'_>, mut diagnostic: Diagnostic) -> (Place, Diagnostic) {
    let Some((path, range)) = objects.location(diagnostic.range) else {
        return (Place::Launch, diagnostic);
    };
    diagnostic.range = range;
    let path = path.to_path_buf();
    (Place::File { path, range }, diagnostic)
}
