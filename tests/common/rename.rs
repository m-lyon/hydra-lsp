//! Rename requests, and the changes that they give.

use std::collections::BTreeMap;

use tower_lsp::lsp_types::request::Rename;
use tower_lsp::lsp_types::*;

use super::files::{LAUNCHER, PROJECT};
use super::*;

/// A server for a workspace with `files`, with a client that can rename files if `rename_files`.
pub async fn workspace(files: &[(&str, &str)], rename_files: bool) -> TestContext {
    let mut ctx = with_files(files);
    start(&mut ctx, rename_files).await;
    ctx
}

pub fn with_files(files: &[(&str, &str)]) -> TestContext {
    let ctx = TestContext::new(TestWorkspace::Simple);
    for entry in std::fs::read_dir(ctx.workspace.path()).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => std::fs::remove_dir_all(path).unwrap(),
            false => std::fs::remove_file(path).unwrap(),
        }
    }
    for (path, text) in files {
        ctx.write(path, text);
    }
    ctx
}

pub async fn start(ctx: &mut TestContext, rename_files: bool) {
    start_with(ctx, rename_files, true).await;
}

/// Start with or without file renames, and annotations.
pub async fn start_with(ctx: &mut TestContext, rename_files: bool, annotations: bool) {
    let interpreter = ctx.workspace.path().join(".venv");
    let settings = serde_json::json!({ "pythonInterpreter": interpreter.to_str().unwrap() });
    let mut params = ctx.initialize_params(Default::default(), Some(settings));
    let workspace = params.capabilities.workspace.as_mut().unwrap();
    workspace.workspace_edit = Some(WorkspaceEditClientCapabilities {
        document_changes: Some(true),
        change_annotation_support: annotations.then_some(
            ChangeAnnotationWorkspaceEditClientCapabilities {
                groups_on_label: Some(true),
            },
        ),
        resource_operations: rename_files.then(|| vec![ResourceOperationKind::Rename]),
        ..Default::default()
    });
    params.capabilities.text_document.as_mut().unwrap().rename = Some(RenameClientCapabilities {
        prepare_support: Some(true),
        ..Default::default()
    });
    ctx.request::<request::Initialize>(params).await;
    ctx.notify::<notification::Initialized>(InitializedParams {})
        .await;
}

/// `PROJECT` and `LAUNCHER` with `files` in `conf`.
pub async fn launched(files: &[(&str, &str)]) -> TestContext {
    let launcher = LAUNCHER.replace("VERSION", "None");
    let mut all = vec![
        ("launch.py".to_string(), launcher.as_str()),
        ("hydrust.toml".to_string(), PROJECT),
    ];
    all.extend(
        files
            .iter()
            .map(|(path, text)| (format!("conf/{path}"), *text)),
    );
    let all: Vec<_> = all
        .iter()
        .map(|(path, text)| (path.as_str(), *text))
        .collect();
    workspace(&all, true).await
}

/// The position of `|` in `cursor`, a part of the text of `path`.
pub fn position(text: &str, cursor: &str) -> Position {
    let before = cursor.find('|').expect("a cursor");
    let part = cursor.replace('|', "");
    let found: Vec<_> = text.match_indices(&part).collect();
    assert_eq!(found.len(), 1, "{part:?} in {text}");
    let offset = found[0].0 + before;
    let line = text[..offset].matches('\n').count();
    let start = text[..offset].rfind('\n').map_or(0, |at| at + 1);
    Position::new(line as u32, (offset - start) as u32)
}

/// Open `path` and rename the name at `cursor`. Gives each line that changes, then each file
/// that gets a new name. A change that the user has to confirm ends with `(?)`.
pub async fn rename(
    ctx: &mut TestContext,
    path: &str,
    cursor: &str,
    new_name: &str,
) -> Result<Vec<String>, String> {
    let text = ctx.read(path);
    ctx.open_document(path, text.clone()).await;
    let params = RenameParams {
        text_document_position: ctx.cursor(path, position(&text, cursor)),
        new_name: new_name.to_string(),
        work_done_progress_params: Default::default(),
    };
    let edit = ctx.try_request::<RawRename>(params).await?;
    Ok(edit.map_or_else(|| vec!["none".to_string()], |edit| changes(ctx, edit)))
}

/// Ask for the changes of a move of `files`, each with its old and its new path, in the format of
/// [`rename`]. The URI of a path that ends with a `/` ends with a `/` too.
pub async fn move_files(ctx: &mut TestContext, files: &[(&str, &str)]) -> Vec<String> {
    let uri = |path: &str| {
        let full = ctx.workspace.path().join(path);
        let uri = match path.ends_with('/') {
            true => Url::from_directory_path(full),
            false => Url::from_file_path(full),
        };
        uri.unwrap().to_string()
    };
    let files = files.iter().map(|(old, new)| FileRename {
        old_uri: uri(old),
        new_uri: uri(new),
    });
    let params = RenameFilesParams {
        files: files.collect(),
    };
    let edit = ctx.try_request::<request::WillRenameFiles>(params).await;
    match edit.unwrap() {
        Some(edit) => changed_lines(ctx, edit, &[], &[]),
        None => vec!["none".to_string()],
    }
}

/// The messages that the server showed, after at least one.
pub async fn shown(ctx: &mut TestContext) -> &[String] {
    if ctx.shown.is_empty() {
        let shown = ctx.recv_until(|message| message["method"] == "window/showMessage");
        let shown = shown.await.pop().unwrap();
        ctx.shown
            .push(shown["params"]["message"].as_str().unwrap().to_string());
    }
    &ctx.shown
}

/// The rename request with the JSON of its result. `lsp_types` drops the ids of annotations.
pub enum RawRename {}

impl request::Request for RawRename {
    type Params = RenameParams;
    type Result = Option<serde_json::Value>;
    const METHOD: &'static str = Rename::METHOD;
}

fn changes(ctx: &TestContext, edit: serde_json::Value) -> Vec<String> {
    let mut uncertain = Vec::new();
    let mut uncertain_files = Vec::new();
    for document in edit["documentChanges"].as_array().into_iter().flatten() {
        if let Some(id) = document["annotationId"].as_str() {
            assert_eq!(edit["changeAnnotations"][id]["needsConfirmation"], true);
            uncertain_files.push(Url::parse(document["oldUri"].as_str().unwrap()).unwrap());
        }
        for text_edit in document["edits"].as_array().into_iter().flatten() {
            if let Some(id) = text_edit["annotationId"].as_str() {
                assert_eq!(edit["changeAnnotations"][id]["needsConfirmation"], true);
                let uri = document["textDocument"]["uri"].as_str().unwrap();
                let line = text_edit["range"]["start"]["line"].as_u64().unwrap();
                uncertain.push((Url::parse(uri).unwrap(), line as u32));
            }
        }
    }
    let edit = serde_json::from_value(edit).unwrap();
    changed_lines(ctx, edit, &uncertain, &uncertain_files)
}

fn changed_lines(
    ctx: &TestContext,
    edit: WorkspaceEdit,
    uncertain: &[(Url, u32)],
    uncertain_files: &[Url],
) -> Vec<String> {
    let root = ctx.workspace.path().to_path_buf();
    let relative = |uri: &Url| {
        let path = uri.to_file_path().unwrap();
        let path = path.strip_prefix(&root).unwrap();
        path.to_str().unwrap().replace('\\', "/")
    };
    let mut changes = Vec::new();
    let mut files = Vec::new();
    let mut texts: BTreeMap<Url, Vec<TextEdit>> = BTreeMap::new();
    for (uri, edits) in edit.changes.unwrap_or_default() {
        texts.insert(uri, edits);
    }
    if let Some(operations) = edit.document_changes {
        let operations = match operations {
            DocumentChanges::Edits(edits) => edits
                .into_iter()
                .map(DocumentChangeOperation::Edit)
                .collect(),
            DocumentChanges::Operations(operations) => operations,
        };
        for operation in operations {
            match operation {
                DocumentChangeOperation::Edit(edit) => {
                    assert!(files.is_empty(), "text edits come before file renames");
                    let path = edit.text_document.uri;
                    let edits = edit.edits.into_iter().map(|edit| match edit {
                        OneOf::Left(edit) => edit,
                        OneOf::Right(edit) => edit.text_edit,
                    });
                    texts.insert(path, edits.collect());
                }
                DocumentChangeOperation::Op(ResourceOp::Rename(file)) => {
                    let (old, new) = (relative(&file.old_uri), relative(&file.new_uri));
                    let mark = match uncertain_files.contains(&file.old_uri) {
                        true => " (?)",
                        false => "",
                    };
                    files.push(format!("{old} -> {new}{mark}"));
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
    for (uri, mut edits) in texts {
        let path = relative(&uri);
        let mut lines: Vec<String> = ctx.read(&path).lines().map(str::to_string).collect();
        edits.sort_by_key(|edit| std::cmp::Reverse(edit.range.start));
        let mut changed: Vec<usize> = Vec::new();
        for edit in edits {
            let line = edit.range.start.line as usize;
            let (start, end) = (edit.range.start.character, edit.range.end.character);
            lines[line].replace_range(start as usize..end as usize, &edit.new_text);
            changed.push(line);
        }
        changed.sort();
        changed.dedup();
        for line in changed {
            let mark = match uncertain.contains(&(uri.clone(), line as u32)) {
                true => " (?)",
                false => "",
            };
            changes.push(format!("{path}:{}: {}{mark}", line + 1, lines[line].trim()));
        }
    }
    changes.extend(files);
    changes
}
