//! Settings, what the client can do, and the capabilities the server sends back
//! from `initialize`, including the `experimental.hydrust` block.

use super::HydraLspBackend;
use super::pools::clamp_num_threads;
use crate::ide::rename::ClientEdits;
use crate::ide::semantic_tokens::SEMANTIC_TOKEN_LEGEND;
use crate::rules::{DiagnosticRule, RuleLevel, RuleSeverities};
use crate::yaml::InstantiateDefaults;
use tower_lsp::lsp_types::*;

/// Declare the per-capability feature toggles once, as
/// `field => "settingKey", "logName"` triples.
///
/// One invocation generates everything that has to agree about a toggle: the
/// [`FeatureToggles`] field, its default, the settings key it is parsed from,
/// the name used when logging it as disabled, and the key list that goes out in
/// [`HydrustCapabilities::supported_settings`]. Adding a toggle is a one-line
/// edit here, so none of those can drift apart.
macro_rules! feature_toggles {
    ($($field:ident => $key:literal, $name:literal),+ $(,)?) => {
        /// Feature toggle settings for individual LSP capabilities, and for `ConfigStore` support.
        #[derive(Debug, Clone, Copy)]
        pub struct FeatureToggles {
            $(pub $field: bool,)+
        }

        impl Default for FeatureToggles {
            fn default() -> Self {
                Self { $($field: true,)+ }
            }
        }

        impl FeatureToggles {
            /// The `initializationOptions.settings` keys these toggles read.
            /// Part of [`SUPPORTED_SETTINGS`].
            pub const SETTING_KEYS: &'static [&'static str] = &[$($key,)+];

            /// Parse feature toggles from a JSON settings object. A key that is
            /// missing or not a boolean leaves the feature on.
            fn from_json(settings: &serde_json::Value) -> Self {
                Self {
                    $($field: settings.get($key).and_then(|v| v.as_bool()).unwrap_or(true),)+
                }
            }

            /// Return names of disabled features, if any.
            fn disabled_names(&self) -> Vec<&'static str> {
                let mut names = Vec::new();
                $(if !self.$field {
                    names.push($name);
                })+
                names
            }
        }
    };
}

feature_toggles! {
    hover => "enableHover", "hover",
    completion => "enableCompletion", "completion",
    signature_help => "enableSignatureHelp", "signatureHelp",
    goto_definition => "enableGotoDefinition", "gotoDefinition",
    semantic_tokens => "enableSemanticTokens", "semanticTokens",
    diagnostics => "enableDiagnostics", "diagnostics",
    rename => "enableRename", "rename",
    references => "enableReferences", "references",
    code_actions => "enableCodeActions", "codeActions",
    config_store => "enableConfigStore", "configStore",
}

/// Server-wide settings for Hydrust Server.
#[derive(Debug, Default)]
pub struct Settings {
    pub python_interpreter: Option<String>,
    pub rule_levels: RuleSeverities,
    pub features: FeatureToggles,
    pub instantiate_defaults: InstantiateDefaults,
}

impl Settings {
    /// Parse the `initializationOptions.settings` object. Unknown keys, and
    /// values of the wrong type, are ignored.
    fn from_json(settings: &serde_json::Value) -> Self {
        let python_interpreter = settings
            .get("pythonInterpreter")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let mut rule_levels = RuleSeverities::default();
        if let Some(rules) = settings.get("disabledRules")
            && let Some(rules_array) = rules.as_array()
        {
            for rule_value in rules_array {
                if let Some(rule_str) = rule_value.as_str()
                    && let Some(rule) = DiagnosticRule::from_code(rule_str)
                {
                    rule_levels.set(rule, RuleLevel::Off);
                }
            }
        }
        // Read second, so a level here wins over `disabledRules` for its rule.
        if let Some(rules) = settings.get("rules").and_then(|v| v.as_object()) {
            for (code, level) in rules {
                if let Some(rule) = DiagnosticRule::from_code(code)
                    && let Some(level) = level.as_str().and_then(RuleLevel::from_name)
                {
                    rule_levels.set(rule, level);
                }
            }
        }

        let mut instantiate_defaults = InstantiateDefaults::default();
        if let Some(mode) = settings
            .get("defaultConvert")
            .and_then(|v| v.as_str())
            .and_then(|mode| mode.parse().ok())
        {
            instantiate_defaults.convert = mode;
        }
        if let Some(recursive) = settings.get("defaultRecursive").and_then(|v| v.as_bool()) {
            instantiate_defaults.recursive = recursive;
        }

        Self {
            python_interpreter,
            rule_levels,
            features: FeatureToggles::from_json(settings),
            instantiate_defaults,
        }
    }
}

/// Version of the `experimental.hydrust` block described by
/// [`HydrustCapabilities`]. A client compares it against the highest version it
/// knows how to read.
///
/// Bump this only when something already in the block changes meaning in a way
/// that would mislead an older client: a setting key that starts doing
/// something different, a renamed or repurposed feature name, a field that
/// changes type. Purely additive changes do NOT need a bump, because clients are
/// expected to ignore names they do not recognise.
const HYDRUST_PROTOCOL_VERSION: u32 = 1;

/// The non-toggle keys the server reads out of
/// `initializationOptions.settings`. This list must stay in step with the
/// parsing in [`Settings::from_json`] and `apply_settings` (which reads
/// `numThreads`); the feature toggles alongside it come from
/// [`FeatureToggles::SETTING_KEYS`], which is generated with the toggles
/// themselves.
const CORE_SETTINGS: &[&str] = &[
    "pythonInterpreter",
    "disabledRules",
    "rules",
    "numThreads",
    "defaultConvert",
    "defaultRecursive",
];

/// Every key the server actually reads out of `initializationOptions.settings`.
/// Anything else a client sends is silently ignored.
static SUPPORTED_SETTINGS: std::sync::LazyLock<Vec<&'static str>> =
    std::sync::LazyLock::new(|| {
        CORE_SETTINGS
            .iter()
            .chain(FeatureToggles::SETTING_KEYS)
            .copied()
            .collect()
    });

/// Which optional behaviours the server will actually use this session. Each
/// one needs the client to have asked for it in its `initialize` capabilities,
/// so these are read by `ClientFeatures::from_capabilities`. The handlers
/// gate on the same value the `experimental.hydrust` block is built from.
#[derive(Debug, Clone, Copy, Default)]
pub struct NegotiatedFeatures {
    /// The client issues `textDocument/diagnostic`, so we answer pull requests
    /// rather than pushing diagnostics at it.
    pub pull_diagnostics: bool,
    /// The client allows watchers to be registered at runtime, so we set up our
    /// own `workspace/didChangeWatchedFiles` watchers.
    pub watched_files: bool,
    /// The client accepts `workspace/diagnostic/refresh`, so we can ask it to
    /// re-pull after a watched Python file changes.
    pub diagnostic_refresh: bool,
    /// The client accepts `workspace/semanticTokens/refresh`, so we can ask it
    /// to re-request tokens after a watched file or an open config changes.
    pub semantic_tokens_refresh: bool,
}

/// How the client gets new diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiagnosticDelivery {
    /// The server publishes them.
    Push,
    /// The client pulls them, and the server can ask it to pull again.
    PullWithRefresh,
    /// The client pulls them when it decides to.
    PullOnly,
}

impl NegotiatedFeatures {
    pub(crate) fn diagnostic_delivery(&self) -> DiagnosticDelivery {
        match (self.pull_diagnostics, self.diagnostic_refresh) {
            (false, _) => DiagnosticDelivery::Push,
            (true, true) => DiagnosticDelivery::PullWithRefresh,
            (true, false) => DiagnosticDelivery::PullOnly,
        }
    }
}

/// What the client said it can do, read once from its `initialize`
/// capabilities and kept for the whole session.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ClientFeatures {
    /// The optional behaviours advertised in `experimental.hydrust`, and the
    /// flags the handlers gate those behaviours on.
    pub(crate) negotiated: NegotiatedFeatures,
    /// The client accepts relative patterns for watched files. Required to watch
    /// out-of-workspace Python search paths. Not advertised: it only refines
    /// which watchers `watched_files` registers.
    pub(crate) relative_patterns: bool,
    /// The client shows the `relatedInformation` of a diagnostic. Not advertised: without
    /// it, a diagnostic names the other file in its message.
    pub(crate) related_information: bool,
    /// The client asks whether it can rename a name before it asks for the new one.
    pub(crate) prepare_rename: bool,
    /// The client shows a code action that has its edit. An older client only runs commands.
    pub(crate) code_action_literals: bool,
    /// Whether the server can ask for the text of files that are not YAML.
    pub(crate) document_registration: bool,
    /// Whether the server can ask for references requests in files that are not YAML.
    pub(crate) references_registration: bool,
    /// What the edit of a rename can hold.
    pub(crate) edits: ClientEdits,
}

impl ClientFeatures {
    /// Read the client capabilities the server branches on.
    pub(crate) fn from_capabilities(capabilities: &ClientCapabilities) -> Self {
        let workspace = capabilities.workspace.as_ref();
        let edits = workspace.and_then(|w| w.workspace_edit.as_ref());
        let document_changes = edits.and_then(|e| e.document_changes).unwrap_or(false);
        let watched_files_caps = workspace.and_then(|w| w.did_change_watched_files.as_ref());
        Self {
            negotiated: NegotiatedFeatures {
                // Pull diagnostics: does the client issue `textDocument/diagnostic`?
                pull_diagnostics: capabilities
                    .text_document
                    .as_ref()
                    .and_then(|t| t.diagnostic.as_ref())
                    .is_some(),
                watched_files: watched_files_caps
                    .and_then(|d| d.dynamic_registration)
                    .unwrap_or(false),
                // Refresh: can we nudge the client to re-pull with
                // `workspace/diagnostic/refresh`?
                diagnostic_refresh: workspace
                    .and_then(|w| w.diagnostic.as_ref())
                    .and_then(|d| d.refresh_support)
                    .unwrap_or(false),
                semantic_tokens_refresh: workspace
                    .and_then(|w| w.semantic_tokens.as_ref())
                    .and_then(|s| s.refresh_support)
                    .unwrap_or(false),
            },
            relative_patterns: watched_files_caps
                .and_then(|d| d.relative_pattern_support)
                .unwrap_or(false),
            related_information: capabilities
                .text_document
                .as_ref()
                .and_then(|t| t.publish_diagnostics.as_ref())
                .and_then(|p| p.related_information)
                .unwrap_or(false),
            prepare_rename: capabilities
                .text_document
                .as_ref()
                .and_then(|t| t.rename.as_ref())
                .and_then(|r| r.prepare_support)
                .unwrap_or(false),
            code_action_literals: capabilities
                .text_document
                .as_ref()
                .and_then(|t| t.code_action.as_ref())
                .is_some_and(|c| c.code_action_literal_support.is_some()),
            document_registration: capabilities
                .text_document
                .as_ref()
                .and_then(|t| t.synchronization.as_ref())
                .and_then(|s| s.dynamic_registration)
                .unwrap_or(false),
            references_registration: capabilities
                .text_document
                .as_ref()
                .and_then(|t| t.references.as_ref())
                .and_then(|r| r.dynamic_registration)
                .unwrap_or(false),
            edits: ClientEdits {
                document_changes,
                annotations: document_changes
                    && edits
                        .and_then(|e| e.change_annotation_support.as_ref())
                        .is_some(),
                rename_files: document_changes
                    && edits
                        .and_then(|e| e.resource_operations.as_ref())
                        .is_some_and(|kinds| kinds.contains(&ResourceOperationKind::Rename)),
            },
        }
    }

    /// Turn off each refresh whose feature the user switched off, so the
    /// server never advertises a refresh that it will not send.
    pub(crate) fn gated_by(mut self, toggles: FeatureToggles) -> Self {
        self.negotiated.diagnostic_refresh &= toggles.diagnostics;
        self.negotiated.semantic_tokens_refresh &= toggles.semantic_tokens;
        self
    }
}

/// A feature name paired with the flag that decides whether it is on.
type FeatureGate = (&'static str, fn(&NegotiatedFeatures) -> bool);

/// The coarse feature names, each paired with the flag that decides whether it
/// is active. Keeping the name and its gate together means a name can only be
/// advertised when the matching behaviour really is switched on.
///
/// Every name here but `composedConfig` is only sent to a client that advertised the
/// capability it depends on. The two refresh names are also absent when the user switched
/// off the feature they refresh (see [`ClientFeatures::gated_by`]):
///
/// - `pullDiagnostics` — we answer `textDocument/diagnostic`, returning
///   unchanged reports via result IDs. Absent when the client did not advertise
///   pull support, in which case it gets diagnostics pushed to it instead.
/// - `watchedFiles` — we register our own file watchers on `initialized`, so
///   the client does not need to configure any. Absent when the client did not
///   advertise dynamic registration for `workspace/didChangeWatchedFiles`.
/// - `diagnosticRefresh` — we send `workspace/diagnostic/refresh` after a
///   watched Python file changes. Absent when the client did not advertise
///   refresh support, in which case it would need to re-pull on its own.
/// - `semanticTokensRefresh` — we send `workspace/semanticTokens/refresh` after
///   a watched file or an open config changes, since a `_target_`'s token type
///   comes from the Python it resolves to, and can be in another config. Absent when the client did not advertise
///   refresh support, in which case tokens update on the next edit.
/// - `composedConfig` — we answer `hydrust/composedConfig`.
const SUPPORTED_FEATURES: &[FeatureGate] = &[
    ("pullDiagnostics", |f| f.pull_diagnostics),
    ("watchedFiles", |f| f.watched_files),
    ("diagnosticRefresh", |f| f.diagnostic_refresh),
    ("semanticTokensRefresh", |f| f.semantic_tokens_refresh),
    ("composedConfig", |_| true),
];

/// What this build of the server understands, sent back from `initialize` as
/// `capabilities.experimental.hydrust`.
///
/// This lets a client that may be driving any released server version discover
/// the surface directly.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HydrustCapabilities {
    /// See `HYDRUST_PROTOCOL_VERSION`.
    pub protocol_version: u32,
    /// Setting keys under `initializationOptions.settings` that do something.
    pub supported_settings: &'static [&'static str],
    /// Rule codes accepted in the `rules` and `disabledRules` settings, and
    /// emitted as diagnostic codes.
    pub supported_rules: &'static [&'static str],
    /// The features that are switched on for this session, after matching what
    /// the server can do against what the client asked for. A name being absent
    /// means the behaviour will not happen on this connection, not that the
    /// server is too old to do it. See `SUPPORTED_FEATURES`.
    pub features: Vec<&'static str>,
}

impl HydrustCapabilities {
    /// Build the block for a session, keeping only the features the client and
    /// server agreed on.
    pub fn new(negotiated: NegotiatedFeatures) -> Self {
        Self {
            protocol_version: HYDRUST_PROTOCOL_VERSION,
            supported_settings: SUPPORTED_SETTINGS.as_slice(),
            supported_rules: DiagnosticRule::all_codes(),
            features: SUPPORTED_FEATURES
                .iter()
                .filter(|(_, is_active)| is_active(&negotiated))
                .map(|(name, _)| *name)
                .collect(),
        }
    }

    /// Build the value for `ServerCapabilities::experimental`, i.e. this block
    /// wrapped in its `hydrust` key. Returns `None` only if serialization
    /// fails, which it cannot for these plain fields.
    pub fn to_experimental(&self) -> Option<serde_json::Value> {
        #[derive(serde::Serialize)]
        struct Experimental<'a> {
            hydrust: &'a HydrustCapabilities,
        }
        serde_json::to_value(Experimental { hydrust: self }).ok()
    }
}

/// The `ServerCapabilities` sent back from `initialize`. Everything is fixed
/// except the `experimental.hydrust` block, which lists the features negotiated
/// with this client.
pub(super) fn server_capabilities(client: &ClientFeatures) -> ServerCapabilities {
    ServerCapabilities {
        // `position_encoding` is intentionally left unset (it falls under
        // `..Default::default()` below). Per the LSP spec, an unset
        // encoding means the default: UTF-16. Every position we emit and
        // consume is therefore counted in UTF-16 code units (see
        // `cp_to_utf16_col` / `utf16_col_to_byte_offset` in yaml
        // and the `PositionEncoding::Utf16` conversion in python::extract).
        // The only realistic client is the UTF-16-native VSCode extension,
        // so explicit negotiation buys nothing; revisit only if a client
        // that prefers UTF-8 is added (which would also require making the
        // internals byte-native to be worthwhile).
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some([".", "_", "{", "[", "="].map(str::to_string).to_vec()),
            resolve_provider: Some(false),
            ..Default::default()
        }),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec![
                ":".to_string(),
                "-".to_string(),
                "[".to_string(),
                ",".to_string(),
            ]),
            retrigger_characters: None,
            work_done_progress_options: WorkDoneProgressOptions::default(),
        }),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        rename_provider: Some(match client.prepare_rename {
            true => OneOf::Right(RenameOptions {
                prepare_provider: Some(true),
                work_done_progress_options: WorkDoneProgressOptions::default(),
            }),
            false => OneOf::Left(true),
        }),
        code_action_provider: client.code_action_literals.then(|| {
            CodeActionProviderCapability::Options(CodeActionOptions {
                code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
                ..Default::default()
            })
        }),
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: SemanticTokensLegend {
                    token_types: SEMANTIC_TOKEN_LEGEND.to_vec(),
                    token_modifiers: vec![
                        SemanticTokenModifier::DECLARATION,
                        SemanticTokenModifier::DEFINITION,
                    ],
                },
                range: Some(false),
                full: Some(SemanticTokensFullOptions::Bool(true)),
                ..Default::default()
            },
        )),
        diagnostic_provider: Some(DiagnosticServerCapabilities::Options(DiagnosticOptions {
            identifier: Some(crate::ide::diagnostics::diagnostic::DIAGNOSTIC_SOURCE.to_string()),
            // Hydra targets resolve into watched Python files, so a
            // change in one file can affect another's diagnostics.
            inter_file_dependencies: true,
            // Document/open-files pull only; no whole-workspace pull.
            workspace_diagnostics: false,
            work_done_progress_options: Default::default(),
        })),
        // Tell the client which settings and rules this build
        // understands, so it can warn about anything it sends that
        // would be silently ignored, plus the features that are
        // actually switched on for this session.
        experimental: HydrustCapabilities::new(client.negotiated).to_experimental(),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: None,
            file_operations: Some(WorkspaceFileOperationsServerCapabilities {
                will_rename: Some(moved_files()),
                ..Default::default()
            }),
        }),
        ..Default::default()
    }
}

/// The files and the directories whose moves can change a config.
fn moved_files() -> FileOperationRegistrationOptions {
    let filter = |glob: &str, kind| FileOperationFilter {
        scheme: Some("file".to_string()),
        pattern: FileOperationPattern {
            glob: glob.to_string(),
            matches: Some(kind),
            options: None,
        },
    };
    FileOperationRegistrationOptions {
        filters: vec![
            filter("**/*.{yaml,yml,py}", FileOperationPatternKind::File),
            filter("**", FileOperationPatternKind::Folder),
        ],
    }
}

impl HydraLspBackend {
    /// Parse `initializationOptions.settings` into [`Self::settings`], log what
    /// was set, and return the `numThreads` override (`None` for the server
    /// default), already clamped to a range the server can honour.
    ///
    /// Without a `settings` object everything keeps its default.
    pub(super) fn apply_settings(&self, init_options: Option<&serde_json::Value>) -> Option<usize> {
        let settings = init_options?.get("settings")?;
        let parsed = Settings::from_json(settings);

        // Parse optional thread-count override (every thread the server
        // runs, the protocol loop's included), clamped to a range the server
        // can honour.
        let (num_threads, num_threads_warning) = settings
            .get("numThreads")
            .and_then(|v| v.as_u64())
            .map_or((None, None), clamp_num_threads);

        if let Some(ref path) = parsed.python_interpreter {
            self.outbox.log(
                MessageType::INFO,
                format!("Python interpreter configured: {}", path),
            );
        }

        if !parsed.rule_levels.is_empty() {
            self.outbox.log(
                MessageType::INFO,
                format!(
                    "Rule levels: {}",
                    parsed.rule_levels.configured().join(", ")
                ),
            );
        }

        let disabled_features = parsed.features.disabled_names();
        if !disabled_features.is_empty() {
            self.outbox.log(
                MessageType::INFO,
                format!("Disabled features: {:?}", disabled_features),
            );
        }

        {
            let mut s = self.settings.write();
            if parsed.python_interpreter.is_some() {
                s.python_interpreter = parsed.python_interpreter;
            }
            s.rule_levels = parsed.rule_levels;
            s.features = parsed.features;
            s.instantiate_defaults = parsed.instantiate_defaults;
        }

        if let Some(warning) = num_threads_warning {
            self.outbox.log(MessageType::WARNING, warning);
        }

        num_threads
    }
}
