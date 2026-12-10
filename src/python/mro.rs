//! What a class inherits: walking its bases for constructors, docstrings,
//! attributes and methods.

use ruff_db::files::File;
use std::sync::Arc;
use ty_module_resolver::ResolverEnvironment;

use super::extract::{
    ClassAttribute, extract_class_attribute, extract_class_info, extract_method_info,
};
use super::import_resolver::{ImportResolver, ResolvedSymbol};
use super::model::{ClassAttributeInfo, FunctionSignature, split_target};
use super::modules::{SymbolName, resolve_module_by_name};

/// The salsa key for a class: the file it is defined in and its name.
#[salsa::interned]
pub(super) struct ClassKey {
    #[returns(copy)]
    pub file: File,
    pub class: String,
}

/// Bases that exist only for the type system: they carry no constructor,
/// docstring or attributes of their own, so MRO walks skip them.
const TYPE_ONLY_BASES: &[&str] = &["object", "ABC", "Protocol", "Generic"];

/// Cached docstring + `__init__` resolution for a class, walking its MRO.
///
/// Salsa memoises each `(class_key, environment)` pair, so parent classes
/// shared across different child classes are resolved at most once per revision.
/// The own class properties take priority; parent properties fill in only what
/// is missing.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ClassMembers {
    docstring: Option<String>,
    init_signature: Option<FunctionSignature>,
    new_signature: Option<FunctionSignature>,
    all_bases_resolved: bool,
}

#[derive(Clone, Debug)]
pub(super) struct InheritedClassMembers {
    inner: Arc<ClassMembers>,
}

impl InheritedClassMembers {
    fn new(
        docstring: Option<String>,
        init_signature: Option<FunctionSignature>,
        new_signature: Option<FunctionSignature>,
        all_bases_resolved: bool,
    ) -> Self {
        Self {
            inner: Arc::new(ClassMembers {
                docstring,
                init_signature,
                new_signature,
                all_bases_resolved,
            }),
        }
    }

    /// Resolved docstring — from the class itself or the nearest ancestor that has one.
    pub fn docstring(&self) -> Option<&String> {
        self.inner.docstring.as_ref()
    }

    /// Resolved `__init__` signature — from the class itself or the nearest ancestor.
    pub fn init_signature(&self) -> Option<&FunctionSignature> {
        self.inner.init_signature.as_ref()
    }

    /// Resolved `__new__` signature — from the class itself or the nearest ancestor.
    ///
    /// Only meaningful when [`init_signature`](Self::init_signature) is `None`; see
    /// [`ClassInfo::new_signature`](crate::python::model::ClassInfo::new_signature).
    pub fn new_signature(&self) -> Option<&FunctionSignature> {
        self.inner.new_signature.as_ref()
    }

    /// Whether every base class along the walked MRO was found.
    pub fn all_bases_resolved(&self) -> bool {
        self.inner.all_bases_resolved
    }

    /// Fill each `None` slot from these docs.
    pub(super) fn fill_missing(
        &self,
        docstring: &mut Option<String>,
        init: &mut Option<FunctionSignature>,
        new_signature: &mut Option<FunctionSignature>,
    ) {
        fill(docstring, self.docstring());
        fill(init, self.init_signature());
        fill(new_signature, self.new_signature());
    }
}

pub(super) fn fill<T: Clone>(slot: &mut Option<T>, from: Option<&T>) {
    if slot.is_none() {
        *slot = from.cloned();
    }
}

/// The key of each base class in `base_classes` that the MRO walks visit, or
/// `None` for a base that did not resolve.
fn parent_keys<'db, 'a>(
    db: &'db dyn ty_module_resolver::Db,
    file: File,
    base_classes: &'a [String],
    environment: ResolverEnvironment<'db>,
) -> impl Iterator<Item = Option<ClassKey<'db>>> + 'a
where
    'db: 'a,
{
    base_classes
        .iter()
        .filter(|base| !TYPE_ONLY_BASES.contains(&base_class_name(base)))
        .map(move |base| {
            let base = resolve_base_class(db, file, base, environment)?;
            Some(ClassKey::new(db, base.file, base.name))
        })
}

impl PartialEq for InheritedClassMembers {
    /// Value equality (deep-compares the resolved docstring and `__init__`).
    fn eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }
}
impl Eq for InheritedClassMembers {}

/// A class attribute and the class in the MRO that assigns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InheritedAttribute {
    pub info: ClassAttributeInfo,
    pub file: File,
    pub class: String,
}

/// Cached result of looking up a class attribute by walking the MRO.
///
/// `None` inner value means the attribute was not found on the class or any parent.
#[derive(Clone, Debug)]
pub(super) struct ClassAttributeLookup {
    inner: Arc<Option<InheritedAttribute>>,
}

impl ClassAttributeLookup {
    fn found(info: ClassAttributeInfo, file: File, class: String) -> Self {
        Self {
            inner: Arc::new(Some(InheritedAttribute { info, file, class })),
        }
    }

    fn not_found() -> Self {
        Self {
            inner: Arc::new(None),
        }
    }

    /// The attribute, if the class or a parent assigns it.
    pub fn get(&self) -> Option<&InheritedAttribute> {
        self.inner.as_ref().as_ref()
    }
}

impl PartialEq for ClassAttributeLookup {
    /// Value equality (deep-compares the resolved attribute, file path, and class).
    fn eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }
}
impl Eq for ClassAttributeLookup {}

/// Cached docstring + `__init__` resolution for one class, including its MRO.
///
/// The query calls `extract_class_info` for the class itself and, for any missing property,
/// recursively invokes itself for each parent (MRO order, left-to-right).
/// Salsa memoises every node independently, so a grandparent shared by two
/// sibling classes is resolved only once per revision.
///
/// `cycle_result` handles circular inheritance (invalid Python) gracefully by
/// returning empty docs rather than panicking.
#[salsa::tracked(returns(clone), lru = 512, cycle_result = inherited_class_members_cycle)]
pub(super) fn inherited_class_members<'db>(
    db: &'db dyn ty_module_resolver::Db,
    class_key: ClassKey<'db>,
    environment: ResolverEnvironment<'db>,
) -> InheritedClassMembers {
    let file = class_key.file(db);
    let class_name = class_key.class(db).as_str();
    let python_version = environment.python_version(db);

    let class_info = match extract_class_info(db, file, class_name, python_version) {
        Some(class_info) => class_info,
        None => {
            return match ImportResolver::new(db, environment).resolve_symbol(file, class_name) {
                Some(resolved) => {
                    let resolved_key = ClassKey::new(db, resolved.file, resolved.name);
                    if resolved_key == class_key {
                        return InheritedClassMembers::new(None, None, None, false);
                    }
                    inherited_class_members(db, resolved_key, environment)
                }
                None => InheritedClassMembers::new(None, None, None, false),
            };
        }
    };

    let mut docstring = class_info.docstring;
    let mut init = class_info.init_signature;
    let mut new_signature = class_info.new_signature;

    if docstring.is_some() && init.is_some() {
        return InheritedClassMembers::new(docstring, init, new_signature, true);
    }

    // Tracks whether the walk saw the whole hierarchy. Only meaningful when it
    // finds no `__init__`.
    let mut all_bases_resolved = true;

    for parent_key in parent_keys(db, file, &class_info.base_classes, environment) {
        let Some(parent_key) = parent_key else {
            all_bases_resolved = false;
            continue;
        };
        let parent_docs = inherited_class_members(db, parent_key, environment);
        all_bases_resolved &= parent_docs.all_bases_resolved();
        parent_docs.fill_missing(&mut docstring, &mut init, &mut new_signature);
        if docstring.is_some() && init.is_some() {
            break;
        }
    }

    InheritedClassMembers::new(docstring, init, new_signature, all_bases_resolved)
}

fn inherited_class_members_cycle(
    _db: &dyn ty_module_resolver::Db,
    _id: salsa::Id,
    _class_key: ClassKey,
    _environment: ResolverEnvironment,
) -> InheritedClassMembers {
    InheritedClassMembers::new(None, None, None, true)
}

/// Cached class-attribute lookup, walking the MRO when not found directly.
///
/// Each `(class_key, attribute_key, environment)` triple is memoised, so
/// shared parent classes are looked up at most once per revision.
///
/// `cycle_result` handles circular inheritance gracefully.
#[salsa::tracked(returns(clone), lru = 512, cycle_result = class_parent_attribute_cycle)]
pub(super) fn class_parent_attribute<'db>(
    db: &'db dyn ty_module_resolver::Db,
    class_key: ClassKey<'db>,
    attribute_key: SymbolName<'db>,
    environment: ResolverEnvironment<'db>,
) -> ClassAttributeLookup {
    let file = class_key.file(db);
    let class_name = class_key.class(db).as_str();
    let attribute_name = attribute_key.value(db);
    let python_version = environment.python_version(db);

    // An attribute the class defines shadows its parents', even one that
    // cannot resolve.
    match extract_class_attribute(db, file, class_name, attribute_name, python_version) {
        ClassAttribute::Found(info) => {
            return ClassAttributeLookup::found(info, file, class_name.to_string());
        }
        ClassAttribute::Unresolvable => return ClassAttributeLookup::not_found(),
        ClassAttribute::Absent => {}
    }

    let Some(class_info) = extract_class_info(db, file, class_name, python_version) else {
        return ClassAttributeLookup::not_found();
    };

    for parent_key in parent_keys(db, file, &class_info.base_classes, environment).flatten() {
        let result = class_parent_attribute(db, parent_key, attribute_key, environment);
        if result.get().is_some() {
            return result;
        }
    }

    ClassAttributeLookup::not_found()
}

fn class_parent_attribute_cycle(
    _db: &dyn ty_module_resolver::Db,
    _id: salsa::Id,
    _class_key: ClassKey,
    _attribute_key: SymbolName,
    _environment: ResolverEnvironment,
) -> ClassAttributeLookup {
    ClassAttributeLookup::not_found()
}

/// The class that defines the method `method_key` for `class_key`: the class
/// itself, or the first class in its MRO that does.
#[salsa::tracked(returns(copy), lru = 512, cycle_result = class_defining_method_cycle)]
pub(super) fn class_defining_method<'db>(
    db: &'db dyn ty_module_resolver::Db,
    class_key: ClassKey<'db>,
    method_key: SymbolName<'db>,
    environment: ResolverEnvironment<'db>,
) -> Option<ClassKey<'db>> {
    let file = class_key.file(db);
    let class_name = class_key.class(db).as_str();
    let python_version = environment.python_version(db);

    if extract_method_info(db, file, class_name, method_key.value(db), python_version).is_some() {
        return Some(class_key);
    }
    let class_info = extract_class_info(db, file, class_name, python_version)?;
    parent_keys(db, file, &class_info.base_classes, environment)
        .flatten()
        .find_map(|parent_key| class_defining_method(db, parent_key, method_key, environment))
}

fn class_defining_method_cycle<'db>(
    _db: &'db dyn ty_module_resolver::Db,
    _id: salsa::Id,
    _class_key: ClassKey<'db>,
    _method_key: SymbolName<'db>,
    _environment: ResolverEnvironment<'db>,
) -> Option<ClassKey<'db>> {
    None
}

/// Resolve a base class expression to the file and name of the class.
///
/// This function handles:
/// - Simple names: `ParentClass` - looks up in the current file's imports
/// - Qualified names: `module.ClassName` - resolves the module path
pub(super) fn resolve_base_class<'db>(
    db: &'db dyn ty_module_resolver::Db,
    current_file: File,
    base_class_expr: &str,
    environment: ResolverEnvironment<'db>,
) -> Option<ResolvedSymbol> {
    let base_class_expr = base_class_name(base_class_expr);

    // Qualified name like `module.ClassName`. The cached lookup is shared
    // across the MRO walk and across sibling hover requests.
    if let Some((module_path, class_name)) = split_target(base_class_expr)
        && let Some(file) = resolve_module_by_name(db, module_path, environment)
    {
        return Some(ResolvedSymbol {
            file,
            name: class_name.to_string(),
        });
    }

    // Simple name - try to resolve through imports in the current file
    let resolver = ImportResolver::new(db, environment);
    if let Some(resolved) = resolver.resolve_symbol(current_file, base_class_expr) {
        return Some(resolved);
    }

    // Check if the class is defined in the same file
    extract_class_info(
        db,
        current_file,
        base_class_expr,
        environment.python_version(db),
    )
    .map(|_| ResolvedSymbol {
        file: current_file,
        name: base_class_expr.to_string(),
    })
}

/// The class named by a base-class expression, with any generic subscript
/// removed: `Sequence[_T_co]` is `Sequence` and `typing.Generic[T]` is
/// `typing.Generic`.
pub(super) fn base_class_name(base_class_expr: &str) -> &str {
    base_class_expr
        .split('[')
        .next()
        .unwrap_or(base_class_expr)
        .trim()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruff_db::files::{FilePath, system_path_to_file};
    use std::path::{Path, PathBuf};

    use crate::database::HydraDatabase;
    use crate::database::tests::TestDb;
    use crate::python::environment::resolver_environment_for_roots;
    use crate::python::model::ParameterKind;
    use crate::python::test_support::{sig_for, sig_param, system_file, system_path, test_db};

    /// Minimal `FunctionSignature` with `param_count` positional parameters.
    fn test_sig(name: &str, param_count: usize) -> FunctionSignature {
        let parameters = (0..param_count)
            .map(|i| sig_param(&format!("p{i}"), ParameterKind::PositionalOrKeyword))
            .collect();
        sig_for(name, parameters)
    }

    /// Sync `path` as the LSP client reports it on a `did_change_watched_files`
    /// event: by its lexical path, not resolving symlinks.
    fn sync_lexical(db: &mut HydraDatabase, path: &Path) {
        File::sync_path(db, &system_path(path));
    }

    /// Write a 3-file `Child -> Parent -> GrandParent` workspace and return the
    /// file paths. `gp_body` is the body of the GrandParent class file.
    fn write_mro_workspace(workspace: &Path, gp_body: &str) -> (PathBuf, PathBuf, PathBuf) {
        use filetime::{FileTime, set_file_mtime};
        use std::fs;

        let gp = workspace.join("gp.py");
        fs::write(&gp, gp_body).expect("write gp");
        let parent = workspace.join("parent.py");
        fs::write(
            &parent,
            "from gp import GrandParent\n\n\nclass Parent(GrandParent):\n    pass\n",
        )
        .expect("write parent");
        let child = workspace.join("child.py");
        fs::write(
            &child,
            "from parent import Parent\n\n\nclass Child(Parent):\n    pass\n",
        )
        .expect("write child");
        for f in [&gp, &parent, &child] {
            set_file_mtime(f, FileTime::from_unix_time(1_000_000, 0)).expect("set mtime");
        }
        (gp, parent, child)
    }

    #[test]
    fn test_class_key_is_shared_across_path_spellings() {
        use ruff_db::system::DbWithWritableSystem;

        let mut db = TestDb::new();
        db.write_file("/work/models.py", "").expect("write models");
        let file = |path: &str| system_path_to_file(&db, path).expect("file exists");

        let key = ClassKey::new(&db, file("/work/pkg/../models.py"), "Model");
        assert_eq!(
            key.file(&db).path(&db),
            &FilePath::system("/work/models.py")
        );
        assert_eq!(key.class(&db), "Model");
        assert!(key == ClassKey::new(&db, file("/work/./models.py"), "Model"));
    }

    #[test]
    fn test_class_parent_docs_value_equality() {
        // Two independently-allocated results with identical contents must be
        // equal so salsa can backdate. Under the old `Arc::ptr_eq` impl these
        // were always `!=`.
        let a = InheritedClassMembers::new(
            Some("doc".to_string()),
            Some(test_sig("__init__", 1)),
            None,
            true,
        );
        let b = InheritedClassMembers::new(
            Some("doc".to_string()),
            Some(test_sig("__init__", 1)),
            None,
            true,
        );
        assert_eq!(a, b, "equal contents must compare equal (value equality)");

        // Differing contents must compare unequal — guards against false
        // negatives (failing to invalidate on a real change).
        let diff_doc = InheritedClassMembers::new(
            Some("other".to_string()),
            Some(test_sig("__init__", 1)),
            None,
            true,
        );
        assert_ne!(a, diff_doc, "different docstring must compare unequal");
        let diff_init = InheritedClassMembers::new(
            Some("doc".to_string()),
            Some(test_sig("__init__", 2)),
            None,
            true,
        );
        assert_ne!(
            a, diff_init,
            "different __init__ signature must compare unequal"
        );
    }

    #[test]
    fn test_cached_class_attribute_value_equality() {
        use ruff_db::system::DbWithWritableSystem;

        let mut db = TestDb::new();
        db.write_file("/p.py", "").expect("write p");
        db.write_file("/q.py", "").expect("write q");
        let p = system_path_to_file(&db, "/p.py").expect("p exists");
        let q = system_path_to_file(&db, "/q.py").expect("q exists");
        let attr = |v: &str| ClassAttributeInfo {
            name: "factory".to_string(),
            value: v.to_string(),
        };
        let a = ClassAttributeLookup::found(attr("Foo"), p, "C".to_string());
        let b = ClassAttributeLookup::found(attr("Foo"), p, "C".to_string());
        assert_eq!(a, b, "equal contents must compare equal (value equality)");

        // Each component participates in equality (no false negatives).
        let diff_value = ClassAttributeLookup::found(attr("Bar"), p, "C".to_string());
        assert_ne!(
            a, diff_value,
            "different attribute value must compare unequal"
        );
        let diff_file = ClassAttributeLookup::found(attr("Foo"), q, "C".to_string());
        assert_ne!(a, diff_file, "different file must compare unequal");

        let n1 = ClassAttributeLookup::not_found();
        let n2 = ClassAttributeLookup::not_found();
        assert_eq!(n1, n2, "two not-found results must compare equal");
        assert_ne!(a, n1, "found vs not-found must compare unequal");
    }

    #[test]
    fn test_class_parent_docs_backdates_on_irrelevant_ancestor_edit() {
        use filetime::{FileTime, set_file_mtime};
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();
        let gp_v1 = "class GrandParent:\n    \"\"\"gp docstring\"\"\"\n    def __init__(self, a):\n        pass\n";
        let (gp, _parent, child) = write_mro_workspace(workspace, gp_v1);

        let mut db = test_db();

        let r1 = {
            let sp = resolver_environment_for_roots(&db, &[workspace.to_path_buf()]);
            let child_key = ClassKey::new(&db, system_file(&db, &child), "Child");
            inherited_class_members(&db, child_key, sp)
        };
        // Prove the MRO walk really resolved through to GrandParent — otherwise
        // a trivially-empty result could make this test pass for the wrong reason.
        assert_eq!(
            r1.docstring().map(String::as_str),
            Some("gp docstring"),
            "Child must inherit GrandParent's docstring via the MRO"
        );
        assert_eq!(
            r1.init_signature().map(|s| s.parameters.len()),
            Some(2),
            "Child must inherit GrandParent's __init__(self, a) — 2 params incl. self"
        );

        // Append an unrelated function AFTER the class so GrandParent's own
        // docstring and __init__ spans are byte-for-byte unchanged.
        fs::write(&gp, format!("{gp_v1}\n\ndef unrelated():\n    pass\n")).expect("write gp v2");
        set_file_mtime(&gp, FileTime::from_unix_time(2_000_000, 0)).expect("bump gp mtime");
        sync_lexical(&mut db, &gp);

        let r2 = {
            let sp = resolver_environment_for_roots(&db, &[workspace.to_path_buf()]);
            let child_key = ClassKey::new(&db, system_file(&db, &child), "Child");
            inherited_class_members(&db, child_key, sp)
        };

        // Backdating: GrandParent re-executed but produced a value-equal result,
        // so its `changed_at` did not advance and the Parent/Child memos were
        // never re-run — the Child result is the *same* cached Arc.
        assert!(
            Arc::ptr_eq(&r1.inner, &r2.inner),
            "an irrelevant ancestor edit must backdate; the Child result must \
             not be recomputed (this fails under Arc::ptr_eq equality)"
        );
    }

    #[test]
    fn test_class_parent_docs_invalidates_on_relevant_ancestor_edit() {
        use filetime::{FileTime, set_file_mtime};
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();
        let (gp, _parent, child) = write_mro_workspace(
            workspace,
            "class GrandParent:\n    \"\"\"gp docstring\"\"\"\n    def __init__(self, a):\n        pass\n",
        );

        let mut db = test_db();
        let r1 = {
            let sp = resolver_environment_for_roots(&db, &[workspace.to_path_buf()]);
            let child_key = ClassKey::new(&db, system_file(&db, &child), "Child");
            inherited_class_members(&db, child_key, sp)
        };
        assert_eq!(r1.init_signature().map(|s| s.parameters.len()), Some(2));

        // Genuinely change GrandParent's __init__ signature: the inherited
        // result MUST update (no false negative).
        fs::write(
            &gp,
            "class GrandParent:\n    \"\"\"gp docstring\"\"\"\n    def __init__(self, a, b):\n        pass\n",
        )
        .expect("write gp v2");
        set_file_mtime(&gp, FileTime::from_unix_time(2_000_000, 0)).expect("bump gp mtime");
        sync_lexical(&mut db, &gp);

        let r2 = {
            let sp = resolver_environment_for_roots(&db, &[workspace.to_path_buf()]);
            let child_key = ClassKey::new(&db, system_file(&db, &child), "Child");
            inherited_class_members(&db, child_key, sp)
        };
        assert_eq!(
            r2.init_signature().map(|s| s.parameters.len()),
            Some(3),
            "a real __init__ change must propagate through the MRO"
        );
        assert!(r1 != r2, "result must differ after a meaningful change");
    }

    #[test]
    fn test_class_parent_attribute_backdates_on_irrelevant_ancestor_edit() {
        use filetime::{FileTime, set_file_mtime};
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();
        let gp_v1 = "class GrandParent:\n    factory = SomeFactory\n";
        let (gp, _parent, child) = write_mro_workspace(workspace, gp_v1);

        let mut db = test_db();
        let r1 = {
            let sp = resolver_environment_for_roots(&db, &[workspace.to_path_buf()]);
            let child_key = ClassKey::new(&db, system_file(&db, &child), "Child");
            let attr_key = SymbolName::new(&db, "factory".to_string());
            class_parent_attribute(&db, child_key, attr_key, sp)
        };
        assert_eq!(
            r1.get().map(|a| a.info.value.as_str()),
            Some("SomeFactory"),
            "Child must inherit GrandParent's `factory` attribute via the MRO"
        );

        // Append unrelated content; the `factory` assignment is unchanged.
        fs::write(&gp, format!("{gp_v1}\n\ndef unrelated():\n    pass\n")).expect("write gp v2");
        set_file_mtime(&gp, FileTime::from_unix_time(2_000_000, 0)).expect("bump gp mtime");
        sync_lexical(&mut db, &gp);

        let r2 = {
            let sp = resolver_environment_for_roots(&db, &[workspace.to_path_buf()]);
            let child_key = ClassKey::new(&db, system_file(&db, &child), "Child");
            let attr_key = SymbolName::new(&db, "factory".to_string());
            class_parent_attribute(&db, child_key, attr_key, sp)
        };
        assert!(
            Arc::ptr_eq(&r1.inner, &r2.inner),
            "an irrelevant ancestor edit must backdate the attribute lookup \
             (this fails under Arc::ptr_eq equality)"
        );
    }

    #[test]
    fn test_class_parent_attribute_invalidates_on_relevant_ancestor_edit() {
        use filetime::{FileTime, set_file_mtime};
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();
        let (gp, _parent, child) =
            write_mro_workspace(workspace, "class GrandParent:\n    factory = SomeFactory\n");

        let mut db = test_db();
        let r1 = {
            let sp = resolver_environment_for_roots(&db, &[workspace.to_path_buf()]);
            let child_key = ClassKey::new(&db, system_file(&db, &child), "Child");
            let attr_key = SymbolName::new(&db, "factory".to_string());
            class_parent_attribute(&db, child_key, attr_key, sp)
        };
        assert_eq!(r1.get().map(|a| a.info.value.as_str()), Some("SomeFactory"));

        // Change the attribute's value: the inherited result MUST update.
        fs::write(&gp, "class GrandParent:\n    factory = OtherFactory\n").expect("write gp v2");
        set_file_mtime(&gp, FileTime::from_unix_time(2_000_000, 0)).expect("bump gp mtime");
        sync_lexical(&mut db, &gp);

        let r2 = {
            let sp = resolver_environment_for_roots(&db, &[workspace.to_path_buf()]);
            let child_key = ClassKey::new(&db, system_file(&db, &child), "Child");
            let attr_key = SymbolName::new(&db, "factory".to_string());
            class_parent_attribute(&db, child_key, attr_key, sp)
        };
        assert_eq!(
            r2.get().map(|a| a.info.value.as_str()),
            Some("OtherFactory"),
            "a real attribute change must propagate through the MRO"
        );
        assert!(r1 != r2, "result must differ after a meaningful change");
    }

    /// When the workspace is reached through a symlinked path (the path the LSP client
    /// reports), a real ancestor edit must still invalidate the MRO memo.
    #[cfg(unix)]
    #[test]
    fn test_class_parent_docs_invalidates_via_symlinked_workspace() {
        use filetime::{FileTime, set_file_mtime};
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let real_ws = tmp.path().join("real");
        fs::create_dir_all(&real_ws).expect("create real workspace");
        let (gp, _parent, _child) = write_mro_workspace(
            &real_ws,
            "class GrandParent:\n    \"\"\"gp docstring\"\"\"\n    def __init__(self, a):\n        pass\n",
        );

        // Access the same tree through a symlink — this is the lexical path the
        // editor/client would report, distinct from the canonical `real/` path.
        let link_ws = tmp.path().join("link");
        std::os::unix::fs::symlink(&real_ws, &link_ws).expect("create workspace symlink");
        // Sanity: the symlink path really is non-canonical.
        assert_ne!(
            link_ws,
            link_ws.canonicalize().expect("canonicalize link"),
            "symlink path must differ from its canonical target for this test to be meaningful"
        );

        let mut db = test_db();
        let child_via_link = link_ws.join("child.py");
        let query = |db: &HydraDatabase| {
            let sp = resolver_environment_for_roots(db, std::slice::from_ref(&link_ws));
            let child_key = ClassKey::new(db, system_file(db, &child_via_link), "Child");
            inherited_class_members(db, child_key, sp)
        };

        let r1 = query(&db);
        assert_eq!(
            r1.init_signature().map(|s| s.parameters.len()),
            Some(2),
            "Child must inherit GrandParent's __init__(self, a) via the symlinked workspace"
        );

        // Genuinely change GrandParent's __init__, then sync the *lexical*
        // symlink path (as the client reports on a watch event).
        fs::write(
            &gp,
            "class GrandParent:\n    \"\"\"gp docstring\"\"\"\n    def __init__(self, a, b):\n        pass\n",
        )
        .expect("write gp v2");
        set_file_mtime(&gp, FileTime::from_unix_time(2_000_000, 0)).expect("bump gp mtime");
        sync_lexical(&mut db, &link_ws.join("gp.py"));

        let r2 = query(&db);
        assert_eq!(
            r2.init_signature().map(|s| s.parameters.len()),
            Some(3),
            "a real __init__ change must invalidate the MRO memo even when the \
             workspace is reached through a symlink"
        );
    }
}
