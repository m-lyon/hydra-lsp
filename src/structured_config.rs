//! Reads dataclasses and literal values of Python files as the configs that OmegaConf makes of them.

mod fields;
mod type_hints;
mod values;

pub(crate) use fields::{is_subclass, structured_class};

use ruff_db::files::File;
use ruff_db::source::{SourceText, line_index, source_text};
use ruff_python_ast as ast;
use ruff_python_ast::Expr;
use ruff_source_file::{LineIndex, PositionEncoding};
use ruff_text_size::{TextRange, TextSize};
use tower_lsp::lsp_types::{Position, Range};
use ty_module_resolver::ResolverEnvironment;

use crate::config::{Assignment, ComposedNode, Source, TypeHint};
use crate::python::environment::{PythonConfig, resolver_environment};
use crate::python::location::ClassRef;
use crate::python::mro::resolve_base_class;
use crate::python::reachable::FileDefinitions;

/// A value or an annotation that goes through more names or calls than this is not read.
const MAX_DEPTH: usize = 20;

/// `C` for `C` and for `module.C`.
fn last_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(name) => Some(name.id.as_str()),
        Expr::Attribute(attribute) => Some(attribute.attr.as_str()),
        Expr::Subscript(subscript) => last_name(&subscript.value),
        _ => None,
    }
}

fn dotted_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(name) => Some(name.id.to_string()),
        Expr::Attribute(attribute) => Some(format!(
            "{}.{}",
            dotted_name(&attribute.value)?,
            attribute.attr
        )),
        Expr::Subscript(subscript) => dotted_name(&subscript.value),
        _ => None,
    }
}

/// A Python file whose values are read.
pub(crate) struct PythonModule<'db> {
    db: &'db dyn ty_python_semantic::Db,
    python: PythonConfig,
    environment: ResolverEnvironment<'db>,
    file: File,
    definitions: FileDefinitions<'db>,
    text: SourceText,
    lines: LineIndex,
}

impl<'db> PythonModule<'db> {
    pub(crate) fn new(
        db: &'db dyn ty_python_semantic::Db,
        python: PythonConfig,
        file: File,
    ) -> Option<Self> {
        let text = source_text(db, file);
        if text.read_error().is_some() {
            return None;
        }
        let environment = resolver_environment(db, python);
        Some(Self {
            db,
            python,
            environment,
            file,
            definitions: FileDefinitions::new(db, file, environment),
            text,
            lines: line_index(db, file),
        })
    }

    pub(crate) fn range(&self, range: TextRange) -> Range {
        let position = |offset: TextSize| {
            let location =
                self.lines
                    .source_location(offset, self.text.as_str(), PositionEncoding::Utf16);
            Position::new(
                location.line.to_zero_indexed() as u32,
                location.character_offset.to_zero_indexed() as u32,
            )
        };
        Range::new(position(range.start()), position(range.end()))
    }

    fn source(&self, range: TextRange) -> Source {
        Source::Python {
            file: self.file,
            range: self.range(range),
        }
    }

    fn class_definition(&self, name: &str) -> Option<&ast::StmtClassDef> {
        self.definitions
            .find_for_name(name, |scope| self.definitions.classes(scope, name).pop())
    }

    /// The class that `expr` names.
    pub(crate) fn class(&self, expr: &Expr) -> Option<ClassRef> {
        let found = resolve_base_class(self.db, self.file, &dotted_name(expr)?, self.environment)?;
        let class = ClassRef {
            file: found.file,
            name: found.name,
        };
        // An import can also end on a function or a module.
        PythonModule::new(self.db, self.python, class.file)?.class_definition(&class.name)?;
        Some(class)
    }

    fn assigned(&self, hint: &TypeHint, value: ComposedNode) -> ComposedNode {
        let is_subclass =
            |class: &ClassRef, other: &ClassRef| is_subclass(self.db, self.python, class, other);
        Assignment::new(&is_subclass).assign(hint, value)
    }
}

#[cfg(test)]
mod test_support {
    use ruff_db::files::system_path_to_file;

    use super::PythonModule;
    use crate::compose::test_support::{Fixture, env};

    /// Read the file `source`, which can use the names of the libraries.
    pub(super) fn with_module<T>(source: &str, read: impl FnOnce(&PythonModule<'_>) -> T) -> T {
        let fixture = Fixture::new();
        fixture.write("a.py", source);
        let (db, python) = env(&fixture);
        let file = system_path_to_file(&db, fixture.path("a.py")).unwrap();
        read(&PythonModule::new(&db, python, file).unwrap())
    }
}
