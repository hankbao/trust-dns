//! A DNS socket that cannot be created because the process is out of file descriptors fails its
//! future with the OS error instead of aborting the process.

// `libc` is a dependency of this crate only on macOS, under the `bindif` feature.
#![cfg(all(feature = "bindif", target_os = "macos"))]

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use futures::{Async, Future};
use trust_dns_proto::tcp::TcpStream;
use trust_dns_proto::udp::UdpStream;

/// `bind_if` value that leaves the socket unbound to any interface.
const NO_BIND_IF: u32 = u32::max_value();

/// Lowers the soft descriptor limit to zero, so that no new descriptor can be created, and puts
/// the original limits back when dropped, also while unwinding from a failed assertion.
struct NoNewDescriptors {
    original: libc::rlimit,
}

impl NoNewDescriptors {
    fn install() -> Self {
        let mut original = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
            0,
            "getrlimit: {}",
            io::Error::last_os_error()
        );

        let lowered = libc::rlimit {
            rlim_cur: 0,
            rlim_max: original.rlim_max,
        };
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) },
            0,
            "setrlimit: {}",
            io::Error::last_os_error()
        );

        NoNewDescriptors { original }
    }
}

impl Drop for NoNewDescriptors {
    fn drop(&mut self) {
        let restored = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &self.original) };
        // Panicking while already unwinding would abort and hide the original failure.
        if restored != 0 && !std::thread::panicking() {
            panic!("setrlimit restore: {}", io::Error::last_os_error());
        }
    }
}

/// Polls `future` once: the socket-creation failure is reported on the first poll, before any
/// reactor is involved.
fn first_poll_error<F, T>(mut future: F, what: &str) -> io::Error
where
    F: Future<Item = T, Error = io::Error>,
{
    match future.poll() {
        Err(e) => e,
        Ok(Async::Ready(_)) => panic!("{}: created a socket with no descriptors left", what),
        Ok(Async::NotReady) => panic!("{}: did not report the socket-creation failure", what),
    }
}

// The descriptor limit is process-wide: every case runs in this one test so that no other test
// in this binary runs while the limit is lowered.
#[test]
fn socket_creation_failure_fails_the_future_with_the_os_error() {
    let v4: SocketAddr = "127.0.0.1:53".parse().unwrap();
    let v6: SocketAddr = "[::1]:53".parse().unwrap();

    let errors = {
        let _limit = NoNewDescriptors::install();

        let mut errors = Vec::new();
        for &name_server in &[v4, v6] {
            let (udp, _handle) = UdpStream::new(name_server, NO_BIND_IF);
            errors.push((format!("UDP {}", name_server), first_poll_error(udp, "UDP")));

            let (tcp, _handle) = TcpStream::<tokio::net::TcpStream>::with_timeout(
                name_server,
                Duration::from_secs(5),
                NO_BIND_IF,
            );
            errors.push((format!("TCP {}", name_server), first_poll_error(tcp, "TCP")));
        }
        errors
    };

    for (what, error) in errors {
        assert_eq!(
            error.raw_os_error(),
            Some(libc::EMFILE),
            "{}: {}",
            what,
            error
        );
    }
}
