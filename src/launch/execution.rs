//! The order in which the code of a launch and its imports store configs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ruff_db::files::{File, system_path_to_file};
use ruff_db::system::{SystemPath, SystemPathBuf};

use super::calls::compose_calls;
use super::installed::{InstalledPackage, installed_package, is_read};
use super::python_files::{mentions, python_files};
use super::scope::is_within;
use super::steps::{Action, Import, Step, file_steps, shown_path};
use super::store::{Candidate, ConfigStore, Time};
use super::store_object::packages;
use crate::config::{EntryCode, EntryPoint};
use crate::python::environment::PythonConfig;
use crate::python::modules::{ImportedModule, imported_module};

/// Every call of the workspace of `python`, as if each one runs.
#[salsa::tracked(returns(clone))]
pub(crate) fn workspace_store(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
) -> Arc<ConfigStore> {
    let mut store = ConfigStore::default();
    for file in python_files(db, python).iter() {
        if !mentions(db, *file, ".store") {
            continue;
        }
        for step in file_steps(db, python, *file).iter() {
            match &step.action {
                Action::Import(_) => {}
                Action::Store { config, block } => {
                    store.add(Candidate {
                        config: config.clone(),
                        block: *block,
                        time: Time::Unordered,
                        is_imported: true,
                    });
                }
                Action::UnreadStore(call) => store.unread.push(call.clone()),
            }
        }
    }
    store.merge_equal();
    Arc::new(store)
}

#[salsa::interned]
struct EntryKey {
    #[returns(ref)]
    entry: EntryPoint,
}

/// The configs that the code of a launch stores before the launch: the code itself, and the
/// files that it imports.
pub(crate) fn launch_store(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    entry: &EntryPoint,
) -> Arc<ConfigStore> {
    if !python.reads_config_store(db) {
        return Arc::new(ConfigStore {
            is_off: true,
            ..ConfigStore::default()
        });
    }
    entry_store(db, python, EntryKey::new(db, entry.clone()))
}

#[salsa::tracked(returns(clone))]
fn entry_store<'db>(
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    key: EntryKey<'db>,
) -> Arc<ConfigStore> {
    let entry = key.entry(db);
    let mut store = match system_path_to_file(db, &entry.path) {
        Ok(file) => Execution::new(db, python, entry, file).run(),
        Err(_) => ConfigStore::default(),
    };
    store.merge_equal();
    store.entry = shown_path(db, python, &entry.path);
    store.workspace = Some(workspace_store(db, python));
    Arc::new(store)
}

/// One file that runs.
struct Frame {
    steps: Vec<(Step, Time)>,
    next: usize,
    path: SystemPathBuf,
    /// The installed package of the file.
    package: Option<Arc<InstalledPackage>>,
    time: Time,
    is_imported: bool,
}

/// A file that runs, or one that runs when nothing is above it.
enum Task {
    Run(Frame),
    Enter {
        file: File,
        package: Option<Arc<InstalledPackage>>,
        time: Time,
        is_imported: bool,
    },
    /// The call of the function that starts the launch.
    Call,
}

/// Runs the imports and the `store` calls of a launch in the order in which Python runs them.
struct Execution<'db> {
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    /// Python also imports from the directory of a script.
    script_directory: SystemPathBuf,
    /// The top-level package of the entry point.
    package: Option<String>,
    imported: HashSet<File>,
    /// The files that an import can have run, with the time of the import and the value of
    /// `replaced` then.
    maybe_imported: HashMap<File, (Time, usize)>,
    /// How many calls replaced a call that an import can run again.
    replaced: usize,
    tasks: Vec<Task>,
    store: ConfigStore,
}

impl<'db> Execution<'db> {
    fn new(
        db: &'db dyn ty_python_semantic::Db,
        python: PythonConfig,
        entry: &EntryPoint,
        file: File,
    ) -> Self {
        let directory = entry.path.parent().unwrap_or(&entry.path);
        let packages: Vec<&SystemPath> = packages(db, directory).collect();
        let mut execution = Self {
            db,
            python,
            script_directory: directory.to_path_buf(),
            package: packages
                .last()
                .and_then(|package| package.file_name())
                .map(str::to_string),
            imported: HashSet::from([file]),
            maybe_imported: HashMap::new(),
            replaced: 0,
            tasks: Vec::new(),
            store: ConfigStore::default(),
        };
        let [module, function] = entry_steps(db, python, entry, file);
        let run = |steps| {
            Task::Run(Frame {
                steps,
                next: 0,
                path: entry.path.clone(),
                package: None,
                time: Time::InOrder,
                is_imported: true,
            })
        };
        execution.tasks = vec![run(function), Task::Call, run(module)];
        for package in packages {
            if let Ok(file) = system_path_to_file(db, package.join("__init__.py")) {
                execution.tasks.push(Task::Enter {
                    file,
                    package: None,
                    time: Time::InOrder,
                    is_imported: true,
                });
            }
        }
        execution
    }

    fn run(mut self) -> ConfigStore {
        while let Some(task) = self.tasks.last_mut() {
            let frame = match task {
                Task::Run(frame) => frame,
                Task::Call => {
                    self.tasks.pop();
                    self.store.end_functions();
                    continue;
                }
                Task::Enter {
                    file,
                    package,
                    time,
                    is_imported,
                } => {
                    let (file, time, is_imported) = (*file, *time, *is_imported);
                    let package = package.take();
                    self.tasks.pop();
                    self.enter(file, package, time, is_imported);
                    continue;
                }
            };
            let Some((step, time)) = frame.steps.get(frame.next).cloned() else {
                self.tasks.pop();
                continue;
            };
            frame.next += 1;
            let is_imported = frame.is_imported;
            let is_run = is_imported && time == Time::InOrder;
            let time = time.max(frame.time);
            match step.action {
                Action::Import(import) => {
                    let (path, package) = (frame.path.clone(), frame.package.clone());
                    let files = self.files_of(&import, &path, package);
                    let tasks = files.into_iter().map(|(file, package)| Task::Enter {
                        file,
                        package,
                        time,
                        is_imported: is_run,
                    });
                    self.tasks.extend(tasks.rev());
                }
                Action::Store { config, block } => {
                    let candidate = Candidate {
                        config,
                        block,
                        time,
                        is_imported,
                    };
                    self.replaced += usize::from(self.store.add(candidate));
                }
                Action::UnreadStore(call) => self.store.unread.push(call),
            }
        }
        self.store
    }

    /// Run `file` for an import at `time`. `is_imported` is whether the import always runs.
    fn enter(
        &mut self,
        file: File,
        package: Option<Arc<InstalledPackage>>,
        time: Time,
        is_imported: bool,
    ) {
        if self.imported.contains(&file) {
            return;
        }
        let earlier = self.maybe_imported.get(&file).copied();
        let time = if is_imported {
            self.imported.insert(file);
            earlier.map_or(time, |_| Time::Maybe)
        } else {
            let is_known = earlier.is_some_and(|(earlier, replaced)| {
                earlier == Time::Unordered || (earlier == time && replaced == self.replaced)
            });
            if is_known {
                return;
            }
            self.maybe_imported.insert(file, (time, self.replaced));
            time
        };
        let Some(path) = file.path(self.db).as_system_path() else {
            return;
        };
        let steps = file_steps(self.db, self.python, file);
        let steps = steps.iter().filter(|step| !step.is_script_only);
        self.tasks.push(Task::Run(Frame {
            steps: steps.map(|step| (step.clone(), step.time())).collect(),
            next: 0,
            path: path.to_path_buf(),
            package,
            time,
            is_imported,
        }));
    }

    /// The files that `import` runs in the file `importer` of `package`, each with its
    /// installed package.
    fn files_of(
        &mut self,
        import: &Import,
        importer: &SystemPath,
        package: Option<Arc<InstalledPackage>>,
    ) -> Vec<(File, Option<Arc<InstalledPackage>>)> {
        if let Some(package) = package {
            let files = package.files_of(self.db, import, importer).into_iter();
            return files
                .filter(|file| package.can_store(*file))
                .map(|file| (file, Some(package.clone())))
                .collect();
        }
        let names = import.names();
        let own = self.package.clone();
        let own = own.as_deref();
        let (db, python) = (self.db, self.python);
        let find = |module: &str| imported_module(db, python, module, own);
        if import.level > 0 || names.first().is_some_and(|top| find(top).is_none()) {
            let files = import.files_from(self.db, importer, &self.script_directory);
            return files.into_iter().map(|file| (file, None)).collect();
        }
        let is_searching = self.python.is_searching_packages(self.db);
        let module = names.join(".");
        let mut installed = None;
        let mut files = Vec::new();
        for count in 1..=names.len() {
            match find(&names[..count].join(".")) {
                Some(ImportedModule::Own(file)) => files.push((file, None)),
                Some(ImportedModule::Installed(_)) if is_searching => {
                    if is_read(&module) {
                        self.store.unsearched.insert(module.clone());
                    }
                }
                Some(ImportedModule::Installed(file)) => {
                    let package = installed
                        .get_or_insert_with(|| installed_package(self.db, self.python, &module));
                    if package.can_store(file) {
                        files.push((file, Some(package.clone())));
                    }
                }
                Some(ImportedModule::NotRead) | None => {}
            }
        }
        files
    }
}

/// The steps of the file that starts the launch, up to the launch: those of the module, and
/// those of the function that calls `compose`.
fn entry_steps(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    entry: &EntryPoint,
    file: File,
) -> [Vec<(Step, Time)>; 2] {
    let call = match &entry.code {
        EntryCode::Main => None,
        EntryCode::Compose(function) => compose_calls(db, python, file)
            .into_iter()
            .rfind(|call| call.is_in(function.as_deref())),
    };
    let caller = call.as_ref().and_then(|call| call.function.as_deref());
    let is_before = |step: &Step| call.as_ref().is_none_or(|call| step.start < call.start);
    let (mut module, mut function) = (Vec::new(), Vec::new());
    for step in file_steps(db, python, file).iter() {
        let own = step.function.as_deref();
        // The function of the call, and the functions around it.
        let is_around = own.is_some() && is_within(caller, own);
        let is_inside = caller.is_some() && is_within(own, caller);
        if (caller.is_none() || is_around || is_inside) && !is_before(step) {
            continue;
        }
        let time = match step.time() {
            Time::Unordered if is_around && step.is_conditional => Time::Maybe,
            Time::Unordered if is_around => Time::InOrder,
            time if step.is_script_only && caller.is_some() => time.max(Time::Maybe),
            time => time,
        };
        let steps = match is_around || is_inside {
            true => &mut function,
            false => &mut module,
        };
        steps.push((step.clone(), time));
    }
    [module, function]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::test_support::Fixture;
    use crate::launch::store::{Stored, StoredConfig};

    /// What the launch that `app.py` starts has for the config `x`: `path:line` for one
    /// config, and the calls after a mark for the rest.
    fn launched(code: EntryCode, files: &[(&str, &str)]) -> String {
        let fixture = Fixture::with_files(files);
        let (db, python) = fixture.env();
        let entry = EntryPoint {
            path: fixture.path("app.py"),
            code,
        };
        let calls = |configs: &[Arc<StoredConfig>]| {
            let calls: Vec<String> = configs.iter().map(|c| c.call.to_string()).collect();
            calls.join(" ")
        };
        match launch_store(&db, python, &entry).find("x") {
            None => "none".to_string(),
            Some(Stored::Config(config)) => config.call.to_string(),
            Some(Stored::Several(configs)) => format!("several {}", calls(&configs)),
            Some(Stored::NotImported { configs, .. }) => format!("? {}", calls(&configs)),
            Some(Stored::Possible(call)) => format!("possible {call}"),
            Some(Stored::NotSearched(configs)) => format!("not searched {}", calls(&configs)),
        }
    }

    /// A file that stores the config `x` on its line 2.
    const X: &str =
        "from hydra.core.config_store import ConfigStore\nConfigStore.instance().store('x', {})\n";

    fn from_main(files: &[(&str, &str)]) -> String {
        launched(EntryCode::Main, files)
    }

    #[test]
    fn a_config_comes_from_the_files_that_the_launch_imports() {
        for (app, path) in [
            ("import a\n", "a.py"),
            ("import p.a\n", "p/a.py"),
            ("import p.a\n", "p/__init__.py"),
            ("from p import a\n", "p/a.py"),
            ("from p.a import f\n", "p/a.py"),
            ("try:\n    import a\nexcept ImportError: ...\n", "a.py"),
        ] {
            let init = ("p/__init__.py", "");
            let files = [("app.py", app), init, (path, X)];
            assert_eq!(from_main(&files), format!("{path}:2"), "{app}");
        }
        // Through another file, and through a relative import.
        assert_eq!(
            from_main(&[
                ("app.py", "import p\n"),
                ("p/__init__.py", "from . import a\n"),
                ("p/a.py", "from .b import f\n"),
                ("p/b.py", X),
            ]),
            "p/b.py:2"
        );
    }

    #[test]
    fn a_type_checking_test_can_have_an_alias_or_a_not() {
        for app in [
            "from typing import TYPE_CHECKING\nif not TYPE_CHECKING:\n    import a\n",
            "from typing import TYPE_CHECKING as TC\nif not TC:\n    import a\n",
            "from typing import TYPE_CHECKING as TC\nif TC:\n    pass\nelse:\n    import a\n",
            "import typing as t\nif not t.TYPE_CHECKING:\n    import a\nelse:\n    import b\n",
        ] {
            let files = [("app.py", app), ("a.py", X), ("b.py", X)];
            assert_eq!(from_main(&files), "a.py:2", "{app}");
        }
    }

    #[test]
    fn a_config_that_no_import_reaches_is_only_possible() {
        for app in [
            "",
            "if FAST:\n    import a\n",
            "def later():\n    import a\n",
            "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    import a\n",
            "from typing import TYPE_CHECKING as TC\nif TC:\n    import a\n",
            "from typing import TYPE_CHECKING\nif not TYPE_CHECKING:\n    pass\nelse:\n    import a\n",
        ] {
            assert_eq!(
                from_main(&[("app.py", app), ("a.py", X)]),
                "? a.py:2",
                "{app}"
            );
        }
        assert_eq!(from_main(&[("app.py", "import a\n"), ("a.py", "")]), "none");
    }

    #[test]
    fn the_last_call_in_the_order_of_the_imports_wins() {
        let app = |app: &str| from_main(&[("app.py", app), ("a.py", X), ("b.py", X)]);
        assert_eq!(app("import a\nimport b\n"), "b.py:2");
        assert_eq!(app("import b\nimport a\n"), "a.py:2");
        // Python runs a file once.
        assert_eq!(app("import a\nimport b\nimport a\n"), "b.py:2");
        assert_eq!(app(&format!("{X}import a\n")), "a.py:2");
        assert_eq!(app(&format!("import a\n{X}")), "app.py:3");
        assert_eq!(
            app("import a\nif FAST:\n    import b\n"),
            "several a.py:2 b.py:2"
        );
    }

    #[test]
    fn the_file_of_a_package_runs_before_its_modules() {
        let init = format!("from . import b\n{X}");
        let files = [
            ("p/__init__.py", init.as_str()),
            ("p/a.py", ""),
            ("p/b.py", X),
        ];
        let app = |app| from_main(&[&[("app.py", app)], &files[..]].concat());
        assert_eq!(app("import p.a\n"), "p/__init__.py:3");
        assert_eq!(app("import p.b\n"), "p/__init__.py:3");
    }

    #[test]
    fn a_file_that_can_have_run_earlier_does_not_win() {
        let app = |app: &str| from_main(&[("app.py", app), ("a.py", X), ("b.py", X)]);
        assert_eq!(
            app("if FAST:\n    import a\nimport b\nimport a\n"),
            "several b.py:2 a.py:2"
        );
        assert_eq!(
            app("if FAST:\n    import a\nimport b\nif FAST:\n    import a\n"),
            "several b.py:2 a.py:2"
        );
    }

    #[test]
    fn a_compose_call_has_the_configs_that_are_stored_before_it() {
        let app = "from hydra import compose\n\ndef one():\n    import a\n    compose('c')\n\ndef two():\n    import b\n    compose('c')\n";
        let of = |function: &str| {
            let code = EntryCode::Compose(Some(function.to_string()));
            launched(code, &[("app.py", app), ("a.py", X), ("b.py", X)])
        };
        assert_eq!(of("one"), "a.py:2");
        assert_eq!(of("two"), "b.py:2");

        let app = "from hydra import compose\nimport a\ncompose('c')\nimport b\n";
        let files = [("app.py", app), ("a.py", X), ("b.py", X)];
        assert_eq!(launched(EntryCode::Compose(None), &files), "a.py:2");
    }
}
