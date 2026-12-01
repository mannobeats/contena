//! The engine as the app and `cx` use it: a process they start, ask and stop over its socket.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use contena_proto::rpc::{self, Caller, Incoming};
use rustix::fs::FlockOperation;
use rustix::process::{Pid, Signal};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::api::{ClientCall, EngineNote, Status};
use crate::error::{Error, Result};
use crate::home::Home;

const PROGRAM: &str = "contena-engine";
const START_PATIENCE: Duration = Duration::from_secs(10);
/// How long an engine gets to stop when asked: its own limit for the VM, and a little more.
/// One that takes longer is stuck, and is ended with signals.
const STOP_PATIENCE: Duration =
    crate::daemon::STOP_PATIENCE.saturating_add(Duration::from_secs(10));
/// How long an engine sent a signal gets to end before the next, stronger one.
const SIGNAL_PATIENCE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct Engine {
    home: Home,
    program: PathBuf,
}

/// An open conversation with the engine. Its calls end when it is dropped.
struct Connection {
    caller: Caller,
    notes: mpsc::UnboundedReceiver<Incoming<EngineNote>>,
}

/// Keeps the engine's VM awake until dropped.
#[derive(Debug)]
pub struct Hold {
    _connection: Caller,
    notes: mpsc::UnboundedReceiver<Incoming<EngineNote>>,
}

impl Hold {
    /// Waits until the engine is gone, and this hold with it: whoever wants the VM awake takes a
    /// new one from the engine's next run.
    pub async fn lost(&mut self) {
        while self.notes.recv().await.is_some() {}
    }
}

/// The engine's status each time its phase changes.
#[derive(Debug)]
pub struct Changes {
    _connection: Caller,
    notes: mpsc::UnboundedReceiver<Incoming<EngineNote>>,
}

impl Changes {
    /// The next status, or `None` once the engine has stopped.
    pub async fn next(&mut self) -> Option<Status> {
        let (EngineNote::Changed(status), answer) = self.notes.recv().await?.split();
        answer.send(Ok::<_, String>(())).await;
        Some(status)
    }
}

/// Ends process `pid`, which `running` says is still there: SIGTERM, which a stuck engine may
/// not act on, then a second, on which it ends at once and kills its VM, then SIGKILL. Each gets
/// `patience`.
async fn end(pid: Pid, patience: Duration, running: impl Fn() -> bool) {
    for signal in [Signal::TERM, Signal::TERM, Signal::KILL] {
        let _ = rustix::process::kill_process(pid, signal);
        let sent = Instant::now();
        while sent.elapsed() < patience {
            if !running() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Engine {
    /// The engine for `home`. Its program is `$CONTENA_ENGINE`, else `bundled` (the app's
    /// copy), else the one next to this program, else the one in the app bundle this program is
    /// part of, which is where `cx` finds it.
    #[must_use]
    pub fn locate(home: Home, bundled: Option<&Path>) -> Self {
        let own = std::env::current_exe().and_then(std::fs::canonicalize).unwrap_or_default();
        let folder = own.parent().unwrap_or_else(|| Path::new(""));
        let beside = folder.join(PROGRAM);
        let in_bundle = folder.join("../../engine").join(PROGRAM);
        let in_bundle = std::fs::canonicalize(&in_bundle).unwrap_or(in_bundle);
        let program = std::env::var_os("CONTENA_ENGINE")
            .map(PathBuf::from)
            .or_else(|| bundled.map(Path::to_path_buf))
            .unwrap_or_else(|| if in_bundle.is_file() { in_bundle } else { beside });
        Self { home, program }
    }

    #[must_use]
    pub const fn home(&self) -> &Home {
        &self.home
    }

    /// What the engine is doing. An engine that isn't running is `Stopped`, not an error.
    pub async fn status(&self) -> Status {
        match self.connect().await {
            Ok(connection) => connection
                .caller
                .call(&ClientCall::Status)
                .await
                .unwrap_or_else(|_| Status::stopped()),
            Err(_) => Status::stopped(),
        }
    }

    /// Starts the engine, or wakes its VM, and returns once Docker answers.
    ///
    /// # Errors
    /// Fails with the engine's own sentence when the VM doesn't start, and with `Missing` when the
    /// engine isn't installed where it should be.
    pub async fn start(&self) -> Result<()> {
        let connection = match self.connect().await {
            Ok(connection) => connection,
            Err(_) => self.launch().await?,
        };
        Ok(connection.caller.call(&ClientCall::Start).await?)
    }

    /// Stops the engine: its containers, its VM and the process. Returns once the process is
    /// gone, so a start right after begins a new one. Does nothing when the engine is stopped.
    /// An engine that doesn't stop in time is ended with signals, and its VM with it.
    ///
    /// # Errors
    /// Fails when the engine goes away without answering.
    pub async fn stop(&self) -> Result<()> {
        let Ok(mut connection) = self.connect().await else { return Ok(()) };
        let asked = connection.caller.call::<_, ()>(&ClientCall::Stop);
        let Ok(answered) = tokio::time::timeout(STOP_PATIENCE, asked).await else {
            tracing::warn!("the engine didn't stop within {STOP_PATIENCE:?}; ending it");
            self.end().await;
            return Ok(());
        };
        answered?;
        // The engine closes its connections as it exits.
        let gone = async { while connection.notes.recv().await.is_some() {} };
        let _ = tokio::time::timeout(START_PATIENCE, gone).await;
        Ok(())
    }

    /// Ends an engine that doesn't answer.
    async fn end(&self) {
        if let Some(pid) = self.running_pid() {
            end(pid, SIGNAL_PATIENCE, || self.running_pid().is_some()).await;
        }
    }

    /// The process ID of the engine that holds the lock, or `None` when none does.
    fn running_pid(&self) -> Option<Pid> {
        let lock = std::fs::File::open(self.home.engine_lock()).ok()?;
        if rustix::fs::flock(&lock, FlockOperation::NonBlockingLockShared).is_ok() {
            return None;
        }
        let pid = std::fs::read_to_string(self.home.engine_lock()).ok()?;
        pid.trim().parse().ok().and_then(Pid::from_raw)
    }

    /// Starts the Kubernetes cluster with the saved settings and makes it `kubectl`'s current
    /// one. Returns once its API answers; the first time, that includes fetching k3s.
    ///
    /// # Errors
    /// Fails with the engine's sentence when the cluster doesn't start.
    pub async fn start_kubernetes(&self) -> Result<()> {
        Ok(self.connect().await?.caller.call(&ClientCall::KubernetesStart).await?)
    }

    /// Stops the cluster and takes it out of the kubeconfig. Its objects are kept.
    ///
    /// # Errors
    /// Fails with `Stopped` when the engine isn't running.
    pub async fn stop_kubernetes(&self) -> Result<()> {
        Ok(self.connect().await?.caller.call(&ClientCall::KubernetesStop).await?)
    }

    /// Deletes everything in the cluster and starts a fresh one.
    ///
    /// # Errors
    /// Fails with the engine's sentence when the fresh cluster doesn't start.
    pub async fn reset_kubernetes(&self) -> Result<()> {
        Ok(self.connect().await?.caller.call(&ClientCall::KubernetesReset).await?)
    }

    /// Deletes the engine's data disk: every image, container and volume. Settings stay, so the
    /// next start makes a fresh engine the same size.
    ///
    /// # Errors
    /// Fails when the engine can't be stopped first or the disk can't be removed.
    pub async fn reset(&self) -> Result<()> {
        self.stop().await?;
        match std::fs::remove_file(self.home.data_disk()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Whether the engine was ever started: its data disk exists.
    #[must_use]
    pub fn created(&self) -> bool {
        self.home.data_disk().exists()
    }

    /// Whether the engine's program is where it should be.
    #[must_use]
    pub fn installed(&self) -> bool {
        self.program.is_file()
    }

    /// Wakes the VM and keeps it awake while something watches it, as an open window does.
    ///
    /// # Errors
    /// Fails with `Stopped` when the engine isn't running.
    pub async fn hold(&self) -> Result<Hold> {
        let Connection { caller, notes } = self.connect().await?;
        caller.call::<_, ()>(&ClientCall::Hold).await?;
        Ok(Hold { _connection: caller, notes })
    }

    /// Follows the engine's phase.
    ///
    /// # Errors
    /// Fails with `Stopped` when the engine isn't running.
    pub async fn changes(&self) -> Result<Changes> {
        let Connection { caller, notes } = self.connect().await?;
        caller.call::<_, ()>(&ClientCall::Subscribe).await?;
        Ok(Changes { _connection: caller, notes })
    }

    async fn connect(&self) -> Result<Connection> {
        let stream =
            UnixStream::connect(self.home.engine_socket()).await.map_err(|_| Error::Stopped)?;
        let (reader, writer) = stream.into_split();
        let (caller, notes) = rpc::open(reader, writer);
        Ok(Connection { caller, notes })
    }

    /// Starts the engine process, detached from this one, and connects to it.
    async fn launch(&self) -> Result<Connection> {
        if !self.program.is_file() {
            return Err(Error::Missing {
                what: "The engine",
                searched: self.program.display().to_string(),
            });
        }
        std::fs::create_dir_all(self.home.logs())?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.home.logs().join("engine.log"))?;
        let mut engine = Command::new(&self.program)
            .env("CONTENA_HOME", self.home.root())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .process_group(0)
            .spawn()?;
        let started = Instant::now();
        loop {
            if let Ok(connection) = self.connect().await {
                return Ok(connection);
            }
            if let Some(status) = engine.try_wait()? {
                return Err(Error::Engine(format!(
                    "The engine ended as it started ({status}). Its log is in {}.",
                    self.home.logs().display()
                )));
            }
            if started.elapsed() > START_PATIENCE {
                return Err(Error::Engine(
                    "The engine didn't answer within 10 seconds.".to_owned(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A process that ignores SIGTERM, as an engine whose tasks are stuck does.
    fn deaf_to_sigterm() -> std::process::Child {
        std::process::Command::new("sh")
            .args(["-c", "trap '' TERM; exec sleep 600"])
            .spawn()
            .unwrap()
    }

    #[tokio::test]
    async fn ends_an_engine_that_ignores_sigterm() {
        let child = Arc::new(Mutex::new(deaf_to_sigterm()));
        let pid = Pid::from_raw(i32::try_from(child.lock().unwrap().id()).unwrap()).unwrap();
        // Let the shell set its trap before the first signal.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = Instant::now();
        end(pid, Duration::from_millis(500), || {
            child.lock().unwrap().try_wait().unwrap().is_none()
        })
        .await;
        let status = child.lock().unwrap().try_wait().unwrap();
        assert!(status.is_some(), "the process still runs");
        assert!(started.elapsed() < Duration::from_secs(3), "took {:?}", started.elapsed());
    }

    #[test]
    fn no_engine_runs_where_nobody_holds_the_lock() {
        let folder = tempfile::tempdir().unwrap();
        let home = Home::at(folder.path().to_path_buf());
        let engine = Engine::locate(home.clone(), None);
        assert_eq!(engine.running_pid(), None);
        std::fs::create_dir_all(home.run()).unwrap();
        std::fs::write(home.engine_lock(), "4242").unwrap();
        assert_eq!(engine.running_pid(), None, "a lock nobody holds names no engine");
    }

    #[test]
    fn the_engine_holding_the_lock_is_found_by_its_process_id() {
        let folder = tempfile::tempdir().unwrap();
        let home = Home::at(folder.path().to_path_buf());
        std::fs::create_dir_all(home.run()).unwrap();
        let held = crate::daemon::only_one(&home).unwrap();
        let engine = Engine::locate(home, None);
        let own = i32::try_from(std::process::id()).unwrap();
        assert_eq!(engine.running_pid(), Pid::from_raw(own));
        drop(held);
    }
}
