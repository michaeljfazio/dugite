//! The only test of this file, for it lowers the limit on open files of the whole
//! process.
#![cfg(unix)]

mod common;

use common::{TestServer, HANG_GUARD};
use dugite_rpc::proto::v1beta::sync::sync_service_client::SyncServiceClient;
use dugite_rpc::proto::v1beta::sync::ReadTipRequest;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use tonic::transport::Endpoint;

fn set_limit(limit: libc::rlimit) {
    // SAFETY: setrlimit(2) reads the struct it is given.
    let result = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
}

#[tokio::test]
async fn the_server_goes_on_after_it_had_no_file_descriptor() {
    let server = TestServer::start(true).await;
    let client = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();

    let mut before = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit(2) fills the struct it is given.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) },
        0
    );
    // The lowest free descriptor is the one the next open would get.
    let probe = std::fs::File::open("/dev/null").unwrap();
    let free = probe.as_raw_fd() as libc::rlim_t;
    drop(probe);
    set_limit(libc::rlimit {
        rlim_cur: free,
        ..before
    });
    let error = std::fs::File::open("/dev/null").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EMFILE));

    client.connect(&server.addr.into()).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let ended = server.join.is_finished();
    set_limit(before);
    assert!(!ended, "the server ended when `accept` failed");

    let start = Instant::now();
    loop {
        let endpoint = Endpoint::from_shared(format!("http://{}", server.addr)).unwrap();
        if let Ok(channel) = endpoint.connect().await {
            let mut client = SyncServiceClient::new(channel);
            let status = client
                .read_tip(ReadTipRequest::default())
                .await
                .unwrap_err();
            if status.code() == tonic::Code::Unimplemented {
                break;
            }
        }
        assert!(start.elapsed() < HANG_GUARD, "not served again");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    server.stop().await;
}
