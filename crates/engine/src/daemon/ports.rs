//! Ports containers publish, listened for on the Mac and carried into the guest.
//!
//! Docker can give a port a container let go of to the next container before the first one's
//! proxy has said it is gone, so the two publications of one address overlap: the newer says
//! where connections go, and the Mac stops listening only when the last of them ends. Without
//! that, the newer container failed to start because the engine itself still held its port, or
//! lost its port when the older one's end arrived after it.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use contena_proto::{
    DOCKER_PORTS, FORWARD_PORT, Forward, Port, Taken, Transport, datagram, window,
};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use super::vmm::{Connection, Vmm};

/// A sender of datagrams that has been silent this long is forgotten.
const UDP_IDLE: Duration = Duration::from_secs(90);
/// The addresses Docker publishes a port on: every one and the Mac's own, in both versions.
const DOCKERS_ADDRESSES: [IpAddr; 4] = [
    IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    IpAddr::V4(Ipv4Addr::LOCALHOST),
    IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    IpAddr::V6(Ipv6Addr::LOCALHOST),
];

/// Where on the Mac a port is listened for.
type Address = (Transport, SocketAddr);

#[derive(Debug)]
struct Listening {
    /// Where connections go: the newest publication's container.
    to: watch::Sender<SocketAddr>,
    /// The containers of the publications that share the address, oldest first. Empty for one
    /// the engine made for itself, which nothing shares.
    docker: Vec<SocketAddr>,
    serving: JoinHandle<()>,
}

#[derive(Debug, Default)]
pub(crate) struct Ports {
    listening: Mutex<HashMap<Address, Listening>>,
    /// The last port Docker chose on each address, which is where it goes on from.
    chosen: Mutex<HashMap<(Transport, IpAddr), u16>>,
    /// Told when Docker chose a port, so the ports it will choose next are looked at on the
    /// Mac without waiting.
    pub(crate) chose: Notify,
}

impl Ports {
    /// Starts listening on the Mac for a port Docker publishes, or, when an earlier publication
    /// of the same address hasn't ended yet, sends its connections to this one's container. The
    /// error is a sentence for whoever started the container: Docker shows it and the container
    /// doesn't start.
    pub(crate) fn publish(&self, port: Port, vmm: &Arc<Vmm>) -> Result<(), String> {
        if DOCKER_PORTS.contains(&port.host_port) {
            let mut chosen = self.chosen.lock().unwrap_or_else(PoisonError::into_inner);
            chosen.insert((port.transport, port.host_ip), port.host_port);
            self.chose.notify_one();
        }
        let mut listening = self.listening.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(shared) = listening.get_mut(&(port.transport, port.host()))
            && !shared.docker.is_empty()
        {
            shared.docker.push(port.container());
            shared.to.send_replace(port.container());
            return Ok(());
        }
        let (to, serving) = Self::listen(port, vmm)?;
        let docker = vec![port.container()];
        listening.insert((port.transport, port.host()), Listening { to, docker, serving });
        Ok(())
    }

    /// Starts listening on the Mac for a port the engine publishes for itself, such as the
    /// Kubernetes API's. Fails when anything else, a container included, has its address.
    pub(crate) fn publish_own(&self, port: Port, vmm: &Arc<Vmm>) -> Result<(), String> {
        let mut listening = self.listening.lock().unwrap_or_else(PoisonError::into_inner);
        if listening.contains_key(&(port.transport, port.host())) {
            return Err(format!("Port {} is already in use on your Mac.", port.host_port));
        }
        let (to, serving) = Self::listen(port, vmm)?;
        listening
            .insert((port.transport, port.host()), Listening { to, docker: Vec::new(), serving });
        Ok(())
    }

    fn listen(
        port: Port,
        vmm: &Arc<Vmm>,
    ) -> Result<(watch::Sender<SocketAddr>, JoinHandle<()>), String> {
        let address = port.host();
        let failed = |error: io::Error| match error.kind() {
            io::ErrorKind::AddrInUse => {
                format!("Port {} is already in use on your Mac.", address.port())
            }
            io::ErrorKind::PermissionDenied => format!(
                "macOS doesn't let apps listen on {address}; ports below 1024 can only be published on every address."
            ),
            _ => format!("The Mac can't listen on {address}: {error}"),
        };
        let vmm = Arc::clone(vmm);
        let (to, target) = watch::channel(port.container());
        let serving = match port.transport {
            Transport::Tcp => {
                let listener =
                    bind(address, Type::STREAM).and_then(TcpListener::from_std).map_err(failed)?;
                tokio::spawn(serve_tcp(listener, vmm, target))
            }
            Transport::Udp => {
                let socket =
                    bind(address, Type::DGRAM).and_then(UdpSocket::from_std).map_err(failed)?;
                tokio::spawn(serve_udp(Arc::new(socket), vmm, target))
            }
        };
        Ok((to, serving))
    }

    /// One publication of `port` ended. The Mac stops listening once no other shares it, and
    /// has stopped when this returns, so the port can be published again at once.
    pub(crate) async fn unpublish(&self, port: &Port) {
        let stopped = {
            let mut listening = self.listening.lock().unwrap_or_else(PoisonError::into_inner);
            let address = (port.transport, port.host());
            let Some(shared) = listening.get_mut(&address) else { return };
            if let Some(index) = shared.docker.iter().position(|&to| to == port.container()) {
                shared.docker.remove(index);
            }
            if let Some(&newest) = shared.docker.last() {
                shared.to.send_replace(newest);
                return;
            }
            listening.remove(&address).map(|gone| gone.serving)
        };
        if let Some(serving) = stopped {
            serving.abort();
            // Done once the task is dropped, and the listener closed with it.
            let _ = serving.await;
        }
    }

    /// Stops listening for a port the engine published for itself.
    pub(crate) fn unpublish_own(&self, port: &Port) {
        let mut listening = self.listening.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(gone) = listening.remove(&(port.transport, port.host())) {
            gone.serving.abort();
        }
    }

    /// Stops listening for every port, as when the VM goes off. Docker in the next guest
    /// starts choosing ports from the first again.
    pub(crate) fn clear(&self) {
        self.chosen.lock().unwrap_or_else(PoisonError::into_inner).clear();
        for (_, gone) in self.listening.lock().unwrap_or_else(PoisonError::into_inner).drain() {
            gone.serving.abort();
        }
    }

    /// The ports Docker is about to choose that are taken on the Mac. Docker goes through
    /// [`DOCKER_PORTS`] in order, from the last port it chose on an address, so these are the
    /// [`AHEAD`] ports after the last on each address it publishes on; ports this engine holds
    /// for containers are Docker's own and not counted.
    pub(crate) fn taken_ahead(&self) -> Taken {
        let ours: Vec<Address> =
            self.listening.lock().unwrap_or_else(PoisonError::into_inner).keys().copied().collect();
        let chosen = self.chosen.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let taken = |transport: Transport, kind: Type| {
            let mut ahead: Vec<u16> = DOCKERS_ADDRESSES
                .iter()
                .flat_map(|&ip| next(chosen.get(&(transport, ip)).copied()))
                .collect();
            ahead.sort_unstable();
            ahead.dedup();
            ahead
                .into_iter()
                .filter(|&port| {
                    !ours.iter().any(|&(held, at)| held == transport && at.port() == port)
                })
                .filter(|&port| held_on_the_mac(kind, port))
                .collect()
        };
        Taken { tcp: taken(Transport::Tcp, Type::STREAM), udp: taken(Transport::Udp, Type::DGRAM) }
    }
}

/// How many of the ports Docker would choose next are looked at on the Mac: enough for every
/// container a test suite starts between two looks.
const AHEAD: u16 = 64;

/// The [`AHEAD`] ports of [`DOCKER_PORTS`] after `last`, going round to the first after the
/// end: the order Docker tries them in. Docker starts at the first when it has chosen none.
fn next(last: Option<u16>) -> impl Iterator<Item = u16> {
    let (first, end) = (*DOCKER_PORTS.start(), *DOCKER_PORTS.end());
    let mut port = last.filter(|last| DOCKER_PORTS.contains(last)).unwrap_or(end);
    (0..AHEAD).map(move |_| {
        port = if port >= end { first } else { port + 1 };
        port
    })
}

/// Whether a publication of `port` would fail on any address Docker publishes on.
fn held_on_the_mac(kind: Type, port: u16) -> bool {
    DOCKERS_ADDRESSES.iter().any(|&ip| {
        bind::<Socket>(SocketAddr::new(ip, port), kind)
            .is_err_and(|error| error.kind() == io::ErrorKind::AddrInUse)
    })
}

/// A socket on `address`, of whichever std type `kind` makes. An IPv6 one takes IPv6 only: Docker
/// publishes a port on `0.0.0.0` and on `::` separately.
fn bind<T: From<Socket>>(address: SocketAddr, kind: Type) -> io::Result<T> {
    let protocol = if kind == Type::STREAM { Protocol::TCP } else { Protocol::UDP };
    let socket = Socket::new(Domain::for_address(address), kind, Some(protocol))?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    if kind == Type::STREAM {
        socket.listen(1024)?;
    }
    Ok(socket.into())
}

/// A connection into the guest that goes on to `to`.
async fn carried(vmm: &Vmm, transport: Transport, to: SocketAddr) -> io::Result<Connection> {
    let mut guest = vmm.connect(FORWARD_PORT).await.map_err(io::Error::other)?;
    let mut line = serde_json::to_vec(&Forward { transport, to })?;
    line.push(b'\n');
    guest.write_all(&line).await?;
    Ok(guest)
}

async fn serve_tcp(listener: TcpListener, vmm: Arc<Vmm>, target: watch::Receiver<SocketAddr>) {
    loop {
        let client = match listener.accept().await {
            Ok((client, _)) => client,
            Err(error) => {
                super::not_taken(&error).await;
                continue;
            }
        };
        let vmm = Arc::clone(&vmm);
        let to = *target.borrow();
        tokio::spawn(async move {
            let _ = client.set_nodelay(true);
            if let Ok(guest) = carried(&vmm, Transport::Tcp, to).await {
                // Either side hanging up ends the connection; there is nothing to report.
                let _ = window::relay(guest, client).await;
            }
        });
    }
}

/// Each sender gets its own connection into the guest, so the container's answers find their way
/// back to it.
/// Each sender's connection is a task of this one's, so all of them, and the socket they share,
/// end with it.
async fn serve_udp(socket: Arc<UdpSocket>, vmm: Arc<Vmm>, target: watch::Receiver<SocketAddr>) {
    let senders: Arc<Mutex<HashMap<SocketAddr, tokio::sync::mpsc::Sender<Vec<u8>>>>> =
        Arc::default();
    let mut carrying = tokio::task::JoinSet::new();
    let mut packet = vec![0; datagram::MAX];
    while let Ok((length, sender)) = socket.recv_from(&mut packet).await {
        while carrying.try_join_next().is_some() {}
        let known = senders.lock().unwrap_or_else(PoisonError::into_inner).get(&sender).cloned();
        let queue = if let Some(queue) = known {
            queue
        } else {
            let (queue, queued) = tokio::sync::mpsc::channel(64);
            let to = *target.borrow();
            senders.lock().unwrap_or_else(PoisonError::into_inner).insert(sender, queue.clone());
            let (socket, vmm, senders) =
                (Arc::clone(&socket), Arc::clone(&vmm), Arc::clone(&senders));
            carrying.spawn(async move {
                let _ = carry_udp(&socket, &vmm, sender, to, queued).await;
                senders.lock().unwrap_or_else(PoisonError::into_inner).remove(&sender);
            });
            queue
        };
        // A full queue drops the datagram, as a busy network would.
        let _ = queue.try_send(packet[..length].to_vec());
    }
}

async fn carry_udp(
    socket: &UdpSocket,
    vmm: &Vmm,
    sender: SocketAddr,
    to: SocketAddr,
    mut queued: tokio::sync::mpsc::Receiver<Vec<u8>>,
) -> io::Result<()> {
    let (mut from_guest, mut to_guest) = tokio::io::split(carried(vmm, Transport::Udp, to).await?);
    let mut answer = Vec::new();
    loop {
        tokio::select! {
            packet = queued.recv() => match packet {
                Some(packet) => datagram::write(&mut to_guest, &packet).await?,
                None => return Ok(()),
            },
            read = datagram::read(&mut from_guest, &mut answer) => {
                read?;
                socket.send_to(&answer, sender).await?;
            }
            () = tokio::time::sleep(UDP_IDLE) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_starts_at_the_first_port_and_goes_on_from_the_last_it_chose() {
        let first: Vec<u16> = next(None).take(3).collect();
        assert_eq!(first, [32768, 32769, 32770]);
        let after: Vec<u16> = next(Some(40000)).take(2).collect();
        assert_eq!(after, [40001, 40002]);
        assert_eq!(next(None).count(), usize::from(AHEAD));
    }

    #[test]
    fn after_the_last_port_docker_goes_round_to_the_first() {
        let round: Vec<u16> = next(Some(60998)).take(3).collect();
        assert_eq!(round, [60999, 32768, 32769]);
    }

    #[test]
    fn a_port_another_program_holds_is_taken() {
        let ports = Ports::default();
        let last = 45000;
        ports
            .chosen
            .lock()
            .unwrap()
            .insert((Transport::Tcp, IpAddr::V4(Ipv4Addr::LOCALHOST)), last);
        let Some(other) = (last + 1..last + AHEAD)
            .find_map(|port| std::net::TcpListener::bind(("127.0.0.1", port)).ok())
        else {
            return;
        };
        let port = other.local_addr().unwrap().port();
        assert!(ports.taken_ahead().tcp.contains(&port), "{port} wasn't found");
        drop(other);
        assert!(!ports.taken_ahead().tcp.contains(&port), "{port} is still taken");
    }

    /// A VM helper that is gone at once: enough for publications no connection goes through.
    fn no_vm(folder: &std::path::Path) -> Arc<Vmm> {
        let machine = super::super::vmm::Machine {
            cpus: 1,
            memory_bytes: 0,
            kernel: folder.into(),
            command_line: String::new(),
            disks: Vec::new(),
            shares: Vec::new(),
            rosetta_tag: None,
            console: folder.into(),
            mac_address: String::new(),
            host_port: 0,
        };
        Arc::new(Vmm::start(std::path::Path::new("/bin/cat"), &machine, folder).unwrap())
    }

    fn docker_port(host_port: u16, container: [u8; 4]) -> Port {
        Port {
            transport: Transport::Tcp,
            host_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            host_port,
            container_ip: IpAddr::from(container),
            container_port: 80,
        }
    }

    /// Held by each test that publishes, so none is handed a port another just let go of.
    static PUBLISHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    /// Publishes a port for `container` on a free port of the Mac, and returns the port. A port
    /// found free can be taken before it is published; another is tried then.
    fn publish_anywhere(ports: &Ports, vmm: &Arc<Vmm>, container: [u8; 4]) -> Port {
        (0..10)
            .find_map(|_| {
                let port = docker_port(free_port(), container);
                ports.publish(port, vmm).ok().map(|()| port)
            })
            .unwrap()
    }

    fn listened_for(port: u16) -> bool {
        std::net::TcpListener::bind(("127.0.0.1", port)).is_err()
    }

    #[tokio::test]
    async fn a_port_docker_gives_the_next_container_before_the_last_one_ended_is_published() {
        let _publishing = PUBLISHING.lock().await;
        let folder = tempfile::tempdir().unwrap();
        let (ports, vmm) = (Ports::default(), no_vm(folder.path()));
        let old = publish_anywhere(&ports, &vmm, [172, 17, 0, 2]);
        let port = old.host_port;
        let new = docker_port(port, [172, 17, 0, 3]);
        ports.publish(new, &vmm).unwrap();
        ports.unpublish(&old).await;
        assert!(listened_for(port), "the newer container lost its port");
        ports.unpublish(&new).await;
        assert!(!listened_for(port), "the port outlived both containers");
    }

    #[tokio::test]
    async fn a_port_published_again_right_after_it_ended_is_listened_for() {
        let _publishing = PUBLISHING.lock().await;
        let folder = tempfile::tempdir().unwrap();
        let (ports, vmm) = (Ports::default(), no_vm(folder.path()));
        let first = publish_anywhere(&ports, &vmm, [172, 17, 0, 2]);
        ports.unpublish(&first).await;
        ports.publish(docker_port(first.host_port, [172, 17, 0, 3]), &vmm).unwrap();
        assert!(listened_for(first.host_port));
    }

    #[tokio::test]
    async fn the_engines_own_port_is_shared_with_nobody() {
        let _publishing = PUBLISHING.lock().await;
        let folder = tempfile::tempdir().unwrap();
        let (ports, vmm) = (Ports::default(), no_vm(folder.path()));
        let docker = publish_anywhere(&ports, &vmm, [172, 17, 0, 2]);
        assert!(ports.publish_own(docker_port(docker.host_port, [127, 0, 0, 1]), &vmm).is_err());
        let own = (0..10)
            .find_map(|_| {
                let own = docker_port(free_port(), [127, 0, 0, 1]);
                ports.publish_own(own, &vmm).ok().map(|()| own)
            })
            .unwrap();
        assert!(ports.publish(docker_port(own.host_port, [172, 17, 0, 4]), &vmm).is_err());
    }

    #[test]
    fn a_port_in_use_is_refused() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = taken.local_addr().unwrap();
        let error = bind::<std::net::TcpListener>(address, Type::STREAM).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
    }

    #[test]
    fn ipv4_and_ipv6_listen_on_the_same_port_side_by_side() {
        let first = bind::<std::net::TcpListener>("[::]:0".parse().unwrap(), Type::STREAM).unwrap();
        let port = first.local_addr().unwrap().port();
        let address = SocketAddr::from(([0, 0, 0, 0], port));
        bind::<std::net::TcpListener>(address, Type::STREAM).unwrap();
    }
}
