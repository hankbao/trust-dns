// Copyright 2015-2018 Benjamin Fry <benjaminfry@me.com>
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

//! This module contains all the types for demuxing DNS oriented streams.

use futures::stream::{Peekable, Stream};
use futures::sync::mpsc::{unbounded, UnboundedReceiver};
use futures::{Async, Future, Poll};

use crate::error::*;
use crate::xfer::{DnsRequest, DnsRequestSender, DnsRequestStreamHandle, DnsResponse, OneshotDnsRequest};

/// This is a generic Exchange implemented over multiplexed DNS connection providers.
///
/// The underlying `DnsRequestSender` is expected to multiplex any I/O connections. DnsExchange assumes that the underlying stream is responsible for this.
#[must_use = "futures do nothing unless polled"]
pub struct DnsExchange<S, R>
where
    S: DnsRequestSender<DnsResponseFuture = R>,
    R: Future<Item = DnsResponse, Error = ProtoError> + 'static + Send,
{
    io_stream: S,
    outbound_messages: Peekable<UnboundedReceiver<OneshotDnsRequest<R>>>,
}

impl<S, R> DnsExchange<S, R>
where
    S: DnsRequestSender<DnsResponseFuture = R>,
    R: Future<Item = DnsResponse, Error = ProtoError> + 'static + Send,
{
    /// Initializes a TcpStream with an existing tokio::net::TcpStream.
    ///
    /// This is intended for use with a TcpListener and Incoming.
    ///
    /// # Arguments
    ///
    /// * `stream` - the established IO stream for communication
    pub fn from_stream(stream: S) -> (Self, DnsRequestStreamHandle<R>) {
        let (message_sender, outbound_messages) = unbounded();
        let message_sender = DnsRequestStreamHandle::<R>::new(message_sender);

        let stream = Self::from_stream_with_receiver(stream, outbound_messages);

        (stream, message_sender)
    }

    /// Wrapps a stream where a sender and receiver have already been established
    pub fn from_stream_with_receiver(
        stream: S,
        receiver: UnboundedReceiver<OneshotDnsRequest<R>>,
    ) -> Self {
        DnsExchange {
            io_stream: stream,
            outbound_messages: receiver.peekable(),
        }
    }

    /// Returns a future, which itself wraps a future which is awaiting connection.
    ///
    /// The connect_future should be lazy.
    pub fn connect<F>(connect_future: F) -> (DnsExchangeConnect<F, S, R>, DnsRequestStreamHandle<R>)
    where
        F: Future<Item = S, Error = ProtoError> + 'static + Send,
    {
        let (message_sender, outbound_messages) = unbounded();
        (
            DnsExchangeConnect::connect(connect_future, outbound_messages),
            DnsRequestStreamHandle::<R>::new(message_sender),
        )
    }
}

impl<S, R> Future for DnsExchange<S, R>
where
    S: DnsRequestSender<DnsResponseFuture = R>,
    R: Future<Item = DnsResponse, Error = ProtoError> + 'static + Send,
{
    type Item = ();
    type Error = ProtoError;

    #[allow(clippy::unused_unit)]
    fn poll(&mut self) -> Poll<Self::Item, Self::Error> {
        // this will not accept incoming data while there is data to send
        //  makes this self throttling.
        loop {
            // poll the underlying stream, to drive it...
            match self.io_stream.poll() {
                // The stream is ready
                Ok(Async::Ready(Some(()))) => (),
                Ok(Async::NotReady) => {
                    if self.io_stream.is_shutdown() {
                        // the io_stream is in a shutdown state, we are only waiting for final results...
                        return Ok(Async::NotReady);
                    }

                    // NotReady and not shutdown, see if there are more messages to send
                    ()
                } // underlying stream is complete.
                Ok(Async::Ready(None)) => {
                    debug!("io_stream is done, shutting down");
                    // TODO: return shutdown error to anything in the stream?

                    return Ok(Async::Ready(()));
                }
                Err(err) => return Err(err),
            }

            // then see if there is more to send
            match self
                .outbound_messages
                .poll()
                .map_err(|()| ProtoError::from("unknown from outbound_message receiver"))?
            {
                // already handled above, here to make sure the poll() pops the next message
                Async::Ready(Some(dns_request)) => {
                    // if there is no peer, this connection should die...
                    let (dns_request, serial_response): (DnsRequest, _) = dns_request.unwrap();

                    debug!("sending message via: {}", self.io_stream);

                    // the requester dropped its response future, the query was cancelled; the
                    // connection still serves every other request, so carry on with the next one
                    if serial_response
                        .send_response(self.io_stream.send_message(dns_request))
                        .is_err()
                    {
                        debug!("request was cancelled, dropping its response");
                    }
                }
                // On not ready, this is our time to return...
                Async::NotReady => return Ok(Async::NotReady),
                Async::Ready(None) => {
                    debug!("all handles closed, shutting down: {}", self.io_stream);
                    // if there is nothing that can use this connection to send messages, then this is done...
                    self.io_stream.shutdown();

                    // now we'll await the stream to shutdown... see io_stream poll above
                }
            }

            // else we loop to poll on the outbound_messages
        }
    }
}

/// A wrapper for a future DnsExchange connection
pub struct DnsExchangeConnect<F, S, R>(DnsExchangeConnectInner<F, S, R>)
where
    F: Future<Item = S, Error = ProtoError> + 'static + Send,
    S: DnsRequestSender<DnsResponseFuture = R>,
    R: Future<Item = DnsResponse, Error = ProtoError> + 'static + Send;

impl<F, S, R> DnsExchangeConnect<F, S, R>
where
    F: Future<Item = S, Error = ProtoError> + 'static + Send,
    S: DnsRequestSender<DnsResponseFuture = R>,
    R: Future<Item = DnsResponse, Error = ProtoError> + 'static + Send,
{
    fn connect(
        connect_future: F,
        outbound_messages: UnboundedReceiver<OneshotDnsRequest<R>>,
    ) -> Self {
        DnsExchangeConnect(DnsExchangeConnectInner::Connecting {
            connect_future,
            outbound_messages: Some(outbound_messages),
        })
    }
}

impl<F, S, R> Future for DnsExchangeConnect<F, S, R>
where
    F: Future<Item = S, Error = ProtoError> + 'static + Send,
    S: DnsRequestSender<DnsResponseFuture = R>,
    R: Future<Item = DnsResponse, Error = ProtoError> + 'static + Send,
{
    type Item = DnsExchange<S, R>;
    type Error = ProtoError;

    fn poll(&mut self) -> Poll<Self::Item, Self::Error> {
        self.0.poll()
    }
}

enum DnsExchangeConnectInner<F, S, R>
where
    F: Future<Item = S, Error = ProtoError> + 'static + Send,
    S: DnsRequestSender<DnsResponseFuture = R>,
    R: Future<Item = DnsResponse, Error = ProtoError> + 'static + Send,
{
    Connecting {
        connect_future: F,
        outbound_messages: Option<UnboundedReceiver<OneshotDnsRequest<R>>>,
    },
    FailAll {
        error: ProtoError,
        outbound_messages: UnboundedReceiver<OneshotDnsRequest<R>>,
    },
}

impl<F, S, R> Future for DnsExchangeConnectInner<F, S, R>
where
    F: Future<Item = S, Error = ProtoError> + 'static + Send,
    S: DnsRequestSender<DnsResponseFuture = R>,
    R: Future<Item = DnsResponse, Error = ProtoError> + 'static + Send,
{
    type Item = DnsExchange<S, R>;
    type Error = ProtoError;

    fn poll(&mut self) -> Poll<Self::Item, Self::Error> {
        loop {
            let next;
            match self {
                DnsExchangeConnectInner::Connecting {
                    ref mut connect_future,
                    ref mut outbound_messages,
                } => {
                    match connect_future.poll() {
                        Ok(Async::Ready(stream)) => {
                            debug!("connection established: {}", stream);
                            return Ok(Async::Ready(DnsExchange::from_stream_with_receiver(
                                stream,
                                outbound_messages
                                    .take()
                                    .expect("cannot poll after complete"),
                            )));
                        }
                        Ok(Async::NotReady) => return Ok(Async::NotReady),
                        Err(error) => {
                            debug!("stream errored while connecting: {:?}", error);
                            let mut outbound_messages = outbound_messages
                                .take()
                                .expect("cannot poll after complete");
                            // No request can be served any more: closing the queue lets the
                            // ones already in it receive the error and then ends this future,
                            // even while handles are still alive, so that the handles report
                            // the connection as closed instead of handing this error to every
                            // later request.
                            outbound_messages.close();
                            next = DnsExchangeConnectInner::FailAll {
                                error,
                                outbound_messages,
                            }
                        }
                    };
                }
                DnsExchangeConnectInner::FailAll {
                    error,
                    ref mut outbound_messages,
                } => {
                    while let Some(outbound_message) = match outbound_messages.poll() {
                        Ok(Async::Ready(opt)) => opt,
                        Ok(Async::NotReady) => return Ok(Async::NotReady),
                        Err(_) => None,
                    } {
                        let response = S::error_response(error.clone());
                        // ignoring errors... best effort send...
                        outbound_message.unwrap().1.send_response(response).ok();
                    }

                    return Err(error.clone());
                }
            }

            *self = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::io;

    use failure::Fail;
    use futures::future;

    use super::*;
    use crate::op::Message;
    use crate::xfer::{BufDnsRequestStreamHandle, DnsHandle};

    /// `EMFILE`: the process is out of file descriptors.
    const EMFILE: i32 = 24;

    /// A sender whose stream never yields: this test is decided by the connect future alone.
    struct NeverReady;

    impl fmt::Display for NeverReady {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "NeverReady")
        }
    }

    impl Stream for NeverReady {
        type Item = ();
        type Error = ProtoError;

        fn poll(&mut self) -> Poll<Option<()>, ProtoError> {
            Ok(Async::NotReady)
        }
    }

    impl DnsRequestSender for NeverReady {
        type DnsResponseFuture = Box<dyn Future<Item = DnsResponse, Error = ProtoError> + Send>;

        fn send_message(&mut self, _message: DnsRequest) -> Self::DnsResponseFuture {
            Box::new(future::empty())
        }

        fn error_response(error: ProtoError) -> Self::DnsResponseFuture {
            Box::new(future::err(error))
        }

        fn shutdown(&mut self) {}

        fn is_shutdown(&self) -> bool {
            false
        }
    }

    /// A sender that answers every request at once with an empty message, and ends once it is
    /// shut down.
    #[derive(Default)]
    struct Answering {
        shutdown: bool,
    }

    impl fmt::Display for Answering {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "Answering")
        }
    }

    impl Stream for Answering {
        type Item = ();
        type Error = ProtoError;

        fn poll(&mut self) -> Poll<Option<()>, ProtoError> {
            if self.shutdown {
                Ok(Async::Ready(None))
            } else {
                Ok(Async::NotReady)
            }
        }
    }

    impl DnsRequestSender for Answering {
        type DnsResponseFuture = Box<dyn Future<Item = DnsResponse, Error = ProtoError> + Send>;

        fn send_message(&mut self, _message: DnsRequest) -> Self::DnsResponseFuture {
            Box::new(future::ok(Message::new().into()))
        }

        fn error_response(error: ProtoError) -> Self::DnsResponseFuture {
            Box::new(future::err(error))
        }

        fn shutdown(&mut self) {
            self.shutdown = true;
        }

        fn is_shutdown(&self) -> bool {
            self.shutdown
        }
    }

    fn os_error(error: &ProtoError) -> Option<i32> {
        Fail::cause(error)
            .and_then(|c| c.downcast_ref::<io::Error>())
            .and_then(io::Error::raw_os_error)
    }

    #[test]
    fn a_failed_connection_reports_its_os_error_to_every_request() {
        let connect = future::err::<NeverReady, ProtoError>(ProtoError::from(
            io::Error::from_raw_os_error(EMFILE),
        ));

        let (exchange, handle) = DnsExchange::connect(connect);
        let mut handle = BufDnsRequestStreamHandle::new(handle);
        // Both requests are queued before the connect future is first polled, so the fan-out
        // sees each of them.
        let responses = vec![handle.send(Message::new()), handle.send(Message::new())];

        let connect_error = exchange.wait().err().expect("the connection should fail");
        assert_eq!(os_error(&connect_error), Some(EMFILE));

        for (i, response) in responses.into_iter().enumerate() {
            let response_error = response.wait().err().expect("the request should fail");
            assert_eq!(
                os_error(&response_error),
                Some(EMFILE),
                "the error fanned out to request {} keeps its cause",
                i
            );
        }
    }

    #[test]
    fn a_failed_connection_ends_while_its_handle_is_still_held() {
        let connect = future::err::<NeverReady, _>(ProtoError::from(
            io::Error::from_raw_os_error(EMFILE),
        ));

        let (mut exchange, handle) = DnsExchange::connect(connect);
        let mut handle = BufDnsRequestStreamHandle::new(handle);
        let cancelled = handle.send(Message::new());
        let kept = handle.send(Message::new());
        // One requester gives up before the connection fails; the handle itself stays alive,
        // as the one a name server shares between its queries does.
        drop(cancelled);
        assert!(!handle.is_closed());

        // A single poll, so that a connection left waiting for its handles fails the test
        // instead of hanging it.
        let polled = future::lazy(|| exchange.poll()).wait();
        let connect_error = polled.err().expect("the connection should end with its error");
        assert_eq!(os_error(&connect_error), Some(EMFILE));

        let response_error = kept.wait().err().expect("the queued request should fail");
        assert_eq!(os_error(&response_error), Some(EMFILE));
        assert!(
            handle.is_closed(),
            "the handle reports the failed connection as closed"
        );
    }

    #[test]
    fn a_cancelled_request_does_not_end_the_exchange_for_the_others() {
        let (exchange, handle) =
            DnsExchange::connect(future::ok::<_, ProtoError>(Answering::default()));
        let mut handle = BufDnsRequestStreamHandle::new(handle);
        let cancelled = handle.send(Message::new());
        let kept = handle.send(Message::new());
        // The first requester gives up before the exchange gets to its request.
        drop(cancelled);
        // Dropping the handle lets the exchange finish once both requests are taken.
        drop(handle);

        exchange
            .and_then(|exchange| exchange)
            .wait()
            .expect("the exchange should end cleanly");
        kept.wait()
            .expect("the other request should get its response");
    }
}
