//! Ports taken on the Mac, held in the guest so Docker doesn't choose them.
//!
//! Docker chooses the port of a container that publishes one without naming it in the guest,
//! where it binds it to see that it is free and tries the next when it isn't. It can't see the
//! Mac, where the engine then fails to listen for a port another program has, and the container
//! doesn't start. Holding those ports in the guest makes Docker's own check fail on them, so it
//! goes on to one that is free on both sides and reports that one.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Mutex, PoisonError};

use contena_proto::{Taken, Transport};
use socket2::{Domain, Socket, Type};

use crate::log;

#[derive(Debug, Default)]
pub(crate) struct Held(Mutex<HashMap<(Transport, u16), Socket>>);

impl Held {
    /// Holds exactly the ports of `taken`, letting go of the ones no longer in it. One that can't
    /// be held now, as while a socket of the guest's own has it, is tried again next time.
    pub(crate) fn set(&self, taken: &Taken) {
        let wanted: Vec<(Transport, u16)> = taken
            .tcp
            .iter()
            .map(|&port| (Transport::Tcp, port))
            .chain(taken.udp.iter().map(|&port| (Transport::Udp, port)))
            .collect();
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.retain(|port, _| wanted.contains(port));
        for port in wanted {
            if held.contains_key(&port) {
                continue;
            }
            // A port Docker already uses is in use here too, which is all holding it is for.
            if let Ok(socket) = hold(port) {
                held.insert(port, socket);
            }
        }
    }
}

/// A socket on `port` of every address, IPv4 and IPv6, that Docker's bind of any one of them
/// fails on: a listening one for TCP, as Docker reuses addresses that are only bound. Without
/// IPv6 it holds the IPv4 addresses.
fn hold((transport, port): (Transport, u16)) -> std::io::Result<Socket> {
    let kind = match transport {
        Transport::Tcp => Type::STREAM,
        Transport::Udp => Type::DGRAM,
    };
    let both = SocketAddr::from((Ipv6Addr::UNSPECIFIED, port));
    let socket = Socket::new(Domain::IPV6, kind, None)
        .and_then(|socket| {
            socket.set_only_v6(false)?;
            socket.bind(&both.into())?;
            Ok(socket)
        })
        .or_else(|_| {
            let socket = Socket::new(Domain::IPV4, kind, None)?;
            socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
            Ok::<_, std::io::Error>(socket)
        });
    let socket = socket.inspect_err(|error| {
        if error.kind() != std::io::ErrorKind::AddrInUse {
            log(format_args!("port {port}, taken on the Mac, can't be held: {error}"));
        }
    })?;
    if transport == Transport::Tcp {
        socket.listen(1)?;
    }
    Ok(socket)
}
