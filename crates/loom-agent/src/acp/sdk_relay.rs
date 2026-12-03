use std::collections::HashMap;
use std::time::Duration;

use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{
    Agent, Channel, Client, RawJsonRpcId, RawJsonRpcMessage, TransportFrame, UntypedMessage,
};
use anyhow::{anyhow, bail, Context, Result};
use futures::channel::mpsc;
use futures::StreamExt;
use serde_json::{json, Value};
use tapestry::RelayEvent;
use tokio::sync::oneshot;

use super::wire::Incoming;

const OUTGOING_TIMEOUT: Duration = Duration::from_secs(20);

/// The SDK owns new request IDs and response routing. Loom translates those
/// IDs at the relay edge so its durable prompt and input records keep their
/// existing numeric IDs across process restarts.
pub struct DurableRequests {
    client: ConnectionTo<Agent>,
    outgoing: mpsc::UnboundedReceiver<TransportFrame>,
    incoming: mpsc::UnboundedSender<TransportFrame>,
    pending: HashMap<u64, RawJsonRpcId>,
    connection: tokio::task::JoinHandle<()>,
}

impl DurableRequests {
    pub async fn new() -> Result<Self> {
        let (sdk, relay) = Channel::duplex();
        let (outgoing, incoming) = relay.into_parts();
        let (ready_tx, ready_rx) = oneshot::channel();
        let connection = tokio::spawn(async move {
            let result = Client
                .v1()
                .connect_with(sdk, move |client: ConnectionTo<Agent>| async move {
                    let _ = ready_tx.send(client.clone());
                    std::future::pending::<()>().await;
                    Ok(())
                })
                .await;
            if let Err(error) = result {
                tracing::warn!(%error, "durable ACP SDK connection ended");
            }
        });
        let client = match tokio::time::timeout(OUTGOING_TIMEOUT, ready_rx).await {
            Ok(Ok(client)) => client,
            Ok(Err(error)) => {
                connection.abort();
                return Err(error.into());
            }
            Err(error) => {
                connection.abort();
                return Err(error.into());
            }
        };
        Ok(Self {
            client,
            outgoing,
            incoming,
            pending: HashMap::new(),
            connection,
        })
    }

    pub async fn send(
        &mut self,
        stream: &mut tapestry::RelayStream,
        id: u64,
        method: &str,
        params: Value,
    ) -> Result<()> {
        let request = UntypedMessage::new(method, params)?;
        let prepared = self.client.prepare_request(request);
        let sdk_id = prepared.raw_id().clone();
        self.pending.insert(id, sdk_id.clone());
        if let Err(error) = prepared.detach() {
            self.pending.remove(&id);
            return Err(error.into());
        }
        let result = async {
            let frame = tokio::time::timeout(OUTGOING_TIMEOUT, self.outgoing.next())
                .await
                .context("timed out serializing ACP request")?
                .ok_or_else(|| anyhow!("ACP SDK connection closed"))?;
            let TransportFrame::Single(message @ RawJsonRpcMessage::Request(_)) = frame else {
                bail!("ACP SDK emitted a non-request frame");
            };
            let mut value = serde_json::to_value(message)?;
            if value["id"] != serde_json::to_value(sdk_id)? {
                bail!("ACP SDK request order changed");
            }
            value["id"] = json!(id);
            let mut line = serde_json::to_vec(&value)?;
            line.push(b'\n');
            stream.write(&line).await.context("writing ACP request")
        }
        .await;
        if result.is_err() {
            self.pending.remove(&id);
        }
        result
    }

    pub fn forward_response(&mut self, response: &Incoming) -> Result<()> {
        let Some(id) = response.id.as_ref().and_then(Value::as_u64) else {
            return Ok(());
        };
        let Some(sdk_id) = self.pending.remove(&id) else {
            return Ok(());
        };
        let mut message = json!({ "jsonrpc": "2.0", "id": sdk_id });
        if let Some(result) = &response.result {
            message["result"] = result.clone();
        } else if let Some(error) = &response.error {
            message["error"] = error.clone();
        } else {
            bail!("ACP response has neither result nor error");
        }
        let message: RawJsonRpcMessage = serde_json::from_value(message)?;
        self.incoming
            .unbounded_send(TransportFrame::Single(message))
            .map_err(|_| anyhow!("ACP SDK connection closed"))
    }
}

impl Drop for DurableRequests {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

/// Drive an SDK channel over a transient Tapestry relay. Every incoming frame
/// is acknowledged after the SDK accepts it because transient calls have no
/// journal to recover.
pub async fn drive_transient(mut stream: tapestry::RelayStream, channel: Channel) -> Result<()> {
    let (mut outgoing, incoming) = channel.into_parts();
    loop {
        tokio::select! {
            frame = outgoing.next() => {
                let Some(frame) = frame else { return Ok(()); };
                let mut bytes = match frame {
                    TransportFrame::Single(message) => serde_json::to_vec(&message)?,
                    TransportFrame::Malformed { raw, .. } => raw.into_bytes(),
                    _ => bail!("unsupported ACP transport frame"),
                };
                bytes.push(b'\n');
                stream.write(&bytes).await.context("writing ACP relay frame")?;
            }
            event = stream.recv() => match event {
                Some(RelayEvent::Frame { seq, payload }) => {
                    let message: RawJsonRpcMessage = serde_json::from_slice(&payload)
                        .context("invalid ACP relay frame")?;
                    incoming.unbounded_send(TransportFrame::Single(message))
                        .map_err(|_| anyhow!("ACP SDK connection closed"))?;
                    stream.ack(seq).await.context("acknowledging ACP relay frame")?;
                }
                Some(RelayEvent::Exit { status }) => bail!("ACP adapter exited with status {status:?}"),
                None => bail!("ACP relay closed"),
            }
        }
    }
}
