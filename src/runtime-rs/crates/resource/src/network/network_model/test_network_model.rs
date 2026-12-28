// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::net::{IpAddr, Ipv4Addr};

    use anyhow::{ensure, Context, Result};
    use futures::TryStreamExt;
    use netlink_packet_route::{
        address::AddressAttribute,
        route::{RouteAddress, RouteAttribute},
        tc::{
            TcActionAttribute, TcActionMirrorOption, TcActionOption, TcAttribute,
            TcFilterU32Option, TcHandle, TcMirrorActionType, TcOption,
        },
    };
    use rtnetlink::{Handle, LinkUnspec, LinkVeth, RouteMessageBuilder};
    use scopeguard::defer;
    use test_utils::skip_if_not_root;

    use crate::network::{
        network_model::{
            l3_forwarding_model::fetch_index, L3_FORWARDING_NET_MODEL_STR, TC_FILTER_NET_MODEL_STR,
        },
        network_pair::NetworkPair,
    };

    const POD_ADDR: Ipv4Addr = Ipv4Addr::new(10, 244, 0, 8);
    const ROUTE_TABLE_LOCAL: u8 = 255;
    const TAP_ADDR: Ipv4Addr = Ipv4Addr::new(169, 254, 0, 1);

    /// Build a veth pair, bring both ends up, give the virt end an address, and return the
    /// virt end's index.
    ///
    /// The models operate on real links: `NetworkPair::new` looks the virt interface up by
    /// name, and the l3forwarding model refuses an interface with no addresses. So the pair
    /// has to exist, be up, and be addressed before the model runs.
    async fn create_virt(handle: &Handle, virt_name: &str) -> Result<u32> {
        let peer_name = format!("{}-peer", virt_name);

        handle
            .link()
            .add(LinkVeth::new(virt_name, &peer_name).build())
            .execute()
            .await
            .context("create veth pair")?;

        for name in [virt_name, peer_name.as_str()] {
            let index = fetch_index(handle, name)
                .await
                .with_context(|| format!("fetch index of {}", name))?;
            handle
                .link()
                .set(LinkUnspec::new_with_index(index).up().build())
                .execute()
                .await
                .with_context(|| format!("set {} up", name))?;
        }

        let virt_index = fetch_index(handle, virt_name)
            .await
            .context("fetch virt index")?;
        handle
            .address()
            .add(virt_index, IpAddr::V4(POD_ADDR), 24)
            .execute()
            .await
            .context("assign address to virt iface")?;

        Ok(virt_index)
    }

    /// Drive a network model through `add` and `del` on a fresh veth pair, and check what
    /// `add` set up.
    async fn exercise_model(handle: &Handle, model: &str, idx: u32, virt_name: &str) -> Result<()> {
        let virt_index = create_virt(handle, virt_name).await?;

        let net_pair = NetworkPair::new(handle, idx, virt_name, model, 2)
            .await
            .context("new network pair")?;
        let tap_name = net_pair.tap.tap_iface.name.clone();
        let tap_index = fetch_index(handle, &tap_name)
            .await
            .context("fetch tap index")?;

        net_pair
            .add_network_model()
            .await
            .context("add network model")?;
        if model == TC_FILTER_NET_MODEL_STR {
            for (name, index, peer) in [
                (virt_name, virt_index, tap_index),
                (tap_name.as_str(), tap_index, virt_index),
            ] {
                ensure!(
                    has_ingress_qdisc(handle, index).await?,
                    "add did not install an ingress qdisc on {}",
                    name
                );
                ensure!(
                    redirects_to(handle, index, peer).await?,
                    "add did not redirect the ingress of {} to its peer",
                    name
                );
            }
        } else {
            ensure!(
                has_address(handle, tap_index, TAP_ADDR, 32).await?,
                "add did not give {} its address",
                tap_name
            );
            ensure!(
                has_host_route(handle, POD_ADDR, tap_index).await?,
                "add did not route {} via {}",
                POD_ADDR,
                tap_name
            );
            ensure!(
                !has_local_route(handle, POD_ADDR, virt_index).await?,
                "add left the local route for {} on {}",
                POD_ADDR,
                virt_name
            );
            let proxy_arp =
                std::fs::read_to_string(format!("/proc/sys/net/ipv4/conf/{}/proxy_arp", tap_name))
                    .context("read proxy_arp")?;
            ensure!(
                proxy_arp.trim() == "1",
                "add did not enable proxy_arp on {}",
                tap_name
            );
        }

        net_pair
            .del_network_model()
            .await
            .context("del network model")?;

        Ok(())
    }

    /// Whether the interface has an ingress qdisc. A qdisc dump covers every interface in the
    /// namespace, so filter on the interface index and the ingress parent here.
    async fn has_ingress_qdisc(handle: &Handle, index: u32) -> Result<bool> {
        let mut qdiscs = handle.qdisc().get().execute();
        while let Some(qdisc) = qdiscs.try_next().await.context("dump qdiscs")? {
            if qdisc.header.index == index as i32 && qdisc.header.parent == TcHandle::INGRESS {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether an ingress filter of the interface redirects (not mirrors) to the interface
    /// `target`.
    async fn redirects_to(handle: &Handle, index: u32, target: u32) -> Result<bool> {
        let mut filters = handle
            .traffic_filter(index as i32)
            .get()
            .ingress()
            .execute();
        while let Some(filter) = filters.try_next().await.context("dump filters")? {
            let redirects = filter
                .attributes
                .iter()
                .filter_map(|a| match a {
                    TcAttribute::Options(options) => Some(options),
                    _ => None,
                })
                .flatten()
                .filter_map(|o| match o {
                    TcOption::U32(TcFilterU32Option::Action(actions)) => Some(actions),
                    _ => None,
                })
                .flatten()
                .flat_map(|action| &action.attributes)
                .filter_map(|a| match a {
                    TcActionAttribute::Options(options) => Some(options),
                    _ => None,
                })
                .flatten()
                .any(|o| {
                    matches!(o, TcActionOption::Mirror(TcActionMirrorOption::Parms(mirror))
                        if mirror.eaction == TcMirrorActionType::EgressRedir
                            && mirror.ifindex == target)
                });
            if redirects {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the interface has the given IPv4 address and prefix length.
    async fn has_address(handle: &Handle, index: u32, addr: Ipv4Addr, prefix: u8) -> Result<bool> {
        let mut addresses = handle
            .address()
            .get()
            .set_link_index_filter(index)
            .execute();
        while let Some(address) = addresses.try_next().await.context("dump addresses")? {
            let matches = address
                .attributes
                .iter()
                .any(|a| matches!(a, AddressAttribute::Address(IpAddr::V4(v4)) if *v4 == addr));
            if matches && address.header.prefix_len == prefix {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a /32 route to `addr` goes out of the interface.
    async fn has_host_route(handle: &Handle, addr: Ipv4Addr, index: u32) -> Result<bool> {
        let mut routes = handle
            .route()
            .get(RouteMessageBuilder::<Ipv4Addr>::new().build())
            .execute();
        while let Some(route) = routes.try_next().await.context("dump routes")? {
            let to_addr = route.attributes.iter().any(
                |a| matches!(a, RouteAttribute::Destination(RouteAddress::Inet(v4)) if *v4 == addr),
            );
            let via_index = route
                .attributes
                .iter()
                .any(|a| matches!(a, RouteAttribute::Oif(oif) if *oif == index));
            if to_addr && via_index && route.header.destination_prefix_length == 32 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the local routing table still has the route for `addr` on the interface, which
    /// would deliver traffic for it in the namespace instead of routing it to the tap.
    async fn has_local_route(handle: &Handle, addr: Ipv4Addr, index: u32) -> Result<bool> {
        let mut routes = handle
            .route()
            .get(
                RouteMessageBuilder::<Ipv4Addr>::new()
                    .table_id(ROUTE_TABLE_LOCAL as u32)
                    .build(),
            )
            .execute();
        while let Some(route) = routes.try_next().await.context("dump local routes")? {
            let to_addr = route.attributes.iter().any(
                |a| matches!(a, RouteAttribute::Destination(RouteAddress::Inet(v4)) if *v4 == addr),
            );
            let via_index = route
                .attributes
                .iter()
                .any(|a| matches!(a, RouteAttribute::Oif(oif) if *oif == index));
            if route.header.table == ROUTE_TABLE_LOCAL && to_addr && via_index {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Run a test scenario inside a throwaway network namespace, so the test does not create
    /// veth and tap devices on the host network.
    async fn run_in_netns<F, Fut>(ns_suffix: &str, scenario: F) -> Result<()>
    where
        F: FnOnce(Handle) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let ns_name = format!("kata-{}-{}", ns_suffix, std::process::id());
        // Removed explicitly below; this only runs if the scenario fails before that.
        let netns = scopeguard::guard(
            netns_rs::NetNs::new(&ns_name).context("create netns")?,
            |netns| {
                if let Err(err) = netns.remove() {
                    eprintln!("failed to remove netns {}: {}", ns_name, err);
                }
            },
        );

        let guard = kata_sys_util::netns::NetnsGuard::new(
            netns.path().to_str().context("netns path is not utf-8")?,
        )
        .context("enter netns")?;

        let (connection, handle, _) = rtnetlink::new_connection().context("new connection")?;
        let thread_handler = tokio::spawn(connection);
        defer!({
            thread_handler.abort();
        });

        let result = scenario(handle).await;

        drop(guard);
        // A scenario failure matters more than a failure to clean up after it.
        let removed = scopeguard::ScopeGuard::into_inner(netns)
            .remove()
            .context("remove netns");
        result.and(removed)
    }

    #[actix_rt::test]
    async fn test_tc_redirect_network() {
        skip_if_not_root!();
        run_in_netns("tcfilter", |handle| async move {
            exercise_model(&handle, TC_FILTER_NET_MODEL_STR, 1, "tcvirt").await
        })
        .await
        .expect("tc_filter network model");
    }

    #[actix_rt::test]
    async fn test_l3_redirect_network() {
        skip_if_not_root!();
        run_in_netns("l3fwd", |handle| async move {
            exercise_model(&handle, L3_FORWARDING_NET_MODEL_STR, 2, "l3virt").await
        })
        .await
        .expect("l3forwarding network model");
    }
}
