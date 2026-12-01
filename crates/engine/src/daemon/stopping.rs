//! Ending the engine when a signal asks it to, whatever else it is doing, and saying so in the log
//! when its tasks stop running.
//!
//! Signals are taken on a thread of their own, not by the async runtime, so an engine whose tasks
//! are all stuck still hears them. The first SIGTERM or SIGINT asks for a clean stop, which lets
//! the guest write its disk out. A second one, or a clean stop that doesn't end in time, ends the
//! process at once and kills the VM helpers with it.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use tokio::sync::mpsc;

use super::{STOP_PATIENCE, vmm};

/// How much longer than a clean stop may take the engine gets before it ends at once.
const STOP_SLACK: Duration = Duration::from_secs(10);
/// How long the engine's tasks may go without running before the log says they are stuck.
const STALL: Duration = Duration::from_secs(10);

/// Starts listening for SIGTERM and SIGINT. Each one asked for a clean stop arrives on the
/// returned channel, by name.
pub(crate) fn on_signals() -> io::Result<mpsc::UnboundedReceiver<&'static str>> {
    let mut signals = Signals::new([SIGTERM, SIGINT])?;
    let (asked, asking) = mpsc::unbounded_channel();
    std::thread::Builder::new().name("signals".to_owned()).spawn(move || {
        let mut stopping = false;
        for signal in signals.forever() {
            let name = if signal == SIGINT { "SIGINT" } else { "SIGTERM" };
            if stopping {
                end_now(&format!("{name} received while stopping"));
            }
            stopping = true;
            let _ = asked.send(name);
            std::thread::spawn(|| {
                std::thread::sleep(STOP_PATIENCE + STOP_SLACK);
                end_now("the stop didn't finish in time");
            });
        }
    })?;
    Ok(asking)
}

fn end_now(why: &str) -> ! {
    tracing::error!("{why}: ending the engine and its VM now");
    vmm::kill_all();
    std::process::exit(1)
}

/// Has a thread outside the runtime check that the engine's tasks still run, and log when they
/// don't: a task that blocks a thread it shouldn't stops every other task queued on it, and the
/// engine then answers nobody.
pub(crate) fn watch_the_runtime() {
    let started = Instant::now();
    let since_start = move || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let beat = Arc::new(AtomicU64::new(since_start()));
    tokio::spawn({
        let beat = Arc::clone(&beat);
        async move {
            loop {
                beat.store(since_start(), Ordering::Relaxed);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });
    let watching = std::thread::Builder::new().name("watchdog".to_owned()).spawn(move || {
        let mut stalled = false;
        loop {
            std::thread::sleep(STALL / 2);
            let silent =
                Duration::from_millis(since_start().saturating_sub(beat.load(Ordering::Relaxed)));
            if silent > STALL && !stalled {
                tracing::error!("the engine's tasks haven't run for {silent:?}; it answers nobody");
            } else if silent <= STALL && stalled {
                tracing::warn!("the engine's tasks run again");
            }
            stalled = silent > STALL;
        }
    });
    if let Err(error) = watching {
        tracing::warn!("the engine's tasks go unwatched: {error}");
    }
}
