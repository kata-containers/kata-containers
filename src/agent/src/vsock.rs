// Copyright (c) 2026 Edgeless Systems GmbH
//
// SPDX-License-Identifier: Apache-2.0
//

use anyhow::{Context, Result};
use libc::{VMADDR_CID_ANY, VMADDR_CID_HOST, VMADDR_CID_LOCAL};
use tokio_vsock::SockAddr::Vsock;
use tokio_vsock::VsockListener;
use ttrpc::asynchronous::transport::Listener;

/// create_listener creates a socket listener on the given address.
///
/// This function treats VSOCK listeners special: connections to the agent API server are only
/// expected from the VM host, not from within the guest. Therefore, the returned listener drops
/// connection attempts if they didn't originate from the host (CID=2). However, this filter is
/// ommitted if the listening address is VMADDR_CID_LOCAL (1) - in that case, we assume that
/// local connections are desirable.
/// All other types of listening addresses are only used in testing and passed directly to ttRPC.
pub async fn create_listener(server_address: &str) -> Result<Listener> {
    if let Some(addr_port) = str::strip_prefix(server_address, "vsock://") {
        let (cid, port) = parse_vsock_address(addr_port).context("parsing VSOCK address")?;
        let mut l = VsockListener::bind(cid, port).context("binding server address")?;
        let l = Listener::new(async_stream::stream! {
            loop {
                match l.accept().await {
                    Ok((sock, Vsock(va))) => {
                        if va.0.svm_cid == VMADDR_CID_HOST || cid == VMADDR_CID_LOCAL {
                            yield Ok(sock)
                        } else {
                            drop(sock);
                            warn!(slog_scope::logger(), "dropping unauthorized connection"; "peer_cid" => format!("{:?}", va.cid()));
                        }
                    },
                    Ok((sock, addr)) => {
                        drop(sock);
                        warn!(slog_scope::logger(), "dropping unexpected connection (listening on vsock, connection is not vsock)"; "peer" => format!("{:?}", addr));
                    },
                    // Errors should pass through such that the ttRPC server sees them.
                    err => yield err.map(|(sock, _)| sock),
                }
            }
        });
        Ok(l)
    } else {
        Listener::bind(server_address).context("binding server address")
    }
}

fn parse_vsock_address(addr: &str) -> Result<(u32, u32)> {
    let (cid, port) =
        str::split_once(addr, ":").context("vsock address needs to be in the format CID:port")?;
    let port: u32 = port.parse().context("parsing port as u32")?;
    let cid: u32 = match cid {
        "-1" => Ok(VMADDR_CID_ANY),
        _ => cid.parse(),
    }
    .context("parsing CID as u32")?;
    Ok((cid, port))
}

pub(crate) fn is_host_vsock_peer(peer: &tokio_vsock::SockAddr) -> bool {
    matches!(
        peer,
        tokio_vsock::SockAddr::Vsock(addr) if addr.cid() == libc::VMADDR_CID_HOST
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_parse_vsock_address() {
        let cases = [
            ("-1:0", Some((VMADDR_CID_ANY, 0))),
            ("-1:1024", Some((VMADDR_CID_ANY, 1024))),
            ("0:0", Some((0, 0))),
            ("localhost:1024", None),
            ("3:1024", Some((3, 1024))),
            ("-1:http", None),
            ("4294967296:0", None),
            ("-1:4294967296", None),
        ];

        for (input, want) in cases {
            if let Some(want) = want {
                let got = parse_vsock_address(input).expect(input);
                assert_eq!(got, want)
            } else {
                assert!(parse_vsock_address(input).is_err());
            }
        }
    }

    #[test]
    fn guest_log_peer_must_be_host() {
        let host =
            tokio_vsock::SockAddr::Vsock(tokio_vsock::VsockAddr::new(libc::VMADDR_CID_HOST, 1));
        let local =
            tokio_vsock::SockAddr::Vsock(tokio_vsock::VsockAddr::new(libc::VMADDR_CID_LOCAL, 1));

        assert!(is_host_vsock_peer(&host));
        assert!(!is_host_vsock_peer(&local));
    }
}
