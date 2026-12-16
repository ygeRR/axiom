use crate::db::now_iso;
use crate::middleware::auth::StreamTicketAuth;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use axiom_shared::WsEnvelope;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::MissedTickBehavior;

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(ws_handler))
}

pub async fn ws_handler(
    StreamTicketAuth(user): StreamTicketAuth,
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> Response {
    ws.on_upgrade(move |socket| handle_ws_socket(socket, state, user.id))
}

async fn handle_ws_socket(socket: WebSocket, state: AppState, user_id: String) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = state.ws.subscribe(&user_id);

    let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Consume initial immediate tick
    ping_interval.tick().await;

    loop {
        tokio::select! {
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(envelope) => {
                        if let Ok(txt) = serde_json::to_string(&envelope) {
                            if sender.send(Message::Text(txt.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        tracing::warn!(user_id = %user_id, skipped, "WebSocket client lagged");
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            msg_opt = receiver.next() => {
                match msg_opt {
                    Some(Ok(Message::Text(txt))) => {
                        let is_ping = txt.trim() == "ping"
                            || serde_json::from_str::<Value>(&txt)
                                .ok()
                                .and_then(|v| v.get("event").and_then(|e| e.as_str()).map(|s| s == "ping"))
                                .unwrap_or(false);
                        if is_ping {
                            let pong = WsEnvelope {
                                event: "pong".to_string(),
                                payload: json!({}),
                                timestamp: now_iso(),
                            };
                            if let Ok(pong_txt) = serde_json::to_string(&pong) {
                                if sender.send(Message::Text(pong_txt.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(bytes))) => {
                        if sender.send(Message::Pong(bytes)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                }
            }
            _ = ping_interval.tick() => {
                if sender.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
            _ = state.shutdown_token.cancelled() => {
                let _ = sender.send(Message::Close(None)).await;
                break;
            }
        }
    }

    drop(rx);
    state.ws.cleanup_if_empty(&user_id);
}
