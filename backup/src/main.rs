mod grammarly;
use std::collections::HashMap;

use grammarly::Grammarly;
use serde::{Deserialize, Serialize};
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer, LspService, Server};
use tracing::{error, info, warn};

#[derive(Serialize, Deserialize)]
struct DiagnosticExtra {
    title: String,
    new_text: String,
}

struct Backend {
    client: Client,
    grammarly_map: HashMap<Url, Grammarly>,
}

impl Backend {
    fn get_index_by_position(&self, position: Position) -> u32 {
        // FIXME: get char_index by line_num and col_num

        return position.line + position.character;
    }
    async fn publish_diagnostics(&self, uri: Url, text: String) {
        let mut diagnostics = Vec::new();
        for (line_idx, line) in text.lines().enumerate() {
            if let Ok(messages) = self.grammarly.check(line).await {
                for msg in messages {
                    if let Ok(alert) = serde_json::from_value::<grammarly::AlertMessage>(msg) {
                        if alert.action != "alert" {
                            continue;
                        }

                        // add diagnostic
                        diagnostics.push(Diagnostic {
                            range: Range {
                                start: Position {
                                    line: line_idx as u32,
                                    character: alert.begin,
                                },
                                end: Position {
                                    line: line_idx as u32,
                                    character: alert.end,
                                },
                            },
                            severity: Some(DiagnosticSeverity::ERROR),
                            code: Some(NumberOrString::String(alert.title)),
                            message: alert.explanation,
                            data: Some(
                                serde_json::to_value(DiagnosticExtra {
                                    title: alert.todo,
                                    new_text: alert.replacements.join(""),
                                })
                                .unwrap_or_else(|e| {
                                    error!("JSON error: {}", e);
                                    serde_json::json!({})
                                }),
                            ), // used for code action
                            ..Default::default()
                        });
                    }
                }
            }
        }
        self.client
            .publish_diagnostics(uri, diagnostics, None)
            .await;
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, _: InitializeParams) -> Result<InitializeResult> {
        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::INCREMENTAL),
                        will_save: None,
                        will_save_wait_until: None,
                        save: None,
                    },
                )),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                ..Default::default()
            },
            ..Default::default()
        })
    }
    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "my-lsp initialized!")
            .await;
    }
    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        info!("did_open");

        let url = params.text_document.uri;
        let grammarly = Grammarly::new().await?;
        grammarly.start().await?;
        self.grammarly_map.insert(url, grammarly);

        let all_text = params.text_document.text;
        let ops = vec![grammarly::SubmitOperater::Insert { insert: all_text }];

        self.publish_diagnostics(url, ops).await;

        grammarly.doc_len = all_text.len().try_into().expect("File is too large");
    }
    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        info!("did_change");

        let url = params.text_document.uri;
        let grammarly = self.grammarly_map.get(&url).expect("Grammarly not found");

        let doc_len_inc = 0;
        let change_count = params.content_changes.len();
        let mut ops = Vec::new(); // TODO: fixed capacity
        for e in params.content_changes {
            if let Some(range) = e.range {
                let start_idx = self.get_index_by_position(range.start);
                let end_idx = self.get_index_by_position(range.end);
                let text_len = e.text.len().try_into().expect("Changed text is too large");
                doc_len_inc += text_len - (end_idx - start_idx);

                let operaters = [
                    grammarly::SubmitOperater::Retain { retain: start_idx },
                    grammarly::SubmitOperater::Delete { delete: text_len },
                    grammarly::SubmitOperater::Insert { insert: e.text },
                ];
                ops.extend(operaters);
            } else {
                error!("Should receive INCREMENTAL change");
                return;
            }
        }
        self.publish_diagnostics(url, ops) // TODO: use diff
            .await;

        grammarly.doc_len = doc_len_inc;
    }
    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        info!("did_close");
        let grammarly = (&mut self.grammarly_map)
            .remove(&params.text_document.uri)
            .expect("Grammarly not found");
        grammarly.ws; // TODO: close connection
    }

    async fn code_action(
        &self,
        params: CodeActionParams,
    ) -> Result<Option<Vec<CodeActionOrCommand>>> {
        let mut actions = Vec::new();

        let uri = params.text_document.uri;
        let diags = params.context.diagnostics;
        for diag in diags {
            if let Some(data) = &diag.data {
                if let Ok(extra) = serde_json::from_value::<DiagnosticExtra>(data.clone()) {
                    actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                        title: extra.title,
                        kind: Some(CodeActionKind::QUICKFIX),
                        diagnostics: Some(vec![diag.clone()]),
                        edit: Some(WorkspaceEdit {
                            changes: Some(std::collections::HashMap::from([(
                                uri.clone(),
                                vec![TextEdit {
                                    range: diag.range,
                                    new_text: extra.new_text,
                                }],
                            )])),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }))
                }
            };
        }

        Ok(Some(actions))
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), ()> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let file = std::fs::File::create("lsp.log").expect("Failed to create lsp.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file);
    let _guard = guard;
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt::Subscriber::builder()
            .with_writer(non_blocking)
            .with_env_filter(
                tracing_subscriber::EnvFilter::from_default_env()
                    .add_directive(tracing::Level::DEBUG.into()),
            )
            .finish(),
    )
    .expect("Failed to set tracing subscriber");

    let (service, socket) = LspService::new(|client| Backend {
        client,
        grammarly_map: HashMap::new(),
    });
    Ok(Server::new(stdin, stdout, socket).serve(service).await)
}
