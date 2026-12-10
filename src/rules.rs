//! The diagnostic rules

use std::fmt;

/// Build the `DiagnosticRule` enum and everything that maps a variant to or
/// from its string code from one list of pairs, so the variants, the codes,
/// and the "all rules" list can never fall out of step with each other.
macro_rules! diagnostic_rules {
    ($($variant:ident => $code:literal),+ $(,)?) => {
        /// Diagnostic rule codes for Hydrust diagnostics.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum DiagnosticRule {
            $($variant,)+
        }

        impl DiagnosticRule {
            /// Return the string code for this rule.
            pub fn as_code(&self) -> &'static str {
                match self {
                    $(DiagnosticRule::$variant => $code,)+
                }
            }

            /// Parse a rule from its string code.
            pub fn from_code(code: &str) -> Option<Self> {
                match code {
                    $($code => Some(DiagnosticRule::$variant),)+
                    _ => None,
                }
            }

            /// Return all diagnostic rules.
            pub fn all() -> &'static [DiagnosticRule] {
                &[$(DiagnosticRule::$variant,)+]
            }

            /// Return the string code of every rule, in the same order as
            /// [`DiagnosticRule::all`].
            pub fn all_codes() -> &'static [&'static str] {
                &[$($code,)+]
            }
        }
    };
}

diagnostic_rules! {
    MissingArgument => "missing-argument",
    UnknownArgument => "unknown-argument",
    UnresolvedReference => "unresolved-reference",
    UnresolvedImport => "unresolved-import",
    InvalidHydraParameter => "invalid-hydra-parameter",
    ParameterAlreadyAssigned => "parameter-already-assigned",
    TooManyPositionalArguments => "too-many-positional-arguments",
    PositionalOnlyParameter => "positional-only-parameter",
    YamlSyntaxError => "yaml-syntax-error",
    InvalidArgumentType => "invalid-argument-type",
    MissingValue => "missing-value",
}

impl fmt::Display for DiagnosticRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_diagnostic_rule_round_trip() {
        for rule in DiagnosticRule::all() {
            let code = rule.as_code();
            let parsed = DiagnosticRule::from_code(code);
            assert_eq!(parsed, Some(*rule), "Round-trip failed for {:?}", rule);
        }
    }

    #[test]
    fn test_diagnostic_rule_from_unknown_code() {
        assert_eq!(DiagnosticRule::from_code("nonexistent-rule"), None);
    }
}
