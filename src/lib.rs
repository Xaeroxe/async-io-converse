#![doc = include_str!("../README.md")]

use async_io_typed::{AsyncReadTyped, AsyncWriteTyped};
use futures_io::{AsyncRead, AsyncWrite};
use futures_util::{SinkExt, Stream, StreamExt};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    future::Future,
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, Mutex};

#[cfg(test)]
mod tests;

#[derive(Deserialize, Serialize)]
struct InternalMessage<T> {
    user_message: T,
    conversation_id: u64,
    is_reply: bool,
}

/// A message received from the connected peer, which you may choose to reply to.
///
/// `TRead` is the type of the received message, `TWrite` is the type of the reply.
pub struct ReceivedMessage<
    W: AsyncWrite + Unpin,
    TRead: Serialize + DeserializeOwned + Unpin,
    TWrite: Serialize + DeserializeOwned + Unpin,
> {
    message: Option<TRead>,
    conversation_id: u64,
    raw_write: Arc<Mutex<AsyncWriteTyped<W, InternalMessage<TWrite>>>>,
}

impl<
        W: AsyncWrite + Unpin,
        TRead: Serialize + DeserializeOwned + Unpin,
        TWrite: Serialize + DeserializeOwned + Unpin,
    > ReceivedMessage<W, TRead, TWrite>
{
    /// Peeks at the message, panicking if the message had already been taken prior.
    pub fn message(&self) -> &TRead {
        self.message_opt().expect("message already taken")
    }

    /// Peeks at the message, returning `None` if the message had already been taken prior.
    pub fn message_opt(&self) -> Option<&TRead> {
        self.message.as_ref()
    }

    /// Pulls the message from this, panicking if the message had already been taken prior.
    pub fn take_message(&mut self) -> TRead {
        self.take_message_opt().expect("message already taken")
    }

    /// Pulls the message from this, returning `None` if the message had already been taken prior.
    pub fn take_message_opt(&mut self) -> Option<TRead> {
        self.message.take()
    }

    /// Sends the given message as a reply to this one. There are two ways for the peer to receive this reply
    ///
    /// 1. `.await` both layers of [AsyncWriteConverse::send] or [AsyncWriteConverse::send_timeout]
    /// 2. They'll receive it as the return value of [AsyncWriteConverse::ask] or [AsyncWriteConverse::ask_timeout].
    pub async fn reply(self, reply: TWrite) -> Result<(), Error> {
        SinkExt::send(
            &mut *self.raw_write.lock().await,
            InternalMessage {
                user_message: reply,
                is_reply: true,
                conversation_id: self.conversation_id,
            },
        )
        .await
        .map_err(Into::into)
    }
}

struct ReplySender<T> {
    reply_sender: Option<oneshot::Sender<Result<T, Error>>>,
    conversation_id: u64,
}

/// Errors which can occur on an `async-io-converse` connection.
#[derive(Debug)]
pub enum Error {
    /// Error from `std::io`
    Io(io::Error),
    /// Error from the `postbag` crate
    Postbag(postbag::Error),
    /// A received message was successfully deserialized, but did not consume all of the message's bytes.
    TrailingBytes {
        trailing_bytes: usize,
    },
    /// A message was received that exceeded the configured length limit
    ReceivedMessageTooLarge,
    /// A message was sent that exceeded the configured length limit
    SentMessageTooLarge,
    ChecksumMismatch {
        sent_checksum: u64,
        computed_checksum: u64,
    },
    ProtocolVersionMismatch {
        our_version: u64,
        their_version: u64,
    },
    ChecksumHandshakeFailed {
        checksum_value: u8,
    },
    /// A reply wasn't received within the timeout specified
    Timeout,
    /// The read half was dropped, crippling the ability to receive replies.
    ReadHalfDropped,
}

pub use async_io_typed::ChecksumEnabled;

impl From<async_io_typed::Error> for Error {
    fn from(e: async_io_typed::Error) -> Self {
        match e {
            async_io_typed::Error::Io(e) => Error::Io(e),
            async_io_typed::Error::Postbag(e) => Error::Postbag(e),
            async_io_typed::Error::TrailingBytes { trailing_bytes } => {
                Error::TrailingBytes { trailing_bytes }
            }
            async_io_typed::Error::ReceivedMessageTooLarge => Error::ReceivedMessageTooLarge,
            async_io_typed::Error::SentMessageTooLarge => Error::SentMessageTooLarge,
            async_io_typed::Error::ChecksumMismatch {
                sent_checksum,
                computed_checksum,
            } => Error::ChecksumMismatch {
                sent_checksum,
                computed_checksum,
            },
            async_io_typed::Error::ProtocolVersionMismatch {
                our_version,
                their_version,
            } => Error::ProtocolVersionMismatch {
                our_version,
                their_version,
            },
            async_io_typed::Error::ChecksumHandshakeFailed { checksum_value } => {
                Error::ChecksumHandshakeFailed { checksum_value }
            }
        }
    }
}

/// The read and write halves of a duplex connection, as returned by [new_duplex_connection] and
/// [new_duplex_connection_with_limit].
///
/// `TRead` is the type of messages (and replies) received from the peer, while `TWrite` is the type of
/// messages (and replies) sent to the peer.
pub struct DuplexConnection<
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    TRead: Serialize + DeserializeOwned + Unpin,
    TWrite: Serialize + DeserializeOwned + Unpin,
> {
    /// Receives messages from the peer. ***You must drive this in order to receive replies on `write`.***
    pub read: AsyncReadConverse<R, W, TRead, TWrite>,
    /// Sends messages to the peer, and receives their replies.
    pub write: AsyncWriteConverse<W, TWrite, TRead>,
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Creates a new duplex connection from the given read and write halves, with the given message size limit.
///
/// `TRead` is the type of messages (and replies) received from the peer, while `TWrite` is the type of
/// messages (and replies) sent to the peer. The peer should use the same types, with `TRead` and `TWrite` swapped.
pub fn new_duplex_connection_with_limit<
    TRead: Serialize + DeserializeOwned + Unpin,
    TWrite: Serialize + DeserializeOwned + Unpin,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
>(
    size_limit: u64,
    checksum_enabled: ChecksumEnabled,
    raw_read: R,
    raw_write: W,
) -> DuplexConnection<R, W, TRead, TWrite> {
    let write = Arc::new(Mutex::new(AsyncWriteTyped::new_with_limit(
        raw_write,
        size_limit,
        checksum_enabled,
    )));
    let write_clone = Arc::clone(&write);
    let (reply_data_sender, reply_data_receiver) = mpsc::unbounded_channel();
    let read = AsyncReadConverse {
        raw: AsyncReadTyped::new_with_limit(raw_read, size_limit, checksum_enabled),
        raw_write: write_clone,
        reply_data_receiver,
        pending_reply: Vec::new(),
    };
    let write = AsyncWriteConverse {
        raw: write,
        reply_data_sender,
        next_id: 0,
    };
    DuplexConnection { read, write }
}

/// Creates a new duplex connection from the given read and write halves, with a size limit of 1 MiB.
///
/// `TRead` is the type of messages (and replies) received from the peer, while `TWrite` is the type of
/// messages (and replies) sent to the peer. The peer should use the same types, with `TRead` and `TWrite` swapped.
pub fn new_duplex_connection<
    TRead: Serialize + DeserializeOwned + Unpin,
    TWrite: Serialize + DeserializeOwned + Unpin,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
>(
    checksum_enabled: ChecksumEnabled,
    raw_read: R,
    raw_write: W,
) -> DuplexConnection<R, W, TRead, TWrite> {
    new_duplex_connection_with_limit(1024u64.pow(2), checksum_enabled, raw_read, raw_write)
}

/// Used to receive messages from the connected peer. ***You must drive this in order to receive replies on [AsyncWriteConverse]***
pub struct AsyncReadConverse<
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    TRead: Serialize + DeserializeOwned + Unpin,
    TWrite: Serialize + DeserializeOwned + Unpin,
> {
    raw: AsyncReadTyped<R, InternalMessage<TRead>>,
    raw_write: Arc<Mutex<AsyncWriteTyped<W, InternalMessage<TWrite>>>>,
    reply_data_receiver: mpsc::UnboundedReceiver<ReplySender<TRead>>,
    pending_reply: Vec<ReplySender<TRead>>,
}

impl<
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
        TRead: Serialize + DeserializeOwned + Unpin,
        TWrite: Serialize + DeserializeOwned + Unpin,
    > AsyncReadConverse<R, W, TRead, TWrite>
{
    pub fn inner(&self) -> &R {
        self.raw.inner()
    }

    /// `AsyncReadConverse` keeps a memory buffer for receiving values which is the same size as the largest
    /// message that's been received. If the message size varies a lot, you might find yourself wasting
    /// memory space. This function will reduce the memory usage as much as is possible without impeding
    /// functioning. Overuse of this function may cause excessive memory allocations when the buffer
    /// needs to grow.
    pub fn optimize_memory_usage(&mut self) {
        self.raw.optimize_memory_usage()
    }
}

impl<
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
        TRead: Serialize + DeserializeOwned + Unpin + Send + 'static,
        TWrite: Serialize + DeserializeOwned + Unpin + Send + 'static,
    > AsyncReadConverse<R, W, TRead, TWrite>
{
    /// Returns a future that will drive the receive mechanism. It's recommended to spawn this onto an `async`
    /// runtime, such as `tokio`. This allows you to receive replies to your messages, while completely
    /// ignoring any non-reply messages you get.
    ///
    /// If instead you'd like to see the non-reply messages then you'll need to drive the `Stream` implementation
    /// for `AsyncReadConverse`.
    pub async fn drive_forever(mut self) {
        while StreamExt::next(&mut self).await.is_some() {}
    }
}

impl<
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
        TRead: Serialize + DeserializeOwned + Unpin,
        TWrite: Serialize + DeserializeOwned + Unpin,
    > Stream for AsyncReadConverse<R, W, TRead, TWrite>
{
    type Item = Result<ReceivedMessage<W, TRead, TWrite>, Error>;

    fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let Self {
            ref mut raw,
            ref mut reply_data_receiver,
            ref mut pending_reply,
            ref raw_write,
        } = self.get_mut();
        loop {
            match futures_core::ready!(Pin::new(&mut *raw).poll_next(cx)) {
                Some(r) => {
                    let i = r?;
                    while let Ok(reply_data) = reply_data_receiver.try_recv() {
                        pending_reply.push(reply_data);
                    }
                    let mut user_message = Some(i.user_message);
                    pending_reply.retain_mut(|pending_reply| {
                        if let Some(reply_sender) = pending_reply.reply_sender.as_ref() {
                            if reply_sender.is_closed() {
                                return false;
                            }
                        }
                        let matches =
                            i.is_reply && pending_reply.conversation_id == i.conversation_id;
                        if matches {
                            let _ = pending_reply
                                .reply_sender
                                .take()
                                .expect("infallible")
                                .send(Ok(user_message.take().expect("infallible")));
                        }
                        !matches
                    });
                    if !i.is_reply {
                        return Poll::Ready(Some(Ok(ReceivedMessage {
                            message: Some(user_message.take().expect("infallible")),
                            conversation_id: i.conversation_id,
                            raw_write: Arc::clone(raw_write),
                        })));
                    } else {
                        continue;
                    }
                }
                None => {
                    reply_data_receiver.close();
                    while reply_data_receiver.try_recv().is_ok() {}
                    pending_reply.clear();
                    return Poll::Ready(None);
                }
            }
        }
    }
}

/// Used to send messages to the connected peer. You may optionally receive replies to your messages as well.
///
/// ***You must drive the corresponding [AsyncReadConverse] in order to receive replies to your messages.***
/// You can do this either by driving the `Stream` implementation, or calling [AsyncReadConverse::drive_forever].
///
/// `TWrite` is the type of messages sent, `TRead` is the type of replies received.
pub struct AsyncWriteConverse<
    W: AsyncWrite + Unpin,
    TWrite: Serialize + DeserializeOwned + Unpin,
    TRead: Serialize + DeserializeOwned + Unpin,
> {
    raw: Arc<Mutex<AsyncWriteTyped<W, InternalMessage<TWrite>>>>,
    reply_data_sender: mpsc::UnboundedSender<ReplySender<TRead>>,
    next_id: u64,
}

impl<
        W: AsyncWrite + Unpin,
        TWrite: Serialize + DeserializeOwned + Unpin,
        TRead: Serialize + DeserializeOwned + Unpin,
    > AsyncWriteConverse<W, TWrite, TRead>
{
    pub async fn with_inner<F: FnOnce(&W) -> R, R>(&self, f: F) -> R {
        f(self.raw.lock().await.inner())
    }

    /// `AsyncWriteConverse` keeps a memory buffer for sending values which is the same size as the largest
    /// message that's been sent. If the message size varies a lot, you might find yourself wasting
    /// memory space. This function will reduce the memory usage as much as is possible without impeding
    /// functioning. Overuse of this function may cause excessive memory allocations when the buffer
    /// needs to grow.
    pub async fn optimize_memory_usage(&mut self) {
        self.raw.lock().await.optimize_memory_usage()
    }

    /// Closes the inner sender, flushing any outstanding messages and cleanly ending the stream. You must call
    /// and `.await` this before dropping the `AsyncWriteConverse`.
    pub async fn close(&self) -> Result<(), Error> {
        self.raw.lock().await.close().await.map_err(Into::into)
    }
}

impl<
        W: AsyncWrite + Unpin,
        TWrite: Serialize + DeserializeOwned + Unpin,
        TRead: Serialize + DeserializeOwned + Unpin,
    > AsyncWriteConverse<W, TWrite, TRead>
{
    /// Send a message, and wait for a reply, with the default timeout. Shorthand for `.await`ing both layers of `.send(message)`.
    pub async fn ask(&mut self, message: TWrite) -> Result<TRead, Error> {
        self.ask_timeout(DEFAULT_TIMEOUT, message).await
    }

    /// Send a message, and wait for a reply, up to timeout. Shorthand for `.await`ing both layers of `.send_timeout(message)`.
    pub async fn ask_timeout(
        &mut self,
        timeout: Duration,
        message: TWrite,
    ) -> Result<TRead, Error> {
        match self.send_timeout(timeout, message).await {
            Ok(fut) => fut.await,
            Err(e) => Err(e),
        }
    }

    /// Sends a message to the peer on the other side of the connection. This returns a future wrapped in a future. You must
    /// `.await` the first layer to send the message, however `.await`ing the second layer is optional. You only need to
    /// `.await` the second layer if you care about the reply to your message. Waits up to the default timeout for a reply.
    pub async fn send(
        &mut self,
        message: TWrite,
    ) -> Result<impl Future<Output = Result<TRead, Error>>, Error> {
        self.send_timeout(DEFAULT_TIMEOUT, message).await
    }

    /// Sends a message to the peer on the other side of the connection, waiting up to the specified timeout for a reply.
    /// This returns a future wrapped in a future. You must  `.await` the first layer to send the message, however
    /// `.await`ing the second layer is optional. You only need to  `.await` the second layer if you care about the
    /// reply to your message.
    pub async fn send_timeout(
        &mut self,
        timeout: Duration,
        message: TWrite,
    ) -> Result<impl Future<Output = Result<TRead, Error>>, Error> {
        let conversation_id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let (reply_sender, reply_receiver) = oneshot::channel();
        let read_half_dropped = self
            .reply_data_sender
            .send(ReplySender {
                reply_sender: Some(reply_sender),
                conversation_id,
            })
            .is_err();
        SinkExt::send(
            &mut *self.raw.lock().await,
            InternalMessage {
                user_message: message,
                conversation_id,
                is_reply: false,
            },
        )
        .await?;
        Ok(async move {
            if read_half_dropped {
                return Err(Error::ReadHalfDropped);
            }
            let res = tokio::time::timeout(timeout, reply_receiver).await;
            match res {
                Ok(Ok(Ok(value))) => Ok(value),
                Ok(Ok(Err(e))) => Err(e),
                Ok(Err(_)) => Err(Error::ReadHalfDropped),
                Err(_) => Err(Error::Timeout),
            }
        })
    }
}
