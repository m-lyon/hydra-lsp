//! The interpolations of a config that name a key it does not have, or that hydrust cannot
//! follow.

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{Diagnostic, Range};

use super::diagnostic::rule_diagnostic;
use super::launch_diagnostic::{LaunchDiagnostic, Place};
use crate::compose::{Composition, NamedKey, UnknownKind};
use crate::config::{
    ComposedKind, ComposedNode, ConfigDocument, HYDRA_KEY, Override, Source, resolver_type,
};
use crate::rules::DiagnosticRule;
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{InterpolationKind, InterpolationPath, interpolations};

pub(super) fn interpolation_diagnostics(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    overrides: &[Override],
) -> Vec<LaunchDiagnostic> {
    // A schema that a package stores can have the key.
    if composition.can_change {
        return Vec::new();
    }
    let mut found = Vec::new();
    check_node(
        db,
        composition,
        overrides,
        &composition.root,
        &mut Vec::new(),
        &mut found,
    );
    found
}

/// The interpolations of `doc` whose type hydrust does not know, for a document that no launch loads.
pub(super) fn unsupported_resolvers(
    db: &dyn ty_python_semantic::Db,
    doc: Document,
) -> Vec<Diagnostic> {
    let parsed = parsed_yaml(db, doc);
    let tree = parsed.result().ok().and_then(|parsed| parsed.tree.as_ref());
    let Some(tree) = tree else {
        return Vec::new();
    };
    let path = doc
        .path(db)
        .map(SystemPath::to_path_buf)
        .unwrap_or_default();
    let mut alone = Composition::of_document(doc, path, tree);
    if let Some(mapping) = alone.root.mapping_mut() {
        // Hydra takes this key out of the config of the job.
        mapping.remove(HYDRA_KEY);
    }
    let rule = DiagnosticRule::UnsupportedResolver;
    interpolation_diagnostics(db, &alone, &[])
        .into_iter()
        .map(|found| found.diagnostic)
        // The keys can be in another config.
        .filter(|found| DiagnosticRule::of(found) == Some(rule))
        .filter(|found| !ConfigDocument::Open(doc).ignores(db, found.range.start.line, rule))
        .collect()
}

fn check_node(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    overrides: &[Override],
    node: &ComposedNode,
    path: &mut Vec<String>,
    found: &mut Vec<LaunchDiagnostic>,
) {
    let mut check_child = |key: String, child| {
        path.push(key);
        check_node(db, composition, overrides, child, path, found);
        path.pop();
    };
    let scalar = match &node.kind {
        ComposedKind::Mapping(mapping) => {
            for entry in &mapping.entries {
                check_child(entry.key.clone(), &entry.value);
            }
            return;
        }
        ComposedKind::Sequence(items) => {
            for (index, item) in items.iter().enumerate() {
                check_child(index.to_string(), item);
            }
            return;
        }
        ComposedKind::Scalar(scalar) => scalar,
        ComposedKind::Other => return,
    };
    let value = CheckedValue {
        composition,
        path,
        text: &scalar.text,
    };
    for (index, rule, mut message) in value.problems() {
        if let Source::Override(index) = node.source
            && let Some(item) = overrides.get(index)
        {
            message = format!("{message} (in the override '{item}')");
        }
        let range = written_range(db, composition, node.source, index);
        let place = match composition.location(node.source) {
            Some((file, _)) => Place::File {
                path: file.to_path_buf(),
                range,
            },
            None => Place::Launch,
        };
        found.push(LaunchDiagnostic {
            place,
            diagnostic: rule_diagnostic(range, rule, message),
            argument: rule == DiagnosticRule::UnresolvedInterpolation,
        });
    }
}

/// A scalar of a composed config.
struct CheckedValue<'a> {
    composition: &'a Composition,
    path: &'a [String],
    text: &'a str,
}

impl CheckedValue<'_> {
    /// The interpolations that hydrust reports, each by its index in the text, with the rule and
    /// the message.
    fn problems(&self) -> Vec<(usize, DiagnosticRule, String)> {
        let interpolations = interpolations(self.text);
        // With text around it, the value is a string.
        let is_whole = interpolations
            .first()
            .is_some_and(|first| first.span == (0..self.text.len()));
        // The end of the last call of a resolver. The calls in its arguments get no hint.
        let mut resolver_end = 0;
        let mut problems = Vec::new();
        for (index, interpolation) in interpolations.iter().enumerate() {
            let written = &self.text[interpolation.span.clone()];
            let problem = match &interpolation.kind {
                InterpolationKind::Key(names) => self
                    .unresolved_key(written, names)
                    .map(|message| (DiagnosticRule::UnresolvedInterpolation, message)),
                InterpolationKind::Resolver { name } => {
                    if interpolation.span.start < resolver_end {
                        continue;
                    }
                    resolver_end = interpolation.span.end;
                    if !is_whole {
                        continue;
                    }
                    self.unsupported_resolver(written, &self.text[name.clone()])
                        .map(|message| (DiagnosticRule::UnsupportedResolver, message))
                }
                InterpolationKind::Invalid => None,
            };
            problems.extend(problem.map(|(rule, message)| (index, rule, message)));
        }
        problems
    }

    /// The message if the composed config does not have the key that `written` names.
    fn unresolved_key(
        &self,
        written: &str,
        names: &InterpolationPath<std::ops::Range<usize>>,
    ) -> Option<String> {
        let view = self.composition.view();
        match view.named_key(self.path, names.dots, &names.key_names()) {
            NamedKey::Absent(key) => Some(format!(
                "Could not resolve '{written}': the composed config has no key '{}'",
                key.join(".")
            )),
            NamedKey::AboveRoot => Some(format!(
                "Could not resolve '{written}': it goes above the root of the config"
            )),
            // `missing-value` reports a `???` where a call uses it.
            NamedKey::Found(_)
            | NamedKey::BelowMissing(_)
            | NamedKey::Behind(_)
            | NamedKey::Unknown => None,
        }
    }

    /// The message if hydrust does not know what `written`, a call of the resolver `name`, gives.
    fn unsupported_resolver(&self, written: &str, name: &str) -> Option<String> {
        let is_known = resolver_type(written).is_some()
            || has_merge_hint(self.composition, self.path, self.text);
        (!is_known).then(|| {
            format!(
                "'{written}' is not checked: hydrust does not know the type that the resolver '{name}' returns"
            )
        })
    }
}

/// Whether the hint of a mapping that merges onto `text`, the value at `path`, names it already.
fn has_merge_hint(composition: &Composition, path: &[String], text: &str) -> bool {
    composition.unknown.iter().any(|unknown| {
        matches!(
            &unknown.kind,
            UnknownKind::MergeOntoInterpolation { path: merged, interpolation }
                if merged == path && interpolation == text
        )
    })
}

/// Where the interpolation at `index` of the scalar from `source` is written.
fn written_range(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    source: Source,
    index: usize,
) -> Range {
    let scalar = source.range().unwrap_or_default();
    let document = composition.document_of(source);
    let parsed = document.map(|document| document.parsed(db));
    let written = parsed.as_ref().and_then(|parsed| {
        let interpolations = parsed.result().ok()?.interpolations.iter();
        interpolations.filter(|it| it.scalar == scalar).nth(index)
    });
    written.map_or(scalar, |written| written.interpolation.span)
}
