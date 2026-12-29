//! One bounded TLS write queue per stream. The network task owns the sink,
//! so it can drain a deadline even when rustls is only polling reads.
use bytes::{Bytes, BytesMut};
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::{
    io::AsyncWrite,
    sync::{Notify, Semaphore},
    time::Instant,
};
use tokio_util::sync::PollSemaphore;

use super::{BULK, FRAME};

// Four simultaneous full queues bound the working set on small publishers.
const HOST_BYTES: usize = 4 * FRAME;
// Keep interactive pauses snappy but pack adjacent TLS records of a burst.
const IDLE_WRITE: Duration = Duration::from_millis(50);
const WINDOW: Duration = Duration::from_millis(3);

pub(crate) struct Budget {
    free: Arc<Semaphore>,
    pub(crate) wake: Notify,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            free: Arc::new(Semaphore::new(HOST_BYTES)),
            wake: Notify::new(),
        }
    }
}

#[derive(Default)]
struct Buffer {
    bytes: BytesMut,
    deadline: Option<Instant>,
    last: Option<Instant>,
    waiting: Option<Waker>,
    closed: bool,
}

pub(crate) struct Queue {
    budget: Arc<Budget>,
    buffer: Mutex<Buffer>,
}

impl Queue {
    pub(crate) fn new(budget: Arc<Budget>) -> Arc<Self> {
        Arc::new(Self {
            budget,
            buffer: Mutex::default(),
        })
    }
    fn lock(&self) -> MutexGuard<'_, Buffer> {
        self.buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.lock().deadline
    }
    pub(crate) fn len(&self) -> usize {
        self.lock().bytes.len()
    }
    pub(crate) fn take(&self, limit: usize) -> Bytes {
        let mut buffer = self.lock();
        let n = limit.min(buffer.bytes.len());
        if n == 0 {
            return Bytes::new();
        }
        let bytes = buffer.bytes.split_to(n).freeze();
        buffer.last = Some(Instant::now());
        if buffer.bytes.is_empty() {
            buffer.deadline = None;
        }
        let waiting = buffer.waiting.take();
        drop(buffer);
        self.budget.free.add_permits(n);
        if let Some(waker) = waiting {
            waker.wake();
        }
        bytes
    }
    pub(crate) fn close(&self) {
        let mut buffer = self.lock();
        buffer.closed = true;
        if let Some(waker) = buffer.waiting.take() {
            waker.wake();
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.budget.free.add_permits(self.lock().bytes.len());
    }
}

pub(crate) struct Writer {
    queue: Arc<Queue>,
    permits: PollSemaphore,
}

impl Writer {
    pub(crate) fn new(queue: Arc<Queue>) -> Self {
        Self {
            permits: PollSemaphore::new(queue.budget.free.clone()),
            queue,
        }
    }
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let mut buffer = this.queue.lock();
        if buffer.closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let n = data.len().min(FRAME - buffer.bytes.len());
        if n == 0 {
            buffer.waiting = Some(cx.waker().clone());
            return Poll::Pending;
        }
        // FIFO admission across slots. One permit per queued byte transfers
        // to the queue until take/drop, even if the producer disconnects.
        let Some(permit) = std::task::ready!(this.permits.poll_acquire_many(cx, n as u32)) else {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        };
        permit.forget();
        let now = Instant::now();
        if buffer.bytes.is_empty() {
            buffer.deadline = Some(if buffer.last.is_none_or(|last| now - last >= IDLE_WRITE) {
                now
            } else {
                now + WINDOW
            });
        }
        buffer.bytes.extend_from_slice(&data[..n]);
        if buffer.bytes.len() >= BULK {
            buffer.deadline = Some(buffer.deadline.map_or(now, |at| at.min(now)));
        }
        this.queue.budget.wake.notify_one();
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut buffer = self.queue.lock();
        if buffer.closed {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if buffer.bytes.is_empty() {
            return Poll::Ready(Ok(()));
        }
        let now = Instant::now();
        buffer.deadline = Some(buffer.deadline.map_or(now, |at| at.min(now)));
        buffer.waiting = Some(cx.waker().clone());
        self.queue.budget.wake.notify_one();
        Poll::Pending
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}
