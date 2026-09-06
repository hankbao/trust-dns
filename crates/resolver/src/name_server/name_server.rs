// Copyright 2015-2019 Benjamin Fry <benjaminfry@me.com>
//
// Licensed under the Apache License, Version 2.0, <LICENSE-APACHE or
// http://apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. This file may not be
// copied, modified, or distributed except according to those terms.

use std::cmp::Ordering;
use std::fmt::{self, Debug, Formatter};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures::{future, Future};

use proto::error::{ProtoError, ProtoResult};
#[cfg(feature = "mdns")]
use proto::multicast::MDNS_IPV4;
use proto::op::ResponseCode;
use proto::xfer::{DnsHandle, DnsRequest, DnsResponse};

#[cfg(feature = "mdns")]
use config::Protocol;
use config::{NameServerConfig, ResolverOpts};
use name_server::NameServerState;
use name_server::NameServerStats;
use name_server::{ConnectionHandle, ConnectionProvider, StandardConnection};

/// Specifies the details of a remote NameServer used for lookups
#[derive(Clone)]
pub struct NameServer<C: DnsHandle, P: ConnectionProvider<ConnHandle = C>> {
    config: NameServerConfig,
    options: ResolverOpts,
    // shared by every clone, so the connection a query establishes outlives that query
    client: Arc<Mutex<Option<C>>>,
    state: Arc<NameServerState>,
    stats: Arc<NameServerStats>,
    conn_provider: P,
}

impl<C: DnsHandle, P: ConnectionProvider<ConnHandle = C>> Debug for NameServer<C, P> {
    fn fmt(&self, f: &mut Formatter) -> Result<(), fmt::Error> {
        write!(f, "config: {:?}, options: {:?}", self.config, self.options)
    }
}

impl NameServer<ConnectionHandle, StandardConnection> {
    pub fn new(config: NameServerConfig, options: ResolverOpts) -> Self {
        Self::new_with_provider(config, options, StandardConnection)
    }
}

impl<C: DnsHandle, P: ConnectionProvider<ConnHandle = C>> NameServer<C, P> {
    pub fn new_with_provider(
        config: NameServerConfig,
        options: ResolverOpts,
        conn_provider: P,
    ) -> NameServer<C, P> {
        NameServer {
            config,
            options,
            client: Arc::new(Mutex::new(None)),
            state: Arc::new(NameServerState::init(None)),
            stats: Arc::new(NameServerStats::default()),
            conn_provider,
        }
    }

    #[doc(hidden)]
    pub fn from_conn(
        config: NameServerConfig,
        options: ResolverOpts,
        client: C,
        conn_provider: P,
    ) -> NameServer<C, P> {
        NameServer {
            config,
            options,
            client: Arc::new(Mutex::new(Some(client))),
            state: Arc::new(NameServerState::init(None)),
            stats: Arc::new(NameServerStats::default()),
            conn_provider,
        }
    }

    /// Returns a handle to the client shared by every clone of this NameServer.
    ///
    /// If there is no connection yet, or it is in a failed state, a new one is established
    /// first and stored for the other clones to reuse.
    fn connected_client(&self) -> ProtoResult<C> {
        // a poisoned lock only means another clone panicked while connecting; the slot still
        // holds either nothing or a usable client, so recover the guard and carry on
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());

        // if this is in a failure state
        if self.state.is_failed() || client.is_none() {
            debug!("reconnecting: {:?}", self.config);

            // reset the shared state in place so every clone sees the new connection
            // TODO: we need the local EDNS options
            self.state.reinit(None);

            // establish a new connection
            *client = Some(
                self.conn_provider
                    .new_connection(&self.config, &self.options),
            );
        }

        Ok((*client)
            .clone()
            .expect("bad state, client should be connected"))
    }
}

impl<C, P> DnsHandle for NameServer<C, P>
where
    C: DnsHandle,
    P: ConnectionProvider<ConnHandle = C>,
{
    type Response = Box<dyn Future<Item = DnsResponse, Error = ProtoError> + Send>;

    fn is_verifying_dnssec(&self) -> bool {
        self.options.validate
    }

    // TODO: there needs to be some way of customizing the connection based on EDNS options from the server side...
    fn send<R: Into<DnsRequest>>(&mut self, request: R) -> Self::Response {
        let distrust_nx_responses = self.options.distrust_nx_responses;

        // grab a reference to the stats for this NameServer
        let stats1 = self.stats.clone();
        let stats2 = self.stats.clone();
        let state1 = self.state.clone();
        let state2 = self.state.clone();

        // if state is failed, return future::err(), unless retry delay expired...
        let mut client = match self.connected_client() {
            Ok(client) => client,
            Err(e) => return Box::new(future::err(e)) as Self::Response,
        };

        Box::new(
            client
                .send(request)
                .and_then(move |response| {
                    // first we'll evaluate if the message succeeded
                    //   see https://github.com/bluejekyll/trust-dns/issues/606
                    //   TODO: there are probably other return codes from the server we may want to
                    //    retry on. We may also want to evaluate NoError responses that lack records as errors as well
                    if distrust_nx_responses {
                        if let ResponseCode::ServFail = response.response_code() {
                            let note = "Nameserver responded with SERVFAIL";
                            debug!("{}", note);
                            return future::err(ProtoError::from(note));
                        }
                    }

                    future::ok(response)
                })
                .and_then(move |response| {
                    // TODO: consider making message::take_edns...
                    let remote_edns = response.edns().cloned();

                    // take the remote edns options and store them
                    state1.establish(remote_edns);

                    // record the success
                    stats1.next_success();

                    future::ok(response)
                })
                .or_else(move |error| {
                    debug!("name_server connection failure: {}", error);

                    // this transitions the state to failure
                    state2.fail(Instant::now());

                    // recrod the failure
                    stats2.next_failure();

                    // These are connection failures, not lookup failures, that is handled in the resolver layer
                    future::err(error)
                }),
        )
    }
}

impl<C: DnsHandle, P: ConnectionProvider<ConnHandle = C>> Ord for NameServer<C, P> {
    /// Custom implementation of Ord for NameServer which incorporates the performance of the connection into it's ranking
    fn cmp(&self, other: &Self) -> Ordering {
        // if they are literally equal, just return
        if self == other {
            return Ordering::Equal;
        }

        // otherwise, run our evaluation to determine the next to be returned from the Heap
        //   this will prefer established connections, we should try other connections after
        //   some number to make sure that all are used. This is more important for when
        //   letency is started to be used.
        match self
            .state
            .cmp(&other.state)
        {
            Ordering::Equal => (),
            o => {
                return o;
            }
        }

        self.stats.cmp(&other.stats)
    }
}

impl<C: DnsHandle, P: ConnectionProvider<ConnHandle = C>> PartialOrd for NameServer<C, P> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<C: DnsHandle, P: ConnectionProvider<ConnHandle = C>> PartialEq for NameServer<C, P> {
    /// NameServers are equal if the config (connection information) are equal
    fn eq(&self, other: &Self) -> bool {
        self.config == other.config
    }
}

impl<C: DnsHandle, P: ConnectionProvider<ConnHandle = C>> Eq for NameServer<C, P> {}

// TODO: once IPv6 is better understood, also make this a binary keep.
#[cfg(feature = "mdns")]
pub(crate) fn mdns_nameserver<C, P>(options: ResolverOpts, conn_provider: P) -> NameServer<C, P>
where
    C: DnsHandle,
    P: ConnectionProvider<ConnHandle = C>,
{
    let config = NameServerConfig {
        socket_addr: *MDNS_IPV4,
        protocol: Protocol::Mdns,
        tls_dns_name: None,
    };
    NameServer::new_with_provider(config, options, conn_provider)
}

#[cfg(test)]
mod tests {
    extern crate env_logger;

    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use futures::future;
    use tokio::runtime::current_thread::Runtime;

    use proto::op::{Message, Query, ResponseCode};
    use proto::rr::{Name, RecordType};
    use proto::xfer::{DnsHandle, DnsRequestOptions};

    use super::*;
    use config::Protocol;

    /// Counts connections and can be told to make every send fail.
    #[derive(Clone, Default)]
    struct CountingProvider {
        connections: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    }

    impl ConnectionProvider for CountingProvider {
        type ConnHandle = MockClient;

        fn new_connection(&self, _: &NameServerConfig, _: &ResolverOpts) -> MockClient {
            self.connections.fetch_add(1, Ordering::SeqCst);
            MockClient {
                fail: self.fail.clone(),
            }
        }
    }

    #[derive(Clone)]
    struct MockClient {
        fail: Arc<AtomicBool>,
    }

    impl DnsHandle for MockClient {
        type Response = Box<dyn Future<Item = DnsResponse, Error = ProtoError> + Send>;

        fn send<R: Into<DnsRequest>>(&mut self, _: R) -> Self::Response {
            if self.fail.load(Ordering::SeqCst) {
                Box::new(future::err(ProtoError::from("mock failure")))
            } else {
                Box::new(future::ok(Message::new().into()))
            }
        }
    }

    /// Queries through a fresh clone, the way the pool does for every request.
    fn lookup_via_clone(
        name_server: &NameServer<MockClient, CountingProvider>,
        io_loop: &mut Runtime,
    ) -> Result<DnsResponse, ProtoError> {
        let mut clone = name_server.clone();
        let name = Name::parse("www.example.com.", None).unwrap();
        io_loop.block_on(clone.lookup(
            Query::query(name, RecordType::A),
            DnsRequestOptions::default(),
        ))
    }

    #[test]
    fn clones_share_one_client() {
        let provider = CountingProvider::default();
        let config = NameServerConfig {
            socket_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 53),
            protocol: Protocol::Udp,
            tls_dns_name: None,
        };
        let name_server =
            NameServer::new_with_provider(config, ResolverOpts::default(), provider.clone());
        let mut io_loop = Runtime::new().unwrap();

        // two queries through two clones must not open two connections
        lookup_via_clone(&name_server, &mut io_loop).expect("first lookup");
        lookup_via_clone(&name_server, &mut io_loop).expect("second lookup");
        assert_eq!(provider.connections.load(Ordering::SeqCst), 1);

        // a failure is visible to every clone, so the next query reconnects exactly once
        provider.fail.store(true, Ordering::SeqCst);
        assert!(lookup_via_clone(&name_server, &mut io_loop).is_err());
        provider.fail.store(false, Ordering::SeqCst);
        lookup_via_clone(&name_server, &mut io_loop).expect("lookup after failure");
        lookup_via_clone(&name_server, &mut io_loop).expect("lookup after reconnect");
        assert_eq!(provider.connections.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_name_server() {
        env_logger::try_init().ok();

        let config = NameServerConfig {
            socket_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53),
            protocol: Protocol::Udp,
            tls_dns_name: None,
        };
        let mut io_loop = Runtime::new().unwrap();
        let name_server = future::lazy(|| {
            future::ok(NameServer::<_, StandardConnection>::new(
                config,
                ResolverOpts::default(),
            ))
        });

        let name = Name::parse("www.example.com.", None).unwrap();
        let response = io_loop
            .block_on(name_server.and_then(|mut name_server| {
                name_server.lookup(
                    Query::query(name.clone(), RecordType::A),
                    DnsRequestOptions::default(),
                )
            }))
            .expect("query failed");
        assert_eq!(response.response_code(), ResponseCode::NoError);
    }

    #[test]
    fn test_failed_name_server() {
        let mut options = ResolverOpts::default();
        options.timeout = Duration::from_millis(1); // this is going to fail, make it fail fast...
        let config = NameServerConfig {
            socket_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 252)), 252),
            protocol: Protocol::Udp,
            tls_dns_name: None,
        };
        let mut io_loop = Runtime::new().unwrap();
        let name_server =
            future::lazy(|| future::ok(NameServer::<_, StandardConnection>::new(config, options)));

        let name = Name::parse("www.example.com.", None).unwrap();
        assert!(io_loop
            .block_on(name_server.and_then(|mut name_server| name_server.lookup(
                Query::query(name.clone(), RecordType::A),
                DnsRequestOptions::default()
            )))
            .is_err());
    }
}
