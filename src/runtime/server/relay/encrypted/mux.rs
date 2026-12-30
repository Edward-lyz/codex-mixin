//! Relay v2. One WebSocket owner serializes frames. Each client has an
//! isolated TLS session, input pipe and output queue.
use super::{MAX_STREAMS, ShareRoute, forward};
use crate::provider::tunnel::{
    self,
    queue::{Budget, Queue, Writer},
};
use anyhow::{Context, ensure};
use axum::Router;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures_util::{FutureExt, SinkExt, StreamExt, TryStreamExt};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, DuplexStream},
    sync::watch::Receiver,
    task::{AbortHandle, JoinSet},
    time::Instant,
};
use tokio_tungstenite_proxy::tungstenite::Message;

// Worker v2 opcodes and packed big-endian record layout.
const DATA: u8 = 0x00;
const OPEN: u8 = 0x01;
const CLOSE: u8 = 0x02;
const READY: u8 = 0x03;
const BATCH: u8 = 0x10;
const RECORD: usize = size_of::<u16>() + size_of::<u32>();
const MAX_RECORDS: usize = 64;
// Match the relay's active client allowance. Two inbound frames tolerate
// adjacent bursts without blocking unrelated slots on a paused reader.
const SLOTS: usize = 16;
const INBOUND: usize = 2 * tunnel::FRAME;
// Cloudflare answers protocol pings without waking a hibernating object.
const HEARTBEAT: Duration = Duration::from_secs(60);

struct Slot {
    input: DuplexStream,
    output: Arc<Queue>,
    task: AbortHandle,
}

#[derive(Default)]
struct Mux {
    slots: HashMap<u16, Slot>,
    order: VecDeque<u16>,
    closing: BTreeSet<u16>,
    jobs: JoinSet<anyhow::Result<()>>,
    budget: Arc<Budget>,
}

#[derive(Clone)]
struct Publisher {
    routes: Receiver<Router>,
    route: ShareRoute,
    acceptor: tokio_rustls::TlsAcceptor,
}

impl Publisher {
    async fn serve(self, input: DuplexStream, output: Arc<Queue>) -> anyhow::Result<()> {
        let pipe = tokio::io::join(input, Writer::new(output));
        let tls = tokio::time::timeout(tunnel::HANDSHAKE, self.acceptor.accept(pipe)).await??;
        tunnel::verify_session(tls.get_ref().1)?;
        let history = tunnel::codec::History::default();
        let service = hyper::service::service_fn(move |request| {
            forward(
                self.routes.clone(),
                self.route.clone(),
                history.clone(),
                request,
            )
        });
        hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .max_concurrent_streams(MAX_STREAMS)
            .initial_stream_window_size(tunnel::STREAM_WINDOW)
            .initial_connection_window_size(tunnel::CONNECTION_WINDOW)
            .max_frame_size(tunnel::BULK as u32)
            .serve_connection(TokioIo::new(tls), service)
            .await?;
        Ok(())
    }
}

impl Mux {
    fn remove(&mut self, id: u16, notify: bool) {
        if let Some(slot) = self.slots.remove(&id) {
            slot.task.abort();
            self.order.retain(|n| *n != id);
        }
        if notify {
            self.closing.insert(id);
        } else {
            // A peer CLOSE retires any queued local CLOSE before slot reuse.
            self.closing.remove(&id);
        }
    }

    fn incoming(&mut self, publisher: &Publisher, mut bytes: Bytes) -> anyhow::Result<()> {
        ensure!(bytes.len() >= 3, "short relay frame");
        let op = bytes.get_u8();
        let id = bytes.get_u16();
        ensure!(id != 0, "reserved relay slot");
        match op {
            OPEN if bytes.is_empty() => {
                ensure!(!self.slots.contains_key(&id), "duplicate relay slot");
                if self.slots.len() >= SLOTS {
                    self.closing.insert(id);
                    return Ok(());
                }
                let (input, read) = tokio::io::duplex(INBOUND);
                let output = Queue::new(self.budget.clone());
                let task = self
                    .jobs
                    .spawn(publisher.clone().serve(read, output.clone()));
                self.slots.insert(
                    id,
                    Slot {
                        input,
                        output,
                        task,
                    },
                );
                self.order.push_back(id);
            }
            CLOSE if bytes.is_empty() => self.remove(id, false),
            DATA if !bytes.is_empty() && bytes.len() <= tunnel::FRAME => {
                if let Some(slot) = self.slots.get_mut(&id)
                    // One bounded poll: a depleted Tokio task budget is
                    // not evidence that the slot's input buffer is full.
                    && !matches!(tokio::task::unconstrained(slot.input.write(&bytes)).now_or_never(), Some(Ok(n)) if n==bytes.len())
                {
                    self.remove(id, true);
                }
            }
            _ => anyhow::bail!("invalid relay frame"),
        }
        Ok(())
    }

    fn deadline(&self) -> Option<Instant> {
        if !self.closing.is_empty()
            || self.slots.values().map(|s| s.output.len()).sum::<usize>() >= tunnel::BULK
        {
            return Some(Instant::now());
        }
        self.slots
            .values()
            .filter_map(|s| s.output.deadline())
            .min()
    }

    fn pack(&mut self) -> Bytes {
        let mut out = BytesMut::new();
        out.put_u8(BATCH);
        let mut count = 0;
        while count < MAX_RECORDS
            && let Some(id) = self.closing.pop_first()
        {
            out.put_u16(id);
            out.put_u32(u32::MAX);
            count += 1;
        }
        // One pass per packet. Rotate even after a full packet so a hot
        // slot cannot continually consume the first quantum.
        for _ in 0..self.order.len() {
            if count == MAX_RECORDS || out.len() + RECORD >= tunnel::FRAME {
                break;
            }
            let Some(id) = self.order.pop_front() else {
                break;
            };
            self.order.push_back(id);
            let Some(slot) = self.slots.get(&id) else {
                continue;
            };
            let data = slot
                .output
                .take((tunnel::FRAME - out.len() - RECORD).min(tunnel::BULK));
            if data.is_empty() {
                continue;
            }
            out.put_u16(id);
            out.put_u32(data.len() as u32);
            out.extend_from_slice(&data);
            count += 1;
        }
        if count == 1 {
            // Reuse the batch allocation: replace the length field's tail
            // with the compact opcode and slot, leaving payload in place.
            let id = [out[1], out[2]];
            let opcode = if out.len() == 1 + RECORD { CLOSE } else { DATA };
            out.advance(size_of::<u32>());
            out[..3].copy_from_slice(&[opcode, id[0], id[1]]);
        }
        out.freeze()
    }
}

pub(super) async fn run(
    socket: tunnel::Socket,
    routes: Receiver<Router>,
    route: ShareRoute,
    acceptor: tokio_rustls::TlsAcceptor,
) -> anyhow::Result<()> {
    let publisher = Publisher {
        routes,
        route,
        acceptor,
    };
    let (mut sink, mut stream) = socket.split();
    let awaiting = AtomicBool::new(false);
    // A single queued packet bounds extra memory while a write is in flight.
    // Never await network writes on the task polling DATA and heartbeat Pongs.
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let write = async {
        let mut heartbeat = tokio::time::interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = heartbeat.tick() => {
                    ensure!(!awaiting.swap(true,Ordering::Relaxed), "relay heartbeat expired");
                    sink.send(Message::Ping(Bytes::new())).await?;
                }
                message = rx.recv() => sink.send(message.context("relay writer closed")?).await?,
            }
        }
    };
    let read = async {
        let mut mux = Mux::default();
        loop {
            let deadline = mux.deadline();
            tokio::select! {
                frame = stream.try_next() => match frame?.context("relay closed")? {
                    Message::Binary(bytes) => mux.incoming(&publisher,bytes)?,
                    Message::Pong(_) => awaiting.store(false,Ordering::Relaxed),
                    // Tungstenite flushes its queued Pong on the next read.
                    Message::Ping(_) => (),
                    _ => anyhow::bail!("relay disconnected"),
                },
                Some(result) = mux.jobs.join_next_with_id(), if !mux.jobs.is_empty() => {
                    let finished = match result { Ok((id,_)) => id, Err(error) => error.id() };
                    if let Some(id) = mux.slots.iter().find_map(|(id,slot)| (slot.task.id()==finished).then_some(*id)) {
                        mux.remove(id,true);
                    }
                }
                permit = async {
                    if let Some(at) = deadline && at > Instant::now() {
                        tokio::time::sleep_until(at).await;
                    }
                    tx.reserve().await
                }, if deadline.is_some() => {
                    permit?.send(Message::Binary(mux.pack()));
                }
                _ = mux.budget.wake.notified() => (),
            }
        }
    };
    tokio::select! { result = read => result, result = write => result }
}

pub(super) async fn register(relay: tunnel::Relay, pin: &str) -> anyhow::Result<tunnel::Socket> {
    let mut socket = tunnel::socket(relay, &format!("host/{pin}")).await?;
    let Some(Message::Binary(mut bytes)) = socket.try_next().await? else {
        anyhow::bail!("relay registration failed")
    };
    ensure!(
        bytes.len() == 1 + size_of::<u32>() && bytes.get_u8() == READY,
        "invalid relay registration"
    );
    tracing::debug!(epoch = bytes.get_u32(), "relay registered");
    Ok(socket)
}
