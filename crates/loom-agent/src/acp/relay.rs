//! The tapestry relay mapped onto the `agent-client-protocol` transport seam.
//!
//! An ACP session's adapter is a subprocess under a detached tapestry *relay*
//! supervisor, which spools agent→client frames with sequence numbers and
//! replays them after a loom restart. Loom acks a frame only once the journal
//! writes it fed have committed, so the durable spool cursor never passes
//! un-journaled state.
//!
//! The crate's [`Lines`] transport carries plain newline-delimited messages,
//! so a small bridge shuttles between the relay socket and the connection:
//! relay frames become incoming lines (their seq recorded in a queue the
//! dispatch handler drains, keeping every frame's sequence observable),
//! outgoing lines are written to the relay, and the connection owner asks for
//! acks through a channel so the block-boundary watermark stays in loom's
//! hands. The child's exit is surfaced both as incoming EOF (which ends the
//! connection) and as a status the owner can read after the fact.
//!
//! The crate drops lines it would never dispatch — anything that is not a
//! valid JSON-RPC message (unparseable JSON, a batch, a bare scalar, or a
//! malformed envelope such as a response missing the required `"jsonrpc"`
//! member), and a response whose id has no registered awaiter (a
//! spool-replayed answer to a request the *previous* loom process sent) —
//! and either drop would strand the frame's seq and desync every later
//! pairing. The bridge rewrites all of them as synthetic notifications that
//! ride the ordinary pipeline, and appends one final end-of-stream sentinel
//! at EOF: the task can only exit *because of* a frame ordered last, which
//! is the drain-before-exit guarantee.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use futures::channel::mpsc as futures_mpsc;
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc as tokio_mpsc;

use agent_client_protocol::Lines;
use serde_json::Value;
use tapestry::{RelayEvent, RelayStream};

/// The queue of sequence numbers for frames the bridge has emitted but the
/// dispatch handler has not consumed. The handler pops one per message, so the
/// frame's seq travels with its journal handling.
#[derive(Default)]
pub(crate) struct SeqQueue {
    seqs: Mutex<VecDeque<u64>>,
}

impl SeqQueue {
    fn push(&self, seq: u64) {
        self.seqs.lock().unwrap().push_back(seq);
    }

    /// The seq of the frame the dispatch handler is about to process.
    pub(crate) fn pop(&self) -> Option<u64> {
        self.seqs.lock().unwrap().pop_front()
    }
}

/// The method name carrying a response line diverted from the transport
/// because its id does not belong to a request this connection sent: the
/// crate drops such responses with no registered awaiter ("no subscriber
/// found"), which would strand the frame's seq and desync every later
/// pairing, so the line is rewritten as this (never-real) notification and
/// rides the ordinary pipeline — same order, same per-frame done gate — and
/// the dispatch handler unwraps it.
pub(crate) const DIVERTED_RESPONSE: &str = "_loom/diverted_response";

/// The method name carrying the end-of-stream sentinel: the last line the
/// incoming stream yields before EOF. It rides the same ordered pipeline as
/// every real frame, so the task can only observe it after every preceding
/// frame's journal handling has completed — the drain-before-exit guarantee.
/// A side signal fired at EOF would race: the crate's transport pump drains
/// its line stream into an unbounded channel well ahead of the dispatch
/// loop, so pump-EOF says nothing about what the task has processed.
pub(crate) const RELAY_ENDED: &str = "_loom/relay_ended";

/// The method name carrying a line the relay emitted that is not a valid
/// JSON-RPC message — unparseable JSON, a batch, a bare scalar, or a
/// malformed envelope. The crate would never dispatch it: a response-shaped
/// one is dropped outright, the rest are answered with an error to the
/// adapter, and either way the frame's seq would strand. Rewritten as this
/// notification it still pops one, and the handler ignores it.
pub(crate) const UNPARSED: &str = "_loom/unparsed";

/// The canonical key for a JSON-RPC id, used both for loom's pending-request
/// maps and for the ids the bridge diverts.
pub(crate) fn relay_id_key(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Wrap a payload as the synthetic notification `method`.
fn wrapped_notification(method: &str, params: Value) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
    .to_string()
}

/// Owner-side handle onto one bridged relay.
pub(crate) struct RelayBridge {
    /// Advance the relay's retention watermark; everything up to and
    /// including this seq is durably processed.
    ack_tx: tokio_mpsc::UnboundedSender<u64>,
    /// Sequence numbers for emitted frames, drained by the dispatch handler.
    pub(crate) seqs: Arc<SeqQueue>,
    /// The adapter child's exit status, once observed.
    pub(crate) exit_status: Arc<Mutex<Option<Option<i32>>>>,
}

impl RelayBridge {
    /// Ack frames up to and including `seq` as durably processed.
    pub(crate) fn ack(&self, seq: u64) -> Result<()> {
        self.ack_tx
            .send(seq)
            .map_err(|_| anyhow!("the ACP relay bridge is closed"))
    }
}

/// Bridge one live relay subscription onto the crate's line transport.
///
/// The returned driver future must be spawned (it owns the relay socket); when
/// the [`RelayBridge`] and the transport are dropped, its channels close and it
/// winds down, dropping the relay subscription.
pub(crate) fn bridge(relay: RelayStream) -> (RelayBridge, Lines<Outgoing, Incoming>, BridgeDriver) {
    let seqs = Arc::new(SeqQueue::default());
    let exit_status = Arc::new(Mutex::new(None));
    let live_requests = Arc::new(Mutex::new(HashSet::new()));
    let (incoming_tx, incoming_rx) = futures_mpsc::channel::<io::Result<String>>(32);
    let (write_tx, write_rx) = tokio_mpsc::unbounded_channel::<String>();
    let (ack_tx, ack_rx) = tokio_mpsc::unbounded_channel::<u64>();

    let bridge = RelayBridge {
        ack_tx: ack_tx.clone(),
        seqs: seqs.clone(),
        exit_status: exit_status.clone(),
    };
    let transport = Lines::new(
        Outgoing {
            tx: write_tx,
            live: live_requests.clone(),
        },
        Incoming {
            rx: incoming_rx,
            live: live_requests,
            sentinel_sent: false,
        },
    );
    let driver = BridgeDriver {
        relay,
        incoming_tx,
        write_rx,
        ack_rx,
        seqs,
        exit_status,
    };
    (bridge, transport, driver)
}

/// The socket-shuttling half: run until every channel end closes or the relay
/// ends, then let the transport see EOF.
pub(crate) struct BridgeDriver {
    relay: RelayStream,
    incoming_tx: futures_mpsc::Sender<io::Result<String>>,
    write_rx: tokio_mpsc::UnboundedReceiver<String>,
    ack_rx: tokio_mpsc::UnboundedReceiver<u64>,
    seqs: Arc<SeqQueue>,
    exit_status: Arc<Mutex<Option<Option<i32>>>>,
}

impl BridgeDriver {
    pub(crate) async fn run(mut self) {
        loop {
            tokio::select! {
                // A closed channel is immediately ready forever, so the `None`
                // arms must exit rather than spin: the transport is gone, so
                // nothing more can be written or read, and the task that owned
                // the bridge has ended — holding the loop open would pin the
                // relay subscription (and a CPU core) for as long as the relay
                // lives, which on JournalFailure is exactly as long as the
                // backlog is meant to.
                write = self.write_rx.recv() => match write {
                    Some(mut line) => {
                        line.push('\n');
                        if self.relay.write(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                ack = self.ack_rx.recv() => match ack {
                    Some(seq) => {
                        if self.relay.ack(seq).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                event = self.relay.recv() => match event {
                    Some(RelayEvent::Frame { seq, payload }) => {
                        self.seqs.push(seq);
                        let line = String::from_utf8_lossy(&payload).into_owned();
                        if self.incoming_tx.send(Ok(line)).await.is_err() {
                            // Transport dropped: nobody will read the frame.
                            // The seq entry stays queued, but the connection
                            // is closing anyway.
                            break;
                        }
                    }
                    Some(RelayEvent::Exit { status }) => {
                        *self.exit_status.lock().unwrap() = Some(status);
                        break;
                    }
                    None => break,
                },
            }
        }
        // Dropping `incoming_tx` gives the transport clean EOF, which ends
        // the connection; pending awaiters fail with transport-closed.
    }
}

/// The transport's outgoing half: lines loom authored. Every request line
/// noted here marks its id live, so the incoming half can tell a response
/// that belongs to this connection (route it) from one that belongs to a
/// previous process (divert it) — no caller-side bookkeeping.
pub(crate) struct Outgoing {
    tx: tokio_mpsc::UnboundedSender<String>,
    live: Arc<Mutex<HashSet<String>>>,
}

impl futures::Sink<String> for Outgoing {
    type Error = io::Error;

    fn poll_ready(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn start_send(self: std::pin::Pin<&mut Self>, item: String) -> Result<(), Self::Error> {
        if let Some(id) = outgoing_request_id(&item) {
            self.live.lock().unwrap().insert(id);
        }
        self.tx.send(item).map_err(|_| {
            io::Error::new(io::ErrorKind::BrokenPipe, "the ACP relay bridge is closed")
        })
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// The transport's incoming half: relay frames, one line each, minus the
/// pre-crash responses diverted to the session task.
pub(crate) struct Incoming {
    rx: futures_mpsc::Receiver<io::Result<String>>,
    /// Request ids this connection published; see [`RelayBridge::live_requests`].
    live: Arc<Mutex<HashSet<String>>>,
    /// Whether the end-of-stream sentinel has been emitted.
    sentinel_sent: bool,
}

impl futures::Stream for Incoming {
    type Item = io::Result<String>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.rx.poll_next_unpin(cx) {
            std::task::Poll::Ready(Some(Ok(line))) => {
                if let Some(diverted) = this.rewrite_if_unroutable(&line) {
                    return std::task::Poll::Ready(Some(Ok(diverted)));
                }
                std::task::Poll::Ready(Some(Ok(line)))
            }
            std::task::Poll::Ready(Some(Err(error))) => std::task::Poll::Ready(Some(Err(error))),
            std::task::Poll::Ready(None) => {
                // The relay stream ended. Emit the end-of-stream sentinel as
                // the last line before EOF: it rides the same ordered
                // pipeline as every real frame, so the task observes it only
                // after every preceding frame's journal handling has
                // completed — the drain-before-exit guarantee. (The crate's
                // transport pump drains this stream into an unbounded
                // channel well ahead of the dispatch loop, so this poll
                // reaching EOF says nothing about what the task has seen;
                // the sentinel, not this moment, is the task's exit signal.)
                if this.sentinel_sent {
                    std::task::Poll::Ready(None)
                } else {
                    this.sentinel_sent = true;
                    std::task::Poll::Ready(Some(Ok(wrapped_notification(
                        RELAY_ENDED,
                        serde_json::json!({}),
                    ))))
                }
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl Incoming {
    /// Rewrite a line the crate would never dispatch, stranding the seq the
    /// driver pushed for it and desyncing every later pairing:
    ///
    /// - not a valid JSON-RPC message — unparseable JSON, a batch, a bare
    ///   scalar, or a malformed envelope: a response missing the required
    ///   `"jsonrpc"` member, one carrying both `result` and `error`, a
    ///   request with a non-scalar id. The crate accepts for dispatch
    ///   exactly the lines that deserialize as a JSON-RPC message, so its
    ///   own deserializer is the test — anything it rejects is retained
    ///   here as an [`UNPARSED`] notification the handler ignores, keeping
    ///   one line → one dispatched message → one popped seq;
    /// - a response whose id is not one this connection published — a
    ///   spool-replayed answer to a request a previous process sent, which
    ///   the crate would drop with no registered awaiter. Rewritten as a
    ///   [`DIVERTED_RESPONSE`] notification the handler unwraps, the turn
    ///   settlement it carries survives the restart.
    ///
    /// Responses to live requests pass through untouched and route to their
    /// awaiters normally; requests and notifications always pass through.
    fn rewrite_if_unroutable(&self, line: &str) -> Option<String> {
        let Ok(message) = serde_json::from_str::<agent_client_protocol::RawJsonRpcMessage>(line)
        else {
            return Some(wrapped_notification(UNPARSED, serde_json::json!({})));
        };
        let Some(id) = message.response_id() else {
            // A request or notification; the crate dispatches it.
            return None;
        };
        let key = relay_id_key(&serde_json::to_value(id).expect("a response id is a JSON scalar"));
        let mut live = self.live.lock().unwrap();
        if live.remove(&key) {
            // A response to a request this connection sent; the id is spent.
            return None;
        }
        drop(live);
        let value =
            serde_json::from_str::<Value>(line).expect("the line deserialized as a message");
        Some(wrapped_notification(DIVERTED_RESPONSE, value))
    }
}

/// The canonical key of a request line's id, if `line` is a request at all.
fn outgoing_request_id(line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(line).ok()?;
    if value.get("method").is_none() || value.get("id").is_none() {
        return None;
    }
    Some(relay_id_key(value.get("id")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// An incoming half whose live set holds `ids`, for driving
    /// [`Incoming::rewrite_if_unroutable`] directly.
    fn incoming_with_live(ids: &[&str]) -> Incoming {
        let (_tx, rx) = futures_mpsc::channel(1);
        let live = Arc::new(Mutex::new(
            ids.iter()
                .map(|id| id.to_string())
                .collect::<HashSet<String>>(),
        ));
        Incoming {
            rx,
            live,
            sentinel_sent: false,
        }
    }

    /// The method of the synthetic notification `rewritten` wraps.
    fn rewritten_method(rewritten: &str) -> String {
        serde_json::from_str::<Value>(rewritten)
            .expect("a rewritten line is valid JSON")
            .get("method")
            .expect("a rewritten line is a notification")
            .as_str()
            .expect("the method is a string")
            .to_string()
    }

    /// The crate accepts for dispatch exactly the lines that deserialize as
    /// a JSON-RPC message, so a response carrying a *live* id but a
    /// malformed envelope — one missing the required `"jsonrpc"` member, or
    /// carrying both `result` and `error` — is still dropped before
    /// dispatch. Passing it through would strand the frame's seq and desync
    /// every later pairing, so it must be rewritten as [`UNPARSED`], not
    /// routed to an awaiter that never answers.
    #[test]
    fn a_malformed_response_to_a_live_id_is_rewritten_not_passed_through() {
        let incoming = incoming_with_live(&["req-1"]);
        for line in [
            r#"{"id":"req-1","result":{"stopReason":"end_turn"}}"#,
            r#"{"jsonrpc":"2.0","id":"req-1","result":{},"error":{"code":-1}}"#,
        ] {
            let rewritten = incoming.rewrite_if_unroutable(line).expect(line);
            assert_eq!(rewritten_method(&rewritten), UNPARSED, "{line}");
        }
    }

    /// A well-formed response to a live id is the one class that must keep
    /// passing through untouched — it routes to its awaiter — and the id is
    /// spent with it: a replay of the same line belongs to no request this
    /// connection still has open, so it diverts like any other orphan.
    #[test]
    fn a_valid_response_to_a_live_id_passes_through_and_spends_the_id() {
        let incoming = incoming_with_live(&["req-1"]);
        let line = r#"{"jsonrpc":"2.0","id":"req-1","result":{"sessionId":"s"}}"#;
        assert_eq!(incoming.rewrite_if_unroutable(line), None);
        let replayed = incoming
            .rewrite_if_unroutable(line)
            .expect("the spent id reads as an orphan on replay");
        assert_eq!(rewritten_method(&replayed), DIVERTED_RESPONSE);
    }

    /// A well-formed response whose id this connection never published — a
    /// spool-replayed answer from a previous loom process — carries turn
    /// settlement, so it diverts to the handler instead of dropping. The
    /// same line with a malformed envelope carries no settlement loom can
    /// unwrap, so it is [`UNPARSED`] instead.
    #[test]
    fn an_orphan_response_diverts_only_when_the_envelope_is_valid() {
        let incoming = incoming_with_live(&[]);
        let valid = r#"{"jsonrpc":"2.0","id":"req-old","result":{"stopReason":"end_turn"}}"#;
        let diverted = incoming
            .rewrite_if_unroutable(valid)
            .expect("an orphan response diverts");
        assert_eq!(rewritten_method(&diverted), DIVERTED_RESPONSE);

        let malformed = r#"{"id":"req-old","result":{"stopReason":"end_turn"}}"#;
        let unparsed = incoming
            .rewrite_if_unroutable(malformed)
            .expect("a malformed envelope never routes to an awaiter");
        assert_eq!(rewritten_method(&unparsed), UNPARSED);
    }

    /// A malformed request or notification would strand its seq exactly
    /// like a malformed response — the crate answers the adapter with an
    /// error and never dispatches — so it is rewritten too, alongside the
    /// line classes the bridge has always covered: unparseable JSON, a
    /// batch, and a bare scalar.
    #[test]
    fn a_malformed_request_line_is_rewritten_not_passed_through() {
        let incoming = incoming_with_live(&[]);
        for line in [
            r#"{"method":"session/prompt","id":1}"#,
            "not json at all",
            r#"[{"jsonrpc":"2.0"}]"#,
            r#"42"#,
        ] {
            let rewritten = incoming.rewrite_if_unroutable(line).expect(line);
            assert_eq!(rewritten_method(&rewritten), UNPARSED, "{line}");
        }
    }

    /// The transient flows spawn a real relay supervisor, so isolate its
    /// sockets in a throwaway home — same dance as the integration suites.
    /// A lib test runs from `target/debug/deps`, so the sibling-`tapestry`
    /// resolution the production launcher uses cannot find the supervisor;
    /// point at it explicitly, and keep the local runner: a suite launched
    /// inside a container session inherits a container placement that
    /// refuses a temp-directory cwd.
    fn isolated_home() -> tempfile::TempDir {
        let home = tempfile::tempdir().expect("isolated weaver home");
        let profile = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(profile);
        assert!(
            target.join("tapestry").exists(),
            "workspace binary tapestry not built; run `cargo build --workspace`"
        );
        std::env::set_var("WEAVER_HOME", home.path());
        std::env::set_var("WEAVER_TAPESTRY_BIN", target.join("tapestry"));
        std::env::set_var("LOOM_RUNNER", "local");
        home
    }

    /// Dropping the bridge and the transport must wind the driver down even
    /// while the relay is still alive: its channels close, and a closed
    /// channel is immediately ready forever — the `None` arms must exit
    /// instead of spinning. This is the JournalFailure window, where the
    /// task detaches precisely so the relay's backlog survives for replay.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_driver_exits_when_the_bridge_and_transport_drop_with_the_relay_alive() {
        let _home = isolated_home();
        let cwd = tempfile::tempdir().expect("relay cwd");
        let name = "relay-driver-lifetime-test";
        crate::backend::new_relay_session(name, "sleep 60", &[], false, cwd.path(), 1)
            .await
            .expect("relay session spawns");
        let stream = crate::backend::subscribe_relay(name, 0)
            .await
            .expect("relay subscription opens");
        let (bridge, transport, driver) = bridge(stream);
        drop(bridge);
        drop(transport);
        tokio::time::timeout(Duration::from_secs(10), driver.run())
            .await
            .expect("the driver exits once nobody can write or ack");
        let _ = crate::backend::kill_session_and_wait(name).await;
    }
}
