//! MTProto transport, rate-limiting (FloodWait), PeerRef caching, and delay helpers.

use crate::infrastructure::NETWORK_TIMEOUT;
use grammers_client::Client;
use grammers_client::message::InputMessage;
use grammers_session::types::PeerRef;
use grammers_tl_types as tl;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Asynchronously sleeps for the given delay with subtle +/-10% jitter to humanize requests.
pub async fn apply_optional_delay(delay: Option<f64>) {
    if let Some(d) = delay
        && d > 0.0
    {
        let jitter_factor = (rand::random::<f64>() - 0.5) * 0.2;
        let final_delay = (d + d * jitter_factor).max(0.01);
        tokio::time::sleep(std::time::Duration::from_secs_f64(final_delay)).await;
    }
}

/// Builds an `InputMessage` applying Markdown or HTML parsing if configured.
pub fn build_input_message(text: &str, parse_mode: Option<&str>) -> InputMessage {
    match parse_mode.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("markdown") | Some("md") => InputMessage::new().markdown(text),
        Some("html") => InputMessage::new().html(text),
        _ => InputMessage::new().text(text),
    }
}

/// Invokes a raw MTProto request with automatic backoff retry on `FLOOD_WAIT`.
pub async fn invoke_with_flood_wait<R: tl::RemoteCall>(
    client: &Client,
    request: &R,
) -> Result<R::Return, mlua::Error> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        let res = tokio::time::timeout(NETWORK_TIMEOUT, client.invoke(request)).await;
        match res {
            Ok(Ok(val)) => return Ok(val),
            Ok(Err(grammers_client::InvocationError::Rpc(rpc_err))) => {
                if rpc_err.name == "FLOOD_WAIT" && attempts <= 3 {
                    let wait_secs = rpc_err.value.unwrap_or(1);
                    tracing::warn!(
                        wait_secs,
                        "Telegram FloodWait detected, backing off and retrying..."
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(wait_secs as u64 + 1)).await;
                    continue;
                }
                return Err(mlua::Error::RuntimeError(format!(
                    "Telegram RPC error: {rpc_err}"
                )));
            }
            Ok(Err(e)) => {
                return Err(mlua::Error::RuntimeError(format!(
                    "Telegram invoke error: {e}"
                )));
            }
            Err(_) => {
                return Err(mlua::Error::RuntimeError(
                    "Telegram request timed out".into(),
                ));
            }
        }
    }
}

/// Sends a message with automatic backoff retry on `FLOOD_WAIT`.
pub async fn invoke_send_message(
    client: &Client,
    peer_ref: PeerRef,
    msg: InputMessage,
) -> Result<grammers_client::message::Message, mlua::Error> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        let res =
            tokio::time::timeout(NETWORK_TIMEOUT, client.send_message(peer_ref, msg.clone())).await;
        match res {
            Ok(Ok(m)) => return Ok(m),
            Ok(Err(grammers_client::InvocationError::Rpc(rpc_err))) => {
                if rpc_err.name == "FLOOD_WAIT" && attempts <= 3 {
                    let wait_secs = rpc_err.value.unwrap_or(1);
                    tracing::warn!(
                        wait_secs,
                        "Telegram FloodWait detected on send_message, backing off..."
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(wait_secs as u64 + 1)).await;
                    continue;
                }
                return Err(mlua::Error::RuntimeError(format!(
                    "Telegram send error: {rpc_err}"
                )));
            }
            Ok(Err(e)) => {
                return Err(mlua::Error::RuntimeError(format!(
                    "Telegram send error: {e}"
                )));
            }
            Err(_) => {
                return Err(mlua::Error::RuntimeError(
                    "Telegram send message timed out".into(),
                ));
            }
        }
    }
}

/// Resolves a `PeerRef` from the in-memory cache or falls back to dialog iteration.
pub async fn resolve_peer_ref(
    client: &Client,
    peer_refs: &Arc<RwLock<HashMap<i64, PeerRef>>>,
    chat_id: i64,
) -> Result<PeerRef, mlua::Error> {
    if let Some(&cached) = peer_refs.read().await.get(&chat_id) {
        return Ok(cached);
    }

    let mut dialogs = client.iter_dialogs();
    while let Ok(Some(dialog)) = tokio::time::timeout(NETWORK_TIMEOUT, dialogs.next())
        .await
        .map_err(|_| mlua::Error::RuntimeError("Dialog resolution timed out".into()))?
    {
        if let Some(id) = dialog.peer_id().bare_id() {
            let p_ref = dialog.peer_ref();
            peer_refs.write().await.insert(id, p_ref);
            if id == chat_id {
                return Ok(p_ref);
            }
        }
    }

    Err(mlua::Error::RuntimeError(format!(
        "Telegram peer {chat_id} is unknown; receive a message from it first"
    )))
}
