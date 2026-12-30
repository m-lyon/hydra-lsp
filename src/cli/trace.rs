//! Writing how each `_target_` resolves to stderr, for `--trace-resolution`.

use colored::Colorize;
use ruff_db::files::{File, FilePath};

use hydrust::{
    DefinitionInfo, HydraDatabase, HydraObject, PythonConfig, ResolveError, ResolvedDefinition,
    TargetString, format_params_brief, resolved_definition,
};

/// Write to stderr how the `index`-th `_target_` of a file resolves, for
/// `--trace-resolution`.
pub(crate) fn trace_target_resolution(
    db: &HydraDatabase,
    python_config: PythonConfig,
    index: usize,
    hydra_object: &HydraObject,
) {
    eprintln!(
        "\n{} [{}] {} (line {})",
        "Target".blue().bold(),
        index + 1,
        hydra_object.target.value.yellow(),
        hydra_object.target.line + 1
    );

    let target = TargetString::new(db, hydra_object.target.value.clone());
    let cached = resolved_definition(db, python_config, target);
    match cached.get() {
        Ok(def) => trace_definition(db, def),
        Err(err) => match err {
            ResolveError::InvalidFormat(_) | ResolveError::UnresolvedModule(_) => {
                eprintln!("  {} {}", "Error:".red(), err)
            }
            ResolveError::UnresolvedSymbol { .. }
            | ResolveError::UnresolvedAttribute { .. }
            | ResolveError::TargetIsModule(_) => {
                eprintln!("  {} {}", "Warning:".yellow(), err)
            }
        },
    }

    // Show parameters
    if !hydra_object.parameters.is_empty() {
        eprintln!(
            "  {} {} parameters",
            "Parameters:".dimmed(),
            hydra_object.parameters.len()
        );
        for param in &hydra_object.parameters {
            let name = param.key().unwrap_or("<positional>");
            eprintln!("    - {} (line {})", name.cyan(), param.line + 1);
        }
    }
}

fn trace_definition(db: &HydraDatabase, definition: &ResolvedDefinition) {
    let display_path = |file: File| match file.path(db) {
        // A vendored typeshed stub has no path on disk.
        FilePath::Vendored(path) => format!("<typeshed>/{}", path.as_str()),
        path => path.to_string(),
    };
    field("Module:", &definition.module_name);
    field("Symbol:", &definition.symbol_name);
    eprintln!(
        "  {} {}",
        "Definition found:".green(),
        display_path(definition.file)
    );
    if let Some(source) = &definition.source {
        field("Source:", display_path(source.file));
    }

    let info = &definition.definition_info;
    if info.is_uncertain() {
        field(
            "Type:",
            "Unknown: Python can use one of several definitions",
        );
        return;
    }
    let implicit_param = info.implicit_param();
    match info {
        DefinitionInfo::Function(signature) => {
            field("Type:", "Function");
            field("Signature:", format_params_brief(signature, implicit_param));
        }
        DefinitionInfo::Class(class) => {
            field("Type:", "Class");
            match &class.init_signature {
                Some(init) => field(
                    &format!("{}:", init.name),
                    format_params_brief(init, implicit_param),
                ),
                None if class.has_uncertain_constructor => field(
                    "__init__:",
                    "Unknown: Python can use one of several definitions",
                ),
                None => field("__init__:", "(no __init__ found)"),
            }
        }
        DefinitionInfo::Method(method) => {
            let method_type = if method.is_classmethod {
                "classmethod"
            } else if method.is_staticmethod {
                "staticmethod"
            } else {
                "method"
            };
            field(
                "Type:",
                format_args!("{method_type} ({})", method.class_name),
            );
            field(
                "Signature:",
                format_params_brief(&method.signature, implicit_param),
            );
        }
    }
}

fn field(name: &str, value: impl std::fmt::Display) {
    eprintln!("  {} {value}", name.dimmed());
}
