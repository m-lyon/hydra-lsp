#![allow(dead_code)]

pub mod cli;
pub mod files;
pub mod rename;

use std::fmt::Debug;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use fs_extra::dir::CopyOptions;
use temp_dir::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex};
use tower_lsp::lsp_types::notification::{
    DidChangeTextDocument, DidChangeWatchedFiles, DidCloseTextDocument, Notification,
};
use tower_lsp::lsp_types::request::{
    Completion, DocumentDiagnosticRequest, GotoDefinition, HoverRequest, Request,
    SemanticTokensFullRequest, SignatureHelpRequest,
};
use tower_lsp::lsp_types::*;
use tower_lsp::{LspService, Server, jsonrpc, lsp_types};

use hydrust::{HydraLspBackend, NegotiatedFeatures};

fn encode_message(message: &str) -> String {
    format!("Content-Length: {}\r\n\r\n{message}", message.len())
}

pub enum TestWorkspace {
    Simple,
    Diagnostics,
    Nested,
    Reexport,
    Types,
}

impl AsRef<str> for TestWorkspace {
    fn as_ref(&self) -> &str {
        match self {
            TestWorkspace::Simple => "simple",
            TestWorkspace::Diagnostics => "diagnostics",
            TestWorkspace::Nested => "nested",
            TestWorkspace::Reexport => "reexport",
            TestWorkspace::Types => "types",
        }
    }
}

pub struct TestContext {
    pub request_tx: DuplexStream,
    pub response_rx: BufReader<DuplexStream>,
    pub _server: tokio::task::JoinHandle<()>,
    pub request_id: i64,
    pub workspace: TempDir,
    /// The messages that [`Self::try_request`] read and that the client shows to the user.
    pub shown: Vec<String>,
}

impl TestContext {
    pub fn new(base: TestWorkspace) -> Self {
        let (request_tx, req_server) = duplex(1024);
        let (resp_server, response_rx) = duplex(1024);
        let response_rx = BufReader::new(response_rx);

        let (service, socket) = LspService::new(HydraLspBackend::new);
        let server = tokio::spawn(Server::new(req_server, resp_server, socket).serve(service));

        // Create a temporary workspace and initialize it with our test inputs
        let workspace = TempDir::new().unwrap();
        let test_workspace_path = Path::new("tests").join("workspace").join(base.as_ref());

        if test_workspace_path.exists() {
            for item in fs::read_dir(&test_workspace_path).unwrap() {
                let item = item.unwrap();
                let path = item.path();
                eprintln!("copying {:?}", path);
                fs_extra::copy_items(&[&path], workspace.path(), &CopyOptions::new()).unwrap();
            }
        }

        Self {
            request_tx,
            response_rx,
            _server: server,
            request_id: 0,
            workspace,
            shown: Vec::new(),
        }
    }

    /// A server for a copy of `base`, initialized with the default settings.
    pub async fn started(base: TestWorkspace) -> Self {
        let mut ctx = Self::new(base);
        ctx.initialize().await;
        ctx
    }

    pub fn doc_uri(&self, path: &str) -> Url {
        Url::from_file_path(self.workspace.path().join(path)).unwrap()
    }

    pub async fn send(&mut self, request: &jsonrpc::Request) {
        let content = serde_json::to_string(request).unwrap();
        eprintln!("\nsending: {content}");
        std::io::stderr().flush().unwrap();
        self.request_tx
            .write_all(encode_message(&content).as_bytes())
            .await
            .unwrap();
    }

    /// Read one framed message off the pipe.
    async fn read_message(&mut self) -> serde_json::Value {
        // The content length header, then a blank line, then the body.
        let mut header = String::new();
        self.response_rx.read_line(&mut header).await.unwrap();
        let length = header
            .strip_prefix("Content-Length: ")
            .expect("missing content length header")
            .trim()
            .parse::<usize>()
            .unwrap();
        self.response_rx.read_line(&mut header).await.unwrap();
        let mut content = vec![0; length];
        self.response_rx.read_exact(&mut content).await.unwrap();
        let message: serde_json::Value = serde_json::from_slice(&content).unwrap();
        eprintln!("received: {message}");
        std::io::stderr().flush().unwrap();
        message
    }

    /// Read messages until a response arrives, and return its result.
    /// Notifications and server-initiated requests are skipped.
    pub async fn response<R: std::fmt::Debug + serde::de::DeserializeOwned>(&mut self) -> R {
        loop {
            let message = self.read_message().await;
            if message.get("method").is_some() || message.get("id").is_none() {
                continue;
            }
            let response = serde_json::from_value::<jsonrpc::Response>(message).unwrap();
            let (_id, result) = response.into_parts();
            return serde_json::from_value(result.unwrap()).unwrap();
        }
    }

    pub async fn request<R: Request>(&mut self, params: R::Params) -> R::Result
    where
        R::Result: Debug,
    {
        let request = jsonrpc::Request::build(R::METHOD)
            .id(self.request_id)
            .params(serde_json::to_value(params).unwrap())
            .finish();
        self.request_id += 1;
        self.send(&request).await;
        self.response().await
    }

    /// [`Self::request`] with the message of an error response.
    pub async fn try_request<R: Request>(
        &mut self,
        params: R::Params,
    ) -> Result<R::Result, String> {
        let request = jsonrpc::Request::build(R::METHOD)
            .id(self.request_id)
            .params(serde_json::to_value(params).unwrap())
            .finish();
        self.request_id += 1;
        self.send(&request).await;
        loop {
            let message = self.read_message().await;
            if message.get("method").is_some() {
                self.shown.extend(
                    (message["method"] == "window/showMessage")
                        .then(|| message["params"]["message"].as_str().unwrap().to_string()),
                );
                continue;
            }
            let response = serde_json::from_value::<jsonrpc::Response>(message).unwrap();
            return match response.into_parts().1 {
                Ok(result) => Ok(serde_json::from_value(result).unwrap()),
                Err(error) => Err(error.message.to_string()),
            };
        }
    }

    /// Read messages until one other than a log message arrives, and return
    /// its params.
    pub async fn recv<R: std::fmt::Debug + serde::de::DeserializeOwned>(&mut self) -> R {
        loop {
            let message = self.read_message().await;
            if message["method"] == "window/logMessage" {
                continue;
            }
            let request = serde_json::from_value::<jsonrpc::Request>(message).unwrap();
            let (_method, _id, params) = request.into_parts();
            return serde_json::from_value(params.unwrap()).unwrap();
        }
    }

    pub async fn notify<N: Notification>(&mut self, params: N::Params) {
        let notification = jsonrpc::Request::build(N::METHOD)
            .params(serde_json::to_value(params).unwrap())
            .finish();
        self.send(&notification).await;
    }

    /// The initialize params of a real client, with the optional capabilities
    /// in `client` turned on and `settings` sent as initialization options.
    pub fn initialize_params(
        &self,
        client: NegotiatedFeatures,
        settings: Option<serde_json::Value>,
    ) -> lsp_types::InitializeParams {
        let initialize = r#"{
            "capabilities": {
                "general": {
                    "positionEncodings": ["utf-8", "utf-32", "utf-16"]
                },
                "textDocument": {
                    "hover": {
                        "contentFormat": ["markdown"]
                    },
                    "completion": {
                        "completionItem": {
                            "snippetSupport": true,
                            "deprecatedSupport": true
                        }
                    },
                    "signatureHelp": {
                        "signatureInformation": {
                            "documentationFormat": ["markdown"],
                            "parameterInformation": {
                                "labelOffsetSupport": true
                            }
                        }
                    },
                    "definition": {},
                    "publishDiagnostics": {
                        "versionSupport": true
                    }
                },
                "workspace": {
                    "workspaceFolders": true,
                    "didChangeConfiguration": {
                        "dynamicRegistration": false
                    }
                }
            },
            "clientInfo": {
                "name": "test-client",
                "version": "0.1.0"
            },
            "processId": null,
            "rootPath": null,
            "rootUri": null,
            "workspaceFolders": null
        }"#;
        let mut initialize: lsp_types::InitializeParams = serde_json::from_str(initialize).unwrap();
        let capabilities = &mut initialize.capabilities;
        if client.watched_files
            && let Some(workspace) = capabilities.workspace.as_mut()
        {
            workspace.did_change_watched_files =
                Some(lsp_types::DidChangeWatchedFilesClientCapabilities {
                    dynamic_registration: Some(true),
                    relative_pattern_support: None,
                });
        }
        if client.pull_diagnostics
            && let Some(text_document) = capabilities.text_document.as_mut()
        {
            text_document.diagnostic = Some(lsp_types::DiagnosticClientCapabilities::default());
        }
        if client.diagnostic_refresh
            && let Some(workspace) = capabilities.workspace.as_mut()
        {
            workspace.diagnostic = Some(lsp_types::DiagnosticWorkspaceClientCapabilities {
                refresh_support: Some(true),
            });
        }
        if client.semantic_tokens_refresh
            && let Some(workspace) = capabilities.workspace.as_mut()
        {
            workspace.semantic_tokens =
                Some(lsp_types::SemanticTokensWorkspaceClientCapabilities {
                    refresh_support: Some(true),
                });
        }
        let workspace_url = Url::from_file_path(self.workspace.path()).unwrap();
        initialize.root_uri = Some(workspace_url.clone());
        initialize.workspace_folders = Some(vec![WorkspaceFolder {
            name: "test".to_owned(),
            uri: workspace_url,
        }]);
        initialize.initialization_options =
            settings.map(|settings| serde_json::json!({ "settings": settings }));
        initialize
    }

    /// Initialize the server as a client with the optional capabilities in
    /// `client` and the given `settings`, and return the `InitializeResult`
    /// so tests can inspect what the server advertised.
    pub async fn initialize_with(
        &mut self,
        client: NegotiatedFeatures,
        settings: Option<serde_json::Value>,
    ) -> lsp_types::InitializeResult {
        let initialize = self.initialize_params(client, settings);
        let result = self
            .request::<lsp_types::request::Initialize>(initialize)
            .await;
        self.notify::<lsp_types::notification::Initialized>(InitializedParams {})
            .await;
        result
    }

    pub async fn initialize(&mut self) {
        self.initialize_with(NegotiatedFeatures::default(), None)
            .await;
    }

    /// Like [`initialize_with_watched_files_support`], but the client also accepts
    /// relative patterns, so the server registers watchers outside the workspace.
    pub async fn initialize_with_relative_watchers(&mut self) {
        let mut initialize = self.initialize_params(
            NegotiatedFeatures {
                watched_files: true,
                ..NegotiatedFeatures::default()
            },
            None,
        );
        if let Some(watched) = initialize
            .capabilities
            .workspace
            .as_mut()
            .and_then(|workspace| workspace.did_change_watched_files.as_mut())
        {
            watched.relative_pattern_support = Some(true);
        }
        self.request::<lsp_types::request::Initialize>(initialize)
            .await;
        self.notify::<lsp_types::notification::Initialized>(InitializedParams {})
            .await;
    }

    pub async fn initialize_with_settings(&mut self, settings: serde_json::Value) {
        self.initialize_with(NegotiatedFeatures::default(), Some(settings))
            .await;
    }

    /// Like [`initialize`], but lets the test pick which client capabilities are
    /// advertised, and hands back the server's `InitializeResult`.
    pub async fn initialize_with_capabilities(
        &mut self,
        client: NegotiatedFeatures,
    ) -> lsp_types::InitializeResult {
        self.initialize_with(client, None).await
    }

    /// Like [`initialize`], but advertises `workspace/didChangeWatchedFiles`
    /// dynamic registration so the server registers its file watchers on
    /// `initialized`. Use [`recv_request`]/[`reply_ok`] to observe and answer
    /// the resulting `client/registerCapability` request.
    pub async fn initialize_with_watched_files_support(&mut self) {
        self.initialize_with_capabilities(NegotiatedFeatures {
            watched_files: true,
            ..NegotiatedFeatures::default()
        })
        .await;
    }

    /// Like [`initialize`], but advertises `textDocument/diagnostic` pull
    /// support so the server answers pull requests and suppresses proactive
    /// pushes.
    pub async fn initialize_with_pull_support(&mut self) {
        self.initialize_with_capabilities(NegotiatedFeatures {
            pull_diagnostics: true,
            ..NegotiatedFeatures::default()
        })
        .await;
    }

    /// Read messages off the pipe until a server-initiated request with the
    /// given method arrives; return its id and params. Server notifications
    /// (log messages, diagnostics) and unrelated requests are skipped.
    pub async fn recv_request(&mut self, method: &str) -> (jsonrpc::Id, serde_json::Value) {
        loop {
            let message = self.read_message().await;
            if message["method"] != method {
                continue;
            }
            let request = serde_json::from_value::<jsonrpc::Request>(message).unwrap();
            let (_method, id, params) = request.into_parts();
            let id = id.expect("server-initiated request must carry an id");
            return (id, params.unwrap_or(serde_json::Value::Null));
        }
    }

    /// Read messages off the pipe until one satisfies `stop`, and return every
    /// message read, that one included.
    pub async fn recv_until(
        &mut self,
        stop: impl Fn(&serde_json::Value) -> bool,
    ) -> Vec<serde_json::Value> {
        let mut seen = Vec::new();
        loop {
            let message = self.read_message().await;
            let done = stop(&message);
            seen.push(message);
            if done {
                return seen;
            }
        }
    }

    /// Send a successful (null-result) response to a server-initiated request.
    pub async fn reply_ok(&mut self, id: jsonrpc::Id) {
        let response = jsonrpc::Response::from_ok(id, serde_json::Value::Null);
        let content = serde_json::to_string(&response).unwrap();
        eprintln!("\nreplying: {content}");
        std::io::stderr().flush().unwrap();
        self.request_tx
            .write_all(encode_message(&content).as_bytes())
            .await
            .unwrap();
    }

    /// The text of a file of the workspace.
    pub fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.workspace.path().join(path)).unwrap()
    }

    /// Write a file of the workspace.
    pub fn write(&self, path: &str, contents: &str) {
        files::write(self.workspace.path(), path, contents);
    }

    fn document(&self, path: &str) -> TextDocumentIdentifier {
        TextDocumentIdentifier {
            uri: self.doc_uri(path),
        }
    }

    pub fn cursor(&self, path: &str, position: Position) -> TextDocumentPositionParams {
        TextDocumentPositionParams {
            text_document: self.document(path),
            position,
        }
    }

    pub async fn open_document(&mut self, path: &str, content: impl Into<String>) {
        self.notify::<lsp_types::notification::DidOpenTextDocument>(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: self.doc_uri(path),
                language_id: "yaml".to_string(),
                version: 0,
                text: content.into(),
            },
        })
        .await;
    }

    /// Replace the full text of an open document.
    pub async fn change_document(&mut self, path: &str, version: i32, text: impl Into<String>) {
        self.notify::<DidChangeTextDocument>(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: self.doc_uri(path),
                version,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: text.into(),
            }],
        })
        .await;
    }

    pub async fn close_document(&mut self, path: &str) {
        self.notify::<DidCloseTextDocument>(DidCloseTextDocumentParams {
            text_document: self.document(path),
        })
        .await;
    }

    /// Tell the server that one watched file changed.
    pub async fn notify_watched(&mut self, path: &str, typ: FileChangeType) {
        self.notify::<DidChangeWatchedFiles>(DidChangeWatchedFilesParams {
            changes: vec![FileEvent {
                uri: self.doc_uri(path),
                typ,
            }],
        })
        .await;
    }

    pub async fn next_publish(&mut self) -> PublishDiagnosticsParams {
        tokio::time::timeout(
            Duration::from_secs(10),
            self.recv::<PublishDiagnosticsParams>(),
        )
        .await
        .expect("the server must publish diagnostics")
    }

    /// Open `path` with the text `content`, and return the diagnostics the server publishes.
    pub async fn open_and_check(
        &mut self,
        path: &str,
        content: impl Into<String>,
    ) -> Vec<Diagnostic> {
        self.open_document(path, content).await;
        let published = self.next_publish().await;
        assert_eq!(published.uri, self.doc_uri(path));
        published.diagnostics
    }

    /// The diagnostics of `path` as `line: code: message`, by a pull request.
    pub async fn pull(&mut self, path: &str) -> Vec<String> {
        described(&self.pull_diagnostics(path).await)
    }

    pub async fn pull_diagnostics(&mut self, path: &str) -> Vec<Diagnostic> {
        let report = self
            .request::<DocumentDiagnosticRequest>(DocumentDiagnosticParams {
                text_document: self.document(path),
                identifier: None,
                previous_result_id: None,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await;
        let DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full)) = report
        else {
            panic!("expected a full report, got {report:?}");
        };
        full.full_document_diagnostic_report.items
    }

    pub async fn hover(&mut self, path: &str, position: Position) -> Option<Hover> {
        self.request::<HoverRequest>(HoverParams {
            text_document_position_params: self.cursor(path, position),
            work_done_progress_params: Default::default(),
        })
        .await
    }

    /// The Markdown text of a hover.
    pub async fn hover_text(&mut self, path: &str, position: Position) -> Option<String> {
        let hover = self.hover(path, position).await?;
        let HoverContents::Markup(markup) = hover.contents else {
            panic!("expected markup, got {hover:?}");
        };
        Some(markup.value)
    }

    pub async fn goto_definition(
        &mut self,
        path: &str,
        position: Position,
    ) -> Option<GotoDefinitionResponse> {
        self.request::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: self.cursor(path, position),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
    }

    /// Every location of a goto-definition response.
    pub async fn definitions(&mut self, path: &str, position: Position) -> Vec<Location> {
        match self.goto_definition(path, position).await {
            None => Vec::new(),
            Some(GotoDefinitionResponse::Scalar(location)) => vec![location],
            Some(GotoDefinitionResponse::Array(locations)) => locations,
            Some(other) => panic!("unexpected {other:?}"),
        }
    }

    pub async fn signature_help(
        &mut self,
        path: &str,
        position: Position,
    ) -> Option<SignatureHelp> {
        self.request::<SignatureHelpRequest>(SignatureHelpParams {
            context: None,
            text_document_position_params: self.cursor(path, position),
            work_done_progress_params: Default::default(),
        })
        .await
    }

    pub async fn semantic_tokens(&mut self, path: &str) -> Option<SemanticTokensResult> {
        self.request::<SemanticTokensFullRequest>(SemanticTokensParams {
            text_document: self.document(path),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .await
    }

    pub async fn completion(
        &mut self,
        path: &str,
        position: Position,
    ) -> Option<CompletionResponse> {
        self.request::<Completion>(CompletionParams {
            text_document_position: self.cursor(path, position),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .await
    }
}

/// The number of the first line of `content` that contains `text`.
pub fn line_with(content: &str, text: &str) -> u32 {
    let line = content.lines().position(|line| line.contains(text));
    line.unwrap_or_else(|| panic!("no line with {text:?}")) as u32
}

/// The rule code of `diagnostic`.
pub fn code(diagnostic: &Diagnostic) -> String {
    match &diagnostic.code {
        Some(NumberOrString::String(code)) => code.clone(),
        Some(NumberOrString::Number(code)) => code.to_string(),
        None => "none".to_string(),
    }
}

/// Each diagnostic as `line: code: message`.
pub fn described(diagnostics: &[Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            format!(
                "{}: {}: {}",
                diagnostic.range.start.line,
                code(diagnostic),
                diagnostic.message
            )
        })
        .collect()
}
