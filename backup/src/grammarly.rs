use futures_util::{SinkExt, StreamExt};
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use std::fmt::Debug;
use tokio::sync::Mutex;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, Utf8Bytes, client::IntoClientRequest},
};
use tracing::{debug, error, info, warn};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StartMessage<'a> {
    docid: &'a str,
    client: &'a str,
    client_version: &'a str,
    client_supports: Vec<&'a str>,
    ext_domain: &'a str,
    dialect: &'a str,
    action: &'a str,
    id: u8, // fixed 0
}

#[derive(Debug, Serialize)]
pub enum SubmitOperater {
    Insert { insert: String },
    Retain { retain: u32 }, // NOTE: maybe u8
    Delete { delete: u32 },
}
#[derive(Debug, Serialize)]
struct SubmitDelta {
    ops: Vec<SubmitOperater>,
}
#[derive(Debug, Serialize)]
struct SubmitMessage<'a> {
    deltas: Vec<SubmitDelta>,
    doc_len: u32,
    action: &'a str,
    id: u8, // fixed 0
}

#[derive(Deserialize)]
pub struct AlertMessage {
    pub action: String,
    pub begin: u32,
    pub end: u32,
    pub title: String,
    pub details: String,
    pub explanation: String,
    pub todo: String,
    pub replacements: Vec<String>,
}

pub struct Grammarly {
    pub ws: Mutex<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>>,
    pub doc_len: u32,
}

impl Grammarly {
    pub async fn new() -> Result<Self, ()> {
        let cookie = reqwest::get("https://grammarly.com")
            .await
            .map_err(|e| error!("Failed to get cookie: {}", e))?
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()) // convert HeaderValue to &str
            .filter_map(|s| s.split(';').next()) // take only "name=value"
            .collect::<Vec<&str>>()
            .join("; ");
        let mut request = "wss://capi.grammarly.com/freews"
            .into_client_request()
            .map_err(|e| error!("Failed to into request: {}", e))?;
        let headers = request.headers_mut();
        headers.insert(
            "origin",
            HeaderValue::from_static("chrome-extension://kbfnbcaeplbcioakkpcpgfkobkghlhen"),
        );
        headers.insert(
            "user-agent",
            HeaderValue::from_static("Mozilla/5.0 (Macintosh; Intel Mac OS X 10.14; rv:68.0) Gecko/20100101 Firefox/68.0"),
        );
        headers.insert(
            "cookie",
            cookie
                .parse::<HeaderValue>()
                .map_err(|e| error!("Failed to parse cookie: {}", e))?,
        );

        let (ws, _) = tokio_tungstenite::connect_async(request)
            .await
            .map_err(|e| error!("Failed to connect: {}", e))?;

        Ok(Self {
            ws: Mutex::new(ws),
            doc_len: 0,
        })
    }

    async fn recv<F: FnMut(serde_json::Value) -> Result<bool, ()>>(
        &self,
        mut condition: F,
    ) -> Result<(), ()> {
        while let Some(msg_or_err) = self.ws.lock().await.next().await {
            let msg = msg_or_err.map_err(|e| error!("Connection error: {}", e))?;
            debug!("Recv message: {:#?}", msg);

            match msg {
                Message::Text(bytes) => {
                    let data: serde_json::Value = serde_json::from_str(bytes.as_str())
                        .map_err(|e| error!("ws message JSON parse: {}", e))?;
                    if condition(data)? {
                        info!("Recv final data");
                        break;
                    }
                }
                Message::Close(frame) => {
                    info!(
                        "Connection closed: {}",
                        frame
                            .map(|v| format!("{} {}", v.code, v.reason))
                            .unwrap_or("no frame".to_string())
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn send<T: Debug + Serialize>(&self, value: T) -> Result<(), ()> {
        debug!("Send data: {:#?}", value);
        let json = serde_json::to_string(&value).map_err(|e| error!("JSON stringify: {}", e))?;
        self.ws
            .lock()
            .await
            .send(Message::Text(Utf8Bytes::from(json)))
            .await
            .map_err(|e| error!("Send message error: {}", e))?;
        Ok(())
    }

    pub async fn start(&self) -> Result<(), ()> {
        self.send(StartMessage {
            docid: "db682c57-a3be-24b2-af0d-6160927837ab",
            client: "extension_chrome",
            client_version: "14.1269.0",
            client_supports: vec![
                "free_clarity_alerts",
                "readability_check",
                "filler_words_check",
                "sentence_variety_check",
                // "vox_check",
                // "text_info",
                "free_occasional_premium_alerts",
                // "set_goals_link",
                // "knowledge_hub_suggested_terms",
                // "knowledge_hub",
                // "locked_ui_debounced_unlock_on_focus",
                "reconnect",
                // "gap_transform_card",
                // "tone_cards",
                // "user_mutes",
                // "mute_quoted_alerts",
                // "alerts_changes",
                // "ideas_gallery_link",
                "full_sentence_rewrite_card",
                // "alerts_update",
                // "enclosing_highlight",
                // "tone_slider_card",
                // "ethical_ai_card",
                // "consistency_check",
                // "super_alerts",
                "suggested_snippets",
                // "lazy_vbar_rewrite_card",
                // "super_underlines"
            ],
            ext_domain: "editpad.org",
            dialect: "american",
            action: "start",
            id: 0,
        })
        .await?;

        self.recv(|data| {
            if data
                .get("action")
                .and_then(|v| v.as_str())
                .is_some_and(|v| v == "start")
            {
                Ok(true)
            } else {
                Err(error!("Recv invalid start message"))
            }
        })
        .await
    }

    pub async fn check(&self, deltas: Vec<SubmitDelta>) -> Result<Vec<serde_json::Value>, ()> {
        self.send(SubmitMessage {
            deltas,
            doc_len: 0,
            action: "submit_ot",
            id: 0,
        })
        .await?;

        let mut messages = Vec::new();
        self.recv(|data| {
            let is_finished = data
                .get("action")
                .and_then(|v| v.as_str())
                .is_some_and(|v| v == "finished");

            messages.push(data);
            Ok(is_finished)
        })
        .await?;
        Ok(messages)
    }
}
