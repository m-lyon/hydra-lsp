//! The interpolations of a config that name a key it does not have, or that hydrust cannot
//! follow.

use ruff_db::system::SystemPath;
use tower_lsp::lsp_types::{Diagnostic, Range};

use super::launch_diagnostic::{LaunchDiagnostic, Place};
use crate::compose::{Composition, NamedKey, UnknownKind};
use crate::config::{ComposedKind, ConfigDocument, Override, Source, resolver_type};
use crate::rules::DiagnosticRule;
use crate::yaml::document::{Document, parsed_yaml};
use crate::yaml::{HYDRA_KEY, InterpolationKind, InterpolationPath, interpolations};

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
    composition.root.walk(&mut Vec::new(), &mut |path, node| {
        if let ComposedKind::Scalar(scalar) = &node.kind {
            let value = CheckedValue {
                composition,
                path,
                text: &scalar.text,
            };
            for problem in value.problems() {
                found.push(located(db, composition, overrides, node.source, problem));
            }
        }
    });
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
    let mut alone = Composition::of_document(ConfigDocument::Open(doc), path, tree);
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

/// `problem`, one of [`CheckedValue::problems`], at the place in `source` that causes it.
fn located(
    db: &dyn ty_python_semantic::Db,
    composition: &Composition,
    overrides: &[Override],
    source: Source,
    (index, rule, mut message): (usize, DiagnosticRule, String),
) -> LaunchDiagnostic {
    if let Source::Override(index) = source
        && let Some(item) = overrides.get(index)
    {
        message = format!("{message} (in the override '{item}')");
    }
    let place = match composition.location(source) {
        Some((file, _)) => Place::File {
            path: file.to_path_buf(),
            range: written_range(db, composition, source, index),
        },
        None => Place::Launch,
    };
    LaunchDiagnostic {
        argument: rule == DiagnosticRule::UnresolvedInterpolation,
        ..LaunchDiagnostic::new(place, rule, message)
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
            .is_some_and(|first| first.is_all_of(self.text));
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
