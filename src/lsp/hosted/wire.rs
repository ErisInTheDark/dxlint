//! What a hosted server's relay says to the editor, on a thread of its own:
//! plain traffic goes straight out, its requests' ids and progress tokens
//! carrying the server's number so servers never clash with each other or
//! with the language server; what the request loop must see (registrations,
//! settings asks, pushed diagnostics, answers to its own asks) goes there.

use std::sync::mpsc::Receiver;

use serde_json::{json, Value as Json};

use crate::lsp::transport::Outbox;
use crate::lsp::Inbox;

/// The request loop's notification carrying a server's message:
/// `{ server, message }`.
pub(crate) const SAID: &str = "dxlint/hostedSaid";
/// The request loop's notification that a server's relay ended: `{ server }`.
pub(crate) const GONE: &str = "dxlint/hostedGone";
/// What the request loop's own asks of servers and of the editor (for them)
/// are numbered with.
pub(crate) const ASK: &str = "dxlint-hosted-";
const PREFIX: &str = "hosted:";

/// `id` (a request id or progress token) of server `server`, as the editor
/// sees it.
pub(crate) fn marked(server: u32, id: &Json) -> Json {
    json!(format!("{PREFIX}{server}:{id}"))
}

/// The server and its own id behind a [`marked`] one.
pub(crate) fn unmarked(id: &Json) -> Option<(u32, Json)> {
    let (server, own) = id.as_str()?.strip_prefix(PREFIX)?.split_once(':')?;
    Some((server.parse().ok()?, serde_json::from_str(own).ok()?))
}

/// Whether the request loop must see `message`, else how it goes out.
fn route(server: u32, name: &str, mut message: Json) -> Result<Json, Json> {
    let method = message["method"].as_str().map(str::to_owned);
    let is_request = message.get("id").is_some();
    match (method.as_deref(), is_request) {
        (Some("client/registerCapability" | "client/unregisterCapability" | "workspace/configuration"), true) => Err(message),
        (Some(_), true) => {
            if message["method"] == "window/workDoneProgress/create" {
                message["params"]["token"] = marked(server, &message["params"]["token"]);
            }
            message["id"] = marked(server, &message["id"]);
            Ok(message)
        }
        (Some("textDocument/publishDiagnostics"), false) => Err(message),
        (Some("$/progress"), false) => {
            message["params"]["token"] = marked(server, &message["params"]["token"]);
            Ok(message)
        }
        (Some("window/logMessage" | "window/showMessage"), false) => {
            let said = message["params"]["message"].as_str().unwrap_or_default();
            message["params"]["message"] = json!(format!("{name}: {said}"));
            Ok(message)
        }
        (Some(_), false) => Ok(message),
        // An answer: to the request loop's own ask, else to the editor's
        // request, which passed through as it was.
        (None, _) if message["id"].as_str().is_some_and(|id| id.starts_with(ASK)) => Err(message),
        (None, _) => Ok(message),
    }
}

/// Carries what server `server` (`name`) says until its relay ends, then
/// tells the request loop it is gone.
pub(crate) fn forward(server: u32, name: String, said: Receiver<Json>, out: Outbox, inject: Inbox) {
    std::thread::spawn(move || {
        for message in said {
            match route(server, &name, message) {
                Ok(message) => out.send(message),
                Err(message) => {
                    let posted = json!({ "jsonrpc": "2.0", "method": SAID, "params": { "server": server, "message": message } });
                    if inject.send(Ok(Some(posted))).is_err() { return }
                }
            }
        }
        let _ = inject.send(Ok(Some(json!({ "jsonrpc": "2.0", "method": GONE, "params": { "server": server } }))));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_servers_ids_and_tokens_come_back_to_it() {
        let create = json!({ "jsonrpc": "2.0", "id": "ts3", "method": "window/workDoneProgress/create", "params": { "token": "tsgo-loading-1" } });
        let sent = route(2, "ts", create).expect("goes out");
        assert_eq!(unmarked(&sent["id"]), Some((2, json!("ts3"))));
        assert_eq!(unmarked(&sent["params"]["token"]), Some((2, json!("tsgo-loading-1"))));
        let numbered = route(7, "ts", json!({ "id": 12, "method": "workspace/applyEdit", "params": {} })).expect("goes out");
        assert_eq!(unmarked(&numbered["id"]), Some((7, json!(12))), "a number stays a number");
        assert_ne!(route(1, "a", json!({ "id": 1, "method": "x" })).expect("out")["id"], route(2, "b", json!({ "id": 1, "method": "x" })).expect("out")["id"], "two servers' ids never clash");
    }

    #[test]
    fn the_request_loop_sees_only_what_it_owns() {
        assert!(route(1, "ts", json!({ "id": "r", "method": "client/registerCapability", "params": {} })).is_err());
        assert!(route(1, "ts", json!({ "method": "textDocument/publishDiagnostics", "params": {} })).is_err());
        assert!(route(1, "ts", json!({ "id": format!("{ASK}4"), "result": null })).is_err(), "an answer to its own ask");
        assert_eq!(route(1, "ts", json!({ "id": 9, "result": [] })), Ok(json!({ "id": 9, "result": [] })), "an answer to the editor's request passes");
        let log = route(1, "typescript", json!({ "method": "window/logMessage", "params": { "type": 3, "message": "ready" } })).expect("out");
        assert_eq!(log["params"]["message"], "typescript: ready");
    }
}
