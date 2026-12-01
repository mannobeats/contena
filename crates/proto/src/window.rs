//! One connection between the engine and the agent carrying one of the Mac's or the guest's
//! connections, with flow control of its own.
//!
//! Apple's socket device writes what the guest sends into the Mac's end of the connection, and
//! when that end has no room it waits, holding the guest's CPU that sent it, and with it every
//! connection between the Mac and the guest. A client on the Mac that stopped reading a stream
//! froze them all for as long as it didn't read. So neither end may leave what arrives unread:
//! each reads the connection as it comes, and sends no more than [`WINDOW`] bytes the other end
//! hasn't passed on yet. The other end says how much it passed on as it does. A client that stops
//! reading holds up only its own connection, inside the guest, where waiting costs nothing.
//!
//! Each frame is a kind byte and a big-endian `u32`: `DATA` and that many bytes, `CREDIT` and how
//! many bytes were passed on, or `END` and zero, after which that end sends no more data.

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

/// The most bytes one end sends that the other hasn't passed on yet.
pub const WINDOW: u32 = 256 * 1024;
/// The most bytes in one frame.
const CHUNK: u32 = 64 * 1024;

const DATA: u8 = 0;
const CREDIT: u8 = 1;
const END: u8 = 2;

enum Frame {
    Data(Vec<u8>),
    Credit(u32),
    End,
}

/// How much may still be sent, and whether the other end is gone.
#[derive(Clone, Copy)]
struct Credit {
    left: u32,
    gone: bool,
}

/// Carries `plain`, a connection of the Mac's or the guest's, over `link`, a connection to the
/// other end, which runs this too. Returns once both directions have ended, or either connection
/// broke.
///
/// # Errors
/// Fails when either connection breaks, or the other end sends more than [`WINDOW`] allows.
pub async fn relay<L, P>(link: L, plain: P) -> io::Result<()>
where
    L: AsyncRead + AsyncWrite,
    P: AsyncRead + AsyncWrite,
{
    let (mut link_in, mut link_out) = tokio::io::split(link);
    let (mut plain_in, mut plain_out) = tokio::io::split(plain);
    let (frames, mut outgoing) = mpsc::unbounded_channel::<Frame>();
    let (arrived, mut delivering) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
    let (credit, unpassed) =
        (watch::Sender::new(Credit { left: WINDOW, gone: false }), AtomicU32::new(0));
    // Shared by the four directions below, which run in this one task.
    let (credit, unpassed) = (&credit, &unpassed);

    // Reads the link as it comes, whatever the plain connection does.
    let from_link = async {
        let read = read_link(&mut link_in, &arrived, credit, unpassed).await;
        credit.send_modify(|credit| credit.gone = true);
        drop(arrived);
        read
    };
    let to_plain = {
        let frames = frames.clone();
        async move {
            while let Some(Some(bytes)) = delivering.recv().await {
                plain_out.write_all(&bytes).await?;
                let passed = u32::try_from(bytes.len()).unwrap_or(CHUNK);
                unpassed.fetch_sub(passed, Ordering::Relaxed);
                // Fails only once the link is gone, and then the credit is no use.
                let _ = frames.send(Frame::Credit(passed));
            }
            plain_out.shutdown().await
        }
    };
    let from_plain = {
        let frames = frames;
        async move {
            let mut bytes = vec![0; CHUNK as usize];
            loop {
                let mut waiting = credit.subscribe();
                let now = *waiting
                    .wait_for(|credit| credit.left > 0 || credit.gone)
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the relay ended"))?;
                if now.gone {
                    return Ok(());
                }
                let room = now.left.min(CHUNK) as usize;
                let read = plain_in.read(&mut bytes[..room]).await?;
                if read == 0 {
                    let _ = frames.send(Frame::End);
                    return Ok(());
                }
                let spent = u32::try_from(read).unwrap_or(CHUNK);
                credit.send_modify(|credit| credit.left -= spent);
                let _ = frames.send(Frame::Data(bytes[..read].to_vec()));
            }
        }
    };
    // Ends once nothing more is sent: the plain connection has ended both ways.
    let to_link = async {
        while let Some(frame) = outgoing.recv().await {
            write_frame(&mut link_out, &frame).await?;
        }
        link_out.shutdown().await
    };
    tokio::try_join!(from_link, to_plain, from_plain, to_link).map(|_| ())
}

/// Reads frames until the link ends: data for the plain connection, credit for what may be sent.
async fn read_link<R: AsyncRead + Unpin>(
    link: &mut R,
    arrived: &mpsc::UnboundedSender<Option<Vec<u8>>>,
    credit: &watch::Sender<Credit>,
    unpassed: &AtomicU32,
) -> io::Result<()> {
    let refused = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    loop {
        let kind = match link.read_u8().await {
            Ok(kind) => kind,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        };
        let value = link.read_u32().await?;
        match kind {
            DATA => {
                // An empty frame is never sent, and taking them would queue without end.
                if value == 0 || value > CHUNK || unpassed.load(Ordering::Relaxed) + value > WINDOW
                {
                    return Err(refused("the other end sent data it may not"));
                }
                let mut bytes = vec![0; value as usize];
                link.read_exact(&mut bytes).await?;
                unpassed.fetch_add(value, Ordering::Relaxed);
                // Fails only once the plain connection is gone; what comes after is dropped.
                let _ = arrived.send(Some(bytes));
            }
            CREDIT => credit.send_modify(|credit| credit.left = credit.left.saturating_add(value)),
            END => {
                let _ = arrived.send(None);
            }
            _ => return Err(refused("an unknown frame came")),
        }
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(link: &mut W, frame: &Frame) -> io::Result<()> {
    let (kind, value, bytes): (u8, u32, &[u8]) = match frame {
        Frame::Data(bytes) => (DATA, u32::try_from(bytes.len()).unwrap_or(CHUNK), bytes),
        Frame::Credit(passed) => (CREDIT, *passed, &[]),
        Frame::End => (END, 0, &[]),
    };
    let mut header = [kind, 0, 0, 0, 0];
    header[1..].copy_from_slice(&value.to_be_bytes());
    link.write_all(&header).await?;
    link.write_all(bytes).await
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use tokio::io::{ReadBuf, duplex};

    use super::*;

    /// Counts the bytes read from and written to what it wraps.
    struct Counted<S> {
        inner: S,
        read: Arc<AtomicUsize>,
        written: Arc<AtomicUsize>,
    }

    impl<S> Counted<S> {
        fn new(inner: S) -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let (read, written) = (Arc::default(), Arc::default());
            (Self { inner, read: Arc::clone(&read), written: Arc::clone(&written) }, read, written)
        }
    }

    impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let before = buffer.filled().len();
            let polled = Pin::new(&mut self.inner).poll_read(context, buffer);
            self.read.fetch_add(buffer.filled().len() - before, Ordering::Relaxed);
            polled
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let polled = Pin::new(&mut self.inner).poll_write(context, bytes);
            if let Poll::Ready(Ok(count)) = polled {
                self.written.fetch_add(count, Ordering::Relaxed);
            }
            polled
        }

        fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(context)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(context)
        }
    }

    fn pattern(length: usize, seed: u8) -> Vec<u8> {
        (0..length).map(|at| u8::try_from(at % 251).unwrap_or(0) ^ seed).collect()
    }

    #[tokio::test]
    async fn carries_everything_both_ways_and_each_ones_end() {
        let (engine_link, agent_link) = duplex(4096);
        let (mut client, engine_plain) = duplex(64 * 1024);
        let (mut server, agent_plain) = duplex(64 * 1024);
        let engine = tokio::spawn(relay(engine_link, engine_plain));
        let agent = tokio::spawn(relay(agent_link, agent_plain));
        let (asked, answer) = (pattern(3 << 20, 1), pattern(5 << 20, 2));
        let sending = {
            let asked = asked.clone();
            tokio::spawn(async move {
                client.write_all(&asked).await.unwrap();
                client.shutdown().await.unwrap();
                let mut answered = Vec::new();
                client.read_to_end(&mut answered).await.unwrap();
                answered
            })
        };
        let mut heard = Vec::new();
        server.read_to_end(&mut heard).await.unwrap();
        assert!(heard == asked, "the server heard something else");
        server.write_all(&answer).await.unwrap();
        server.shutdown().await.unwrap();
        assert!(sending.await.unwrap() == answer, "the client heard something else");
        engine.await.unwrap().unwrap();
        agent.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_client_that_stops_reading_leaves_nothing_unread_on_the_link() {
        let (engine_link, agent_link) = duplex(1024);
        let (engine_link, read_by_engine, _) = Counted::new(engine_link);
        let (agent_link, _, written_by_agent) = Counted::new(agent_link);
        let (_client, engine_plain) = duplex(64 * 1024);
        let (mut server, agent_plain) = duplex(64 * 1024);
        tokio::spawn(relay(engine_link, engine_plain));
        tokio::spawn(relay(agent_link, agent_plain));
        let produced = Arc::new(AtomicUsize::new(0));
        let producing = Arc::clone(&produced);
        // The server streams forever; the client never reads.
        tokio::spawn(async move {
            let chunk = pattern(16 * 1024, 3);
            while server.write_all(&chunk).await.is_ok() {
                producing.fetch_add(chunk.len(), Ordering::Relaxed);
            }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (read, written) =
            (read_by_engine.load(Ordering::Relaxed), written_by_agent.load(Ordering::Relaxed));
        assert_eq!(read, written, "the engine left bytes unread on the link");
        let in_flight = 64 * 1024 + WINDOW as usize + 64 * 1024;
        assert!(written <= in_flight + 1024, "{written} bytes crossed for a client reading none");
        assert!(produced.load(Ordering::Relaxed) < 1 << 20, "the server wasn't held back");
    }

    #[tokio::test]
    async fn an_end_that_sends_empty_data_is_cut_off() {
        let (link, mut other) = duplex(1024);
        let (_client, plain) = duplex(1024);
        let relaying = tokio::spawn(relay(link, plain));
        other.write_all(&[DATA, 0, 0, 0, 0]).await.unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), relaying).await.unwrap();
        assert_eq!(ended.unwrap().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn an_end_that_sends_past_the_window_is_cut_off() {
        let (link, mut other) = duplex(1 << 20);
        let (_client, plain) = duplex(1024);
        let relaying = tokio::spawn(relay(link, plain));
        let mut frame = vec![DATA];
        frame.extend_from_slice(&CHUNK.to_be_bytes());
        frame.extend(std::iter::repeat_n(0, CHUNK as usize));
        for _ in 0..=WINDOW / CHUNK {
            if other.write_all(&frame).await.is_err() {
                break;
            }
        }
        let ended = tokio::time::timeout(Duration::from_secs(5), relaying).await.unwrap();
        assert_eq!(ended.unwrap().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
