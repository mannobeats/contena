//! Starting the VM and the guest inside it.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use contena_proto::rpc::{self, Caller, Incoming};
use contena_proto::{AgentCall, Alias, Boot, Booted, CONTROL_PORT, EngineCall, HOST_PORT};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::changes::Watching;
use super::noting_a_wait;
use super::ports::Ports;
use super::reach;
use super::vmm::{Connection, Disk, Machine, Share, Vmm};
use crate::config::EngineConfig;
use crate::error::{Error, Result};
use crate::home::Home;

const HOSTNAME: &str = "contena";
const ROSETTA: &str = "rosetta";
/// The system image is the first disk and the data disk the second, which the agent relies on.
const COMMAND_LINE: &str =
    "console=hvc0 root=/dev/vda ro rootfstype=erofs init=/sbin/contena-agent panic=-1 loglevel=4";
/// The Mac's folders the guest sees at the same paths, so a bind mount means the same on both
/// sides: by tag, then path.
const SHARES: [(&str, &str); 3] =
    [("users", "/Users"), ("volumes", "/Volumes"), ("private", "/private")];
/// Folders macOS knows by a second name, which is the one programs use: where it keeps each
/// user's temporary files, and everyone's.
const ALIASES: [(&str, &str); 2] =
    [("/var/folders", "/private/var/folders"), ("/tmp", "/private/tmp")];
const CONSOLE_KEPT: u64 = 4 << 20;
const ANSWER_PATIENCE: Duration = Duration::from_secs(15);
/// How long the guest gets from the agent's first answer until Docker answers. It takes about a
/// second; a guest that takes this long won't finish.
const BOOT_PATIENCE: Duration = Duration::from_mins(2);
/// How much of the end of the console is read for the guest's last words.
const LAST_WORDS_READ: u64 = 64 << 10;
/// How long a guest gets to power off after its agent ended.
const POWER_OFF_PATIENCE: Duration = Duration::from_secs(30);

/// The files the engine runs from.
#[derive(Debug)]
pub(crate) struct Paths {
    pub(crate) home: Home,
    helper: PathBuf,
    kernel: PathBuf,
    system: PathBuf,
}

impl Paths {
    /// Finds the VM helper and the guest: `$CONTENA_VMM` and `$CONTENA_GUEST`, or next to
    /// this program, where the app bundle has them.
    pub(crate) fn locate(home: Home) -> Result<Self> {
        let beside = std::env::current_exe()?.parent().map(Path::to_path_buf).unwrap_or_default();
        let from = |variable: &str, name: &str| {
            std::env::var_os(variable).map_or_else(|| beside.join(name), PathBuf::from)
        };
        let guest = from("CONTENA_GUEST", "guest");
        let paths = Self {
            home,
            helper: from("CONTENA_VMM", "contena-vmm"),
            kernel: guest.join("Image"),
            system: guest.join("rootfs.erofs"),
        };
        for (what, path) in [
            ("The VM helper", &paths.helper),
            ("The guest's kernel", &paths.kernel),
            ("The guest's system image", &paths.system),
        ] {
            if !path.is_file() {
                return Err(Error::Missing { what, searched: path.display().to_string() });
            }
        }
        Ok(paths)
    }

    fn console(&self) -> PathBuf {
        self.home.logs().join("console.log")
    }
}

/// A running guest.
#[derive(Debug)]
pub(crate) struct Guest {
    pub(crate) vmm: Arc<Vmm>,
    pub(crate) agent: Caller,
    pub(crate) cpus: u16,
    pub(crate) kernel: String,
    /// What went wrong as it started without stopping it, for the user.
    pub(crate) problem: Option<String>,
    /// What serves the guest for as long as it runs: its calls, and the connections it opens.
    serving: Vec<JoinHandle<()>>,
}

impl Drop for Guest {
    fn drop(&mut self) {
        for task in &self.serving {
            task.abort();
        }
    }
}

/// Starts the VM and returns once Docker answers inside it.
pub(crate) async fn boot(
    paths: &Paths,
    config: &EngineConfig,
    ports: &Arc<Ports>,
) -> Result<Guest> {
    let machine = machine(paths, config)?;
    // What this boot writes to the console starts here; what is before is earlier boots'.
    let console_from = fs::metadata(paths.console()).map_or(0, |console| console.len());
    let vmm = Arc::new(Vmm::start(&paths.helper, &machine, &paths.home.run())?);
    let started = async {
        vmm.on().await?;
        let (reader, writer) = tokio::io::split(control(&vmm).await?);
        let (agent, calls) = rpc::open(reader, writer);
        let watching = Watching::start(Arc::clone(&vmm), agent.clone(), paths.home.root());
        let answering = answer(calls, Arc::clone(ports), Arc::clone(&vmm), watching);
        let mut serving = vec![tokio::spawn(answering)];
        serving.extend(vmm.accepted().map(|accepted| tokio::spawn(reach::serve(accepted))));
        // Made before the guest is asked to boot, so a boot that fails ends the serving too.
        let mut guest = Guest {
            vmm: Arc::clone(&vmm),
            agent,
            cpus: config.cpus,
            kernel: String::new(),
            problem: None,
            serving,
        };
        // Before Docker starts, so the first port it chooses is one the Mac can listen for.
        let taken = EngineCall::Taken(ports.taken_ahead());
        tokio::time::timeout(ANSWER_PATIENCE, guest.agent.call::<_, ()>(&taken)).await.map_err(
            |_| Error::Engine("The guest didn't answer within 15 seconds.".to_owned()),
        )??;
        guest.serving.push(tokio::spawn(hold_taken(guest.agent.clone(), Arc::clone(ports))));
        let boot = EngineCall::Boot(settings(config));
        let asked = guest.agent.call::<_, Booted>(&boot);
        let booted = tokio::time::timeout(BOOT_PATIENCE, asked).await.map_err(|_| {
            Error::Engine(format!(
                "The guest didn't finish starting within {} seconds.",
                BOOT_PATIENCE.as_secs()
            ))
        })??;
        guest.kernel = booted.kernel;
        guest.problem = booted.problem;
        Ok::<_, Error>(guest)
    };
    let failed = |what: String| {
        let what = if what.ends_with('.') { what } else { format!("{what}.") };
        let console = paths.console();
        let said = last_words(&console, console_from)
            .map(|line| format!(" The guest's last words: \u{201c}{line}\u{201d}"))
            .unwrap_or_default();
        Error::Engine(format!("{what}{said} Its console is in {}.", console.display()))
    };
    tokio::select! {
        started = started => started.map_err(|error| match error {
            Error::Engine(what) => failed(what),
            other => other,
        }),
        reason = vmm.off() => Err(failed(format!(
            "The VM stopped while starting{}.",
            reason.map(|reason| format!(": {reason}")).unwrap_or_default(),
        ))),
    }
}

/// The last line the guest wrote to its console since `from`: the agent's own when it said
/// anything, since that is the one that says why it stopped.
fn last_words(console: &Path, from: u64) -> Option<String> {
    let mut file = fs::File::open(console).ok()?;
    let length = file.metadata().ok()?.len();
    let from = from.max(length.saturating_sub(LAST_WORDS_READ));
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(from)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    last_line(&String::from_utf8_lossy(&tail))
}

fn last_line(console: &str) -> Option<String> {
    let lines: Vec<String> = console
        .lines()
        .map(|line| without_colors(line).trim().to_owned())
        .filter(|line| !line.is_empty())
        .collect();
    let agent = lines.iter().rev().find_map(|line| line.strip_prefix("agent: "));
    agent.or_else(|| lines.last().map(String::as_str)).map(str::to_owned)
}

/// The text of a line without the terminal's color codes, which Docker's log lines carry.
fn without_colors(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    let mut characters = line.chars();
    while let Some(character) = characters.next() {
        if character == '\u{1b}' {
            // An escape sequence ends with its first letter.
            characters.by_ref().find(char::is_ascii_alphabetic);
        } else {
            text.push(character);
        }
    }
    text
}

fn machine(paths: &Paths, config: &EngineConfig) -> Result<Machine> {
    let home = &paths.home;
    for folder in [home.run(), home.vm(), home.logs()] {
        fs::create_dir_all(folder)?;
    }
    let data = home.data_disk();
    grow(&data, config.disk_bytes())?;
    let console = paths.console();
    if fs::metadata(&console).is_ok_and(|log| log.len() > CONSOLE_KEPT) {
        fs::rename(&console, console.with_extension("log.1"))?;
    }
    Ok(Machine {
        cpus: config.cpus,
        memory_bytes: config.memory_bytes(),
        kernel: paths.kernel.clone(),
        command_line: COMMAND_LINE.to_owned(),
        disks: vec![
            Disk { path: paths.system.clone(), read_only: true },
            Disk { path: data, read_only: false },
        ],
        shares: shared()
            .map(|(tag, path)| Share { tag: tag.to_owned(), path: path.into(), read_only: false })
            .collect(),
        rosetta_tag: config.rosetta.then(|| ROSETTA.to_owned()),
        console,
        mac_address: mac_address(&home.vm().join("mac-address"))?,
        host_port: HOST_PORT,
    })
}

fn shared() -> impl Iterator<Item = (&'static str, &'static str)> {
    SHARES.into_iter().filter(|(_, path)| Path::new(path).is_dir())
}

/// Makes the data disk as large as the settings say. A new one takes no space on the Mac until
/// the guest writes to it, and a disk never shrinks: the guest's filesystem fills it.
fn grow(disk: &Path, bytes: u64) -> Result<()> {
    let file = fs::OpenOptions::new().create(true).append(true).open(disk)?;
    if file.metadata()?.len() < bytes {
        file.set_len(bytes)?;
    }
    Ok(())
}

/// The VM's network address, made once and kept: the Mac's DHCP server hands out an address for
/// each one it sees, and a VM that sleeps and wakes all day must not use them up.
fn mac_address(saved: &Path) -> Result<String> {
    if let Ok(address) = fs::read_to_string(saved) {
        return Ok(address.trim().to_owned());
    }
    let mut random = [0; 6];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    // Locally administered, and for one device rather than a group.
    random[0] = (random[0] | 0x02) & 0xFE;
    let address = random.map(|byte| format!("{byte:02x}")).join(":");
    fs::write(saved, &address)?;
    Ok(address)
}

fn settings(config: &EngineConfig) -> Boot {
    Boot {
        hostname: HOSTNAME.to_owned(),
        unix_seconds: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_secs()),
        shares: shared()
            .map(|(tag, path)| contena_proto::Share { tag: tag.to_owned(), path: path.to_owned() })
            .collect(),
        aliases: ALIASES
            .into_iter()
            .filter(|(_, target)| Path::new(target).is_dir())
            .map(|(path, target)| Alias { path: path.to_owned(), target: target.to_owned() })
            .collect(),
        rosetta: config.rosetta.then(|| ROSETTA.to_owned()),
        docker: config.docker_settings(),
    }
}

/// Connects to the agent, which listens a moment after the VM starts.
async fn control(vmm: &Vmm) -> Result<Connection> {
    let started = Instant::now();
    loop {
        match vmm.connect_once(CONTROL_PORT).await {
            Ok(stream) => return Ok(stream),
            Err(Error::Stopped) => return Err(Error::Stopped),
            Err(error) if started.elapsed() > ANSWER_PATIENCE => {
                return Err(Error::Engine(format!(
                    "The guest didn't answer within 15 seconds: {error}"
                )));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

/// How often the ports Docker will choose next are looked at on the Mac when it chooses none.
const LOOK_FOR_TAKEN: Duration = Duration::from_secs(3);

/// Keeps the agent holding the ports Docker will choose next that are taken on the Mac: looked
/// at whenever Docker chooses one, and every few seconds for a program on the Mac that took one
/// meanwhile. The agent is told each time, so a port it couldn't hold before is tried again.
async fn hold_taken(agent: Caller, ports: Arc<Ports>) {
    loop {
        tokio::select! {
            () = ports.chose.notified() => {}
            () = tokio::time::sleep(LOOK_FOR_TAKEN) => {}
        }
        let taken = EngineCall::Taken(ports.taken_ahead());
        let _ = tokio::time::timeout(LOOK_FOR_TAKEN, agent.call::<_, ()>(&taken)).await;
    }
}

/// Answers the agent's calls until its connection ends. The agent ending is how every shutdown
/// begins: the guest then stops what runs, writes its disk out and powers off by itself, and
/// cutting its power before that loses what it was writing. Only a guest that stays on long
/// after it stopped talking, as one that restarted itself would, has its power cut.
async fn answer(
    mut calls: mpsc::UnboundedReceiver<Incoming<AgentCall>>,
    ports: Arc<Ports>,
    vmm: Arc<Vmm>,
    watching: Watching,
) {
    // One at a time: while a call waits here, the agent's next ones queue, and once the queue
    // is full the engine stops reading what the agent says, its answers included.
    while let Some(incoming) = calls.recv().await {
        let (call, answer) = incoming.split();
        let done = match call {
            AgentCall::Publish(port) => ports.publish(port, &vmm),
            AgentCall::Unpublish(port) => {
                ports.unpublish(&port).await;
                Ok(())
            }
            AgentCall::Watch(folders) => {
                noting_a_wait("watching the Mac's folders", watching.set(&folders)).await
            }
        };
        noting_a_wait("answering the agent", answer.send(done)).await;
    }
    drop(watching);
    if tokio::time::timeout(POWER_OFF_PATIENCE, vmm.off()).await.is_err() {
        tracing::warn!("the guest stopped talking but stayed on; cutting its power");
        let _ = vmm.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_data_disk_takes_no_space() {
        use std::os::unix::fs::MetadataExt;
        let folder = tempfile::tempdir().unwrap();
        let disk = folder.path().join("data.img");
        grow(&disk, 10 << 30).unwrap();
        let file = fs::metadata(&disk).unwrap();
        assert_eq!(file.len(), 10 << 30);
        assert!(file.blocks() * 512 < 1 << 20);
    }

    #[test]
    fn a_data_disk_grows_but_never_shrinks() {
        let folder = tempfile::tempdir().unwrap();
        let disk = folder.path().join("data.img");
        grow(&disk, 2 << 20).unwrap();
        fs::OpenOptions::new().write(true).open(&disk).unwrap().set_len(4 << 20).unwrap();
        grow(&disk, 2 << 20).unwrap();
        assert_eq!(fs::metadata(&disk).unwrap().len(), 4 << 20);
        grow(&disk, 8 << 20).unwrap();
        assert_eq!(fs::metadata(&disk).unwrap().len(), 8 << 20);
    }

    #[test]
    fn the_guests_last_words_are_the_agents_last_line() {
        let console = "\u{1b}[36mINFO\u{1b}[0m[2026-12-01T04:34:49Z] cleaning up dead shim\n\
            agent: can't go on: run resize2fs: No such file or directory (os error 2)\n\
            reboot: Power down\n\n";
        assert_eq!(
            last_line(console).as_deref(),
            Some("can't go on: run resize2fs: No such file or directory (os error 2)")
        );
    }

    #[test]
    fn without_the_agent_the_last_line_is_said_without_its_colors() {
        let console = "booting\n\u{1b}[31mERRO\u{1b}[0m[2026-12-01T04:34:41Z] copy stream failed\n";
        assert_eq!(
            last_line(console).as_deref(),
            Some("ERRO[2026-12-01T04:34:41Z] copy stream failed")
        );
    }

    #[test]
    fn a_silent_console_has_no_last_words() {
        assert_eq!(last_line("\n  \n"), None);
    }

    #[test]
    fn only_what_this_boot_wrote_counts() {
        let folder = tempfile::tempdir().unwrap();
        let console = folder.path().join("console.log");
        fs::write(&console, "agent: an earlier boot's words\n").unwrap();
        let from = fs::metadata(&console).unwrap().len();
        assert_eq!(last_words(&console, from), None);
        let mut file = fs::OpenOptions::new().append(true).open(&console).unwrap();
        std::io::Write::write_all(&mut file, b"agent: this boot's words\n").unwrap();
        assert_eq!(last_words(&console, from).as_deref(), Some("this boot's words"));
    }

    #[test]
    fn the_network_address_is_made_once_and_kept() {
        let folder = tempfile::tempdir().unwrap();
        let saved = folder.path().join("mac-address");
        let first = mac_address(&saved).unwrap();
        assert_eq!(mac_address(&saved).unwrap(), first);
        let bytes: Vec<u8> =
            first.split(':').map(|byte| u8::from_str_radix(byte, 16).unwrap()).collect();
        assert_eq!(bytes.len(), 6);
        assert_eq!(bytes[0] & 0x03, 0x02, "locally administered, for one device");
    }
}
