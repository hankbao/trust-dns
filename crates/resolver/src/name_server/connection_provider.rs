// Copyright 2015-2019 Benjamin Fry <benjaminfry@me.com>
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{Future, Poll};
use tokio::executor::{DefaultExecutor, Executor};

use proto;
#[cfg(feature = "mdns")]
use proto::multicast::{MdnsClientStream, MdnsQueryType};
use proto::op::NoopMessageFinalizer;
use proto::tcp::TcpClientStream;
use proto::udp::{UdpClientStream, UdpResponse};
use proto::xfer::{
    self, BufDnsRequestStreamHandle, DnsExchange, DnsHandle, DnsMultiplexer,
    DnsMultiplexerSerialResponse, DnsRequest, DnsResponse,
};
#[cfg(feature = "dns-over-https")]
use trust_dns_https;

use config::{NameServerConfig, Protocol, ResolverOpts};

/// A type to allow for custom ConnectionProviders. Needed mainly for mocking purposes.
pub trait ConnectionProvider: 'static + Clone + Send + Sync {
    type ConnHandle;

    /// The returned handle should
    fn new_connection(&self, config: &NameServerConfig, options: &ResolverOpts)
        -> Self::ConnHandle;
}

/// Standard connection implements the default mechanism for creating new Connections
#[derive(Clone)]
pub struct StandardConnection;

impl ConnectionProvider for StandardConnection {
    type ConnHandle = ConnectionHandle;

    /// Constructs an initial constructor for the ConnectionHandle to be used to establish a
    ///   future connection.
    fn new_connection(
        &self,
        config: &NameServerConfig,
        options: &ResolverOpts,
    ) -> Self::ConnHandle {
        let dns_handle = match config.protocol {
            Protocol::Udp => ConnectionHandleInner::Connect(Some(ConnectionHandleConnect::Udp {
                socket_addr: config.socket_addr,
                timeout: options.timeout,
                #[cfg(feature = "bindif")]
                bind_if: options.bind_if,
            })),
            Protocol::Tcp => ConnectionHandleInner::Connect(Some(ConnectionHandleConnect::Tcp {
                socket_addr: config.socket_addr,
                timeout: options.timeout,
                #[cfg(feature = "bindif")]
                bind_if: options.bind_if,
            })),
            #[cfg(feature = "dns-over-tls")]
            Protocol::Tls => ConnectionHandleInner::Connect(Some(ConnectionHandleConnect::Tls {
                socket_addr: config.socket_addr,
                timeout: options.timeout,
                tls_dns_name: config.tls_dns_name.clone().unwrap_or_default(),
            })),
            #[cfg(feature = "dns-over-https")]
            Protocol::Https => {
                ConnectionHandleInner::Connect(Some(ConnectionHandleConnect::Https {
                    socket_addr: config.socket_addr,
                    timeout: options.timeout,
                    tls_dns_name: config.tls_dns_name.clone().unwrap_or_default(),
                }))
            }
            #[cfg(feature = "mdns")]
            Protocol::Mdns => ConnectionHandleInner::Connect(Some(ConnectionHandleConnect::Mdns {
                socket_addr: config.socket_addr,
                timeout: options.timeout,
            })),
        };

        ConnectionHandle(Arc::new(Mutex::new(dns_handle)))
    }
}

/// The variants of all supported connections for the Resolver
#[derive(Clone, Debug)]
pub(crate) enum ConnectionHandleConnect {
    Udp {
        socket_addr: SocketAddr,
        timeout: Duration,
        #[cfg(feature = "bindif")]
        bind_if: u32,
    },
    Tcp {
        socket_addr: SocketAddr,
        timeout: Duration,
        #[cfg(feature = "bindif")]
        bind_if: u32,
    },
    #[cfg(feature = "dns-over-tls")]
    Tls {
        socket_addr: SocketAddr,
        timeout: Duration,
        tls_dns_name: String,
    },
    #[cfg(feature = "dns-over-https")]
    Https {
        socket_addr: SocketAddr,
        timeout: Duration,
        tls_dns_name: String,
    },
    #[cfg(feature = "mdns")]
    Mdns {
        socket_addr: SocketAddr,
        timeout: Duration,
    },
}

impl ConnectionHandleConnect {
    /// Establishes the connection, this is allowed to perform network operations,
    ///   suchas tokio::spawns of background tasks, etc.
    fn connect(self) -> Result<ConnectionHandleConnected, proto::error::ProtoError> {
        use self::ConnectionHandleConnect::*;

        debug!("connecting: {:?}", self);
        match self {
            Udp {
                socket_addr,
                timeout,
                #[cfg(feature = "bindif")]
                bind_if,
            } => {
                #[cfg(not(feature = "bindif"))]
                let stream = UdpClientStream::with_timeout(socket_addr, timeout);
                #[cfg(feature = "bindif")]
                let stream = UdpClientStream::with_timeout(socket_addr, timeout, bind_if);

                let (stream, handle) = DnsExchange::connect(stream);

                let stream = stream.and_then(|stream| stream).map_err(|e| {
                    debug!("udp connection shutting down: {}", e);
                });
                let handle = BufDnsRequestStreamHandle::new(handle);

                DefaultExecutor::current().spawn(Box::new(stream))?;
                Ok(ConnectionHandleConnected::Udp(handle))
            }
            Tcp {
                socket_addr,
                timeout,
                #[cfg(feature = "bindif")]
                bind_if,
            } => {
                #[cfg(not(feature = "bindif"))]
                let (stream, handle) = TcpClientStream::with_timeout(socket_addr, timeout);
                #[cfg(feature = "bindif")]
                let (stream, handle) = TcpClientStream::with_timeout(socket_addr, timeout, bind_if);
                // TODO: need config for Signer...
                let dns_conn = DnsMultiplexer::with_timeout(
                    Box::new(stream),
                    handle,
                    timeout,
                    NoopMessageFinalizer::new(),
                );

                let (stream, handle) = DnsExchange::connect(dns_conn);
                let stream = stream.and_then(|stream| stream).map_err(|e| {
                    debug!("tcp connection shutting down: {}", e);
                });
                let handle = BufDnsRequestStreamHandle::new(handle);

                DefaultExecutor::current().spawn(Box::new(stream))?;
                Ok(ConnectionHandleConnected::Tcp(handle))
            }
            #[cfg(feature = "dns-over-tls")]
            Tls {
                socket_addr,
                timeout,
                tls_dns_name,
            } => {
                let (stream, handle) = ::tls::new_tls_stream(socket_addr, tls_dns_name);
                let dns_conn = DnsMultiplexer::with_timeout(
                    stream,
                    Box::new(handle),
                    timeout,
                    NoopMessageFinalizer::new(),
                );

                let (stream, handle) = DnsExchange::connect(dns_conn);
                let stream = stream.and_then(|stream| stream).map_err(|e| {
                    debug!("tls connection shutting down: {}", e);
                });
                let handle = BufDnsRequestStreamHandle::new(handle);

                DefaultExecutor::current().spawn(Box::new(stream))?;
                Ok(ConnectionHandleConnected::Tcp(handle))
            }
            #[cfg(feature = "dns-over-https")]
            Https {
                socket_addr,
                // TODO: https needs timeout!
                timeout: _t,
                tls_dns_name,
            } => {
                let (stream, handle) = ::https::new_https_stream(socket_addr, tls_dns_name);

                let stream = stream.and_then(|stream| stream).map_err(|e| {
                    debug!("https connection shutting down: {}", e);
                });

                DefaultExecutor::current().spawn(Box::new(stream))?;
                Ok(ConnectionHandleConnected::Https(handle))
            }
            #[cfg(feature = "mdns")]
            Mdns {
                socket_addr,
                timeout,
            } => {
                let (stream, handle) =
                    MdnsClientStream::new(socket_addr, MdnsQueryType::OneShot, None, None, None);
                // TODO: need config for Signer...
                let dns_conn = DnsMultiplexer::with_timeout(
                    stream,
                    handle,
                    timeout,
                    NoopMessageFinalizer::new(),
                );

                let (stream, handle) = DnsExchange::connect(dns_conn);
                let stream = stream.and_then(|stream| stream).map_err(|e| {
                    debug!("mdns connection shutting down: {}", e);
                });
                let handle = BufDnsRequestStreamHandle::new(handle);

                DefaultExecutor::current().spawn(Box::new(stream))?;
                Ok(ConnectionHandleConnected::Tcp(handle))
            }
        }
    }
}

/// A representation of an established connection
#[derive(Clone)]
enum ConnectionHandleConnected {
    Udp(xfer::BufDnsRequestStreamHandle<UdpResponse>),
    Tcp(xfer::BufDnsRequestStreamHandle<DnsMultiplexerSerialResponse>),
    #[cfg(feature = "dns-over-https")]
    Https(xfer::BufDnsRequestStreamHandle<trust_dns_https::HttpsSerialResponse>),
}

impl ConnectionHandleConnected {
    /// Returns true if the background task serving this connection has ended, so a request
    /// sent on it would fail without reaching the name server
    fn is_closed(&self) -> bool {
        match self {
            ConnectionHandleConnected::Udp(ref conn) => conn.is_closed(),
            ConnectionHandleConnected::Tcp(ref conn) => conn.is_closed(),
            #[cfg(feature = "dns-over-https")]
            ConnectionHandleConnected::Https(ref https) => https.is_closed(),
        }
    }
}

impl DnsHandle for ConnectionHandleConnected {
    type Response = ConnectionHandleResponseInner;

    fn send<R: Into<DnsRequest>>(&mut self, request: R) -> ConnectionHandleResponseInner {
        match self {
            ConnectionHandleConnected::Udp(ref mut conn) => {
                ConnectionHandleResponseInner::Udp(conn.send(request))
            }
            ConnectionHandleConnected::Tcp(ref mut conn) => {
                ConnectionHandleResponseInner::Tcp(conn.send(request))
            }
            #[cfg(feature = "dns-over-https")]
            ConnectionHandleConnected::Https(ref mut https) => {
                ConnectionHandleResponseInner::Https(https.send(request))
            }
        }
    }
}

/// Allows us to wrap a connection that is either pending or already connected
enum ConnectionHandleInner {
    Connect(Option<ConnectionHandleConnect>),
    /// An established connection, with the parameters it was made from so it can be made again
    /// once it has ended
    Connected {
        params: ConnectionHandleConnect,
        conn: ConnectionHandleConnected,
    },
}

impl ConnectionHandleInner {
    fn send<R: Into<DnsRequest>>(&mut self, request: R) -> ConnectionHandleResponseInner {
        let params = match self {
            // still need to connect, drop through; the handle is shared, so an empty slot
            // means an earlier request already took the connection parameters and failed
            ConnectionHandleInner::Connect(params) => match params.take() {
                Some(params) => params,
                None => {
                    return ConnectionHandleResponseInner::ProtoError(Some(
                        proto::error::ProtoError::from("connection attempt already failed"),
                    ))
                }
            },
            ConnectionHandleInner::Connected { ref mut conn, .. } if !conn.is_closed() => {
                return conn.send(request)
            }
            // the connection has ended, the peer closed it or its task failed; every clone of
            // this handle shares it, so connect again with the same parameters instead of
            // failing this and every later request on the dead connection
            ConnectionHandleInner::Connected { ref params, .. } => {
                debug!("connection has ended, reconnecting: {:?}", params);
                let params = params.clone();
                // a failed reconnect leaves the slot empty, as a failed first connect does
                *self = ConnectionHandleInner::Connect(None);
                params
            }
        };

        match params.clone().connect() {
            Ok(mut conn) => {
                let response = conn.send(request);
                *self = ConnectionHandleInner::Connected { params, conn };
                response
            }
            Err(e) => ConnectionHandleResponseInner::ProtoError(Some(e)),
        }
    }
}

/// ConnectionHandle is used for sending DNS requests to a specific upstream DNS resolver
#[derive(Clone)]
pub struct ConnectionHandle(Arc<Mutex<ConnectionHandleInner>>);

impl DnsHandle for ConnectionHandle {
    type Response = ConnectionHandleResponse;

    fn send<R: Into<DnsRequest>>(&mut self, request: R) -> ConnectionHandleResponse {
        ConnectionHandleResponse(ConnectionHandleResponseInner::ConnectAndRequest {
            conn: self.clone(),
            request: Some(request.into()),
        })
    }
}

/// A wrapper type to switch over a connection that still needs to be made, or is already established
#[must_use = "futures do nothing unless polled"]
enum ConnectionHandleResponseInner {
    ConnectAndRequest {
        conn: ConnectionHandle,
        request: Option<DnsRequest>,
    },
    Udp(xfer::OneshotDnsResponseReceiver<UdpResponse>),
    Tcp(xfer::OneshotDnsResponseReceiver<DnsMultiplexerSerialResponse>),
    #[cfg(feature = "dns-over-https")]
    Https(xfer::OneshotDnsResponseReceiver<trust_dns_https::HttpsSerialResponse>),
    ProtoError(Option<proto::error::ProtoError>),
}

impl Future for ConnectionHandleResponseInner {
    type Item = DnsResponse;
    type Error = proto::error::ProtoError;

    fn poll(&mut self) -> Poll<Self::Item, Self::Error> {
        use self::ConnectionHandleResponseInner::*;

        trace!("polling response inner");
        loop {
            *self = match self {
                // we still need to check the connection
                ConnectAndRequest {
                    ref conn,
                    ref mut request,
                } => match conn.0.lock() {
                    Ok(mut c) => c.send(request.take().expect("already sent request?")),
                    Err(e) => ProtoError(Some(proto::error::ProtoError::from(e))),
                },
                Udp(ref mut resp) => return resp.poll(),
                Tcp(ref mut resp) => return resp.poll(),
                #[cfg(feature = "dns-over-https")]
                Https(ref mut https) => return https.poll(),
                ProtoError(ref mut e) => {
                    return Err(e.take().expect("futures cannot be polled once complete"))
                }
            };

            // ok, connected, loop around and use poll the actual send request
        }
    }
}

/// A future response from a DNS request.
#[must_use = "futures do nothing unless polled"]
pub struct ConnectionHandleResponse(ConnectionHandleResponseInner);

impl Future for ConnectionHandleResponse {
    type Item = DnsResponse;
    type Error = proto::error::ProtoError;

    fn poll(&mut self) -> Poll<Self::Item, Self::Error> {
        self.0.poll()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
    use std::thread;
    use std::time::Instant;

    use futures::Future;
    use tokio::runtime::current_thread::Runtime;
    use tokio::timer::Delay;

    use proto::op::{Message, MessageType};
    use proto::xfer::{DnsHandle, DnsRequest, DnsRequestOptions};

    use super::*;
    use config::{NameServerConfig, Protocol, ResolverOpts};

    #[test]
    fn requests_sharing_a_failed_connect_get_errors() {
        let config = NameServerConfig {
            socket_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 53),
            protocol: Protocol::Udp,
            tls_dns_name: None,
        };
        let mut handle = StandardConnection.new_connection(&config, &ResolverOpts::default());
        let mut other = handle.clone();
        let request = || DnsRequest::new(Message::new(), DnsRequestOptions::default());

        // both requests wait on the same not-yet-made connection
        let first = handle.send(request());
        let second = other.send(request());

        // waiting on a plain thread leaves no default executor, so connecting fails to spawn
        // the connection's background task; the request that comes second must get an error,
        // not a panic on the slot the first one emptied
        assert!(first.wait().is_err());
        assert!(second.wait().is_err());
    }

    #[test]
    fn a_connection_whose_task_has_ended_is_made_again() {
        // a name server on this host that answers two queries, each with the query itself
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let config = NameServerConfig {
            socket_addr: server.local_addr().unwrap(),
            protocol: Protocol::Udp,
            tls_dns_name: None,
        };
        let server = thread::spawn(move || {
            let mut buf = [0_u8; 512];
            for _ in 0..2 {
                let (len, src) = server.recv_from(&mut buf).expect("no query arrived");
                let mut message = Message::from_vec(&buf[..len]).unwrap();
                message.set_message_type(MessageType::Response);
                server.send_to(&message.to_vec().unwrap(), src).unwrap();
            }
        });

        let mut handle = StandardConnection.new_connection(&config, &ResolverOpts::default());
        let request = || DnsRequest::new(Message::new(), DnsRequestOptions::default());

        // the first query connects, which spawns the connection's task on this runtime
        let mut runtime = Runtime::new().unwrap();
        runtime
            .block_on(handle.send(request()))
            .expect("first query");
        // dropping the runtime ends that task, as a peer closing the connection does
        drop(runtime);

        let mut runtime = Runtime::new().unwrap();
        runtime
            .block_on(handle.send(request()))
            .expect("query after the connection ended");
        server.join().expect("the server answers both queries");
    }

    #[test]
    fn a_connection_the_peer_closed_is_made_again() {
        // a name server on this host that answers one query per connection, with the query
        // itself, and then closes that connection
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let config = NameServerConfig {
            socket_addr: server.local_addr().unwrap(),
            protocol: Protocol::Tcp,
            tls_dns_name: None,
        };
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = server.accept().expect("no connection arrived");
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut len = [0_u8; 2];
                stream.read_exact(&mut len).expect("no query arrived");
                let mut buf = vec![0_u8; usize::from(u16::from_be_bytes(len))];
                stream.read_exact(&mut buf).unwrap();
                let mut message = Message::from_vec(&buf).unwrap();
                message.set_message_type(MessageType::Response);
                stream.write_all(&len).unwrap();
                stream.write_all(&message.to_vec().unwrap()).unwrap();
            }
        });

        let mut handle = StandardConnection.new_connection(&config, &ResolverOpts::default());
        let request = || DnsRequest::new(Message::new(), DnsRequestOptions::default());
        let mut runtime = Runtime::new().unwrap();
        runtime
            .block_on(handle.send(request()))
            .expect("first query");

        // let the connection's task see that the peer closed, which ends it
        let has_ended = |handle: &ConnectionHandle| match *handle.0.lock().unwrap() {
            ConnectionHandleInner::Connected { ref conn, .. } => conn.is_closed(),
            ConnectionHandleInner::Connect(_) => panic!("the first query connected"),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !has_ended(&handle) {
            assert!(Instant::now() < deadline, "the closed connection never ended");
            runtime
                .block_on(Delay::new(Instant::now() + Duration::from_millis(10)))
                .unwrap();
        }

        runtime
            .block_on(handle.send(request()))
            .expect("query after the peer closed the connection");
        server.join().expect("the server answers on both connections");
    }
}
