//! The search of the Python files before a config needs it.

use std::collections::BTreeSet;

use super::calls::{file_launches, workspace_launches};
use super::execution::{launch_store, workspace_store};
use super::installed::installed_package;
use super::python_files::python_files;
use crate::config::EntryPoint;
use crate::python::environment::PythonConfig;

/// Search the Python files of the workspace for launches, so that the result is in the cache
/// when a config needs it. Then search the installed packages that their entry points import. A
/// declared launch can use an entry point whose arguments hydrust cannot read.
///
/// Returns whether there are packages that the entry points did not have before.
pub(crate) fn search_python_files(db: &dyn ty_python_semantic::Db, python: PythonConfig) -> bool {
    workspace_launches(db, python);
    if !python.reads_config_store(db) {
        return false;
    }
    workspace_store(db, python);
    let mut unsearched = BTreeSet::new();
    for file in python_files(db, python).iter() {
        let Some(path) = file.path(db).as_system_path() else {
            continue;
        };
        for code in file_launches(db, python, *file).entry_codes() {
            let path = path.to_path_buf();
            let store = launch_store(db, python, &EntryPoint { path, code });
            unsearched.extend(store.unsearched().iter().cloned());
        }
    }
    for module in &unsearched {
        installed_package(db, python, module);
    }
    !unsearched.is_empty()
}

#[cfg(test)]
mod tests {
    use salsa::Setter;

    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::python::test_support::{test_db, write_file, write_venv};

    #[test]
    fn the_search_includes_entry_points_whose_arguments_are_not_read() {
        let main = |arguments: &str| {
            format!("import hydra\nimport lib\n\n@hydra.main({arguments})\ndef main(cfg): ...\n")
        };
        let compose = "import hydra\n\ndef run(name):\n    import lib\n    hydra.compose(name)\n";
        for (source, needs_refresh) in [
            (main("version_base=None, config_path='conf'"), true),
            (main("config_path=PATH, config_name='config'"), true),
            (compose.to_string(), true),
            (
                main("config_path='conf'").replace("import lib\n", ""),
                false,
            ),
            ("import hydra\nimport lib\n".to_string(), false),
        ] {
            let fixture = Fixture::new();
            let site_packages = write_venv(&fixture.root.join(".venv"), "3.12");
            write_file(&site_packages.join("lib.py"), "");
            fixture.write("app.py", &source);
            let mut db = test_db();
            let python = PythonConfig::frozen(&db, fixture.path("."), Some(fixture.path(".venv")));
            python.set_is_searching_packages(&mut db).to(true);
            assert_eq!(search_python_files(&db, python), needs_refresh, "{source}");
        }
    }
}
