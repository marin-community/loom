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

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use futures::channel::mpsc as futures_mpsc;
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc as tokio_mpsc;

use agent_client_protocol::Lines;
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

/// Owner-side handle onto one bridged relay.
pub(crate) struct RelayBridge {
    /// Send a line to the adapter (newline appended here).
    write_tx: tokio_mpsc::UnboundedSender<String>,
    /// Advance the relay's retention watermark; everything up to and
    /// including this seq is durably processed.
    ack_tx: tokio_mpsc::UnboundedSender<u64>,
    /// Sequence numbers for emitted frames, drained by the dispatch handler.
    pub(crate) seqs: Arc<SeqQueue>,
    /// The adapter child's exit status, once observed.
    pub(crate) exit_status: Arc<Mutex<Option<Option<i32>>>>,
}

impl RelayBridge {
    /// Write one line to the adapter without awaiting a reply.
    pub(crate) fn write(&self, line: &str) -> Result<()> {
        self.write_tx
            .send(line.to_string())
            .map_err(|_| anyhow!("the ACP relay bridge is closed"))
    }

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
    let (incoming_tx, incoming_rx) = futures_mpsc::channel::<io::Result<String>>(32);
    let (write_tx, write_rx) = tokio_mpsc::unbounded_channel::<String>();
    let (ack_tx, ack_rx) = tokio_mpsc::unbounded_channel::<u64>();

    let bridge = RelayBridge {
        write_tx: write_tx.clone(),
        ack_tx: ack_tx.clone(),
        seqs: seqs.clone(),
        exit_status: exit_status.clone(),
    };
    let transport = Lines::new(Outgoing { tx: write_tx }, Incoming { rx: incoming_rx });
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
                write = self.write_rx.recv() => match write {
                    Some(mut line) => {
                        line.push('\n');
                        if self.relay.write(line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    None => {}
                },
                ack = self.ack_rx.recv() => match ack {
                    Some(seq) => {
                        if self.relay.ack(seq).await.is_err() {
                            break;
                        }
                    }
                    None => {}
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
        self.tx
            .send(item)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the ACP relay bridge is closed"))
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

/// The transport's incoming half: relay frames, one line each.
pub(crate) struct Incoming {
    rx: futures_mpsc::Receiver<io::Result<String>>,
}

impl futures::Stream for Incoming {
    type Item = io::Result<String>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        this.rx.poll_next_unpin(cx)
    }
}
