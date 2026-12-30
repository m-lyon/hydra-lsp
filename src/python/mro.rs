//! What a class inherits: walking its bases for constructors, docstrings,
//! attributes and methods.

use ruff_db::files::File;
use std::sync::Arc;
use ty_module_resolver::ResolverEnvironment;

use super::dataclass::{Unreadable, generated_init};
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
    is_uncertain: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InheritedClassMembers {
    inner: Arc<ClassMembers>,
}

impl InheritedClassMembers {
    fn new(
        docstring: Option<String>,
        init_signature: Option<FunctionSignature>,
        new_signature: Option<FunctionSignature>,
        all_bases_resolved: bool,
        is_uncertain: bool,
    ) -> Self {
        Self {
            inner: Arc::new(ClassMembers {
                docstring,
                init_signature,
                new_signature,
                all_bases_resolved,
                is_uncertain,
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

    /// Whether hydrust cannot tell which class gives the constructor.
    pub fn is_uncertain(&self) -> bool {
        self.inner.is_uncertain
    }

    /// The members of a class that Python can define in another way.
    fn uncertain() -> Self {
        Self::new(None, None, None, true, true)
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

/// A base class of a class.
pub(super) struct ParentKey<'db> {
    pub key: ClassKey<'db>,
    /// Whether another import can give the class another base.
    pub is_uncertain: bool,
}

/// Each base class in `base_classes` that the MRO walks visit, or `None` for
/// a base that did not resolve.
pub(super) fn parent_keys<'db, 'a>(
    db: &'db dyn ty_python_semantic::Db,
    file: File,
    base_classes: &'a [String],
    environment: ResolverEnvironment<'db>,
) -> impl Iterator<Item = Option<ParentKey<'db>>> + 'a
where
    'db: 'a,
{
    base_classes
        .iter()
        .filter(|base| !TYPE_ONLY_BASES.contains(&base_class_name(base)))
        .map(move |base| {
            let base = resolve_base_class(db, file, base, environment)?;
            Some(ParentKey {
                key: ClassKey::new(db, base.file, base.name),
                is_uncertain: base.is_uncertain,
            })
        })
}

/// A class attribute and the class in the MRO that assigns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InheritedAttribute {
    pub info: ClassAttributeInfo,
    pub file: File,
    pub class: String,
    /// Whether Python can use another definition of a class that the lookup went through.
    pub is_uncertain: bool,
}

/// Cached result of looking up a class attribute by walking the MRO.
///
/// `None` inner value means the attribute was not found on the class or any parent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ClassAttributeLookup {
    inner: Arc<Option<InheritedAttribute>>,
}

impl ClassAttributeLookup {
    fn found(info: ClassAttributeInfo, file: File, class: String) -> Self {
        Self {
            inner: Arc::new(Some(InheritedAttribute {
                info,
                file,
                class,
                is_uncertain: false,
            })),
        }
    }

    /// This lookup through a class that is `is_uncertain`.
    fn through(self, is_uncertain: bool) -> Self {
        let Some(found) = self
            .get()
            .filter(|found| is_uncertain && !found.is_uncertain)
        else {
            return self;
        };
        let found = InheritedAttribute {
            is_uncertain,
            ..found.clone()
        };
        Self {
            inner: Arc::new(Some(found)),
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
    db: &'db dyn ty_python_semantic::Db,
    class_key: ClassKey<'db>,
    environment: ResolverEnvironment<'db>,
) -> InheritedClassMembers {
    let file = class_key.file(db);
    let class_name = class_key.class(db).as_str();

    let class_info = match extract_class_info(db, file, class_name, environment) {
        Some(class_info) => class_info,
        None => {
            return match ImportResolver::new(db, environment).resolve_symbol(file, class_name) {
                Some(resolved) if resolved.is_uncertain => InheritedClassMembers::uncertain(),
                Some(resolved) => {
                    let resolved_key = ClassKey::new(db, resolved.file, resolved.name);
                    if resolved_key == class_key {
                        return InheritedClassMembers::new(None, None, None, false, false);
                    }
                    inherited_class_members(db, resolved_key, environment)
                }
                None => InheritedClassMembers::new(None, None, None, false, false),
            };
        }
    };

    if class_info.is_uncertain {
        return InheritedClassMembers::uncertain();
    }
    let mut docstring = class_info.docstring;
    let mut init = class_info.init_signature;
    let mut new_signature = class_info.new_signature;
    let mut is_uncertain = false;

    // `@dataclass` does not replace an `__init__` that the class defines.
    let mut has_unread_init = false;
    if init.is_none() {
        match generated_init(db, class_key, class_info.range, environment) {
            Ok(generated) => init = generated,
            Err(Unreadable) => has_unread_init = true,
        }
    }

    if docstring.is_some() && init.is_some() {
        return InheritedClassMembers::new(docstring, init, new_signature, true, false);
    }

    // Tracks whether the walk saw the whole hierarchy. Only meaningful when it
    // finds no `__init__`.
    let mut all_bases_resolved = true;

    for parent in parent_keys(db, file, &class_info.base_classes, environment) {
        let Some(parent) = parent else {
            all_bases_resolved = false;
            continue;
        };
        let parent_docs = match parent.is_uncertain {
            true => InheritedClassMembers::uncertain(),
            false => inherited_class_members(db, parent.key, environment),
        };
        all_bases_resolved &= parent_docs.all_bases_resolved();
        is_uncertain |= init.is_none() && parent_docs.is_uncertain();
        parent_docs.fill_missing(&mut docstring, &mut init, &mut new_signature);
        // An uncertain parent can also define what a later parent defines.
        if parent_docs.is_uncertain() || docstring.is_some() && init.is_some() {
            break;
        }
    }
    if has_unread_init {
        (init, new_signature, all_bases_resolved) = (None, None, false);
    }

    InheritedClassMembers::new(
        docstring,
        init,
        new_signature,
        all_bases_resolved,
        is_uncertain,
    )
}

fn inherited_class_members_cycle(
    _db: &dyn ty_python_semantic::Db,
    _id: salsa::Id,
    _class_key: ClassKey,
    _environment: ResolverEnvironment,
) -> InheritedClassMembers {
    InheritedClassMembers::new(None, None, None, true, false)
}

/// Cached class-attribute lookup, walking the MRO when not found directly.
///
/// Each `(class_key, attribute_key, environment)` triple is memoised, so
/// shared parent classes are looked up at most once per revision.
///
/// `cycle_result` handles circular inheritance gracefully.
#[salsa::tracked(returns(clone), lru = 512, cycle_result = class_parent_attribute_cycle)]
pub(super) fn class_parent_attribute<'db>(
    db: &'db dyn ty_python_semantic::Db,
    class_key: ClassKey<'db>,
    attribute_key: SymbolName<'db>,
    environment: ResolverEnvironment<'db>,
) -> ClassAttributeLookup {
    let file = class_key.file(db);
    let class_name = class_key.class(db).as_str();
    let attribute_name = attribute_key.value(db);
    // An attribute the class defines shadows its parents', even one that
    // cannot resolve.
    match extract_class_attribute(db, file, class_name, attribute_name, environment) {
        ClassAttribute::Found(info) => {
            return ClassAttributeLookup::found(info, file, class_name.to_string());
        }
        ClassAttribute::Unresolvable => return ClassAttributeLookup::not_found(),
        ClassAttribute::Absent => {}
    }

    let Some(class_info) = extract_class_info(db, file, class_name, environment) else {
        return ClassAttributeLookup::not_found();
    };

    let mut is_uncertain = class_info.is_uncertain;
    for parent in parent_keys(db, file, &class_info.base_classes, environment).flatten() {
        is_uncertain |= parent.is_uncertain;
        let result = class_parent_attribute(db, parent.key, attribute_key, environment);
        if result.get().is_some() {
            return result.through(is_uncertain);
        }
    }

    ClassAttributeLookup::not_found()
}

fn class_parent_attribute_cycle(
    _db: &dyn ty_python_semantic::Db,
    _id: salsa::Id,
    _class_key: ClassKey,
    _attribute_key: SymbolName,
    _environment: ResolverEnvironment,
) -> ClassAttributeLookup {
    ClassAttributeLookup::not_found()
}

/// The class that defines the method `method_key` for `class_key`: the class
/// itself, or the first class in its MRO that does. Also whether Python can use
/// another definition of a class that the lookup went through.
#[salsa::tracked(returns(copy), lru = 512, cycle_result = class_defining_method_cycle)]
pub(super) fn class_defining_method<'db>(
    db: &'db dyn ty_python_semantic::Db,
    class_key: ClassKey<'db>,
    method_key: SymbolName<'db>,
    environment: ResolverEnvironment<'db>,
) -> Option<(ClassKey<'db>, bool)> {
    let file = class_key.file(db);
    let class_name = class_key.class(db).as_str();

    if extract_method_info(db, file, class_name, method_key.value(db), environment).is_some() {
        return Some((class_key, false));
    }
    let class_info = extract_class_info(db, file, class_name, environment)?;
    let mut is_uncertain = class_info.is_uncertain;
    parent_keys(db, file, &class_info.base_classes, environment)
        .flatten()
        .find_map(|parent| {
            is_uncertain |= parent.is_uncertain;
            let found = class_defining_method(db, parent.key, method_key, environment);
            found.map(|(class, is_unclear)| (class, is_uncertain || is_unclear))
        })
}

fn class_defining_method_cycle<'db>(
    _db: &'db dyn ty_python_semantic::Db,
    _id: salsa::Id,
    _class_key: ClassKey<'db>,
    _method_key: SymbolName<'db>,
    _environment: ResolverEnvironment<'db>,
) -> Option<(ClassKey<'db>, bool)> {
    None
}

/// Resolve a base class expression to the file and name of the class.
///
/// This function handles:
/// - Simple names: `ParentClass` - looks up in the current file's imports
/// - Qualified names: `module.ClassName` - resolves the module path
pub(crate) fn resolve_base_class<'db>(
    db: &'db dyn ty_python_semantic::Db,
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
            is_uncertain: false,
        });
    }

    // Simple name - try to resolve through imports in the current file
    let resolver = ImportResolver::new(db, environment);
    if let Some(resolved) = resolver
        .resolve_symbol(current_file, base_class_expr)
        .or_else(|| resolver.resolve_attribute(current_file, base_class_expr))
    {
        return Some(resolved);
    }

    // Check if the class is defined in the same file
    extract_class_info(db, current_file, base_class_expr, environment).map(|_| ResolvedSymbol {
        file: current_file,
        name: base_class_expr.to_string(),
        is_uncertain: false,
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
    use crate::python::test_support::{
        set_mtime, sig_for, sig_param, system_file, system_path, test_db,
    };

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
    /// path of the GrandParent file, whose text is `gp_body`.
    fn write_mro_workspace(workspace: &Path, gp_body: &str) -> PathBuf {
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
            set_mtime(f, 1_000_000).expect("set mtime");
        }
        gp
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
            false,
        );
        let b = InheritedClassMembers::new(
            Some("doc".to_string()),
            Some(test_sig("__init__", 1)),
            None,
            true,
            false,
        );
        assert_eq!(a, b, "equal contents must compare equal (value equality)");

        // Differing contents must compare unequal — guards against false
        // negatives (failing to invalidate on a real change).
        let diff_doc = InheritedClassMembers::new(
            Some("other".to_string()),
            Some(test_sig("__init__", 1)),
            None,
            true,
            false,
        );
        assert_ne!(a, diff_doc, "different docstring must compare unequal");
        let diff_init = InheritedClassMembers::new(
            Some("doc".to_string()),
            Some(test_sig("__init__", 2)),
            None,
            true,
            false,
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

    const GRAND_PARENT: &str = "class GrandParent:\n    \"\"\"gp docstring\"\"\"\n    def __init__(self, a):\n        pass\n";
    const GRAND_PARENT_WITH_B: &str = "class GrandParent:\n    \"\"\"gp docstring\"\"\"\n    def __init__(self, a, b):\n        pass\n";

    /// What `Child` of the workspace at `root` inherits.
    fn child_members(db: &HydraDatabase, root: &Path) -> InheritedClassMembers {
        let environment = resolver_environment_for_roots(db, &[root.to_path_buf()]);
        let child = ClassKey::new(db, system_file(db, &root.join("child.py")), "Child");
        inherited_class_members(db, child, environment)
    }

    /// The `factory` attribute that `Child` of the workspace at `root` inherits.
    fn child_factory(db: &HydraDatabase, root: &Path) -> ClassAttributeLookup {
        let environment = resolver_environment_for_roots(db, &[root.to_path_buf()]);
        let child = ClassKey::new(db, system_file(db, &root.join("child.py")), "Child");
        class_parent_attribute(
            db,
            child,
            SymbolName::new(db, "factory".to_string()),
            environment,
        )
    }

    /// Write `contents` to `path`, then tell `db` that the file changed.
    fn edit(db: &mut HydraDatabase, path: &Path, contents: impl AsRef<[u8]>) {
        std::fs::write(path, contents).expect("write file");
        set_mtime(path, 2_000_000).expect("set mtime");
        sync_lexical(db, path);
    }

    #[test]
    fn test_class_parent_docs_backdates_on_irrelevant_ancestor_edit() {
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();
        let gp_v1 = GRAND_PARENT;
        let gp = write_mro_workspace(workspace, gp_v1);

        let mut db = test_db();

        let r1 = child_members(&db, workspace);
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
        edit(
            &mut db,
            &gp,
            format!("{gp_v1}\n\ndef unrelated():\n    pass\n"),
        );

        let r2 = child_members(&db, workspace);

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
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();
        let gp = write_mro_workspace(workspace, GRAND_PARENT);

        let mut db = test_db();
        let r1 = child_members(&db, workspace);
        assert_eq!(r1.init_signature().map(|s| s.parameters.len()), Some(2));

        // Genuinely change GrandParent's __init__ signature: the inherited
        // result MUST update (no false negative).
        edit(&mut db, &gp, GRAND_PARENT_WITH_B);

        let r2 = child_members(&db, workspace);
        assert_eq!(
            r2.init_signature().map(|s| s.parameters.len()),
            Some(3),
            "a real __init__ change must propagate through the MRO"
        );
        assert!(r1 != r2, "result must differ after a meaningful change");
    }

    #[test]
    fn test_class_parent_attribute_backdates_on_irrelevant_ancestor_edit() {
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();
        let gp_v1 = "class GrandParent:\n    factory = SomeFactory\n";
        let gp = write_mro_workspace(workspace, gp_v1);

        let mut db = test_db();
        let r1 = child_factory(&db, workspace);
        assert_eq!(
            r1.get().map(|a| a.info.value.as_str()),
            Some("SomeFactory"),
            "Child must inherit GrandParent's `factory` attribute via the MRO"
        );

        // Append unrelated content; the `factory` assignment is unchanged.
        edit(
            &mut db,
            &gp,
            format!("{gp_v1}\n\ndef unrelated():\n    pass\n"),
        );

        let r2 = child_factory(&db, workspace);
        assert!(
            Arc::ptr_eq(&r1.inner, &r2.inner),
            "an irrelevant ancestor edit must backdate the attribute lookup \
             (this fails under Arc::ptr_eq equality)"
        );
    }

    #[test]
    fn test_class_parent_attribute_invalidates_on_relevant_ancestor_edit() {
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let workspace = tmp.path();
        let gp = write_mro_workspace(workspace, "class GrandParent:\n    factory = SomeFactory\n");

        let mut db = test_db();
        let r1 = child_factory(&db, workspace);
        assert_eq!(r1.get().map(|a| a.info.value.as_str()), Some("SomeFactory"));

        // Change the attribute's value: the inherited result MUST update.
        edit(
            &mut db,
            &gp,
            "class GrandParent:\n    factory = OtherFactory\n",
        );

        let r2 = child_factory(&db, workspace);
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
        use std::fs;
        use tempfile::TempDir;

        let tmp = TempDir::new().expect("tempdir");
        let real_ws = tmp.path().join("real");
        fs::create_dir_all(&real_ws).expect("create real workspace");
        let gp = write_mro_workspace(&real_ws, GRAND_PARENT);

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
        let r1 = child_members(&db, &link_ws);
        assert_eq!(
            r1.init_signature().map(|s| s.parameters.len()),
            Some(2),
            "Child must inherit GrandParent's __init__(self, a) via the symlinked workspace"
        );

        // Genuinely change GrandParent's __init__, then sync the *lexical*
        // symlink path (as the client reports on a watch event).
        fs::write(&gp, GRAND_PARENT_WITH_B).expect("write gp v2");
        set_mtime(&gp, 2_000_000).expect("bump gp mtime");
        sync_lexical(&mut db, &link_ws.join("gp.py"));

        let r2 = child_members(&db, &link_ws);
        assert_eq!(
            r2.init_signature().map(|s| s.parameters.len()),
            Some(3),
            "a real __init__ change must invalidate the MRO memo even when the \
             workspace is reached through a symlink"
        );
    }
}
