//! Connections from the Mac, carried to where they belong in the guest.

use std::io;
use std::net::SocketAddr;

use contena_agent::daemon::SOCKET;
use contena_proto::{Forward, Transport, datagram, window};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpStream, UdpSocket, UnixStream};
use tokio_vsock::{VsockListener, VsockStream};

/// Waits before a listener takes the next connection after `error` refused one. Out of files, it
/// waits a second for some to close and says so; anything else passes at once. Either way the
/// listener goes on: one that stopped would leave its connections unanswered until a restart.
pub(crate) async fn not_taken(error: &io::Error) {
    let out_of_files = [rustix::io::Errno::MFILE, rustix::io::Errno::NFILE]
        .iter()
        .any(|code| error.raw_os_error() == Some(code.raw_os_error()));
    if out_of_files {
        crate::log("a connection waits: the agent has no files left to take it with");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    } else {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Every connection is Docker's socket, carried with flow control (see [`window`]).
pub(crate) async fn docker(listener: VsockListener) {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(taken) => taken,
            Err(error) => {
                not_taken(&error).await;
                continue;
            }
        };
        tokio::spawn(async move {
            if let Ok(socket) = UnixStream::connect(SOCKET).await {
                // Either side hanging up ends the connection; there is nothing to report.
                let _ = window::relay(stream, socket).await;
            }
        });
    }
}

/// Every connection names where it goes on its first line, then is that connection.
pub(crate) async fn forward(listener: VsockListener) {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(taken) => taken,
            Err(error) => {
                not_taken(&error).await;
                continue;
            }
        };
        tokio::spawn(async move {
            let _ = carry(stream).await;
        });
    }
}

async fn carry(stream: VsockStream) -> io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    let Forward { transport, to } = serde_json::from_str(&line)?;
    match transport {
        Transport::Tcp => {
            let target = TcpStream::connect(to).await?;
            window::relay(stream, target).await
        }
        Transport::Udp => datagrams(stream, to).await,
    }
}

/// One sender's datagrams, each framed on the stream, to and from the container.
async fn datagrams(stream: BufReader<VsockStream>, to: SocketAddr) -> io::Result<()> {
    let local: SocketAddr =
        if to.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { ([0; 16], 0).into() };
    let socket = UdpSocket::bind(local).await?;
    socket.connect(to).await?;
    let (mut incoming, mut outgoing) = tokio::io::split(stream);
    let to_container = async {
        let mut packet = Vec::new();
        loop {
            datagram::read(&mut incoming, &mut packet).await?;
            socket.send(&packet).await?;
        }
    };
    let from_container = async {
        let mut packet = vec![0; datagram::MAX];
        loop {
            let length = socket.recv(&mut packet).await?;
            datagram::write(&mut outgoing, &packet[..length]).await?;
        }
    };
    tokio::select! {
        ended = to_container => ended,
        ended = from_container => ended,
    }
}
