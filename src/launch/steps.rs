//! The imports and the `store` calls of a Python file.

use std::cell::OnceCell;
use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::system::SystemPath;
use ruff_python_ast as ast;
use ruff_python_ast::visitor::Visitor;
use ruff_python_ast::{Expr, Stmt, visitor};
use ruff_text_size::{Ranged, TextSize};
use tower_lsp::lsp_types::Range;

use super::python_names::{Literal, PythonNames, argument, ranged_text};
use super::scope::{Scope, function_name};
use super::store::{StoreCall, StoredConfig, Time, UnreadCall};
use super::store_object::{is_store_call, module_at};
use crate::config::{ComposedKind, config_node, slashed, strip_extension};
use crate::python::environment::{PythonConfig, site_packages};
use crate::python::extract::has_unpacking;
use crate::python::import_resolver::TypeCheckingTests;
use crate::python::location::PythonLocation;
use crate::python::reachable::parsed_file_for_config;
use crate::structured_config::PythonModule;
use crate::yaml::{DEFAULTS_KEY, PackageHeader, RangedText, defaults_list, normalize_config_path};

pub(super) fn shown_path(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    path: &SystemPath,
) -> String {
    let packages = site_packages(db, python).iter();
    let shown = packages
        .chain([python.workspace_root(db)])
        .find_map(|root| path.strip_prefix(root).ok())
        .unwrap_or(path);
    slashed(shown)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Import {
    /// How many dots are before the name.
    pub(super) level: u32,
    module: String,
}

impl Import {
    pub(super) fn names(&self) -> Vec<&str> {
        self.module
            .split('.')
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// The files that the import runs in the file `importer`, if absolute names start in the
    /// directory `root`.
    pub(super) fn files_from(
        &self,
        db: &dyn ruff_db::Db,
        importer: &SystemPath,
        root: &SystemPath,
    ) -> Vec<File> {
        let base = match self.level {
            0 => Some(root),
            level => importer.ancestors().nth(level as usize),
        };
        let names = self.names();
        base.map_or(Vec::new(), |base| {
            (1..=names.len())
                .filter_map(|count| module_at(db, base, &names[..count]))
                .collect()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Action {
    Import(Import),
    Store {
        config: Arc<StoredConfig>,
        block: TextSize,
    },
    UnreadStore(UnreadCall),
}

/// An import or a `store` call of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Step {
    pub(super) action: Action,
    pub(super) start: TextSize,
    pub(super) function: Option<String>,
    /// Whether it is in a branch that does not always run.
    pub(super) is_conditional: bool,
    /// Whether it is below `if __name__ == "__main__"`.
    pub(super) is_script_only: bool,
}

impl Step {
    pub(super) fn time(&self) -> Time {
        if self.function.is_some() {
            Time::Unordered
        } else if self.is_conditional {
            Time::Maybe
        } else {
            Time::InOrder
        }
    }
}

/// The imports and the `store` calls of `file`, in their order in the file.
#[salsa::tracked(returns(clone))]
pub(super) fn file_steps(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> Arc<Vec<Step>> {
    Arc::new(find_steps(db, python, file).0)
}

/// Where a `store` call writes its arguments. `None` for one that hydrust cannot read.
#[derive(Debug, Clone)]
pub(crate) struct StoreTexts {
    pub(crate) call: StoreCall,
    pub(crate) name: Option<RangedText>,
    pub(crate) group: Option<RangedText>,
    pub(crate) package: Option<RangedText>,
}

/// The texts of each `store` call of `file`.
pub(crate) fn store_texts(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> Vec<StoreTexts> {
    find_steps(db, python, file).1
}

fn find_steps(
    db: &dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
) -> (Vec<Step>, Vec<StoreTexts>) {
    let parsed = parsed_file_for_config(db, python, file);
    let Some(path) = file.path(db).as_system_path() else {
        return Default::default();
    };
    let shown_path = shown_path(db, python, path);
    let mut finder = StepFinder {
        db,
        python,
        file,
        names: PythonNames::of(parsed.suite()),
        type_checking: TypeCheckingTests::of(parsed.suite()),
        module: OnceCell::new(),
        call: |range| StoreCall {
            location: PythonLocation {
                file,
                path: path.to_path_buf(),
                range,
            },
            shown_path: shown_path.clone(),
        },
        block: TextSize::default(),
        scopes: Vec::new(),
        is_conditional: false,
        is_script_only: false,
        steps: Vec::new(),
        texts: Vec::new(),
    };
    finder.visit_body(parsed.suite());
    (finder.steps, finder.texts)
}

struct StepFinder<'a, 'db, C> {
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    file: File,
    names: PythonNames<'a>,
    type_checking: TypeCheckingTests<'a>,
    /// Read for the first `store` call.
    module: OnceCell<Option<PythonModule<'db>>>,
    call: C,
    /// The start of the block of statements that is read.
    block: TextSize,
    scopes: Vec<Scope<'a>>,
    is_conditional: bool,
    is_script_only: bool,
    steps: Vec<Step>,
    texts: Vec<StoreTexts>,
}

impl<'a, C: Fn(Range) -> StoreCall> StepFinder<'a, '_, C> {
    fn push(&mut self, start: TextSize, action: Action) {
        self.steps.push(Step {
            action,
            start,
            function: function_name(&self.scopes),
            is_conditional: self.is_conditional,
            is_script_only: self.is_script_only,
        });
    }

    fn import(&mut self, start: TextSize, level: u32, module: String) {
        self.push(start, Action::Import(Import { level, module }));
    }

    fn conditional_body(&mut self, body: &'a [Stmt]) {
        let around = std::mem::replace(&mut self.is_conditional, true);
        self.visit_body(body);
        self.is_conditional = around;
    }

    fn scope(&mut self, name: &'a str, is_function: bool, statement: &'a Stmt) {
        // A branch around a function does not say when the function runs.
        let around = self.is_conditional;
        self.is_conditional &= !is_function;
        self.scopes.push(Scope { name, is_function });
        visitor::walk_stmt(self, statement);
        self.scopes.pop();
        self.is_conditional = around;
    }

    fn if_statement(&mut self, statement: &'a ast::StmtIf) {
        self.visit_expr(&statement.test);
        let others = statement
            .elif_else_clauses
            .iter()
            .map(|clause| &clause.body);
        let type_checking = self.type_checking.value(&statement.test);
        if type_checking == Some(true) {
            for body in others {
                self.visit_body(body);
            }
        } else if type_checking == Some(false) {
            self.visit_body(&statement.body);
        } else if is_script_test(&statement.test) {
            let around = std::mem::replace(&mut self.is_script_only, true);
            self.visit_body(&statement.body);
            self.is_script_only = around;
        } else {
            self.conditional_body(&statement.body);
            for body in others {
                self.conditional_body(body);
            }
        }
    }

    fn store(&mut self, call: &'a ast::ExprCall) {
        let read = || PythonModule::new(self.db, self.python, self.file);
        let Some(module) = self.module.get_or_init(read) else {
            return;
        };
        let text = |name, position| {
            let value = argument(call, name, position).filter(|_| !has_unpacking(call))?;
            self.names.literal(value)
        };
        let store_call = (self.call)(module.range(call.range()));
        let ranged = |name, position| match text(name, position)? {
            Literal::Text(literal) => Some(ranged_text(literal, |range| module.range(range))),
            Literal::None => None,
        };
        self.texts.push(StoreTexts {
            call: store_call.clone(),
            name: ranged("name", 0),
            group: ranged("group", 2),
            package: ranged("package", 3),
        });
        let name = text("name", 0)
            .and_then(Literal::text)
            .map(|name| strip_extension(name).to_string());
        let group = if has_unpacking(call) {
            None
        } else if argument(call, "group", 2).is_none() {
            Some(String::new())
        } else {
            text("group", 2).map(|group| normalize_config_path(group.text().unwrap_or_default()))
        };
        let (Some(name), Some(group)) = (&name, &group) else {
            let unread = UnreadCall {
                call: store_call,
                group,
                name,
            };
            self.push(call.start(), Action::UnreadStore(unread));
            return;
        };
        let config_path = normalize_config_path(&format!("{group}/{name}"));
        let package_argument = argument(call, "package", 3);
        let package = package_argument.and_then(|package| {
            Some(PackageHeader {
                package: self.names.literal(package)?.text()?.to_string(),
                range: module.range(package.range()),
            })
        });
        let is_package_known =
            package_argument.is_none_or(|package| self.names.literal(package).is_some());
        let node = argument(call, "node", 1);
        let content = node
            .filter(|_| is_package_known)
            .map(|node| module.value(node))
            .filter(|node| matches!(node.kind, ComposedKind::Mapping(_)))
            .filter(|node| {
                node.get(DEFAULTS_KEY)
                    .is_none_or(|defaults| defaults.kind != ComposedKind::Other)
            });
        let tree = content.as_ref().map(config_node);
        let config = Arc::new(StoredConfig {
            config_path,
            package,
            call: store_call,
            class: node
                .and_then(|node| module.node_class(node))
                .map(|class| class.location.clone()),
            defaults: tree.as_ref().and_then(defaults_list),
            tree,
            unclear_class: node
                .filter(|_| is_package_known && content.is_none())
                .and_then(|node| module.unclear_node_class(node)),
            node: content,
        });
        let block = self.block;
        self.push(call.start(), Action::Store { config, block });
    }
}

/// Whether `test` is `__name__ == "__main__"`.
fn is_script_test(test: &Expr) -> bool {
    let Expr::Compare(compare) = test else {
        return false;
    };
    *compare.ops == [ast::CmpOp::Eq]
        && matches!(
            &*compare.operands,
            [Expr::Name(name), Expr::StringLiteral(text)]
                if name.id.as_str() == "__name__" && text.value.to_str() == "__main__"
        )
}

impl<'a, C: Fn(Range) -> StoreCall> Visitor<'a> for StepFinder<'a, '_, C> {
    fn visit_body(&mut self, body: &'a [Stmt]) {
        let around = self.block;
        if let Some(first) = body.first() {
            self.block = first.start();
        }
        visitor::walk_body(self, body);
        self.block = around;
    }

    fn visit_stmt(&mut self, statement: &'a Stmt) {
        match statement {
            Stmt::Import(import) => {
                for alias in &import.names {
                    self.import(import.start(), 0, alias.name.to_string());
                }
            }
            Stmt::ImportFrom(import) => {
                let module = import.module.as_ref().map_or("", |module| module.as_str());
                self.import(import.start(), import.level, module.to_string());
                for alias in &import.names {
                    let submodule = format!("{module}.{}", alias.name);
                    self.import(import.start(), import.level, submodule);
                }
            }
            Stmt::FunctionDef(function) => self.scope(&function.name, true, statement),
            Stmt::ClassDef(class) => self.scope(&class.name, false, statement),
            Stmt::If(statement) => self.if_statement(statement),
            Stmt::Try(statement) => {
                self.visit_body(&statement.body);
                for ast::ExceptHandler::ExceptHandler(handler) in &statement.handlers {
                    self.conditional_body(&handler.body);
                }
                self.visit_body(&statement.orelse);
                self.visit_body(&statement.finalbody);
            }
            Stmt::For(_) | Stmt::While(_) | Stmt::Match(_) => {
                let around = std::mem::replace(&mut self.is_conditional, true);
                visitor::walk_stmt(self, statement);
                self.is_conditional = around;
            }
            _ => visitor::walk_stmt(self, statement),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        visitor::walk_expr(self, expr);
        if let Expr::Call(call) = expr
            && is_store_call(self.db, self.python, self.file, &self.scopes, &call.func)
        {
            self.store(call);
        }
    }
}

#[cfg(test)]
mod tests {

    use crate::compose::test_support::Fixture;
    use crate::launch::execution::workspace_store;

    /// Each stored config as `path @package line,line`, and each call that is not read as
    /// `? line`.
    fn stored(files: &[(&str, &str)]) -> Vec<String> {
        let fixture = Fixture::with_files(files);
        let (db, python) = fixture.env();
        let store = workspace_store(&db, python);
        let configs = store.configs.iter().map(|(path, configs)| {
            let package = configs[0].config.package.as_ref();
            let package = package.map_or(String::new(), |header| format!(" @{}", header.package));
            let calls: Vec<String> = configs.iter().map(|c| c.config.call.to_string()).collect();
            format!("{path}{package} {}", calls.join(" "))
        });
        let unread = store
            .unread
            .iter()
            .map(|unread| format!("? {}", unread.call));
        configs.chain(unread).collect()
    }

    const IMPORT: &str = "from hydra.core.config_store import ConfigStore\n";

    fn from_source(source: &str) -> Vec<String> {
        stored(&[("a.py", &format!("{IMPORT}{source}"))])
    }

    #[test]
    fn a_store_call_is_found_through_the_names_of_the_store() {
        for source in [
            "ConfigStore.instance().store(name='x', node={})\n",
            "ConfigStore.instance().store('x.yaml', {})\n",
            "ConfigStore().store('x', {})\n",
            "cs = ConfigStore.instance(); cs.store('x', {})\n",
            "def add(cs: ConfigStore): cs.store('x', {})\n",
        ] {
            assert_eq!(from_source(source), ["x a.py:2"], "{source}");
        }
        assert_eq!(
            stored(&[(
                "a.py",
                "import hydra.core.config_store as c\nc.ConfigStore.instance().store('x', {})\n"
            )]),
            ["x a.py:2"]
        );
        // Another object with a method `store`.
        assert_eq!(from_source("db = connect()\ndb.store('x', {})\n"), [""; 0]);
    }

    #[test]
    fn a_store_object_can_have_any_name() {
        for source in [
            "db = ConfigStore.instance()\ndb.store('x', {})\n",
            "a = b = ConfigStore.instance()\nb.store('x', {})\n",
            "cs = ConfigStore.instance(); registry = cs\nregistry.store('x', {})\n",
            "cs: ConfigStore = make()\ncs.store('x', {})\n",
            "def add(cs: 'ConfigStore'):\n    cs.store('x', {})\n",
            "cs = ConfigStore.instance()\ndef add(): cs.store('x', {})\ndef other(cs): ...\n",
            "cs = connect()\ndef add(cs: ConfigStore): cs.store('x', {})\n",
        ] {
            assert_eq!(from_source(source), ["x a.py:3"], "{source}");
        }
        // Another object with the name `cs`.
        for source in [
            "cs = ConfigStore.instance()\ncs = connect()\ncs.store('x', {})\n",
            "cs = ConfigStore.instance()\ndef add(cs): cs.store('x', {})\n",
            "a = b\nb = a\na.store('x', {})\n",
        ] {
            assert_eq!(from_source(source), [""; 0], "{source}");
        }
    }

    #[test]
    fn a_name_has_the_value_of_its_last_assignment() {
        let own = "cs = ConfigStore.instance()\n";
        for (source, line) in [
            (format!("{own}cs.store('x', {{}})\ncs = 1\n"), 3),
            (format!("cs = connect()\n{own}cs.store('x', {{}})\n"), 4),
            (
                format!("cs = connect()\ndef f():\n    {own}    cs.store('x', {{}})\n"),
                5,
            ),
            (
                format!("cs = None\nif FAST:\n    {own}cs.store('x', {{}})\n"),
                5,
            ),
            (
                format!("cs = connect()\nif FAST:\n    {own}    cs.store('x', {{}})\n"),
                5,
            ),
            (
                format!(
                    "cs = None\ndef f():\n    global cs\n    {own}def g(): cs.store('x', {{}})\n"
                ),
                6,
            ),
            (format!("{own}def f(cs=cs):\n    cs.store('x', {{}})\n"), 4),
            (
                format!("{own}f(lambda cs: 1, [cs for cs in y])\ncs.store('x', {{}})\n"),
                4,
            ),
        ] {
            assert_eq!(from_source(&source), [format!("x a.py:{line}")], "{source}");
        }
        for source in [
            format!("{own}cs = connect()\ncs.store('x', {{}})\n"),
            format!("{own}def f(cs): cs.store('x', {{}})\n"),
            format!("{own}if FAST:\n    cs = connect()\ncs.store('x', {{}})\n"),
            format!("{own}for i in y:\n    cs.store('x', {{}})\n    cs = connect()\n"),
            format!("{own}with connect() as cs:\n    cs.store('x', {{}})\n"),
            "a = b\nb = a\na.store('x', {})\n".to_string(),
        ] {
            assert_eq!(from_source(&source), [""; 0], "{source}");
        }
    }

    #[test]
    fn a_store_object_can_be_an_attribute() {
        let init = "    def __init__(self): self.db = ConfigStore.instance()\n";
        let add = "    def add(self): self.db.store('x', {})\n";
        for source in [
            format!("class A:\n{init}{add}"),
            format!("class A:\n    db = ConfigStore.instance()\n{add}"),
            format!("class A:\n    db: ConfigStore\n{add}"),
            format!("class A:\n    db: ConfigStore | None = None\n{add}"),
            format!("class A:\n    def __init__(self, cs: ConfigStore): self.db = cs\n{add}"),
            format!("class A:\n{init}A().db.store('x', {{}})\n"),
        ] {
            assert_eq!(from_source(&source), ["x a.py:4"], "{source}");
        }
        for source in [
            format!("class A:\n{init}class B(A):\n{add}"),
            format!("class A:\n{init}a = A()\na.db.store('x', {{}})\n"),
            format!("class A:\n{init}def f(a: A):\n    a.db.store('x', {{}})\n"),
        ] {
            assert_eq!(from_source(&source), ["x a.py:5"], "{source}");
        }
        // In a base class of another file.
        let base = format!("{IMPORT}class A:\n{init}");
        let child = format!("from base import A\nclass B(A):\n{add}");
        let files = [("base.py", base.as_str()), ("child.py", &child)];
        assert_eq!(stored(&files), ["x child.py:3"]);

        for source in [
            format!("class A:\n    def __init__(self, db): self.db = db\n{add}"),
            format!("class A:\n{init}    def reset(self): self.db = connect()\n{add}"),
            format!("class A:\n{init}class B:\n{add}"),
        ] {
            assert_eq!(from_source(&source), [""; 0], "{source}");
        }
    }

    #[test]
    fn a_store_object_can_come_from_another_file() {
        let made = format!("{IMPORT}cs = ConfigStore.instance()\n");
        for (init, user) in [
            ("", "from p.made import cs\ncs.store('x', {})\n"),
            ("", "from p.made import cs as db\ndb.store('x', {})\n"),
            ("", "from .made import cs\ncs.store('x', {})\n"),
            ("", "from . import made\nmade.cs.store('x', {})\n"),
            ("", "from p import made as m\nm.cs.store('x', {})\n"),
            ("", "import p.made\np.made.cs.store('x', {})\n"),
            ("", "import p.made as m\nm.cs.store('x', {})\n"),
            ("", "from .made import *\ncs.store('x', {})\n"),
            (
                "",
                "from .made import ConfigStore\nConfigStore.instance().store('x', {})\n",
            ),
            (
                "from .made import cs\n",
                "from p import cs\ncs.store('x', {})\n",
            ),
            (
                "from .made import *\n",
                "from . import cs\ncs.store('x', {})\n",
            ),
            (
                "from .made import cs as registry\n",
                "import p\np.registry.store('x', {})\n",
            ),
            (
                "from . import made\n",
                "from . import made\nmade.cs.store('x', {})\n",
            ),
            (
                "from p import made\n",
                "import p.made\np.made.cs.store('x', {})\n",
            ),
        ] {
            let files = [
                ("p/__init__.py", init),
                ("p/made.py", &made),
                ("p/user.py", user),
            ];
            assert_eq!(stored(&files), ["x p/user.py:2"], "{init}{user}");
        }
        // The files of a script directory below the workspace root.
        let files = [
            ("scripts/made.py", made.as_str()),
            (
                "scripts/p/user.py",
                "from made import cs\ncs.store('x', {})\n",
            ),
        ];
        assert_eq!(stored(&files), ["x scripts/p/user.py:2"]);

        for made in [
            "cs = connect()\n",
            "def f():\n    from hydra.core.config_store import ConfigStore\n    cs = ConfigStore.instance()\n",
            "from user import cs\n",
        ] {
            let user = "from made import cs\ncs.store('x', {})\n";
            let files = [("made.py", made), ("user.py", user)];
            assert_eq!(stored(&files), [""; 0], "{made}");
        }
    }

    #[test]
    fn the_group_and_the_package_are_read() {
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\nG = 'db/engine'\ncs.store('x', {}, G, 'a.b')\ncs.store(name='x', node={}, group='db', package='_global_')\n"
            ),
            ["db/engine/x @a.b a.py:4", "db/x @_global_ a.py:5"]
        );
    }

    #[test]
    fn a_name_that_code_builds_is_not_read() {
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\nfor i in range(2):\n    cs.store(f'x{i}', {})\ncs.store(**options)\ncs.store('y', {}, group=group())\n"
            ),
            ["? a.py:4", "? a.py:5", "? a.py:6"]
        );
    }

    #[test]
    fn the_last_call_of_a_block_replaces_the_earlier_ones() {
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\ncs.store('x', {})\ncs.store('x', {'a': 1})\n"
            ),
            ["x a.py:4"]
        );
        assert_eq!(
            from_source(
                "cs = ConfigStore.instance()\nif fast:\n    cs.store('x', {})\nelse:\n    cs.store('x', {'a': 1})\n"
            ),
            ["x a.py:4 a.py:6"]
        );
    }

    #[test]
    fn two_files_that_store_the_same_dataclass_agree() {
        let schema = "from dataclasses import dataclass\n\n@dataclass\nclass A:\n    n: int = 1\n";
        let call = |node: &str| {
            format!("{IMPORT}from schema import A\nConfigStore.instance().store('x', {node})\n")
        };
        assert_eq!(
            stored(&[
                ("a.py", &call("A")),
                ("b.py", &call("A")),
                ("schema.py", schema)
            ]),
            ["x a.py:3"]
        );
        assert_eq!(
            stored(&[
                ("a.py", &call("A")),
                ("b.py", &call("A(n=2)")),
                ("schema.py", schema)
            ]),
            ["x a.py:3 b.py:3"]
        );
    }
}
