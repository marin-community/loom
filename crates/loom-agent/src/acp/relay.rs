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
//! One class of frame cannot ride the transport: a spool-replayed response to
//! a request the *previous* loom process sent. The crate drops responses it
//! has no registered awaiter for, which would lose turn settlement across a
//! restart — so responses whose ids the owner registered at attach time are
//! diverted out of the transport and delivered with their seq intact.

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
/// because its id belongs to a request a previous process sent: the crate
/// drops responses it has no awaiter for, so such a line is rewritten as this
/// (never-real) notification and rides the ordinary pipeline — same order,
/// same per-frame done gate — and the dispatch handler unwraps it.
pub(crate) const DIVERTED_RESPONSE: &str = "_loom/diverted_response";

/// The canonical key for a JSON-RPC id, used both for loom's pending-request
/// maps and for the ids the bridge diverts.
pub(crate) fn relay_id_key(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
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
    /// Response ids sent by a previous process whose spool-replayed responses
    /// must still reach the session task. Register before the connection
    /// starts consuming frames.
    pub(crate) replay_responses: Arc<Mutex<HashSet<String>>>,
    /// Fires once the incoming stream ends (eviction, EOF, or agent exit)
    /// and the last dispatched frame has been processed: the dispatch handler
    /// holds the frames channel open for as long as the connection lives, so
    /// channel closure alone would never signal the task that no further
    /// frame can arrive.
    pub(crate) ended: tokio_mpsc::Receiver<()>,
}

impl RelayBridge {
    /// Ack frames up to and including `seq` as durably processed.
    pub(crate) fn ack(&self, seq: u64) -> Result<()> {
        self.ack_tx
            .send(seq)
            .map_err(|_| anyhow!("the ACP relay bridge is closed"))
    }

    /// Register a response id whose spool replay must reach the task even
    /// though this connection never sent the request.
    pub(crate) fn expect_replay_response(&self, id: &Value) {
        self.replay_responses
            .lock()
            .unwrap()
            .insert(relay_id_key(id));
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
    let replay_responses = Arc::new(Mutex::new(HashSet::new()));
    let (incoming_tx, incoming_rx) = futures_mpsc::channel::<io::Result<String>>(32);
    let (write_tx, write_rx) = tokio_mpsc::unbounded_channel::<String>();
    let (ack_tx, ack_rx) = tokio_mpsc::unbounded_channel::<u64>();

    let (ended_tx, ended) = tokio_mpsc::channel(1);
    let bridge = RelayBridge {
        ack_tx: ack_tx.clone(),
        seqs: seqs.clone(),
        exit_status: exit_status.clone(),
        replay_responses: replay_responses.clone(),
        ended,
    };
    let transport = Lines::new(
        Outgoing { tx: write_tx },
        Incoming {
            rx: incoming_rx,
            expected: replay_responses,
            ended_tx: Some(ended_tx),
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
                write = self.write_rx.recv() => if let Some(mut line) = write {
                    line.push('\n');
                    if self.relay.write(line.as_bytes()).await.is_err() {
                        break;
                    }
                },
                ack = self.ack_rx.recv() => if let Some(seq) = ack {
                    if self.relay.ack(seq).await.is_err() {
                        break;
                    }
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

/// The transport's outgoing half: lines loom authored.
pub(crate) struct Outgoing {
    tx: tokio_mpsc::UnboundedSender<String>,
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
    expected: Arc<Mutex<HashSet<String>>>,
    /// Fired at EOF, after which no further frame can arrive.
    ended_tx: Option<tokio_mpsc::Sender<()>>,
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
                if let Some(diverted) = this.divert_if_expected(&line) {
                    return std::task::Poll::Ready(Some(Ok(diverted)));
                }
                std::task::Poll::Ready(Some(Ok(line)))
            }
            std::task::Poll::Ready(Some(Err(error))) => std::task::Poll::Ready(Some(Err(error))),
            std::task::Poll::Ready(None) => {
                // EOF. The crate's actor processes one message fully
                // before polling again, so every frame has been handed to
                // the dispatch handler and its journal handling is
                // complete: tell the task no further frame can arrive.
                if let Some(ended_tx) = this.ended_tx.take() {
                    let _ = ended_tx.try_send(());
                }
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

impl Incoming {
    /// A response whose id a previous process sent is rewritten as a
    /// [`DIVERTED_RESPONSE`] notification: the crate drops responses it has
    /// no awaiter for, which would lose turn settlement across a restart.
    /// The rewrite keeps the frame on the ordinary pipeline — one line, one
    /// dispatched message, one seq popped by the handler — so ordering and
    /// the done gate are exactly those of a live frame.
    fn divert_if_expected(&self, line: &str) -> Option<String> {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return None;
        };
        let id = value.get("id")?;
        if value.get("method").is_some() {
            return None;
        }
        if !self.expected.lock().unwrap().contains(&relay_id_key(id)) {
            return None;
        }
        let wrapped = serde_json::json!({
            "jsonrpc": "2.0",
            "method": DIVERTED_RESPONSE,
            "params": value,
        });
        Some(wrapped.to_string())
    }
}
