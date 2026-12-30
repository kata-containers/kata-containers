// Copyright (c) 2021 Kata Maintainers
//
// SPDX-License-Identifier: Apache-2.0
//

#[cfg(not(target_arch = "s390x"))]
use crate::linux_abi::{create_pci_root_bus_path, pcipath_from_dev_tree_path, SYSFS_DIR};
#[cfg(not(target_arch = "s390x"))]
use crate::{device::pcipath_to_sysfs, pci};
use anyhow::{anyhow, Context, Result};
use futures::{future, TryStreamExt};
use ipnetwork::{IpNetwork, Ipv4Network, Ipv6Network};
use netlink_packet_route::link::{LinkAttribute, LinkFlags, LinkMessage};
use netlink_packet_route::neighbour::NeighbourFlags;
use netlink_packet_route::route::{RouteHeader, RouteProtocol, RouteScope, RouteType};
use netlink_packet_route::{
    address::{AddressAttribute, AddressHeaderFlags, AddressMessage},
    route::RouteMetric,
};
use netlink_packet_route::{
    neighbour::NeighbourState,
    route::{RouteAddress, RouteAttribute, RouteMessage},
};
use nix::errno::Errno;
use protocols::types::{ARPNeighbor, IPAddress, IPFamily, Interface, Route};
use rtnetlink::{new_connection, IpVersion, LinkUnspec, RouteMessageBuilder};
use std::collections::HashMap;
use std::convert::{TryFrom, TryInto};
use std::fmt;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Deref;
use std::os::unix::fs::MetadataExt;
use std::str::{self, FromStr};
use std::time::Instant;

/// Search criteria to use when looking for a link in `find_link`.
#[derive(Clone, Copy)]
pub enum LinkFilter<'a> {
    /// Find by link name.
    Name(&'a str),
    /// Find by link index.
    Index(u32),
    /// Find by MAC address.
    Address(&'a str),
}

impl fmt::Display for LinkFilter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkFilter::Name(name) => write!(f, "Name: {name}"),
            LinkFilter::Index(idx) => write!(f, "Index: {idx}"),
            LinkFilter::Address(addr) => write!(f, "Address: {addr}"),
        }
    }
}

const ALL_RULE_FLAGS: NeighbourFlags = NeighbourFlags::all();

/// A filter to query addresses.
pub enum AddressFilter {
    /// Return addresses that belong to the given interface.
    LinkIndex(u32),
    /// Get addresses with the given prefix.
    #[allow(dead_code)]
    IpAddress(IpAddr),
}

#[derive(Debug, Default)]
struct LinkAddresses {
    // A new interface can reuse the ifindex of a deleted one.
    // Track its sysfs inode to avoid applying stale address state
    // to the replacement interface.
    inode: u64,
    managed: Vec<IpNetwork>,
    // A retry cannot rediscover guest aliases removed with their primary.
    pending: Vec<(IpNetwork, Address, Instant)>,
    temporary_hosts: Vec<AddressMessage>,
}

/// A high level wrapper for netlink (and `rtnetlink` crate) for use by the Agent's RPC.
/// It is expected to be consumed by the `AgentService`, so it operates with protobuf
/// structures directly for convenience.
#[derive(Debug)]
pub struct Handle {
    handle: rtnetlink::Handle,
    addresses: HashMap<u32, LinkAddresses>,
}

impl Handle {
    pub(crate) fn new() -> Result<Handle> {
        let (conn, handle, _) = new_connection()?;
        tokio::spawn(conn);

        Ok(Handle {
            handle,
            addresses: HashMap::new(),
        })
    }

    pub(crate) fn parse_interface_addresses(iface: &Interface) -> Result<Vec<IpNetwork>> {
        // Get whether the network stack has ipv6 enabled or disabled.
        let supports_ipv6_all = fs::read_to_string("/proc/sys/net/ipv6/conf/all/disable_ipv6")
            .map(|s| s.trim() == "0")
            .unwrap_or(false);
        let supports_ipv6_default =
            fs::read_to_string("/proc/sys/net/ipv6/conf/default/disable_ipv6")
                .map(|s| s.trim() == "0")
                .unwrap_or(false);
        let supports_ipv6 = supports_ipv6_default || supports_ipv6_all;

        // Collect supported addresses before changing the link.
        let mut ip_addresses = Vec::with_capacity(iface.IPAddresses.len());
        for ip_address in &iface.IPAddresses {
            let ip = IpAddr::from_str(ip_address.address())?;
            // Linux acknowledges 0.0.0.0 without installing a replacement address.
            if ip == Ipv4Addr::UNSPECIFIED {
                return Err(anyhow!("unspecified IPv4 address on {}", iface.name));
            }

            let mask = ip_address.mask().parse::<u8>()?;

            let net = IpNetwork::new(ip, mask)?;
            if !net.is_ipv4() && !supports_ipv6 {
                // If we're dealing with an ipv6 address, but the stack does not
                // support ipv6, skip adding it otherwise it will lead to an
                // error at the "CreatePodSandbox" time.
                continue;
            }

            ip_addresses.push(net);
        }

        Ok(ip_addresses)
    }

    pub async fn update_interface(
        &mut self,
        iface: &Interface,
        ip_addresses: &[IpNetwork],
    ) -> Result<()> {
        // The reliable way to find link is using hardware address
        // as filter. However, hardware filter might not be supported
        // by netlink, we may have to dump link list and then find the
        // target link. filter using name or family is supported, but
        // we cannot use that to find target link.
        // let's try if hardware address filter works. -_-
        //
        // A NIC captured in a VM template is the exception. VMMs without
        // device hot-plug -- e.g. Dragonball, whose virtio-mmio transport has
        // no native hot-plug -- cannot attach a fresh NIC to the restored VM
        // per pod, so the NIC is baked into the template. A pod restored from
        // that template keeps the template creator's MAC, frozen in the
        // snapshotted guest RAM, and can never be matched by this pod's MAC.
        // Fall back to finding the interface by its (stable) name and
        // retargeting it to the requested MAC, then look it up again. This
        // assumes a deterministic interface name (true for a single-NIC pod,
        // where both sides use "eth0").
        let link = match self
            .try_find_link(LinkFilter::Address(&iface.hwAddr))
            .await?
        {
            Some(link) => link,
            None => {
                self.set_link_mac_by_name(&iface.name, &iface.hwAddr)
                    .await?;
                self.find_link(LinkFilter::Address(&iface.hwAddr)).await?
            }
        };

        let index = link.index();
        let name = link.name();
        let update_addresses = !ip_addresses.is_empty() || self.addresses.contains_key(&index);
        if update_addresses {
            let inode =
                fs::metadata(format!("{}/{}", crate::linux_abi::SYSFS_NET_PATH, name))?.ino();
            let state = self.addresses.entry(index).or_default();
            if state.inode != inode {
                *state = LinkAddresses {
                    inode,
                    ..Default::default()
                };
            }
        }

        // Bring down interface if it is UP
        if link.is_up() {
            self.enable_link(index, false).await?;
        }

        if update_addresses {
            self.set_addresses(index, ip_addresses).await?;
        }

        // we need to update the link's interface name, thus we should rename the existed link whose name
        // is the same with the link's request name, otherwise, it would update the link failed with the
        // name conflicted.
        let mut new_link = None;
        if name != iface.name {
            if let Ok(link) = self.find_link(LinkFilter::Name(iface.name.as_str())).await {
                // Bring down interface if it is UP
                if link.is_up() {
                    self.enable_link(link.index(), false).await?;
                }

                // update the existing interface name with a temporary name, otherwise
                // it would failed to udpate this interface with an existing name.
                let link_name = link.name();
                let temp_name = link_name.clone() + "_temp";
                let msg = LinkUnspec::new_with_index(link.index())
                    .set_header(link.header.clone())
                    .name(temp_name.clone())
                    .build();
                self.handle
                    .link()
                    .change(msg)
                    .execute()
                    .await
                    .map_err(|err| {
                        anyhow!(
                            "Failed to rename interface {} to {}with error: {}",
                            link_name,
                            temp_name,
                            err
                        )
                    })?;

                new_link = Some(link);
            }
        }

        // Update link
        let link = self.find_link(LinkFilter::Address(&iface.hwAddr)).await?;
        let msg = LinkUnspec::new_with_index(link.index())
            .set_header(link.header.clone())
            .mtu(iface.mtu as _)
            .name(iface.name.clone())
            .arp(iface.raw_flags & libc::IFF_NOARP as u32 == 0)
            .up()
            .build();
        self.handle
            .link()
            .change(msg)
            .execute()
            .await
            .map_err(|err| {
                anyhow!(
                    "Failure in LinkSetRequest for interface {}: {}",
                    iface.name.as_str(),
                    err
                )
            })?;

        // swap the updated iface's name.
        if let Some(nlink) = new_link {
            let msg = LinkUnspec::new_with_index(nlink.index())
                .set_header(nlink.header.clone())
                .name(link.name())
                .up()
                .build();
            self.handle
                .link()
                .change(msg)
                .execute()
                .await
                .map_err(|err| {
                    anyhow!(
                        "Error swapping back interface name {} to {}: {}",
                        nlink.name().as_str(),
                        link.name(),
                        err
                    )
                })?;
        }

        Ok(())
    }

    pub async fn handle_localhost(&self) -> Result<()> {
        let link = self.find_link(LinkFilter::Name("lo")).await?;
        self.enable_link(link.index(), true).await?;
        Ok(())
    }

    #[cfg(not(target_arch = "s390x"))]
    pub fn netdev_name_from_pci_path(&self, dev_tree_path: &str) -> Result<Option<String>> {
        let (root_complex, pcipath) = pcipath_from_dev_tree_path(dev_tree_path)
            .with_context(|| format!("invalid PCI path for network interface: {dev_tree_path}"))?;
        let root_bus_sysfs = format!("{}{}", SYSFS_DIR, create_pci_root_bus_path(root_complex));
        let sysfs_rel_path = pcilib_to_sysfs_path(&root_bus_sysfs, &pcipath)?;
        let net_dir = format!("{root_bus_sysfs}{sysfs_rel_path}/net");

        let mut entries = match fs::read_dir(&net_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("failed to read net dir {net_dir}")),
        };

        if let Some(entry) = entries.next() {
            let entry = entry.with_context(|| format!("failed to read entry under {net_dir}"))?;
            let name = entry.file_name().into_string().map_err(|non_utf8| {
                anyhow!("non-UTF8 netdev name under {}: {:?}", net_dir, non_utf8)
            })?;
            return Ok(Some(name));
        }

        Ok(None)
    }

    pub async fn set_link_mac_by_name(&self, ifname: &str, mac: &str) -> Result<String> {
        let link = self.find_link(LinkFilter::Name(ifname)).await?;
        let prev_mac = link.address();
        if prev_mac.eq_ignore_ascii_case(mac) {
            return Ok(prev_mac);
        }

        let parsed_mac = parse_mac_address(mac)
            .with_context(|| format!("failed to parse MAC address: {mac}"))?;
        if link.is_up() {
            self.enable_link(link.index(), false).await?;
        }

        let msg = LinkUnspec::new_with_index(link.index())
            .set_header(link.header.clone())
            .address(parsed_mac.to_vec())
            .build();
        self.handle
            .link()
            .change(msg)
            .execute()
            .await
            .with_context(|| format!("failed to set MAC for interface {} to {}", ifname, mac))?;

        if link.is_up() {
            self.enable_link(link.index(), true).await?;
        }

        Ok(prev_mac)
    }

    /// Retireve available network interfaces.
    pub async fn list_interfaces(&self) -> Result<Vec<Interface>> {
        let mut list = Vec::new();

        let links = self.list_links().await?;

        for link in &links {
            let mut iface = Interface {
                name: link.name(),
                hwAddr: link.address(),
                mtu: link.mtu().unwrap_or(0),
                ..Default::default()
            };

            let ips = self
                .list_addresses(AddressFilter::LinkIndex(link.index()))
                .await?
                .into_iter()
                .map(|p| p.try_into())
                .collect::<Result<Vec<IPAddress>>>()?;

            iface.IPAddresses = ips;

            list.push(iface);
        }

        Ok(list)
    }

    async fn find_link(&self, filter: LinkFilter<'_>) -> Result<Link> {
        self.try_find_link(filter)
            .await?
            .ok_or_else(|| anyhow!("Link not found ({})", filter))
    }

    /// Like [`Self::find_link`], but returns `Ok(None)` when the link is not
    /// found instead of an error, so callers can distinguish "not found" from
    /// a genuine netlink/parse failure.
    async fn try_find_link(&self, filter: LinkFilter<'_>) -> Result<Option<Link>> {
        let request = self.handle.link().get();

        let filtered = match filter {
            LinkFilter::Name(name) => request.match_name(name.to_owned()),
            LinkFilter::Index(index) => request.match_index(index),
            _ => request, // Post filters
        };

        let mut stream = filtered.execute();

        let next = if let LinkFilter::Address(addr) = filter {
            use LinkAttribute as Nla;

            let mac_addr = parse_mac_address(addr)
                .with_context(|| format!("Failed to parse MAC address: {addr}"))?;

            // Hardware filter might not be supported by netlink,
            // we may have to dump link list and then find the target link.
            stream
                .try_filter(|f| {
                    let result = f.attributes.iter().any(|n| match n {
                        Nla::Address(data) => data.eq(&mac_addr),
                        _ => false,
                    });

                    future::ready(result)
                })
                .try_next()
                .await?
        } else {
            stream.try_next().await?
        };

        Ok(next.map(|msg| msg.into()))
    }

    async fn list_links(&self) -> Result<Vec<Link>> {
        let result = self
            .handle
            .link()
            .get()
            .execute()
            .try_filter_map(|msg| future::ready(Ok(Some(msg.into())))) // Don't filter, just map
            .try_collect::<Vec<Link>>()
            .await?;
        Ok(result)
    }

    pub async fn enable_link(&self, link_index: u32, up: bool) -> Result<()> {
        let builder = LinkUnspec::new_with_index(link_index);
        let msg = if up { builder.up() } else { builder.down() };
        self.handle.link().change(msg.build()).execute().await?;
        Ok(())
    }

    async fn query_routes(&self, ip_version: Option<IpVersion>) -> Result<Vec<RouteMessage>> {
        let list = if let Some(ip_version) = ip_version {
            let msg = match ip_version {
                IpVersion::V4 => RouteMessageBuilder::<std::net::Ipv4Addr>::new().build(),
                IpVersion::V6 => RouteMessageBuilder::<std::net::Ipv6Addr>::new().build(),
            };
            self.handle.route().get(msg).execute().try_collect().await?
        } else {
            // These queries must be executed sequentially, otherwise
            // it'll throw "Device or resource busy (os error 16)"
            let routes4 = self
                .handle
                .route()
                .get(RouteMessageBuilder::<std::net::Ipv4Addr>::new().build())
                .execute()
                .try_collect::<Vec<_>>()
                .await
                .with_context(|| "Failed to query IP v4 routes")?;

            let routes6 = self
                .handle
                .route()
                .get(RouteMessageBuilder::<std::net::Ipv6Addr>::new().build())
                .execute()
                .try_collect::<Vec<_>>()
                .await
                .with_context(|| "Failed to query IP v6 routes")?;

            [routes4, routes6].concat()
        };

        Ok(list)
    }

    pub async fn list_routes(&self) -> Result<Vec<Route>> {
        let mut result = Vec::new();

        for msg in self.query_routes(None).await? {
            // Ignore non-main tables
            if msg.header.table != RouteHeader::RT_TABLE_MAIN {
                continue;
            }

            let mut route = Route {
                scope: u8::from(msg.header.scope) as u32,
                ..Default::default()
            };

            for attribute in &msg.attributes {
                if let RouteAttribute::Destination(dest) = attribute {
                    if let Ok(dest) = parse_route_addr(dest) {
                        route.dest = format!("{}/{}", dest, msg.header.destination_prefix_length);
                    }
                }

                if let RouteAttribute::Source(src) = attribute {
                    if let Ok(src) = parse_route_addr(src) {
                        route.source = format!("{}/{}", src, msg.header.source_prefix_length)
                    }
                }

                if let RouteAttribute::Gateway(g) = attribute {
                    if let Ok(addr) = parse_route_addr(g) {
                        // For gateway, destination is 0.0.0.0
                        if addr.is_ipv4() {
                            route.dest = String::from("0.0.0.0");
                        } else {
                            route.dest = String::from("::1");
                        }
                    }

                    route.gateway = parse_route_addr(g)
                        .map(|g| g.to_string())
                        .unwrap_or_default();
                }

                if let RouteAttribute::Metrics(metrics) = attribute {
                    for m in metrics {
                        if let RouteMetric::Mtu(mtu) = m {
                            route.mtu = *mtu;
                            break;
                        }
                    }
                }

                if let RouteAttribute::Oif(index) = attribute {
                    route.device = match self.find_link(LinkFilter::Index(*index)).await {
                        Ok(link) => link.name(),
                        Err(_) => String::new(),
                    };
                }
            }

            if !route.dest.is_empty() {
                result.push(route);
            }
        }

        Ok(result)
    }

    /// Add a list of routes from iterable object `I`.
    /// If the route existed, then replace it with the latest.
    /// It can accept both a collection of routes or a single item (via `iter::once()`).
    /// It'll also take care of proper order when adding routes (gateways first, everything else after).
    pub async fn update_routes<I>(&mut self, list: I) -> Result<()>
    where
        I: IntoIterator<Item = Route>,
    {
        // Split the list so we add routes with no gateway first.
        // Note: `partition_in_place` is a better fit here, since it reorders things inplace (instead of
        // allocating two separate collections), however it's not yet in stable Rust.
        let (a, b): (Vec<Route>, Vec<Route>) = list.into_iter().partition(|p| p.gateway.is_empty());
        let list = a.iter().chain(&b);

        for route in list {
            let link = self.find_link(LinkFilter::Name(&route.device)).await?;

            const MAIN_TABLE: u32 = libc::RT_TABLE_MAIN as u32;
            let uni_cast: RouteType = RouteType::from(libc::RTN_UNICAST);
            let boot_prot: RouteProtocol = RouteProtocol::from(libc::RTPROT_BOOT);

            let scope = RouteScope::from(route.scope as u8);

            use RouteAttribute as Nla;

            // `rtnetlink` offers a separate request builders for different IP versions (IP v4 and v6).
            // This if branch is a bit clumsy because it does almost the same.
            if route.family() == IPFamily::v6 {
                let dest_addr = if !route.dest.is_empty() {
                    Ipv6Network::from_str(&route.dest)?
                } else {
                    Ipv6Network::new(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 0)?
                };

                // Build IP v6 request
                let mut v6_builder = RouteMessageBuilder::<Ipv6Addr>::new()
                    .table_id(MAIN_TABLE)
                    .kind(uni_cast)
                    .protocol(boot_prot)
                    .scope(scope)
                    .destination_prefix(dest_addr.ip(), dest_addr.prefix())
                    .output_interface(link.index());
                {
                    let message = v6_builder.get_mut();
                    message.header.flags =
                        netlink_packet_route::route::RouteFlags::from_bits_retain(route.flags);
                    if route.mtu != 0 {
                        let route_metrics = vec![RouteMetric::Mtu(route.mtu)];
                        message
                            .attributes
                            .push(RouteAttribute::Metrics(route_metrics));
                    }
                }

                if !route.source.is_empty() {
                    let network = Ipv6Network::from_str(&route.source)?;
                    if network.prefix() > 0 {
                        v6_builder = v6_builder.source_prefix(network.ip(), network.prefix());
                    } else {
                        v6_builder
                            .get_mut()
                            .attributes
                            .push(Nla::PrefSource(RouteAddress::from(network.ip())));
                    }
                }

                if !route.gateway.is_empty() {
                    let ip = Ipv6Addr::from_str(&route.gateway)?;
                    v6_builder = v6_builder.gateway(ip);
                }

                let request = self.handle.route().add(v6_builder.build()).replace();
                if let Err(rtnetlink::Error::NetlinkError(message)) = request.execute().await {
                    if let Some(code) = message.code {
                        if Errno::from_raw(code.get()) != Errno::EEXIST {
                            return Err(anyhow!(
                                "Failed to add IP v6 route (src: {}, dst: {}, gtw: {},Err: {})",
                                route.source(),
                                route.dest(),
                                route.gateway(),
                                message
                            ));
                        }
                    }
                }
            } else {
                let dest_addr = if !route.dest.is_empty() {
                    Ipv4Network::from_str(&route.dest)?
                } else {
                    Ipv4Network::new(Ipv4Addr::new(0, 0, 0, 0), 0)?
                };

                // Build IP v4 request
                let mut v4_builder = RouteMessageBuilder::<Ipv4Addr>::new()
                    .table_id(MAIN_TABLE)
                    .kind(uni_cast)
                    .protocol(boot_prot)
                    .scope(scope)
                    .destination_prefix(dest_addr.ip(), dest_addr.prefix())
                    .output_interface(link.index());
                {
                    let message = v4_builder.get_mut();
                    message.header.flags =
                        netlink_packet_route::route::RouteFlags::from_bits_retain(route.flags);
                    if route.mtu != 0 {
                        let route_metrics = vec![RouteMetric::Mtu(route.mtu)];
                        message
                            .attributes
                            .push(RouteAttribute::Metrics(route_metrics));
                    }
                }

                if !route.source.is_empty() {
                    let network = Ipv4Network::from_str(&route.source)?;
                    if network.prefix() > 0 {
                        v4_builder = v4_builder.source_prefix(network.ip(), network.prefix());
                    } else {
                        v4_builder
                            .get_mut()
                            .attributes
                            .push(RouteAttribute::PrefSource(RouteAddress::from(network.ip())));
                    }
                }

                if !route.gateway.is_empty() {
                    let ip = Ipv4Addr::from_str(&route.gateway)?;
                    v4_builder = v4_builder.gateway(ip);
                }

                let request = self.handle.route().add(v4_builder.build()).replace();
                if let Err(rtnetlink::Error::NetlinkError(message)) = request.execute().await {
                    if let Some(code) = message.code {
                        if Errno::from_raw(code.get()) != Errno::EEXIST {
                            return Err(anyhow!(
                                "Failed to add IP v4 route (src: {}, dst: {}, gtw: {},Err: {})",
                                route.source(),
                                route.dest(),
                                route.gateway(),
                                message
                            ));
                        }
                    }
                }
            }
        }

        Ok(())
    }

    async fn list_addresses<F>(&self, filter: F) -> Result<Vec<Address>>
    where
        F: Into<Option<AddressFilter>>,
    {
        let mut request = self.handle.address().get();

        if let Some(filter) = filter.into() {
            request = match filter {
                AddressFilter::LinkIndex(index) => request.set_link_index_filter(index),
                AddressFilter::IpAddress(addr) => request.set_address_filter(addr),
            };
        };

        let list = request
            .execute()
            .try_filter_map(|msg| future::ready(Ok(Some(Address(msg))))) // Map message to `Address`
            .try_collect()
            .await?;
        Ok(list)
    }

    // add the addresses to the specified interface, if the addresses existed,
    // replace it with the latest one.
    async fn add_addresses<I>(&mut self, index: u32, list: I) -> Result<()>
    where
        I: IntoIterator<Item = IpNetwork>,
    {
        for net in list.into_iter() {
            self.handle
                .address()
                .add(index, net.ip(), net.prefix())
                .replace()
                .execute()
                .await
                .map_err(|err| anyhow!("Failed to add address {}: {:?}", net.ip(), err))?;
        }

        Ok(())
    }

    async fn set_addresses(&mut self, index: u32, desired: &[IpNetwork]) -> Result<()> {
        let state = self.addresses.entry(index).or_default();
        state.restore_secondaries(&self.handle).await?;
        // Empty updates can finish cleanup, but must not clear managed IPs.
        if desired.is_empty() {
            return Ok(());
        }

        let stale: Vec<_> = state
            .managed
            .iter()
            .copied()
            .filter(|ip| !desired.contains(ip))
            .collect();

        // Install the replacement before touching the old primary. Remember
        // each successful add so a partial update can be retried.
        for &net in desired {
            self.add_addresses(index, [net]).await?;
            let managed = &mut self.addresses.entry(index).or_default().managed;
            if !managed.contains(&net) {
                managed.push(net);
            }
        }

        if stale.is_empty() {
            return Ok(());
        }

        let observed = Instant::now();
        let mut current = self.list_addresses(AddressFilter::LinkIndex(index)).await?;
        for &net in &stale {
            let state = self.addresses.entry(index).or_default();
            if let Some(pos) = current
                .iter()
                .position(|a| a.managed_network() == Some(net))
            {
                let address = current.remove(pos);
                let result = state
                    .remove_stale(&self.handle, net, address, &stale, &current, observed)
                    .await;

                // Even a failed deletion may have removed guest aliases.
                state.restore_secondaries(&self.handle).await?;

                result?;
            }

            state.managed.retain(|ip| *ip != net);

            // IPv6 replace can acknowledge a prefix change but keep the old prefix.
            if net.is_ipv6() {
                if let Some(&new) = desired.iter().find(|ip| ip.ip() == net.ip()) {
                    self.add_addresses(index, [new]).await?;
                }
            }
        }

        Ok(())
    }

    pub async fn add_arp_neighbors<I>(&mut self, list: I) -> Result<()>
    where
        I: IntoIterator<Item = ARPNeighbor>,
    {
        for neigh in list.into_iter() {
            self.add_arp_neighbor(&neigh).await.map_err(|err| {
                anyhow!(
                    "Failed to add ARP neighbor {}: {:?}",
                    neigh.toIPAddress().address(),
                    err
                )
            })?;
        }

        Ok(())
    }

    /// Adds an ARP neighbor.
    /// TODO: `rtnetlink` has no neighbours API, remove this after https://github.com/little-dude/netlink/pull/135
    async fn add_arp_neighbor(&mut self, neigh: &ARPNeighbor) -> Result<()> {
        let ip_address = neigh
            .toIPAddress
            .as_ref()
            .map(|to| to.address.as_str()) // Extract address field
            .filter(|&addr| !addr.is_empty()) // Make sure it's not empty
            .ok_or_else(|| anyhow!("Unable to determine ip address of ARP neighbor"))?;

        let ip = IpAddr::from_str(ip_address)
            .map_err(|e| anyhow!("Failed to parse IP {}: {:?}", ip_address, e))?;

        let link = self.find_link(LinkFilter::Name(&neigh.device)).await?;

        let flags = ALL_RULE_FLAGS & NeighbourFlags::from_bits_retain(neigh.flags as u8);
        let state = if neigh.state == 0 {
            NeighbourState::Permanent
        } else {
            (neigh.state as u16).into()
        };
        let mut req = self
            .handle
            .neighbours()
            .add(link.index(), ip)
            .state(state)
            .flags(flags)
            .replace();
        if !neigh.lladdr.is_empty() {
            let lladdr = parse_mac_address(&neigh.lladdr).context("parsing lladdr")?;
            req = req.link_layer_address(&lladdr);
        }
        req.execute().await.context("executing NeighbourAddRequest")
    }
}

impl LinkAddresses {
    async fn remove_stale(
        &mut self,
        handle: &rtnetlink::Handle,
        net: IpNetwork,
        address: Address,
        stale: &[IpNetwork],
        current: &[Address],
        observed: Instant,
    ) -> Result<()> {
        // Save surviving aliases before the first deletion, in reverse restore order.
        if net.is_ipv4() && !address.is_secondary() {
            for alias in current.iter().rev().filter(|a| a.is_secondary()) {
                let Some(ip) = alias.network() else { continue };

                // Linux groups secondaries by peer subnet, but routes use the local IP.
                let peer = alias.peer_ip().unwrap_or(ip.ip());
                if ip.prefix() != net.prefix() || !net.contains(peer) {
                    continue;
                }

                if peer == ip.ip() && stale.contains(&ip) {
                    continue;
                }

                self.pending.push((ip, alias.clone(), observed));
            }
        }

        // Deleting a primary can remove even a requested secondary. Keep
        // each surviving source IP local so Linux retains its routes.
        for (ip, alias, saved) in &self.pending {
            let host = IpNetwork::new(ip.ip(), 32)?;
            if current.iter().any(|a| a.managed_network() == Some(host)) {
                continue;
            }

            let mut add = handle
                .address()
                .add(alias.0.header.index, host.ip(), host.prefix());
            // Cancellation can race the ACK. Record cleanup before sending
            // and match the label on delete to leave unrelated addresses alone.
            let temporary = add.message_mut();
            if !alias.apply_lifetime(temporary, *saved) {
                continue;
            }

            temporary
                .attributes
                .push(AddressAttribute::Label("kata:temp".into()));
            self.temporary_hosts.push(temporary.clone());

            if let Err(err) = add.execute().await {
                self.temporary_hosts.pop();
                if !matches!(&err, rtnetlink::Error::NetlinkError(e) if e.raw_code() == -libc::EEXIST)
                {
                    return Err(err).context("preserve IPv4 source");
                }
            }
        }

        // Stale aliases are excluded, so the first managed alias should become
        // primary. Remove guest aliases ahead of it before Linux promotes one.
        let pending = &mut self.pending;
        let managed = &self.managed;
        if let Some(pos) = pending.iter().rposition(|(_, alias, _)| {
            alias
                .managed_network()
                .is_some_and(|ip| managed.contains(&ip))
        }) {
            // Restore from the end, starting with the requested address even
            // if Linux removes the entire subnet with the old primary.
            pending[pos..].rotate_left(1);
            for i in (pos..pending.len() - 1).rev() {
                let alias = &pending[i].1;
                match handle.address().del(alias.0.clone()).execute().await {
                    Ok(()) => {}
                    Err(rtnetlink::Error::NetlinkError(err))
                        if err.raw_code() == -libc::EADDRNOTAVAIL =>
                    {
                        // The alias disappeared after the dump. Do not recreate it.
                        pending.remove(i);
                    }
                    Err(err) => return Err(err).context("temporarily remove guest IPv4 secondary"),
                }
            }
        }

        match handle.address().del(address.0).execute().await {
            Ok(()) => Ok(()),
            // Removing a primary may already have removed this secondary.
            Err(rtnetlink::Error::NetlinkError(err)) if err.raw_code() == -libc::EADDRNOTAVAIL => {
                Ok(())
            }
            Err(err) => Err(err).context("delete stale interface address"),
        }
    }

    // Linux can remove secondary addresses with their primary, including those
    // added inside the guest. An exclusive add leaves surviving addresses intact.
    async fn restore_secondaries(&mut self, handle: &rtnetlink::Handle) -> Result<()> {
        while let Some((net, alias, saved)) = self.pending.last() {
            let mut message = alias.0.clone();
            if !alias.apply_lifetime(&mut message, *saved) {
                self.pending.pop();
                continue;
            }

            let mut add = handle
                .address()
                .add(message.header.index, net.ip(), net.prefix());
            *add.message_mut() = message;

            match add.execute().await {
                Ok(()) => {}
                Err(rtnetlink::Error::NetlinkError(err)) if err.raw_code() == -libc::EEXIST => {}
                Err(err) => return Err(err).context("restore secondary IPv4 address"),
            }

            self.pending.pop();
        }

        // Remove temporary /32s only after restoring the original addresses.
        while let Some(address) = self.temporary_hosts.last() {
            match handle.address().del(address.clone()).execute().await {
                Ok(()) => {}
                Err(rtnetlink::Error::NetlinkError(err))
                    if err.raw_code() == -libc::EADDRNOTAVAIL => {}
                Err(err) => return Err(err).context("remove temporary IPv4 address"),
            }

            self.temporary_hosts.pop();
        }

        Ok(())
    }
}

#[cfg(not(target_arch = "s390x"))]
fn pcilib_to_sysfs_path(root_bus_sysfs: &str, pcipath: &pci::Path) -> Result<String> {
    pcipath_to_sysfs(root_bus_sysfs, pcipath)
}

fn format_address(data: &[u8]) -> Result<String> {
    match data.len() {
        4 => {
            // IP v4
            Ok(format!("{}.{}.{}.{}", data[0], data[1], data[2], data[3]))
        }
        6 => {
            // Mac address
            Ok(format!(
                "{:0>2X}:{:0>2X}:{:0>2X}:{:0>2X}:{:0>2X}:{:0>2X}",
                data[0], data[1], data[2], data[3], data[4], data[5]
            ))
        }
        16 => {
            // IP v6
            let octets = <[u8; 16]>::try_from(data)?;
            Ok(Ipv6Addr::from(octets).to_string())
        }
        _ => Err(anyhow!("Unsupported address length: {}", data.len())),
    }
}

fn parse_mac_address(addr: &str) -> Result<[u8; 6]> {
    let mut split = addr.splitn(6, ':');

    // Parse single Mac address block
    let mut parse_next = || -> Result<u8> {
        let v = u8::from_str_radix(
            split
                .next()
                .ok_or_else(|| anyhow!("Invalid MAC address {}", addr))?,
            16,
        )?;
        Ok(v)
    };

    // Parse all 6 blocks
    let arr = [
        parse_next()?,
        parse_next()?,
        parse_next()?,
        parse_next()?,
        parse_next()?,
        parse_next()?,
    ];

    Ok(arr)
}

/// Wraps external type with the local one, so we can implement various extensions and type conversions.
struct Link(LinkMessage);

impl Link {
    /// If name.
    fn name(&self) -> String {
        use LinkAttribute as Nla;
        self.attributes
            .iter()
            .find_map(|n| {
                if let Nla::IfName(name) = n {
                    Some(name.clone())
                } else {
                    None
                }
            })
            .unwrap_or_default()
    }

    /// Extract Mac address.
    fn address(&self) -> String {
        use LinkAttribute as Nla;
        self.attributes
            .iter()
            .find_map(|n| {
                if let Nla::Address(data) = n {
                    format_address(data).ok()
                } else {
                    None
                }
            })
            .unwrap_or_default()
    }

    /// Returns whether the link is UP
    fn is_up(&self) -> bool {
        self.header.flags.contains(LinkFlags::Up)
    }

    fn index(&self) -> u32 {
        self.header.index
    }

    fn mtu(&self) -> Option<u64> {
        use LinkAttribute as Nla;
        self.attributes.iter().find_map(|n| {
            if let Nla::Mtu(mtu) = n {
                Some(*mtu as u64)
            } else {
                None
            }
        })
    }
}

impl From<LinkMessage> for Link {
    fn from(msg: LinkMessage) -> Self {
        Link(msg)
    }
}

impl Deref for Link {
    type Target = LinkMessage;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Clone, Debug)]
struct Address(AddressMessage);

impl TryFrom<Address> for IPAddress {
    type Error = anyhow::Error;

    fn try_from(value: Address) -> Result<Self, Self::Error> {
        let family = if value.is_ipv6() {
            IPFamily::v4
        } else {
            IPFamily::v6
        };

        let mut address = value.address();
        if address.is_empty() {
            address = value.local();
        }

        let mask = format!("{}", value.0.header.prefix_len);

        Ok(IPAddress {
            family: family.into(),
            address,
            mask,
            ..Default::default()
        })
    }
}

impl Address {
    fn peer_ip(&self) -> Option<IpAddr> {
        self.0.attributes.iter().find_map(|attr| match attr {
            AddressAttribute::Address(ip) => Some(*ip),
            _ => None,
        })
    }

    fn network(&self) -> Option<IpNetwork> {
        let local = self.0.attributes.iter().find_map(|attr| match attr {
            AddressAttribute::Local(ip) => Some(*ip),
            _ => None,
        });
        IpNetwork::new(local.or_else(|| self.peer_ip())?, self.prefix()).ok()
    }

    // Agent-created addresses have no distinct peer.
    fn managed_network(&self) -> Option<IpNetwork> {
        let net = self.network()?;
        (self.peer_ip().unwrap_or(net.ip()) == net.ip()).then_some(net)
    }

    // IFA_CACHEINFO is relative to the dump. Don't renew a lease on retry
    // or let a temporary /32 outlive its source address.
    fn apply_lifetime(&self, target: &mut AddressMessage, saved: Instant) -> bool {
        let Some(mut cache) = self.0.attributes.iter().find_map(|attr| match attr {
            AddressAttribute::CacheInfo(info) => Some(*info),
            _ => None,
        }) else {
            return true;
        };

        if cache.ifa_valid == u32::MAX && cache.ifa_preferred == u32::MAX {
            return true;
        }

        // Netlink only accepts whole seconds. Never round a remaining lifetime up.
        let elapsed = saved.elapsed();
        let elapsed = u32::try_from(elapsed.as_secs())
            .unwrap_or(u32::MAX)
            .saturating_add(u32::from(elapsed.subsec_nanos() != 0));
        for lifetime in [&mut cache.ifa_preferred, &mut cache.ifa_valid] {
            if *lifetime != u32::MAX {
                *lifetime = lifetime.saturating_sub(elapsed);
            }
        }

        if cache.ifa_valid == 0 {
            return false;
        }

        target
            .attributes
            .retain(|a| !matches!(a, AddressAttribute::CacheInfo(_)));
        target.attributes.push(AddressAttribute::CacheInfo(cache));

        true
    }

    fn is_secondary(&self) -> bool {
        self.0.header.flags.contains(AddressHeaderFlags::Secondary)
    }

    fn is_ipv6(&self) -> bool {
        u8::from(self.0.header.family) == libc::AF_INET6 as u8
    }

    fn prefix(&self) -> u8 {
        self.0.header.prefix_len
    }

    fn address(&self) -> String {
        self.peer_ip().map(|ip| ip.to_string()).unwrap_or_default()
    }

    fn local(&self) -> String {
        use AddressAttribute as Nla;
        self.0
            .attributes
            .iter()
            .find_map(|n| {
                if let Nla::Local(data) = n {
                    Some(data.to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default()
    }
}

fn parse_route_addr(ra: &RouteAddress) -> Result<IpAddr> {
    let ipaddr = match ra {
        RouteAddress::Inet6(ipv6_addr) => ipv6_addr.to_canonical(),
        RouteAddress::Inet(ipv4_addr) => IpAddr::from(*ipv4_addr),
        _ => return Err(anyhow!("got invalid route address")),
    };

    Ok(ipaddr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use netlink_packet_route::address::{AddressHeader, CacheInfo};
    use netlink_packet_route::link::LinkHeader;
    use serial_test::serial;
    use std::iter;
    use std::process::Command;
    use test_utils::skip_if_not_root;

    // Constants for ARP neighbor tests
    const TEST_DUMMY_INTERFACE: &str = "dummy_for_arp";
    const TEST_ARP_IP: &str = "192.0.2.127";
    const ADDRESS_LINK: &str = "addr-test";

    /// Helper function to check if the result is a netlink EACCES error
    fn is_netlink_permission_error<T>(result: &Result<T>) -> bool {
        if let Err(e) = result {
            let error_string = format!("{e:?}");
            if error_string.contains("code: Some(-13)") {
                println!("INFO: skipping test - netlink operations are restricted in this environment (EACCES)");
                return true;
            }
        }
        false
    }

    #[tokio::test]
    async fn find_link_by_name() {
        let message = Handle::new()
            .expect("Failed to create netlink handle")
            .find_link(LinkFilter::Name("lo"))
            .await
            .expect("Loopback not found");

        assert_ne!(message.header, LinkHeader::default());
        assert_eq!(message.name(), "lo");
    }

    #[tokio::test]
    async fn find_link_by_addr() {
        let handle = Handle::new().unwrap();

        let list = handle.list_links().await.unwrap();
        let link = list.first().expect("At least one link required");

        let result = handle
            .find_link(LinkFilter::Address(&link.address()))
            .await
            .expect("Failed to query link by address");

        assert_eq!(result.header.index, link.header.index);
    }

    #[tokio::test]
    #[serial(template_mac_retarget)]
    async fn update_interface_retargets_mac_by_name() {
        skip_if_not_root!();

        const LINK_NAME: &str = "tmpl-mac-test";
        const OLD_MAC: &str = "02:00:00:00:00:01";
        const NEW_MAC: &str = "02:00:00:00:00:02";

        let _ = Command::new("ip")
            .args(["link", "delete", LINK_NAME])
            .output();
        let add_result = Command::new("ip")
            .args([
                "link", "add", LINK_NAME, "address", OLD_MAC, "type", "dummy",
            ])
            .output()
            .expect("failed to run ip link add");
        if !add_result.status.success() {
            println!(
                "INFO: skipping test - cannot create dummy link: {}",
                String::from_utf8_lossy(&add_result.stderr)
            );
            return;
        }
        struct LinkCleanup(&'static str);
        impl Drop for LinkCleanup {
            fn drop(&mut self) {
                let _ = Command::new("ip").args(["link", "delete", self.0]).output();
            }
        }
        let _link_cleanup = LinkCleanup(LINK_NAME);

        let mut handle = Handle::new().unwrap();
        let iface = Interface {
            name: LINK_NAME.to_string(),
            hwAddr: NEW_MAC.to_string(),
            mtu: 1500,
            ..Default::default()
        };

        let update_result = update_interface(&mut handle, &iface).await;
        let observed_mac = handle
            .find_link(LinkFilter::Name(LINK_NAME))
            .await
            .map(|link| link.address());

        update_result.expect("failed to update interface with a restored MAC");
        assert_eq!(observed_mac.unwrap().to_lowercase(), NEW_MAC);
    }

    #[tokio::test]
    async fn link_up() {
        skip_if_not_root!();

        let handle = Handle::new().unwrap();
        let link = handle.find_link(LinkFilter::Name("lo")).await.unwrap();

        handle
            .enable_link(link.header.index, true)
            .await
            .expect("Failed to bring link up");

        assert!(handle
            .find_link(LinkFilter::Name("lo"))
            .await
            .unwrap()
            .is_up());
    }

    #[tokio::test]
    async fn link_ext() {
        let lo = Handle::new()
            .unwrap()
            .find_link(LinkFilter::Name("lo"))
            .await
            .unwrap();

        assert_eq!(lo.name(), "lo");
        assert_ne!(lo.address().len(), 0);
    }

    #[tokio::test]
    #[serial(arp_neighbor_tests)]
    async fn list_routes() {
        clean_env_for_test_add_one_arp_neighbor(TEST_DUMMY_INTERFACE, TEST_ARP_IP);
        let devices: Vec<Interface> = Handle::new().unwrap().list_interfaces().await.unwrap();
        let all = Handle::new()
            .unwrap()
            .list_routes()
            .await
            .context(format!("available devices: {devices:?}"))
            .expect("Failed to list routes");

        assert_ne!(all.len(), 0);
    }

    #[tokio::test]
    async fn list_addresses() {
        let list = Handle::new()
            .unwrap()
            .list_addresses(None)
            .await
            .expect("Failed to list addresses");

        assert_ne!(list.len(), 0);
        for addr in &list {
            assert_ne!(addr.0.header, AddressHeader::default());
        }
    }

    #[tokio::test]
    async fn list_interfaces() {
        let list = Handle::new()
            .unwrap()
            .list_interfaces()
            .await
            .expect("Failed to list interfaces");

        for iface in &list {
            assert_ne!(iface.name.len(), 0);
            assert_ne!(iface.mtu, 0);

            for ip in &iface.IPAddresses {
                assert_ne!(ip.mask.len(), 0);
                assert_ne!(ip.address.len(), 0);
            }
        }
    }

    #[tokio::test]
    async fn add_update_addresses() {
        skip_if_not_root!();

        let list = vec![
            IpNetwork::from_str("169.254.1.1/31").unwrap(),
            IpNetwork::from_str("2001:db8:85a3::8a2e:370:7334/128").unwrap(),
        ];

        let mut handle = Handle::new().unwrap();
        let lo = handle.find_link(LinkFilter::Name("lo")).await.unwrap();

        for network in list {
            let result = handle.add_addresses(lo.index(), iter::once(network)).await;

            // Skip test if netlink operations are restricted (EACCES = -13)
            if is_netlink_permission_error(&result) {
                return;
            }

            result.expect("Failed to add IP");

            // Make sure the address is there
            let result = handle
                .list_addresses(AddressFilter::LinkIndex(lo.index()))
                .await
                .unwrap()
                .into_iter()
                .find(|p| {
                    p.prefix() == network.prefix() && p.address() == network.ip().to_string()
                });

            assert!(result.is_some());

            // Update it
            let result = handle.add_addresses(lo.index(), iter::once(network)).await;

            // Skip test if netlink operations are restricted (EACCES = -13)
            if is_netlink_permission_error(&result) {
                return;
            }

            result.expect("Failed to delete address");
        }
    }

    #[test]
    fn format_addr() {
        let buf = [1u8, 2u8, 3u8, 4u8];
        let addr = format_address(&buf).unwrap();
        assert_eq!(addr, "1.2.3.4");

        let buf = [1u8, 2u8, 3u8, 4u8, 5u8, 10u8];
        let addr = format_address(&buf).unwrap();
        assert_eq!(addr, "01:02:03:04:05:0A");
    }

    #[test]
    fn parse_mac() {
        let bytes = parse_mac_address("AB:0C:DE:12:34:56").expect("Failed to parse mac address");
        assert_eq!(bytes, [0xAB, 0x0C, 0xDE, 0x12, 0x34, 0x56]);
    }

    fn clean_env_for_test_add_one_arp_neighbor(dummy_name: &str, ip: &str) {
        // ip link delete dummy
        Command::new("ip")
            .args(["link", "delete", dummy_name])
            .output()
            .expect("prepare: failed to delete dummy");

        // ip neigh del dev dummy ip
        Command::new("ip")
            .args(["neigh", "del", dummy_name, ip])
            .output()
            .expect("prepare: failed to delete neigh");
    }

    async fn prepare_env_for_test_add_one_arp_neighbor(dummy_name: &str, ip: &str) {
        clean_env_for_test_add_one_arp_neighbor(dummy_name, ip);
        // modprobe dummy
        Command::new("modprobe")
            .arg("dummy")
            .output()
            .expect("failed to run modprobe dummy");

        // ip link add dummy type dummy
        Command::new("ip")
            .args(["link", "add", dummy_name, "type", "dummy"])
            .output()
            .expect("failed to add dummy interface");

        // ip addr add 192.0.2.2/24 dev dummy
        Command::new("ip")
            .args(["addr", "add", "192.0.2.2/24", "dev", dummy_name])
            .output()
            .expect("failed to add ip for dummy");

        // ip link set dummy up;
        Command::new("ip")
            .args(["link", "set", dummy_name, "up"])
            .output()
            .expect("failed to up dummy");

        // Wait briefly to ensure the IP address addition is fully complete
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    #[tokio::test]
    #[serial(arp_neighbor_tests)]
    async fn test_add_one_arp_neighbor() {
        skip_if_not_root!();

        let mac = "6a:92:3a:59:70:aa";

        prepare_env_for_test_add_one_arp_neighbor(TEST_DUMMY_INTERFACE, TEST_ARP_IP).await;

        let mut ip_address = IPAddress::new();
        ip_address.set_address(TEST_ARP_IP.to_string());

        let mut neigh = ARPNeighbor::new();
        neigh.set_toIPAddress(ip_address);
        neigh.set_device(TEST_DUMMY_INTERFACE.to_string());
        neigh.set_lladdr(mac.to_string());
        neigh.set_state(0x80);

        Handle::new()
            .unwrap()
            .add_arp_neighbor(&neigh)
            .await
            .expect("Failed to add ARP neighbor");

        // ip neigh show dev dummy ip
        let output = Command::new("ip")
            .args(["neigh", "show", "dev", TEST_DUMMY_INTERFACE, TEST_ARP_IP])
            .output()
            .expect("failed to show neigh");

        let stdout = std::str::from_utf8(&output.stdout).expect("failed to convert stdout");
        let stderr = std::str::from_utf8(&output.stderr).expect("failed to convert stderr");
        assert!(
            output.status.success(),
            "`ip neigh show` returned exit code {:?}. stderr: {:?}",
            output.status.code(),
            stderr
        );
        assert_eq!(
            stdout.trim(),
            format!("{TEST_ARP_IP} lladdr {mac} PERMANENT")
        );

        clean_env_for_test_add_one_arp_neighbor(TEST_DUMMY_INTERFACE, TEST_ARP_IP);
    }

    #[tokio::test]
    #[serial(route_tests)]
    async fn update_routes_ipv4() {
        skip_if_not_root!();

        const IFACE: &str = "dummy_route4";
        const DEST: &str = "198.51.100.0/24";
        const GW: &str = "192.0.2.1";
        const IFACE_ADDR: &str = "192.0.2.2/24";

        // Setup: create dummy interface and assign an address so the gateway
        // is reachable (required for adding a route with a gateway).
        let _ = Command::new("ip").args(["link", "delete", IFACE]).output();
        Command::new("modprobe")
            .arg("dummy")
            .output()
            .expect("modprobe dummy");
        let out = Command::new("ip")
            .args(["link", "add", IFACE, "type", "dummy"])
            .output()
            .expect("ip link add");
        if !out.status.success() {
            println!(
                "INFO: skipping test - cannot create dummy link: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        struct Cleanup(&'static str);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = Command::new("ip").args(["link", "delete", self.0]).output();
            }
        }
        let _cleanup = Cleanup(IFACE);

        let out = Command::new("ip")
            .args(["addr", "add", IFACE_ADDR, "dev", IFACE])
            .output()
            .expect("ip addr add");
        if !out.status.success() {
            println!(
                "INFO: skipping test - cannot assign address: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        Command::new("ip")
            .args(["link", "set", IFACE, "up"])
            .output()
            .expect("ip link set up");

        let mut handle = Handle::new().unwrap();
        let route = Route {
            dest: DEST.to_string(),
            gateway: GW.to_string(),
            device: IFACE.to_string(),
            ..Default::default()
        };

        let result = handle.update_routes(iter::once(route)).await;
        if is_netlink_permission_error(&result) {
            return;
        }
        result.expect("update_routes IPv4 failed");

        // Verify the route exists via `ip route show`.
        let out = Command::new("ip")
            .args(["route", "show", DEST])
            .output()
            .expect("ip route show");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("198.51.100"),
            "expected route not found in `ip route show` output: {}",
            stdout
        );
    }

    #[tokio::test]
    #[serial(route_tests)]
    async fn update_routes_ipv6() {
        skip_if_not_root!();

        const IFACE: &str = "dummy_route6";
        const DEST: &str = "2001:db8:1::/48";
        const GW: &str = "2001:db8::1";
        const IFACE_ADDR: &str = "2001:db8::2/32";

        let _ = Command::new("ip").args(["link", "delete", IFACE]).output();
        Command::new("modprobe")
            .arg("dummy")
            .output()
            .expect("modprobe dummy");
        let out = Command::new("ip")
            .args(["link", "add", IFACE, "type", "dummy"])
            .output()
            .expect("ip link add");
        if !out.status.success() {
            println!(
                "INFO: skipping test - cannot create dummy link: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        struct Cleanup(&'static str);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = Command::new("ip").args(["link", "delete", self.0]).output();
            }
        }
        let _cleanup = Cleanup(IFACE);

        let out = Command::new("ip")
            .args(["addr", "add", IFACE_ADDR, "dev", IFACE])
            .output()
            .expect("ip addr add");
        if !out.status.success() {
            println!(
                "INFO: skipping test - cannot assign address: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        Command::new("ip")
            .args(["link", "set", IFACE, "up"])
            .output()
            .expect("ip link set up");

        let mut handle = Handle::new().unwrap();
        let mut route = Route::default();
        route.set_dest(DEST.to_string());
        route.set_gateway(GW.to_string());
        route.set_device(IFACE.to_string());
        route.set_family(IPFamily::v6);

        let result = handle.update_routes(iter::once(route)).await;
        if is_netlink_permission_error(&result) {
            return;
        }
        result.expect("update_routes IPv6 failed");

        // Verify the route exists via `ip -6 route show`.
        let out = Command::new("ip")
            .args(["-6", "route", "show", DEST])
            .output()
            .expect("ip -6 route show");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("2001:db8:1::"),
            "expected route not found in `ip -6 route show` output: {}",
            stdout
        );
    }

    async fn update_interface(handle: &mut Handle, iface: &Interface) -> Result<()> {
        let addresses = Handle::parse_interface_addresses(iface)?;
        handle.update_interface(iface, &addresses).await
    }

    async fn address_test_link() -> Option<(Handle, u32, impl Drop)> {
        let handle = Handle::new().unwrap();
        let link = rtnetlink::LinkDummy::new(ADDRESS_LINK).up().build();
        match handle.handle.link().add(link).execute().await {
            Ok(()) => {}
            Err(rtnetlink::Error::NetlinkError(err))
                if matches!(
                    -err.raw_code(),
                    libc::EPERM | libc::EACCES | libc::EOPNOTSUPP
                ) =>
            {
                eprintln!("Skipping test: cannot create dummy link: {err}");
                return None;
            }
            Err(err) => panic!("failed to create {}: {}", ADDRESS_LINK, err),
        }
        let cleanup = scopeguard::guard(ADDRESS_LINK, |name| {
            let _ = Command::new("ip").args(["link", "delete", name]).output();
        });
        let index = handle
            .find_link(LinkFilter::Name(ADDRESS_LINK))
            .await
            .unwrap()
            .index();
        Some((handle, index, cleanup))
    }

    fn test_interface(ip: &str) -> Interface {
        Interface {
            name: ADDRESS_LINK.into(),
            hwAddr: "02:00:00:00:00:31".into(),
            IPAddresses: vec![IPAddress {
                address: ip.into(),
                mask: "24".into(),
                ..Default::default()
            }],
            mtu: 1500,
            ..Default::default()
        }
    }

    async fn assert_ipv4(handle: &Handle, index: u32, primary: &[&str], secondary: &[&str]) {
        let addresses = handle
            .list_addresses(AddressFilter::LinkIndex(index))
            .await
            .unwrap();
        for (is_secondary, expected) in [(false, primary), (true, secondary)] {
            let mut ips: Vec<_> = addresses
                .iter()
                .filter(|a| !a.is_ipv6() && a.is_secondary() == is_secondary)
                .map(|a| {
                    let local = a.local();
                    let peer = a.address();
                    if local == peer {
                        format!("{local}/{}", a.prefix())
                    } else {
                        format!("{local} peer {peer}/{}", a.prefix())
                    }
                })
                .collect();
            ips.sort();
            assert_eq!(ips, expected, "secondary = {}", is_secondary);
        }
    }

    #[tokio::test]
    #[serial(address_updates)]
    async fn replace_managed_ipv4_address() {
        skip_if_not_root!();
        let Some((mut handle, index, _link)) = address_test_link().await else {
            return;
        };
        let mut iface = test_interface("192.0.2.1");
        update_interface(&mut handle, &iface).await.unwrap();
        let mut invalid = test_interface("0.0.0.0");
        invalid.hwAddr = "02:00:00:00:00:32".into();
        assert!(update_interface(&mut handle, &invalid).await.is_err());
        let link = handle.find_link(LinkFilter::Index(index)).await.unwrap();
        assert_eq!(link.address().to_lowercase(), iface.hwAddr);
        assert_ipv4(&handle, index, &["192.0.2.1/24"], &[]).await;

        let guest = "192.0.2.9/24".parse().unwrap();
        handle.add_addresses(index, [guest]).await.unwrap();
        // A route on another link must survive removal of the old primary.
        let route = |op| {
            let dst = "203.0.113.80/32";
            let args = ["route", op, dst, "dev", "lo", "src", "192.0.2.9"];
            Command::new("ip").args(args).output().unwrap()
        };
        assert!(route("add").status.success());
        let _cleanup = scopeguard::guard((), |_| {
            let _ = route("del");
        });
        iface = test_interface("192.0.2.2");
        update_interface(&mut handle, &iface).await.unwrap();
        assert_ipv4(&handle, index, &["192.0.2.2/24"], &["192.0.2.9/24"]).await;
        assert!(!route("show").stdout.is_empty(), "guest source route lost");

        iface.IPAddresses.clear();
        update_interface(&mut handle, &iface).await.unwrap();
        assert_ipv4(&handle, index, &["192.0.2.2/24"], &["192.0.2.9/24"]).await;

        // The guest removes its alias between the address dump and primary replacement.
        let old = "192.0.2.2/24".parse().unwrap();
        let new = "192.0.2.3/24".parse().unwrap();
        handle.set_addresses(index, &[old, new]).await.unwrap();
        let mut current = handle
            .list_addresses(AddressFilter::LinkIndex(index))
            .await
            .unwrap();
        current.retain(|a| !a.is_ipv6());
        let primary = current.remove(0);
        let args = ["addr", "del", "192.0.2.9/24", "dev", ADDRESS_LINK];
        assert!(Command::new("ip").args(args).status().unwrap().success());

        let rtnl = &handle.handle;
        let state = handle.addresses.get_mut(&index).unwrap();
        state
            .remove_stale(rtnl, old, primary, &[old], &current, Instant::now())
            .await
            .unwrap();
        state.restore_secondaries(rtnl).await.unwrap();
        assert_ipv4(&handle, index, &["192.0.2.3/24"], &[]).await;

        // Reuse the old link's managed IP as a guest address on the new link.
        handle.handle.link().del(index).execute().await.unwrap();
        let mut link = rtnetlink::LinkDummy::new(ADDRESS_LINK).up().build();
        link.header.index = index;
        handle.handle.link().add(link).execute().await.unwrap();
        handle.add_addresses(index, [new]).await.unwrap();
        let replacement = test_interface("198.51.100.1");
        update_interface(&mut handle, &replacement).await.unwrap();
        assert_ipv4(&handle, index, &["192.0.2.3/24", "198.51.100.1/24"], &[]).await;
    }

    #[tokio::test]
    #[serial(address_updates)]
    async fn preserve_guest_peer_addresses() {
        skip_if_not_root!();
        let Some((mut handle, index, _link)) = address_test_link().await else {
            return;
        };
        let add_peer = |local, peer| {
            let args = ["addr", "add", local, "peer", peer, "dev", ADDRESS_LINK];
            assert!(Command::new("ip").args(args).status().unwrap().success());
        };
        // The first peer shares the old local IP. The second depends on its subnet.
        add_peer("192.0.2.1", "198.51.100.1/24");
        let old = "192.0.2.1/24".parse().unwrap();
        let new = "192.0.2.2/24".parse().unwrap();
        handle.set_addresses(index, &[old]).await.unwrap();
        add_peer("198.51.100.9", "192.0.2.9/24");
        handle.set_addresses(index, &[new]).await.unwrap();
        let primary = ["192.0.2.1 peer 198.51.100.1/24", "192.0.2.2/24"];
        let secondary = ["198.51.100.9 peer 192.0.2.9/24"];
        assert_ipv4(&handle, index, &primary, &secondary).await;
    }

    #[tokio::test]
    #[serial(address_updates)]
    async fn restore_pending_addresses_on_empty_update() {
        skip_if_not_root!();
        let Some((mut handle, index, _link)) = address_test_link().await else {
            return;
        };
        let mut iface = test_interface("192.0.2.1");
        update_interface(&mut handle, &iface).await.unwrap();
        let ip: IpNetwork = "192.0.2.8/24".parse().unwrap();
        let mut add = handle.handle.address().add(index, ip.ip(), ip.prefix());
        let state = handle.addresses.get_mut(&index).unwrap();
        state
            .pending
            .push((ip, Address(add.message_mut().clone()), Instant::now()));

        iface.IPAddresses.clear();
        update_interface(&mut handle, &iface).await.unwrap();
        assert_ipv4(&handle, index, &["192.0.2.1/24"], &["192.0.2.8/24"]).await;
    }

    #[test]
    fn skip_expired_secondary_address() {
        let mut cache = CacheInfo::default();
        cache.ifa_valid = 5;
        cache.ifa_preferred = 5;
        let mut msg = AddressMessage::default();
        msg.attributes.push(AddressAttribute::CacheInfo(cache));
        let address = Address(msg);
        // Neither a sub-second remainder nor an expired lifetime can be restored.
        for millis in [4100, 10000] {
            let saved = Instant::now() - std::time::Duration::from_millis(millis);
            assert!(!address.apply_lifetime(&mut AddressMessage::default(), saved));
        }
    }
}
