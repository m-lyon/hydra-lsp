//! The launches of Python files that load a config file.

use ruff_db::system::SystemPath;

use super::reach::{Reach, reach};
use crate::compose::compose;
use crate::config::{Context, OpenDocuments, same_path};
use crate::launch_code::{PythonLaunch, Stored, launch_store, workspace_launches};
use crate::python::environment::PythonConfig;

/// Whether a launch of the Python files has a primary config that no file has, and the search of
/// the installed packages can find it. The files that this launch loads are not known.
pub(crate) fn can_find_primary(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
) -> bool {
    workspace_launches(db, python)
        .values()
        .flatten()
        .filter(|launch| launch.problem.is_none())
        .any(|launch| can_find_primary_of(db, python, open, &launch.context))
}

pub(super) fn can_find_primary_of(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    context: &Context,
) -> bool {
    context.can_change(db, python) && {
        let search_path = context.resolve(db, python, open);
        context.primary_file(db, open, &search_path).is_none()
    }
}

/// The launches of the Python files whose primary config is the config file `path`.
pub(super) fn python_launches(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    path: &SystemPath,
) -> Vec<PythonLaunch> {
    let Some(file_name) = path.file_name() else {
        return Vec::new();
    };
    let by_file_name = workspace_launches(db, python);
    let named = by_file_name.get(file_name).into_iter().flatten();
    let named = named.filter(|launch| {
        let search_path = launch.context.resolve(db, python, open);
        launch
            .context
            .primary_file(db, open, &search_path)
            .is_some_and(|file| same_path(&file.path, path))
    });
    let stored = by_file_name.values().flatten().filter(|launch| {
        launch.problem.is_none() && is_loaded_by_stored(db, python, open, &launch.context, path)
    });
    let mut found: Vec<PythonLaunch> = Vec::new();
    for launch in named.chain(stored) {
        let same = found.iter_mut().find(|known| {
            known.problem.is_none()
                && launch.problem.is_none()
                && known.call.ignored == launch.call.ignored
                && known.context.is_same_launch(db, python, &launch.context)
        });
        match same {
            Some(known) if known.call.is_main && !launch.call.is_main => *known = launch.clone(),
            Some(_) => {}
            None => found.push(launch.clone()),
        }
    }
    found
}

/// Whether only `ConfigStore` has the primary config of `context`, and the launch loads the config
/// file `path`. The file then shows the diagnostics of the launch.
pub(super) fn is_loaded_by_stored(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    open: &dyn OpenDocuments,
    context: &Context,
    path: &SystemPath,
) -> bool {
    let Some(primary) = context.primary_config.as_deref() else {
        return false;
    };
    let store = launch_store(db, python, &context.entry);
    if store.find(primary).is_none() {
        return false;
    }
    let search_path = context.resolve(db, python, open);
    context.primary_file(db, open, &search_path).is_none()
        && matches!(search_path.find_stored(primary), Some(Stored::Config(_)))
        && reach(db, python, open, context, path) == Reach::Reached
        && !leaves_out(db, python, context, path)
}

/// Whether `context` is a valid launch that does not load the config file `path`. [`reach`] also
/// follows a default that an override replaces.
pub(super) fn leaves_out(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    context: &Context,
    path: &SystemPath,
) -> bool {
    let composition = compose(db, python, context);
    composition.is_composed() && composition.errors.is_empty() && !composition.loads(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::config::NoOpenDocuments;
    use crate::python::test_support::test_db;

    #[test]
    fn equal_calls_give_one_context() {
        let fixture = Fixture::new();
        fixture.write("app/conf/config.yaml", "a: 1\n");
        for path in ["app/a.py", "app/b.py"] {
            fixture.write(
                path,
                "from hydra import compose, initialize\n\nwith initialize('conf'):\n    compose('config')\n",
            );
        }
        let db = test_db();
        let python = PythonConfig::frozen(&db, fixture.path("."), Some("/nonexistent".into()));
        let config = fixture.path("app/conf/config.yaml");
        let launches = python_launches(&db, python, &NoOpenDocuments, &config);
        assert_eq!(launches.len(), 1);
    }
}
