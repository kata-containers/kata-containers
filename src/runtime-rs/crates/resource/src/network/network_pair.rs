// Copyright (c) 2019-2022 Alibaba Cloud
// Copyright (c) 2019-2022 Ant Group
//
// SPDX-License-Identifier: Apache-2.0
//

use std::{convert::TryFrom, sync::Arc};

use anyhow::{anyhow, Context, Result};
use futures::stream::TryStreamExt;
use netlink_packet_route::link::NetkitMode;
use rtnetlink::LinkUnspec;

use super::{
    network_model,
    utils::{self, address::Address, link},
};

const TAP_SUFFIX: &str = "_kata";

#[derive(Default, Debug, Clone)]
pub struct NetworkInterface {
    pub name: String,
    pub hard_addr: String,
    pub addrs: Vec<Address>,
}

#[derive(Default, Debug)]
pub struct TapInterface {
    pub id: String,
    pub name: String,
    pub tap_iface: NetworkInterface,
}
#[derive(Debug)]
pub struct NetworkPair {
    pub tap: TapInterface,
    pub virt_iface: NetworkInterface,
    pub model: Arc<dyn network_model::NetworkModel>,
    pub network_qos: bool,
    /// Number of virtio queue pairs (each pair = 1 RX + 1 TX).
    /// Derived from `network_queues` in the hypervisor TOML config.
    pub network_queues: usize,
}

impl NetworkPair {
    pub(crate) async fn new(
        handle: &rtnetlink::Handle,
        idx: u32,
        name: &str,
        model: &str,
        queues: usize,
    ) -> Result<Self> {
        // Ensure that the queues >= 1
        let queues = queues.max(1);
        let unique_id = kata_sys_util::rand::UUID::new();
        let model = network_model::new(model).context("new network model")?;
        let tap_iface_name = format!("tap{idx}{TAP_SUFFIX}");
        let virt_iface_name = if name.is_empty() {
            format!("eth{idx}")
        } else {
            String::from(name)
        };
        let tap_link = create_link(handle, &tap_iface_name, queues)
            .await
            .context("create link")?;

        // The TAP exists from here on and nothing records it yet, so a step
        // that fails must take it back out rather than leak it to the
        // namespace with no object naming it.
        let built = async {
            let virt_link = get_link_by_name(handle, virt_iface_name.as_str())
                .await
                .context("get link by name")?;
            // A netkit device in L3 mode has no MAC address. It needs IP
            // routing instead of L2 bridging, which is not implemented.
            if virt_link.netkit_mode() == Some(NetkitMode::L3) {
                return Err(anyhow!(
                    "device {} is in netkit L3 mode, which is not supported: use netkit L2 mode or a veth device",
                    virt_iface_name
                ));
            }

            let mut virt_addr_msg_list = handle
                .address()
                .get()
                .set_link_index_filter(virt_link.attrs().index)
                .execute();

            let mut virt_address = vec![];
            while let Some(addr_msg) = virt_addr_msg_list.try_next().await? {
                let addr = Address::try_from(addr_msg).context("get address from msg")?;
                virt_address.push(addr);
            }

            // Save the veth MAC address to the TAP so that it can later be used
            // to build the hypervisor command line. This MAC address has to be
            // the one inside the VM in order to avoid any firewall issues. The
            // bridge created by the network plugin on the host actually expects
            // to see traffic from this MAC address and not another one.
            let tap_hard_addr =
                utils::get_mac_addr(&virt_link.attrs().hardware_addr).context("get mac addr")?;

            // Save the TAP Mac address to the virt_iface so that it can later updated
            // the guest's gateway IP's mac as this TAP device. This MAC address has
            // to be inside the VM in order to the network reach to the gateway.
            let virt_hard_addr =
                utils::get_mac_addr(&tap_link.attrs().hardware_addr).context("get mac addr")?;

            handle
                .link()
                .set(
                    LinkUnspec::new_with_index(tap_link.attrs().index)
                        .mtu(virt_link.attrs().mtu)
                        .build(),
                )
                .execute()
                .await
                .context("set link mtu")?;

            handle
                .link()
                .set(
                    LinkUnspec::new_with_index(tap_link.attrs().index)
                        .up()
                        .build(),
                )
                .execute()
                .await
                .context("set link up")?;

            Ok::<_, anyhow::Error>((virt_address, tap_hard_addr, virt_hard_addr))
        }
        .await;

        let (virt_address, tap_hard_addr, virt_hard_addr) = match built {
            Ok(built) => built,
            Err(e) => {
                if let Err(del_err) = delete_link_by_name(handle, &tap_iface_name).await {
                    warn!(
                        sl!(),
                        "failed to remove the tap {} of a failed pair: {:#}",
                        tap_iface_name,
                        del_err
                    );
                }
                return Err(e);
            }
        };

        let net_pair = NetworkPair {
            tap: TapInterface {
                id: String::from(&unique_id),
                name: format!("br{idx}{TAP_SUFFIX}"),
                tap_iface: NetworkInterface {
                    name: tap_iface_name,
                    hard_addr: tap_hard_addr,
                    ..Default::default()
                },
            },
            virt_iface: NetworkInterface {
                name: virt_iface_name,
                hard_addr: virt_hard_addr,
                addrs: virt_address,
            },
            model,
            network_qos: false,
            network_queues: queues,
        };

        Ok(net_pair)
    }

    pub(crate) async fn add_network_model(&self) -> Result<()> {
        let model = self.model.clone();
        model.add(self).await.context("add")?;
        Ok(())
    }

    pub(crate) async fn del_network_model(&self) -> Result<()> {
        let model = self.model.clone();
        model.del(self).await.context("del")?;
        Ok(())
    }

    /// Delete the persistent TAP new() created. The caller must be inside
    /// the network namespace the TAP was made in. A TAP that is already
    /// gone is fine, so a retry succeeds.
    pub(crate) async fn remove_created_tap(&self) -> Result<()> {
        let (connection, handle, _) =
            rtnetlink::new_connection().context("new netlink connection")?;
        let thread_handler = tokio::spawn(connection);
        scopeguard::defer!({
            thread_handler.abort();
        });
        delete_link_by_name(&handle, &self.tap.tap_iface.name).await
    }
}

/// The names of the links Kata made in the current network namespace. Every
/// link Kata creates there is `tap<idx>` or `br<idx>` plus [`TAP_SUFFIX`], a
/// name fixed before the link exists, in a namespace that belongs to one
/// live sandbox at a time (two would collide on the names): the names are
/// the record, and anything else, a user's own `*_kata` interface included,
/// is not Kata's to touch. The one case the names cannot tell apart is a
/// caller reusing a namespace across a dead sandbox and a live one; the dead
/// one's sweep then takes the live one's links, a limit of naming-as-record.
pub(crate) async fn kata_link_names(handle: &rtnetlink::Handle) -> Result<Vec<String>> {
    let mut links = handle.link().get().execute();
    let mut names = vec![];
    while let Some(msg) = links.try_next().await.context("list links")? {
        let link = link::get_link_from_message(msg);
        let name = link.attrs().name.clone();
        if is_kata_link_name(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

/// Whether the name is one [`NetworkPair::new`] generates: `tap<idx>` or
/// `br<idx>` plus [`TAP_SUFFIX`], nothing looser.
fn is_kata_link_name(name: &str) -> bool {
    name.strip_suffix(TAP_SUFFIX)
        .and_then(|stem| stem.strip_prefix("tap").or_else(|| stem.strip_prefix("br")))
        .is_some_and(|idx| !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()))
}

/// Delete a link by name, treating an absent link as already deleted.
pub(crate) async fn delete_link_by_name(handle: &rtnetlink::Handle, name: &str) -> Result<()> {
    let mut links = handle.link().get().match_name(name.to_string()).execute();
    let link = match links.try_next().await {
        Ok(Some(msg)) => link::get_link_from_message(msg),
        // rtnetlink reports a name that matches nothing as a netlink error,
        // not as an empty stream. Any other error says nothing about the
        // link, so it must not count as the link being gone.
        Ok(None) => return Ok(()),
        Err(rtnetlink::Error::NetlinkError(msg))
            if msg
                .code
                .is_some_and(|c| c.get() == -libc::ENODEV || c.get() == -libc::ENOENT) =>
        {
            return Ok(())
        }
        Err(e) => return Err(e).with_context(|| format!("look up link {name}")),
    };
    handle
        .link()
        .del(link.attrs().index)
        .execute()
        .await
        .with_context(|| format!("delete link {name}"))
}

pub async fn create_link(
    handle: &rtnetlink::Handle,
    name: &str,
    queues: usize,
) -> Result<Box<dyn link::Link>> {
    link::create_link(name, link::LinkType::Tap, queues)?;

    let link = get_link_by_name(handle, name)
        .await
        .context("get link by name")?;

    let base = link.attrs();
    if base.master_index != 0 {
        handle
            .link()
            .set(
                LinkUnspec::new_with_index(base.index)
                    .controller(base.master_index)
                    .build(),
            )
            .execute()
            .await
            .context("set index")?;
    }
    Ok(link)
}

pub async fn get_link_by_name(
    handle: &rtnetlink::Handle,
    name: &str,
) -> Result<Box<dyn link::Link>> {
    let mut link_msg_list = handle.link().get().match_name(name.to_string()).execute();
    let msg = if let Some(msg) = link_msg_list.try_next().await? {
        msg
    } else {
        return Err(anyhow!("failed to find link by name {}", name));
    };

    Ok(link::get_link_from_message(msg))
}

#[cfg(test)]
mod tests {
    use scopeguard::defer;

    use super::*;
    use crate::network::network_model::TC_FILTER_NET_MODEL_STR;
    use test_utils::skip_if_not_root;
    use utils::link::net_test_utils::delete_link;

    #[test]
    fn only_generated_names_count_as_kata_links() {
        for name in ["tap0_kata", "br0_kata", "tap17_kata"] {
            assert!(is_kata_link_name(name), "{}", name);
        }
        // A user's own *_kata interface is not Kata's to sweep.
        for name in ["vpn_kata", "_kata", "tap_kata", "br1a_kata", "tap0_kata0"] {
            assert!(!is_kata_link_name(name), "{}", name);
        }
    }

    #[actix_rt::test]
    async fn a_failed_lookup_is_not_a_deleted_link() {
        let (connection, handle, _) = rtnetlink::new_connection().unwrap();
        // With the IO task never spawned, every request fails without saying
        // anything about the link. That must not count as a deletion.
        drop(connection);
        assert!(delete_link_by_name(&handle, "kata-test-absent")
            .await
            .is_err());
    }

    // this ut tests create_link() and get_link_by_name()
    #[actix_rt::test]
    async fn test_utils() {
        skip_if_not_root!();

        if let Ok((conn, handle, _)) =
            rtnetlink::new_connection().context("failed to create netlink connection")
        {
            let thread_handler = tokio::spawn(conn);
            defer!({
                thread_handler.abort();
            });

            assert!(create_link(&handle, "kata_test_1", 2).await.is_ok());
            assert!(create_link(&handle, "kata_test_2", 3).await.is_ok());
            assert!(create_link(&handle, "kata_test_3", 4).await.is_ok());

            assert!(get_link_by_name(&handle, "kata_test_1").await.is_ok());
            assert!(get_link_by_name(&handle, "kata_test_2").await.is_ok());
            assert!(get_link_by_name(&handle, "kata_test_3").await.is_ok());

            assert!(delete_link(&handle, "kata_test_1").await.is_ok());
            assert!(delete_link(&handle, "kata_test_2").await.is_ok());
            assert!(delete_link(&handle, "kata_test_3").await.is_ok());

            assert!(get_link_by_name(&handle, "kata_test_1").await.is_err());
            assert!(get_link_by_name(&handle, "kata_test_2").await.is_err());
            assert!(get_link_by_name(&handle, "kata_test_3").await.is_err());
        }
    }

    #[actix_rt::test]
    async fn test_network_pair() {
        let idx = 123456;
        let virt_iface_name = format!("eth{}", idx);
        let tap_name = format!("tap{}{}", idx, TAP_SUFFIX);
        let queues = 2;
        let model = TC_FILTER_NET_MODEL_STR;

        skip_if_not_root!();

        if let Ok((conn, handle, _)) =
            rtnetlink::new_connection().context("failed to create netlink connection")
        {
            let thread_handler = tokio::spawn(conn);
            defer!({
                thread_handler.abort();
            });
            // the network pair has not been created
            assert!(get_link_by_name(&handle, virt_iface_name.as_str())
                .await
                .is_err());

            // mock containerd to create one end of the network pair
            assert!(create_link(&handle, virt_iface_name.as_str(), queues)
                .await
                .is_ok());

            if let Ok(_pair) = NetworkPair::new(&handle, idx, "", model, queues).await {
                // the pair is created, we can find the two ends of network pair
                assert!(get_link_by_name(&handle, virt_iface_name.as_str())
                    .await
                    .is_ok());
                assert!(get_link_by_name(&handle, tap_name.as_str()).await.is_ok());

                //delete the link created in test
                assert!(delete_link(&handle, virt_iface_name.as_str()).await.is_ok());
                assert!(delete_link(&handle, tap_name.as_str()).await.is_ok());
            }
        }
    }

    // Creates a netkit pair whose primary end is `name`. Returns false when
    // the kernel cannot create netkit devices, so that the caller can skip.
    async fn add_netkit(
        handle: &rtnetlink::Handle,
        name: &str,
        peer: &str,
        mode: NetkitMode,
    ) -> bool {
        let link = rtnetlink::LinkNetkit::new(name, peer, mode).build();
        match handle.link().add(link).execute().await {
            Ok(()) => true,
            Err(e) => {
                eprintln!("skipped: cannot create a netkit device: {e}");
                false
            }
        }
    }

    #[actix_rt::test]
    async fn test_netkit_l2_network_pair() {
        let idx = 123457;
        let virt_iface_name = format!("eth{}", idx);
        let peer_name = format!("nk{}", idx);
        let tap_name = format!("tap{}{}", idx, TAP_SUFFIX);

        skip_if_not_root!();

        let (conn, handle, _) = rtnetlink::new_connection().unwrap();
        let thread_handler = tokio::spawn(conn);
        defer!({
            thread_handler.abort();
        });

        if !add_netkit(&handle, &virt_iface_name, &peer_name, NetkitMode::L2).await {
            return;
        }

        let virt_link = get_link_by_name(&handle, &virt_iface_name).await.unwrap();
        assert_eq!(virt_link.r#type(), "netkit");
        assert_eq!(virt_link.netkit_mode(), Some(NetkitMode::L2));
        let virt_mac = utils::get_mac_addr(&virt_link.attrs().hardware_addr).unwrap();

        let pair = NetworkPair::new(&handle, idx, "", TC_FILTER_NET_MODEL_STR, 1).await;

        let tap_found = get_link_by_name(&handle, &tap_name).await.is_ok();
        if tap_found {
            assert!(delete_link(&handle, &tap_name).await.is_ok());
        }
        assert!(delete_link(&handle, &virt_iface_name).await.is_ok());

        let pair = pair.unwrap();
        assert!(tap_found);
        // The VM takes the MAC address of the netkit device.
        assert_eq!(pair.tap.tap_iface.hard_addr, virt_mac);
    }

    #[actix_rt::test]
    async fn test_netkit_l3_network_pair_is_rejected() {
        let idx = 123458;
        let virt_iface_name = format!("eth{}", idx);
        let peer_name = format!("nk{}", idx);
        let tap_name = format!("tap{}{}", idx, TAP_SUFFIX);

        skip_if_not_root!();

        let (conn, handle, _) = rtnetlink::new_connection().unwrap();
        let thread_handler = tokio::spawn(conn);
        defer!({
            thread_handler.abort();
        });

        if !add_netkit(&handle, &virt_iface_name, &peer_name, NetkitMode::L3).await {
            return;
        }

        let pair = NetworkPair::new(&handle, idx, "", TC_FILTER_NET_MODEL_STR, 1).await;

        let tap_found = get_link_by_name(&handle, &tap_name).await.is_ok();
        if tap_found {
            assert!(delete_link(&handle, &tap_name).await.is_ok());
        }
        assert!(delete_link(&handle, &virt_iface_name).await.is_ok());

        let err = pair.unwrap_err().to_string();
        assert!(err.contains("netkit L3 mode"), "unexpected error: {}", err);
        // Nothing is left behind.
        assert!(!tap_found);
    }
}
