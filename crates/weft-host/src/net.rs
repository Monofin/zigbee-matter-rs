//! The node's loop: Weft's sans-IO node driven from the bridge's tokio task.
use crate::endpoints::{self, AGGREGATOR, AGGREGATOR_KEY, key};
use anyhow::{Context as _, Result, anyhow};
use matter_api::{
    Applied, AttributePath, EndpointFeatures, Gesture, Instance, Kind, Request, Samples, Update,
    Updates,
};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::unix::AsyncFd;
use tokio::sync::{Notify, mpsc, watch};
use weft_dnssd::Destination;
use weft_dnssd::responder::{MDNS_GROUP_V6, MDNS_PORT};
use weft_im::engine::model::Endpoint;
use weft_node::app::switch as sw;
use weft_node::factory::FactoryData;
use weft_node::io::{LinuxPlatform, bind_matter, bind_mdns, watch_interfaces};
use weft_node::runtime::{Config, ExposeError, FileStore, MdnsHost, Node};
use weft_tlv::Value;

type N = Node<FileStore>;

fn ex(e: ExposeError) -> anyhow::Error {
    anyhow!("{e:?}")
}

/// The interface of the IPv4 default route, from /proc/net/route.
fn default_interface() -> Result<String> {
    let routes = std::fs::read_to_string("/proc/net/route").context("/proc/net/route")?;
    routes
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<_> = l.split_whitespace().collect();
            (f.len() > 2 && f[1] == "00000000").then(|| f[0].to_string())
        })
        .next()
        .context("no default route: cannot choose the Matter interface")
}

/// A bridged endpoint as the node serves it.
struct Served {
    key: Vec<u8>,
    kind: Kind,
    features: EndpointFeatures,
    reachable: bool,
}

struct Bridge {
    aggregator: u16,
    served: BTreeMap<u16, Served>,
    /// The values last given to the node, by the bridge's path.
    given: BTreeMap<AttributePath, Option<i64>>,
    /// Paths the node refused, logged once each.
    refused: BTreeSet<AttributePath>,
    /// Button releases due: the node derives long presses from how long a
    /// press lasts, so a Hold gesture is a press held past the long-press
    /// time.
    releases: BTreeMap<Instant, Vec<u16>>,
    instance_id: String,
}

impl Bridge {
    fn expose(&mut self, node: &mut N, ep: u16, kind: Kind, features: &EndpointFeatures) -> Result<u16> {
        let e = endpoints::endpoint(node, self.aggregator, ep, kind, features, &self.instance_id)?;
        let k = key(ep);
        let n = node
            .expose(&k, e, Instant::now())
            .map_err(|e| anyhow!("endpoint {ep}: {e:?}"))?;
        self.served.insert(
            ep,
            Served {
                key: k,
                kind,
                features: features.only(ep),
                reachable: true,
            },
        );
        self.given.retain(|p, _| p.0 != ep);
        Ok(n)
    }

    fn withdraw(&mut self, node: &mut N, ep: u16) -> Result<()> {
        if let Some(s) = self.served.remove(&ep) {
            node.withdraw(&s.key, Instant::now()).map_err(ex)?;
        }
        self.given.retain(|p, _| p.0 != ep);
        Ok(())
    }

    /// Gives the node every value and reachability that changed.
    fn sync(&mut self, node: &mut N, samples: &Samples, freshness: Duration) {
        let now = Instant::now();
        for (&path, sample) in samples.iter() {
            let Some(s) = self.served.get(&path.0) else {
                continue;
            };
            if self.given.get(&path) == Some(&sample.value) {
                continue;
            }
            let r = give(node, &s.key, path, sample.value, now);
            if let Err(e) = r
                && self.refused.insert(path) {
                    eprintln!("Matter: endpoint {} {:#06x}/{:#06x}: value {:?} refused: {e:#}", path.0, path.1, path.2, sample.value);
                }
            self.given.insert(path, sample.value);
        }
        for (&ep, s) in &mut self.served {
            let reachable = samples.reachable(ep, now, freshness);
            if reachable != s.reachable {
                if let Err(e) = node.set_reachable(&s.key, reachable, now) {
                    eprintln!("Matter: endpoint {ep}: reachable {reachable}: {e:?}");
                }
                s.reachable = reachable;
            }
        }
    }

    fn gesture(&mut self, node: &mut N, ep: u16, g: Gesture) {
        let Some(s) = self.served.get(&ep) else {
            return;
        };
        let now = Instant::now();
        let mut position = |p: u64| {
            node.report_attribute(&s.key, sw::ID, sw::attr::CURRENT_POSITION, Value::Unsigned(p), now)
        };
        let r = match g {
            Gesture::Single => position(1).and_then(|()| position(0)),
            Gesture::Double => position(1)
                .and_then(|()| position(0))
                .and_then(|()| position(1))
                .and_then(|()| position(0)),
            Gesture::Hold => {
                let held = sw::Config::momentary(0).long_press_ms;
                self.releases
                    .entry(now + Duration::from_millis(held + 1))
                    .or_default()
                    .push(ep);
                position(1)
            }
        };
        if let Err(e) = r {
            eprintln!("Matter: button {ep}: {g:?}: {e:?}");
        }
    }

    fn release_due(&mut self, node: &mut N) {
        let now = Instant::now();
        let due: Vec<_> = self.releases.range(..=now).map(|(k, _)| *k).collect();
        for at in due {
            for ep in self.releases.remove(&at).unwrap_or_default() {
                if let Some(s) = self.served.get(&ep) {
                    let _ = node.report_attribute(&s.key, sw::ID, sw::attr::CURRENT_POSITION, Value::Unsigned(0), now);
                }
            }
        }
    }

    fn apply(&mut self, node: &mut N, update: &Update) -> Result<Applied> {
        matter_api::check_endpoints(&update.kinds, &update.features)?;
        let mut applied = Applied::default();
        let current: BTreeSet<u16> = self.served.keys().copied().collect();
        for (&ep, &kind) in &update.kinds {
            if let Some(s) = self.served.get(&ep) {
                let same = crate::same_shape(ep, (s.kind, &s.features), (kind, &update.features))?;
                if !same && !update.same_id_reshape {
                    anyhow::bail!("endpoint {ep} would change shape under the same ID");
                }
            }
        }
        for &ep in current.difference(&update.kinds.keys().copied().collect()) {
            self.withdraw(node, ep)?;
            applied.retired.push(ep);
        }
        for (&ep, &kind) in &update.kinds {
            let only = update.features.only(ep);
            match self.served.get(&ep) {
                None => {
                    self.expose(node, ep, kind, &update.features)?;
                    applied.added.push(ep);
                }
                Some(s) if s.kind == kind && format!("{:?}", s.features.labels) == format!("{:?}", only.labels)
                    && s.features.names == only.names && s.features.serials == only.serials => {}
                Some(s) => {
                    let reshaped = !crate::same_shape(ep, (s.kind, &s.features), (kind, &update.features))?;
                    self.withdraw(node, ep)?;
                    self.expose(node, ep, kind, &update.features)?;
                    if reshaped {
                        applied.reshaped.push(ep);
                    } else {
                        applied.updated.push(ep);
                    }
                }
            }
        }
        Ok(applied)
    }
}

/// The value the node takes for a sample at `path`.
fn value(path: AttributePath, v: Option<i64>) -> Value {
    match (path.1, path.2, v) {
        (_, _, None) => Value::Null,
        // Temperature and Pressure MeasuredValue are int16.
        (0x0402 | 0x0403, 0..=3, Some(v)) => Value::Signed(v),
        // Boolean State StateValue.
        (0x0045, 0, Some(v)) => Value::Bool(v != 0),
        (_, _, Some(v)) => Value::Unsigned(v.max(0) as u64),
    }
}

fn give(node: &mut N, key: &[u8], path: AttributePath, v: Option<i64>, now: Instant) -> Result<()> {
    let value = value(path, v);
    match path.1 {
        // Power Source.
        0x002F => node.set_power_source(key, path.2, value, now).map_err(ex),
        _ => node.report_attribute(key, path.1, path.2, value, now).map_err(ex),
    }
}

fn send_all(node: &mut N, matter: &UdpSocket, mdns: &UdpSocket, index: u32) {
    // A datagram the network refuses is lost as it would be on the wire;
    // MRP retransmits what needs it.
    while let Some(t) = node.poll_transmit() {
        let _ = matter.send_to(&t.data, t.to);
    }
    while let Some(t) = node.poll_mdns_transmit() {
        let to = match t.to {
            Destination::Multicast => SocketAddr::V6(SocketAddrV6::new(MDNS_GROUP_V6, MDNS_PORT, 0, index)),
            Destination::Unicast(a) => a,
        };
        let _ = mdns.send_to(&t.data, to);
    }
}

fn sync_multicast(matter: &UdpSocket, index: u32, joined: &mut BTreeSet<Ipv6Addr>, want: &BTreeSet<Ipv6Addr>) {
    for a in joined.difference(want) {
        let _ = matter.leave_multicast_v6(a, index);
    }
    for a in want.difference(joined) {
        if let Err(e) = matter.join_multicast_v6(a, index) {
            eprintln!("Matter: joining group address {a}: {e}");
        }
    }
    *joined = want.clone();
}

#[allow(clippy::too_many_arguments)]
pub async fn serve(
    settings: Instance<'_>,
    dir: &Path,
    factory: FactoryData,
    kinds: &BTreeMap<u16, Kind>,
    features: &EndpointFeatures,
    mut rx: watch::Receiver<Samples>,
    mut gestures: mpsc::Receiver<(u16, Gesture)>,
    _requests: mpsc::Sender<Request>,
    mut updates: Option<Updates>,
    stop: &Notify,
) -> Result<()> {
    let ifname = default_interface()?;
    let iface = weft_dnssd::linux::interfaces()
        .context("interfaces")?
        .into_iter()
        .find(|i| i.name == ifname)
        .with_context(|| format!("no interface {ifname}"))?;
    let mac = iface.mac.clone().with_context(|| format!("{ifname} has no MAC address"))?;
    let host = MdnsHost {
        host: weft_dnssd::matter::host_name(&mac).map_err(|e| anyhow!("host name: {e:?}"))?,
        addresses: iface.usable_addresses(),
    };
    let mut cfg = Config::new(&ifname);
    cfg.port = settings.matter_port;
    let matter = bind_matter(cfg.port).with_context(|| format!("UDP port {}", cfg.port))?;
    let mdns = bind_mdns(iface.index).with_context(|| format!("mDNS on {ifname}"))?;
    mdns.set_nonblocking(true)?;
    let mut node = Node::new(factory, cfg, FileStore::new(dir.join("state.tlv")), Some(host), Instant::now())
        .map_err(|e| anyhow!("Matter node: {e}"))?;
    node.set_platform(Box::new(LinuxPlatform::new(&ifname)), Instant::now())?;
    node.set_wall_clock(Some((std::time::SystemTime::now(), 0)), Instant::now())?;

    let aggregator_endpoint = {
        let e = Endpoint {
            device_types: vec![AGGREGATOR],
            full_family: true,
            ..Default::default()
        };
        node.expose(AGGREGATOR_KEY, e, Instant::now()).map_err(ex)?
    };
    let mut bridge = Bridge {
        aggregator: aggregator_endpoint,
        served: BTreeMap::new(),
        given: BTreeMap::new(),
        refused: BTreeSet::new(),
        releases: BTreeMap::new(),
        instance_id: settings.instance_id.to_string(),
    };
    let mut numbers = Vec::new();
    for (&ep, &kind) in kinds {
        numbers.push((ep, bridge.expose(&mut node, ep, kind, features)?));
    }
    node.exposure_restored(Instant::now())?;
    let (fabrics, open) = {
        let c = node.core();
        (c.fabrics.len(), c.window().is_some())
    };
    eprintln!(
        "Matter (Weft) on {ifname} port {}: {fabrics} fabric(s), commissioning window {}; aggregator on endpoint {aggregator_endpoint}, {} bridged endpoints",
        settings.matter_port,
        if open { "open" } else { "closed" },
        numbers.len()
    );
    eprintln!(
        "Matter endpoints (bridge -> node): {}",
        numbers.iter().map(|(a, b)| format!("{a}->{b}")).collect::<Vec<_>>().join(" ")
    );

    let freshness = settings.freshness;
    bridge.sync(&mut node, &rx.borrow_and_update(), freshness);

    let index = iface.index;
    // SAFETY (each register): the AsyncFd owns the socket, so its
    // descriptor stays open and the same for the AsyncFd's whole life.
    let matter = unsafe { AsyncFd::register(matter) }.map_err(|e| anyhow!("{e:?}"))?;
    let mdns = unsafe { AsyncFd::register(mdns) }.map_err(|e| anyhow!("{e:?}"))?;
    let links = match watch_interfaces() {
        Ok(fd) => Some(unsafe { AsyncFd::register(fd) }.map_err(|e| anyhow!("{e:?}"))?),
        Err(e) => {
            eprintln!("Matter: not watching interface changes: {e}");
            None
        }
    };
    let mut joined = BTreeSet::new();
    let mut buf = vec![0u8; 9000];
    loop {
        send_all(&mut node, matter.get_ref(), mdns.get_ref(), index);
        let want: BTreeSet<Ipv6Addr> = node.multicast_addresses().into_iter().collect();
        if want != joined {
            sync_multicast(matter.get_ref(), index, &mut joined, &want);
        }
        let next = [
            node.poll_timeout(),
            bridge.releases.keys().next().copied(),
            rx.borrow().activity_deadline(Instant::now(), freshness),
        ]
        .into_iter()
        .flatten()
        .min();
        let sleep = async {
            match next {
                Some(t) => tokio::time::sleep_until(t.into()).await,
                None => std::future::pending().await,
            }
        };
        let links_ready = async {
            match &links {
                Some(l) => {
                    let mut g = l.readable().await?;
                    // Empty the netlink socket: what changed is read again
                    // from the interfaces.
                    let mut b = [0u8; 8192];
                    while nix_recv(l.get_ref(), &mut b) {}
                    g.clear_ready();
                    Ok::<_, std::io::Error>(())
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            r = matter.readable() => {
                let mut g = r?;
                loop {
                    match g.get_inner().recv_from(&mut buf) {
                        Ok((n, from)) => node.receive(&buf[..n], from, Instant::now())?,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => { g.clear_ready(); break; }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        // ICMP errors of earlier sends surface here on Linux.
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            r = mdns.readable() => {
                let mut g = r?;
                loop {
                    match g.get_inner().recv_from(&mut buf) {
                        Ok((n, from)) => node.receive_mdns(&buf[..n], from, Instant::now())?,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => { g.clear_ready(); break; }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            r = links_ready => {
                r?;
                node.network_interfaces_changed(Instant::now())?;
            }
            () = sleep => {}
            r = rx.changed() => {
                if r.is_err() {
                    return Ok(());
                }
                let samples = rx.borrow_and_update().clone();
                bridge.sync(&mut node, &samples, freshness);
            }
            Some((ep, g)) = gestures.recv() => bridge.gesture(&mut node, ep, g),
            Some((update, reply)) = async {
                match &mut updates {
                    Some(u) => u.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let r = bridge.apply(&mut node, &update);
                if r.is_ok() {
                    bridge.sync(&mut node, &rx.borrow(), freshness);
                }
                let _ = reply.send(r);
            }
            () = stop.notified() => {
                node.shut_down(Instant::now())?;
                send_all(&mut node, matter.get_ref(), mdns.get_ref(), index);
                return Ok(());
            }
        }
        node.handle_timeout(Instant::now())?;
        bridge.release_due(&mut node);
        // Values the node has for the application: the bridge's sensors
        // take no commands, so effects are only logged.
        for (ep, e) in node.take_effects() {
            eprintln!("Matter: endpoint {ep}: {e:?}");
        }
    }
}

/// Reads one message from a non-blocking socket; whether there was one.
fn nix_recv(fd: &std::os::fd::OwnedFd, buf: &mut [u8]) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: a plain read into a buffer we own, on a descriptor we own.
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    n > 0
}
