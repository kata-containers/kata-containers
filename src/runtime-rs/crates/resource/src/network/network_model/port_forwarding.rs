// Copyright (c) 2026 Microsoft Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use std::{fs, net::Ipv4Addr};

use anyhow::{anyhow, Context, Result};
use tokio::process::Command;

const IPV4_LOOPBACK: &str = "127.0.0.1/32";
const IPV4_LOOPBACK_CIDR: &str = "127.0.0.0/8";
const KATA_OUTPUT_CHAIN: &str = "KATA_PORTFW_OUTPUT";
const KATA_POSTROUTING_CHAIN: &str = "KATA_PORTFW_POSTRT";
const XTABLES_LOCK_WAIT_SECONDS: &str = "5";
pub(crate) const TAP_IPV4_ADDR: Ipv4Addr = Ipv4Addr::new(169, 254, 0, 1);

pub(crate) async fn configure_port_forwarding(
    tap_name: &str,
    pod_ipv4: Option<Ipv4Addr>,
    tap_ipv4: Ipv4Addr,
) {
    if let Some(pod_ip) = pod_ipv4 {
        if let Err(err) = configure_ipv4(tap_name, pod_ip, tap_ipv4).await {
            warn!(
                sl!(),
                "failed to configure IPv4 port-forward NAT; continuing without it: {}", err
            );
        }
    }
}

async fn configure_ipv4(tap_name: &str, pod_ip: Ipv4Addr, tap_ip: Ipv4Addr) -> Result<()> {
    let iptables = detect_iptables_binary().await?;
    let pod_cidr = format!("{pod_ip}/32");
    let tap_ip = tap_ip.to_string();
    let pod_ip = pod_ip.to_string();

    // Drop packets addressed to loopback on arrival, before reverse NAT for
    // port-forward replies or Ambient's DNS DNAT can set a loopback destination.
    run_iptables(
        iptables,
        &[
            "-t",
            "raw",
            "-I",
            "PREROUTING",
            "-i",
            tap_name,
            "-d",
            IPV4_LOOPBACK_CIDR,
            "-j",
            "DROP",
        ],
    )
    .await
    .context("guard loopback ingress from tap")?;

    run_iptables(iptables, &["-t", "nat", "-N", KATA_POSTROUTING_CHAIN]).await?;
    run_iptables(iptables, &["-t", "nat", "-N", KATA_OUTPUT_CHAIN]).await?;

    // Make replies from the guest routable back to the host-side pod
    // namespace. Install this before DNAT so a partial failure cannot leave
    // destination rewriting active without a valid reply path.
    run_iptables(
        iptables,
        &[
            "-t",
            "nat",
            "-A",
            KATA_POSTROUTING_CHAIN,
            "-s",
            IPV4_LOOPBACK,
            "-d",
            &pod_cidr,
            "-o",
            tap_name,
            "-p",
            "tcp",
            "-j",
            "SNAT",
            "--to-source",
            &tap_ip,
        ],
    )
    .await?;
    run_iptables(
        iptables,
        &[
            "-t",
            "nat",
            "-A",
            "POSTROUTING",
            "-j",
            KATA_POSTROUTING_CHAIN,
        ],
    )
    .await?;

    // containerd port-forward connects to localhost inside the pod network
    // namespace. Preserve the requested port while redirecting that
    // connection to the workload inside the guest.
    run_iptables(
        iptables,
        &[
            "-t",
            "nat",
            "-A",
            KATA_OUTPUT_CHAIN,
            "-s",
            IPV4_LOOPBACK,
            "-d",
            IPV4_LOOPBACK,
            "-p",
            "tcp",
            "-j",
            "DNAT",
            "--to-destination",
            &pod_ip,
        ],
    )
    .await?;
    run_iptables(
        iptables,
        &["-t", "nat", "-A", "OUTPUT", "-j", KATA_OUTPUT_CHAIN],
    )
    .await?;

    if let Err(err) = fs::write(
        format!("/proc/sys/net/ipv4/conf/{tap_name}/route_localnet"),
        "1",
    ) {
        run_iptables(
            iptables,
            &["-t", "nat", "-D", "OUTPUT", "-j", KATA_OUTPUT_CHAIN],
        )
        .await
        .with_context(|| format!("enable route localnet: {err}; remove port-forward DNAT jump"))?;
        return Err(err).context("enable route localnet");
    }

    Ok(())
}

async fn run_iptables(binary: &str, args: &[&str]) -> Result<()> {
    // Note that "-w" is a no-op for iptables-nft.
    let output = Command::new(binary)
        .args(["-w", XTABLES_LOCK_WAIT_SECONDS])
        .args(args)
        .output()
        .await
        .map_err(|err| anyhow!("failed to execute {binary}: {err}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "{} {} failed: {}",
            binary,
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

// Simplified version of what Istio does in
// https://github.com/istio/istio/blob/1ef2d93c3b1ba12922d2e8e1384e4ec7317a973f/tools/istio-iptables/pkg/dependencies/implementation.go#L179-L210
// In short, if "iptables-legacy" is available and has rules, use it.
// If "iptables-nft" is available, use it.
// If "iptables" (which symlinks to iptables-nft or iptables) is available, use it.
// Finally, fail.
// This error should be caught and logged, but should not be fatal.
async fn detect_iptables_binary() -> Result<&'static str> {
    let [legacy, plain, nft] = ["iptables-legacy", "iptables", "iptables-nft"];

    let legacy_output = probe_binary(legacy).await;
    if legacy_output.as_deref().is_some_and(has_rules) {
        return Ok(legacy);
    }

    let nft_output = probe_binary(nft).await;
    if nft_output.is_some() {
        return Ok(nft);
    }

    if probe_binary(plain).await.is_some() {
        return Ok(plain);
    }

    Err(anyhow!(
        "no usable IPv4 iptables binary found (tried {}, {}, {})",
        legacy,
        nft,
        plain
    ))
}

// Check if the output of iptablesxxx-save has any rules.
// Istio does the same heuristic.
// https://github.com/istio/istio/blob/1ef2d93c3b1ba12922d2e8e1384e4ec7317a973f/tools/istio-iptables/pkg/dependencies/implementation_linux.go#L140-L144
fn has_rules(output: &str) -> bool {
    output.matches('\n').count() >= 3
}

// We assume that iptablesxxx-save runs iff iptablesxxx is usable.
async fn probe_binary(binary: &'static str) -> Option<String> {
    let save_binary = format!("{binary}-save");
    match Command::new(save_binary).output().await {
        Ok(output) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::empty("", false)]
    #[case::one_line("*nat\n", false)]
    #[case::two_lines("*nat\nCOMMIT\n", false)]
    #[case::three_lines("*nat\n:PREROUTING ACCEPT [0:0]\nCOMMIT\n", true)]
    #[case::multi_rules(
        "# Generated by iptables-save\n*nat\n:POSTROUTING ACCEPT [0:0]\n-A POSTROUTING -j MASQUERADE\nCOMMIT\n",
        true
    )]
    fn test_has_rules(#[case] output: &str, #[case] expected: bool) {
        assert_eq!(has_rules(output), expected);
    }

    #[test]
    fn test_tap_ipv4_addr_is_link_local() {
        assert_eq!(TAP_IPV4_ADDR, Ipv4Addr::new(169, 254, 0, 1));
        assert!(TAP_IPV4_ADDR.is_link_local());
    }
}
