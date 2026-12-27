//! The output formats of `hydrust check`: pretty, JSON, compact and GitHub annotations.

use std::path::Path;

use colored::Colorize;
use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity};

use crate::args::OutputFormat;
use crate::check::FileReport;

pub(crate) fn emit(format: OutputFormat, reports: &[FileReport]) -> anyhow::Result<()> {
    match format {
        OutputFormat::Pretty => output_pretty(reports),
        OutputFormat::Json => output_json(reports)?,
        OutputFormat::Compact => output_compact(reports),
        OutputFormat::Github => output_github(reports),
    }
    Ok(())
}

fn severity_label(diagnostic: &Diagnostic) -> &'static str {
    match diagnostic.severity {
        Some(DiagnosticSeverity::ERROR) => "error",
        Some(DiagnosticSeverity::WARNING) => "warning",
        Some(DiagnosticSeverity::INFORMATION) => "info",
        Some(DiagnosticSeverity::HINT) => "hint",
        _ => "unknown",
    }
}

/// The JSON severity is a stable contract, kept separate from `severity_label`
/// (which spells `INFORMATION` as `info` for the compact output).
fn json_severity_label(diagnostic: &Diagnostic) -> &'static str {
    match diagnostic.severity {
        Some(DiagnosticSeverity::ERROR) => "error",
        Some(DiagnosticSeverity::WARNING) => "warning",
        Some(DiagnosticSeverity::INFORMATION) => "information",
        Some(DiagnosticSeverity::HINT) => "hint",
        _ => "unknown",
    }
}

fn diagnostic_code(diagnostic: &Diagnostic) -> String {
    match &diagnostic.code {
        Some(tower_lsp::lsp_types::NumberOrString::String(s)) => s.clone(),
        Some(tower_lsp::lsp_types::NumberOrString::Number(n)) => n.to_string(),
        None => String::new(),
    }
}

/// Totals across every checked file, used by the summary lines.
struct Totals {
    files: usize,
    failures: usize,
    errors: usize,
    warnings: usize,
    other: usize,
}

impl Totals {
    fn from_reports(reports: &[FileReport]) -> Self {
        let mut totals = Totals {
            files: reports.len(),
            failures: 0,
            errors: 0,
            warnings: 0,
            other: 0,
        };
        for report in reports {
            if report.failure.is_some() {
                totals.failures += 1;
            }
            for diag in &report.diagnostics {
                match diag.severity {
                    Some(DiagnosticSeverity::ERROR) => totals.errors += 1,
                    Some(DiagnosticSeverity::WARNING) => totals.warnings += 1,
                    _ => totals.other += 1,
                }
            }
        }
        totals
    }

    fn is_clean(&self) -> bool {
        self.failures == 0 && self.errors == 0 && self.warnings == 0 && self.other == 0
    }
}

fn output_pretty(reports: &[FileReport]) {
    for report in reports {
        if let Some(ref failure) = report.failure {
            println!("\n{} {}", "Diagnostics for".bold(), report.path.underline());
            println!("{}", "─".repeat(60));
            println!("\n  {} {}", "ERROR".red().bold(), failure.message);
            continue;
        }

        if report.diagnostics.is_empty() {
            println!("\n{} {} - no issues found", "✓".green().bold(), report.path);
            continue;
        }

        println!("\n{} {}", "Diagnostics for".bold(), report.path.underline());
        println!("{}", "─".repeat(60));

        for diag in &report.diagnostics {
            let severity_str = match diag.severity {
                Some(DiagnosticSeverity::ERROR) => "ERROR".red().bold(),
                Some(DiagnosticSeverity::WARNING) => "WARNING".yellow().bold(),
                Some(DiagnosticSeverity::INFORMATION) => "INFO".blue().bold(),
                Some(DiagnosticSeverity::HINT) => "HINT".dimmed().bold(),
                _ => "UNKNOWN".dimmed().bold(),
            };

            let code = diagnostic_code(diag);
            let code_str = if code.is_empty() {
                String::new()
            } else {
                format!("[{}]", code)
            };

            println!(
                "\n  {} {} at line {}:{}",
                severity_str,
                code_str.dimmed(),
                diag.range.start.line + 1,
                diag.range.start.character + 1
            );
            println!("  {}", diag.message);
        }
    }

    // Summary
    let totals = Totals::from_reports(reports);

    let mut parts = Vec::new();
    if totals.errors > 0 {
        parts.push(format!(
            "{} error(s)",
            totals.errors.to_string().red().bold()
        ));
    }
    if totals.warnings > 0 {
        parts.push(format!(
            "{} warning(s)",
            totals.warnings.to_string().yellow().bold()
        ));
    }
    if totals.other > 0 {
        parts.push(format!("{} other(s)", totals.other.to_string().blue()));
    }
    if totals.failures > 0 {
        parts.push(format!(
            "{} file(s) that could not be checked",
            totals.failures.to_string().red().bold()
        ));
    }
    if totals.is_clean() {
        parts.push(format!("{}", "No issues".green()));
    }

    println!("\n{}", "─".repeat(60));
    println!(
        "{}{} across {} file(s)",
        "Summary: ".bold(),
        parts.join(", "),
        totals.files
    );
}

/// Inclusive 1-based end line and column: the LSP end is exclusive 0-based, so
/// the last covered column is `end.character`. A single-line range is widened
/// to cover at least its start column; columns on different lines are not
/// comparable. A multi-line range ending at column 0 of a line really ends at
/// the end of the previous line, whose length is not known here, so the column
/// is omitted.
fn inclusive_end(diag: &Diagnostic) -> (u32, Option<u32>) {
    let range = diag.range;
    if range.start.line == range.end.line {
        (
            range.end.line + 1,
            Some(range.end.character.max(range.start.character + 1)),
        )
    } else if range.end.character == 0 {
        (range.end.line, None)
    } else {
        (range.end.line + 1, Some(range.end.character))
    }
}

fn output_json(reports: &[FileReport]) -> anyhow::Result<()> {
    let totals = Totals::from_reports(reports);
    let output = serde_json::json!({
        "files": reports.iter().map(|report| {
            serde_json::json!({
                "file": report.path.to_string(),
                "error": report.failure.as_ref().map(|failure| &failure.message),
                "error_code": report.failure.as_ref().map(|failure| failure.code),
                "diagnostics": report.diagnostics.iter().map(|d| {
                    let (end_line, end_column) = inclusive_end(d);
                    serde_json::json!({
                        "severity": json_severity_label(d),
                        "code": diagnostic_code(d),
                        "line": d.range.start.line + 1,
                        "column": d.range.start.character + 1,
                        "end_line": end_line,
                        "end_column": end_column,
                        "message": d.message.clone(),
                    })
                }).collect::<Vec<_>>(),
            })
        }).collect::<Vec<_>>(),
        "summary": {
            "files": totals.files,
            "failed_files": totals.failures,
            "total": totals.errors + totals.warnings + totals.other,
            "errors": totals.errors,
            "warnings": totals.warnings,
            "other": totals.other,
        }
    });

    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn output_compact(reports: &[FileReport]) {
    for report in reports {
        if let Some(ref failure) = report.failure {
            println!(
                "{}:1:1: error: [{}] {}",
                report.path,
                failure.code,
                failure.message.replace('\n', " ")
            );
            continue;
        }

        for diag in &report.diagnostics {
            println!(
                "{}:{}:{}: {}: [{}] {}",
                report.path,
                diag.range.start.line + 1,
                diag.range.start.character + 1,
                severity_label(diag),
                diagnostic_code(diag),
                diag.message.replace('\n', " ")
            );
        }
    }

    let totals = Totals::from_reports(reports);
    if totals.is_clean() {
        println!("OK - no issues found across {} file(s)", totals.files);
    }
}

/// Escape a value for the body of a GitHub Actions workflow command.
///
/// See <https://docs.github.com/actions/reference/workflow-commands-for-github-actions>.
fn escape_workflow_data(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// Escape a value used as a workflow command property, which additionally may
/// not contain the `:` and `,` separators.
fn escape_workflow_property(value: &str) -> String {
    escape_workflow_data(value)
        .replace(':', "%3A")
        .replace(',', "%2C")
}

fn output_github(reports: &[FileReport]) {
    // GitHub silently drops an annotation whose `file=` is not relative to the
    // repository root, so say so once rather than exiting 1 with nothing shown.
    if reports.iter().any(|r| Path::new(&r.path).is_absolute()) {
        eprintln!(
            "{}: some paths are outside the current directory; GitHub will not \
             attach their annotations. Run hydrust from the repository root.",
            "warning".yellow().bold()
        );
    }

    for report in reports {
        let file = escape_workflow_property(&report.path);

        if let Some(ref failure) = report.failure {
            println!(
                "::error file={},line=1,col=1,title=hydrust::{}",
                file,
                escape_workflow_data(&failure.message)
            );
            continue;
        }

        for diag in &report.diagnostics {
            // GitHub only renders error, warning and notice.
            let level = match diag.severity {
                Some(DiagnosticSeverity::ERROR) => "error",
                Some(DiagnosticSeverity::WARNING) => "warning",
                _ => "notice",
            };

            let code = diagnostic_code(diag);
            let title = if code.is_empty() {
                "hydrust".to_string()
            } else {
                format!("hydrust({})", escape_workflow_property(&code))
            };

            let (end_line, end_column) = inclusive_end(diag);
            let end_column = end_column
                .map(|column| format!(",endColumn={column}"))
                .unwrap_or_default();
            println!(
                "::{} file={},line={},col={},endLine={}{},title={}::{}",
                level,
                file,
                diag.range.start.line + 1,
                diag.range.start.character + 1,
                end_line,
                end_column,
                title,
                escape_workflow_data(&diag.message)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::{Position, Range};

    fn diag(start: (u32, u32), end: (u32, u32)) -> Diagnostic {
        Diagnostic {
            range: Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1)),
            ..Default::default()
        }
    }

    #[test]
    fn inclusive_end_single_line() {
        assert_eq!(inclusive_end(&diag((0, 4), (0, 9))), (1, Some(9)));
        assert_eq!(inclusive_end(&diag((0, 4), (0, 4))), (1, Some(5)));
    }

    #[test]
    fn inclusive_end_multi_line_ignores_start_column() {
        assert_eq!(inclusive_end(&diag((0, 10), (2, 3))), (3, Some(3)));
    }

    #[test]
    fn inclusive_end_multi_line_at_column_zero_is_previous_line() {
        assert_eq!(inclusive_end(&diag((0, 10), (2, 0))), (2, None));
    }
}
