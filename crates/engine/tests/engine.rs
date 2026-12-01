//! The engine, end to end: a real VM, real Docker, driven by the `docker` command.
//!
//! Needs the VM helper (`scripts/build-engine.sh`), the guest (`scripts/build-guest.sh`) and
//! the Docker CLI (`scripts/fetch-tools.sh`), and pulls two small images. Run with
//! `cargo test -p contena-engine -- --ignored`.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use contena_engine::{Engine, EngineConfig, Home, Phase};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;

type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Fails the scenario without panicking, so the engine it started is always stopped.
macro_rules! ensure {
    ($held:expr, $($why:tt)+) => {
        if !$held {
            return Err(format!($($why)+).into());
        }
    };
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The engine binary Cargo built, with the helper and the guest linked beside it as they are in
/// the app bundle.
fn engine_program() -> Outcome<PathBuf> {
    let program = PathBuf::from(env!("CARGO_BIN_EXE_contena-engine"));
    let beside = program.parent().ok_or("the engine binary has no folder")?;
    for (name, built) in [
        ("contena-vmm", "apps/desktop/src-tauri/resources/engine/contena-vmm"),
        ("guest", "apps/desktop/src-tauri/resources/engine/guest"),
    ] {
        let built = repository().join(built);
        assert!(built.exists(), "{} is missing; see this file's first lines", built.display());
        let link = beside.join(name);
        // A link from before the parts moved points nowhere now.
        if std::fs::read_link(&link).ok().as_deref() != Some(built.as_path()) {
            let _ = std::fs::remove_file(&link);
            symlink(&built, &link)?;
        }
    }
    Ok(program)
}

struct Docker {
    program: PathBuf,
    socket: PathBuf,
}

impl Docker {
    fn new(home: &Home) -> Self {
        let bundled = repository().join("apps/desktop/src-tauri/resources/tools/bin/docker");
        let program = if bundled.is_file() { bundled } else { PathBuf::from("docker") };
        Self { program, socket: home.docker_socket() }
    }

    async fn run(&self, arguments: &[&str], input: &str) -> Outcome<Output> {
        let mut docker = Command::new(&self.program)
            .args(arguments)
            .env("DOCKER_HOST", format!("unix://{}", self.socket.display()))
            .env("DOCKER_CONFIG", self.socket.with_file_name("docker-config"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = docker.stdin.take().ok_or("docker has no input")?;
        stdin.write_all(input.as_bytes()).await?;
        drop(stdin);
        Ok(docker.wait_with_output().await?)
    }

    /// Runs a command that must succeed and returns what it printed.
    async fn ok(&self, arguments: &[&str]) -> Outcome<String> {
        let output = self.run(arguments, "").await?;
        let errors = String::from_utf8_lossy(&output.stderr);
        ensure!(output.status.success(), "docker {arguments:?} failed: {errors}");
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }
}

async fn free_port() -> Outcome<u16> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    Ok(listener.local_addr()?.port())
}

async fn http_status(port: u16) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream.write_all(b"GET / HTTP/1.0\r\n\r\n").await?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await?;
    Ok(answer.lines().next().unwrap_or_default().to_owned())
}

async fn phase_becomes(engine: &Engine, wanted: Phase, within: Duration) -> Outcome {
    let started = Instant::now();
    loop {
        let phase = engine.status().await.phase;
        if phase == wanted {
            return Ok(());
        }
        ensure!(started.elapsed() < within, "the engine is {phase:?}, not {wanted:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the VM helper, the guest and the Docker CLI; see the top of this file"]
async fn runs_containers_and_sleeps_between_them() -> Outcome {
    let folder = tempfile::tempdir()?;
    let home = Home::at(folder.path().join("home"));
    let config = EngineConfig { idle_seconds: 3, ..EngineConfig::default() };
    config.save(&home.config_file())?;
    let engine = Engine::locate(home.clone(), Some(&engine_program()?));
    ensure!(engine.status().await.phase == Phase::Stopped, "an engine already runs here");

    let outcome = scenario(&engine, &Docker::new(&home), folder.path()).await;
    engine.stop().await?;
    outcome?;
    ensure!(engine.status().await.phase == Phase::Stopped, "the engine didn't stop");
    ensure!(!home.docker_socket().exists(), "Docker's socket outlived the engine");
    Ok(())
}

async fn scenario(engine: &Engine, docker: &Docker, folder: &Path) -> Outcome {
    let started = Instant::now();
    engine.start().await?;
    ensure!(started.elapsed() < Duration::from_secs(10), "starting took {:?}", started.elapsed());
    let status = engine.status().await;
    ensure!(status.phase == Phase::Running && status.vm.is_some(), "not running: {status:?}");
    runs_and_shares(engine, docker, folder).await?;
    publishes_ports(engine, docker).await?;
    knows_the_mac(docker).await?;
    keeps_its_own_way_in(docker).await?;
    sees_changes_on_the_mac(docker, folder).await?;
    sleeps_and_keeps_data(engine, docker).await
}

/// Containers run, every connection is answered, and the Mac's folders are theirs too.
async fn runs_and_shares(engine: &Engine, docker: &Docker, folder: &Path) -> Outcome {
    // A container runs, and its input reaches it and ends when ours does.
    let said = docker.ok(&["run", "--rm", "alpine", "echo", "hello"]).await?;
    ensure!(said == "hello", "the container said {said:?}");
    let piped = docker.run(&["run", "-i", "--rm", "alpine", "cat"], "piped in").await?;
    ensure!(piped.stdout == b"piped in", "the container's input came back as {piped:?}");

    // Every new connection to Docker gets its answer. One in a hundred didn't, when the VM
    // helper let go of a connection the engine was still using.
    for attempt in 0..300 {
        let mut docker = tokio::net::UnixStream::connect(engine.home().docker_socket()).await?;
        docker.write_all(b"GET /_ping HTTP/1.0\r\n\r\n").await?;
        let mut answer = String::new();
        docker.read_to_string(&mut answer).await?;
        ensure!(answer.starts_with("HTTP/1.0 200"), "connection {attempt} was answered {answer:?}");
    }

    // A folder on the Mac is the same folder in a container, both ways.
    let shared = folder.join("shared");
    std::fs::create_dir(&shared)?;
    std::fs::write(shared.join("from-the-mac"), "read me")?;
    let mount = format!("{}:/shared", shared.display());
    let script = "cat /shared/from-the-mac && echo written > /shared/from-the-container";
    let read = docker.ok(&["run", "--rm", "-v", &mount, "alpine", "sh", "-c", script]).await?;
    ensure!(read == "read me", "the container read {read:?}");
    let written = std::fs::read_to_string(shared.join("from-the-container"))?;
    ensure!(written == "written\n", "the Mac read {written:?}");
    Ok(())
}

/// Published ports answer on the Mac, a port the Mac uses is refused with the reason, and a
/// container that publishes nothing is still reached through the engine.
async fn publishes_ports(engine: &Engine, docker: &Docker) -> Outcome {
    // A published port answers on the Mac, and stops answering with its container.
    let port = free_port().await?;
    let publish = format!("127.0.0.1:{port}:80");
    docker.ok(&["run", "-d", "--name", "web", "-p", &publish, "nginx:alpine"]).await?;
    let answered = Instant::now();
    while http_status(port).await.ok().as_deref() != Some("HTTP/1.1 200 OK") {
        ensure!(answered.elapsed() < Duration::from_secs(10), "nginx never answered on {port}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    docker.ok(&["rm", "-f", "web"]).await?;
    ensure!(TcpStream::connect(("127.0.0.1", port)).await.is_err(), "port {port} still answers");

    // A port the Mac already uses fails the container's start, and says so.
    let taken = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let publish = format!("127.0.0.1:{}:80", taken.local_addr()?.port());
    let clash = docker.run(&["run", "--rm", "-p", &publish, "nginx:alpine"], "").await?;
    let reason = String::from_utf8_lossy(&clash.stderr);
    ensure!(!clash.status.success(), "a container took a port the Mac was using");
    ensure!(reason.contains("is already in use on your Mac"), "the reason given was: {reason}");

    // The engine's way into the guest's network reaches a container that publishes no port,
    // which is how a domain name leads to one.
    docker.ok(&["run", "-d", "--name", "unpublished", "nginx:alpine"]).await?;
    let address = [
        "inspect",
        "-f",
        "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
        "unpublished",
    ];
    let to = std::net::SocketAddr::new(docker.ok(&address).await?.parse()?, 80);
    let asked = Instant::now();
    loop {
        let mut inside = tokio::net::UnixStream::connect(engine.home().inside_socket()).await?;
        let forward = contena_proto::Forward { transport: contena_proto::Transport::Tcp, to };
        inside.write_all(format!("{}\n", serde_json::to_string(&forward)?).as_bytes()).await?;
        inside.write_all(b"GET / HTTP/1.0\r\n\r\n").await?;
        let mut answer = String::new();
        // A connection the container isn't listening for yet ends without an answer.
        let _ = inside.read_to_string(&mut answer).await;
        if answer.starts_with("HTTP/1.1 200") {
            break;
        }
        ensure!(asked.elapsed() < Duration::from_secs(10), "{to} answered {answer:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    docker.ok(&["rm", "-f", "unpublished"]).await?;
    Ok(())
}

/// The guest keeps the way between it and the Mac clear of the rest of its work: the socket
/// device's interrupts go to a CPU of its own, and the agent is never the one ended when memory
/// runs out, while Docker is like any other program.
async fn keeps_its_own_way_in(docker: &Docker) -> Outcome {
    let look = r#"
        for device in /sys/bus/virtio/devices/*; do
            [ "$(cat "$device/device")" = 0x0013 ] && name=${device##*/}
        done
        irq=$(awk -v name="$name" '$NF == name { sub(":", "", $1); print $1 }' /proc/interrupts)
        echo "$(cat /proc/irq/$irq/effective_affinity_list) $(nproc)"
        cat /proc/$(pgrep -f '^/proc/self/exe serve$')/oom_score_adj
        cat /proc/$(pgrep -x dockerd)/oom_score_adj
    "#;
    let said = docker
        .ok(&["run", "--rm", "--privileged", "--pid=host", "alpine", "sh", "-c", look])
        .await?;
    let lines: Vec<&str> = said.lines().collect();
    let [cpus_line, agent, dockerd] = lines.as_slice() else {
        return Err(format!("the guest said {said:?}").into());
    };
    let (socket_cpu, cpus) = cpus_line.split_once(' ').ok_or("no CPUs said")?;
    let last = cpus.parse::<usize>()?.saturating_sub(1);
    ensure!(socket_cpu.parse::<usize>()? == last, "the socket device is on CPU {socket_cpu}");
    ensure!(*agent == "-1000", "the agent's OOM score adjustment is {agent}");
    ensure!(*dockerd == "0", "Docker's OOM score adjustment is {dockerd}");
    Ok(())
}

/// The guest knows where the Mac is and what time it is, and containers get their limits.
async fn knows_the_mac(docker: &Docker) -> Outcome {
    // `host.docker.internal` is the Mac in every container, with nothing added to it, and
    // reaches a server that listens for nobody but the Mac itself.
    let mac = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = mac.local_addr()?.port();
    let url = format!("http://host.docker.internal:{port}/");
    let serving = tokio::spawn(async move {
        while let Ok((mut client, _)) = mac.accept().await {
            let _ = client.write_all(b"HTTP/1.0 200 OK\r\n\r\nfrom the Mac").await;
        }
    });
    let ask = ["run", "--rm", "alpine", "wget", "-qO-", "-T", "5", &url];
    let answer = docker.ok(&ask).await?;
    ensure!(answer == "from the Mac", "a container asking the Mac got {answer:?}");
    // So does `host-gateway`, for a name of the user's own.
    let named = format!("http://the-mac:{port}/");
    let asked = ["run", "--rm", "--add-host", "the-mac:host-gateway", "alpine"];
    let answer =
        docker.ok(&[asked.as_slice(), &["wget", "-qO-", "-T", "5", &named]].concat()).await?;
    ensure!(answer == "from the Mac", "a container asking host-gateway got {answer:?}");
    // A port nothing listens on is refused at once, not left to time out.
    serving.abort();
    let _ = serving.await;
    let refused = Instant::now();
    let nothing = docker.run(&ask, "").await?;
    ensure!(!nothing.status.success(), "a closed port on the Mac answered");
    ensure!(
        refused.elapsed() < Duration::from_secs(4),
        "a closed port took {:?}",
        refused.elapsed()
    );
    // Names that are not the Mac's still resolve, over UDP and TCP.
    let resolved = docker.ok(&["run", "--rm", "alpine", "nslookup", "example.com"]).await?;
    ensure!(resolved.contains("Address"), "example.com resolved to {resolved:?}");

    // The Mac's SSH agent answers in a container, to a user who is not root.
    if std::env::var_os("SSH_AUTH_SOCK").is_some() {
        let here = Command::new("ssh-add").arg("-l").output().await?;
        let agent = contena_proto::SSH_AGENT;
        let mount = format!("{agent}:{agent}");
        let environment = format!("SSH_AUTH_SOCK={agent}");
        let listed = docker
            .run(
                &[
                    "run",
                    "--rm",
                    "--user",
                    "1000:1000",
                    "-v",
                    &mount,
                    "-e",
                    &environment,
                    "--entrypoint",
                    "ssh-add",
                    "alpine/git",
                    "-l",
                ],
                "",
            )
            .await?;
        let (here, there) =
            (String::from_utf8_lossy(&here.stdout), String::from_utf8_lossy(&listed.stdout));
        ensure!(here == there, "the Mac's agent lists {here:?}, the container sees {there:?}");
    }

    // A guest whose clock is wrong, as after the Mac slept, gets the Mac's time again.
    docker
        .ok(&["run", "--rm", "--privileged", "alpine", "date", "-s", "2020-01-01 00:00:00"])
        .await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let guest: u64 = docker.ok(&["run", "--rm", "alpine", "date", "+%s"]).await?.parse()?;
    let here = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    ensure!(guest.abs_diff(here) < 5, "the guest's clock is {guest}, the Mac's {here}");

    // Limits reach the container.
    let limit = ["run", "--rm", "-m", "64m", "alpine", "cat", "/sys/fs/cgroup/memory.max"];
    let limited = docker.ok(&limit).await?;
    ensure!(limited == "67108864", "the memory limit read {limited:?}");

    // Intel images run through Rosetta, where the Mac has it.
    if Path::new("/Library/Apple/usr/libexec/oah").exists() {
        let machine = ["run", "--rm", "--platform", "linux/amd64", "alpine", "uname", "-m"];
        let machine = docker.ok(&machine).await?;
        ensure!(machine == "x86_64", "an Intel image ran as {machine:?}");
    }
    Ok(())
}

/// What changes on the Mac is what a container sees at once, and what its watchers hear of.
async fn sees_changes_on_the_mac(docker: &Docker, folder: &Path) -> Outcome {
    let watched = folder.join("watched");
    std::fs::create_dir(&watched)?;
    let file = watched.join("page.html");
    std::fs::write(&file, "one")?;
    let mount = format!("{}:/watched", watched.display());
    docker.ok(&["run", "-d", "--name", "watching", "-v", &mount, "alpine", "sleep", "600"]).await?;
    let inside = |script: &'static str| async move {
        docker.ok(&["exec", "watching", "sh", "-c", script]).await
    };
    // The agent hears of the container's mount a moment after it starts.
    tokio::time::sleep(Duration::from_secs(1)).await;

    // With nothing watching: a file saved on the Mac has its new size and contents the moment
    // a container looks, and one saved by renaming a new file over it can be opened. Without
    // the engine telling the guest, each is the old file for up to a second.
    ensure!(inside("cat /watched/page.html").await? == "one", "the container can't read the file");
    for (round, saved) in ["one two", "one two three", "one two three four"].into_iter().enumerate()
    {
        if round % 2 == 0 {
            std::fs::write(&file, saved)?;
        } else {
            std::fs::write(watched.join(".page.html.new"), saved)?;
            std::fs::rename(watched.join(".page.html.new"), &file)?;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let read = inside("stat -c %s /watched/page.html; cat /watched/page.html").await?;
        let wanted = format!("{}\n{saved}", saved.len());
        ensure!(read == wanted, "after save {round} the container read {read:?}");
    }

    // With something watching: each change on the Mac raises the event the same change in the
    // guest would. Busybox's `inotifyd` prints `c` for changed contents, `n` for a new file,
    // `d` for a deleted one, then the folder and the name.
    inside("inotifyd - /watched:cnd > /tmp/events 2>&1 & sleep 0.5").await?;
    let heard = |event: &'static str| async move {
        let started = Instant::now();
        loop {
            let events = docker.ok(&["exec", "watching", "cat", "/tmp/events"]).await?;
            if events.lines().any(|line| line == event) {
                return Ok::<_, Box<dyn std::error::Error>>(());
            }
            ensure!(
                started.elapsed() < Duration::from_secs(5),
                "no {event:?} among what the watcher heard: {events:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    std::fs::write(&file, "saved in place")?;
    heard("c\t/watched\tpage.html").await?;
    std::fs::write(watched.join("new.css"), "body {}")?;
    heard("n\t/watched\tnew.css").await?;
    std::fs::remove_file(watched.join("new.css"))?;
    heard("d\t/watched\tnew.css").await?;
    std::fs::write(watched.join(".page.html.new"), "saved by renaming")?;
    std::fs::rename(watched.join(".page.html.new"), &file)?;
    heard("n\t/watched\tpage.html").await?;
    ensure!(
        inside("cat /watched/page.html").await? == "saved by renaming",
        "the watcher was told before the container could read the new file"
    );
    docker.ok(&["rm", "-f", "watching"]).await?;

    // `/tmp` is the Mac's `/tmp`, as it is for programs on the Mac.
    let temporary = tempfile::tempdir_in("/tmp")?;
    std::fs::write(temporary.path().join("note"), "in /tmp")?;
    let mount = format!("{}:/note", temporary.path().display());
    let read = docker.ok(&["run", "--rm", "-v", &mount, "alpine", "cat", "/note/note"]).await?;
    ensure!(read == "in /tmp", "a folder in /tmp was read as {read:?}");
    Ok(())
}

/// The VM sleeps and wakes, and nothing written is lost over a sleep or a stop.
async fn sleeps_and_keeps_data(engine: &Engine, docker: &Docker) -> Outcome {
    // With nothing running the VM turns off, and the next command turns it back on with
    // everything still there.
    docker.ok(&["volume", "create", "kept"]).await?;
    phase_becomes(engine, Phase::Asleep, Duration::from_secs(30)).await?;
    let woke = Instant::now();
    let volumes = docker.ok(&["volume", "ls", "--format", "{{.Name}}"]).await?;
    ensure!(volumes.contains("kept"), "the volume is gone after sleeping: {volumes:?}");
    ensure!(woke.elapsed() < Duration::from_secs(5), "waking took {:?}", woke.elapsed());
    ensure!(engine.status().await.phase == Phase::Running, "the engine didn't wake");

    // What the guest wrote just before a stop is all there after it. The writer is a process
    // of the guest itself, outside any container, since Docker writes the disk out whenever it
    // takes a container down. It ignores being asked to end, so the shutdown takes its full
    // course: the disk is written out last, and the power must not go before that.
    let pattern = "yes contena | head -c 33554432";
    let writer = format!(
        "echo $$ > /sys/fs/cgroup/cgroup.procs; trap '' TERM; \
         (sleep 1; {pattern} > /var/lib/written-before-the-stop; sleep 600) >/dev/null 2>&1 &"
    );
    let guest = ["run", "--rm", "--privileged", "--pid=host", "alpine", "nsenter", "-t", "1", "-m"];
    docker.ok(&[guest.as_slice(), &["--", "sh", "-c", &writer]].concat()).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    engine.stop().await?;
    engine.start().await?;
    let wanted = docker
        .ok(&["run", "--rm", "alpine", "sh", "-c", &format!("{pattern} | sha256sum")])
        .await?;
    let read = docker
        .ok(&[
            guest.as_slice(),
            &["--", "sh", "-c", "sha256sum < /var/lib/written-before-the-stop"],
        ]
        .concat())
        .await?;
    ensure!(read == wanted, "what the guest wrote before the stop came back different");

    // A hold wakes a sleeping VM by itself, and keeps it awake while nothing runs.
    phase_becomes(engine, Phase::Asleep, Duration::from_secs(30)).await?;
    let hold = engine.hold().await?;
    phase_becomes(engine, Phase::Running, Duration::from_secs(5)).await?;
    tokio::time::sleep(Duration::from_secs(8)).await;
    ensure!(engine.status().await.phase == Phase::Running, "the VM slept while held");
    drop(hold);
    phase_becomes(engine, Phase::Asleep, Duration::from_secs(30)).await?;

    // A client connected to Docker keeps the VM awake between its requests, however long it
    // says nothing, as a test suite's client does.
    let mut client = tokio::net::UnixStream::connect(engine.home().docker_socket()).await?;
    client.write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\n\r\n").await?;
    let mut answer = [0; 12];
    client.read_exact(&mut answer).await?;
    ensure!(answer.starts_with(b"HTTP/1.1 200"), "Docker answered {answer:?}");
    tokio::time::sleep(Duration::from_secs(8)).await;
    ensure!(engine.status().await.phase == Phase::Running, "the VM slept with a client connected");
    drop(client);
    phase_becomes(engine, Phase::Asleep, Duration::from_secs(30)).await
}

/// An engine in a home of its own, small and awake, for the scenarios below.
async fn small_engine(folder: &Path, disk_gib: u16) -> Outcome<(Engine, Docker)> {
    let home = Home::at(folder.join("home"));
    let config = EngineConfig {
        cpus: 2,
        memory_gib: 2,
        disk_gib,
        sleep_when_idle: false,
        ..EngineConfig::default()
    };
    config.save(&home.config_file())?;
    let engine = Engine::locate(home.clone(), Some(&engine_program()?));
    ensure!(engine.status().await.phase == Phase::Stopped, "an engine already runs here");
    let docker = Docker::new(&home);
    Ok((engine, docker))
}

/// The size of the filesystem containers live on, in GiB.
async fn data_gib(docker: &Docker) -> Outcome<f64> {
    let blocks = docker.ok(&["run", "--rm", "alpine", "sh", "-c", "df -k / | tail -1"]).await?;
    let kib: f64 = blocks.split_whitespace().nth(1).ok_or("df said nothing")?.parse()?;
    Ok(kib / f64::from(1 << 20))
}

/// The engine's process, as its lock names it, and its VM helper's.
fn processes(home: &Home) -> Outcome<(i32, i32)> {
    let engine = std::fs::read_to_string(home.engine_lock())?.trim().parse()?;
    let settings = home.run().join("vm.json");
    let found = std::process::Command::new("pgrep").arg("-f").arg(&settings).output()?;
    let helper = String::from_utf8_lossy(&found.stdout).trim().parse()?;
    Ok((engine, helper))
}

fn signal(pid: i32, name: &str) -> Outcome {
    let sent =
        std::process::Command::new("kill").arg(format!("-{name}")).arg(pid.to_string()).status()?;
    ensure!(sent.success(), "kill -{name} {pid} failed");
    Ok(())
}

fn alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Waits until neither process runs any more, for at most `within`.
async fn both_end(engine: i32, helper: i32, within: Duration) -> Outcome<Duration> {
    let started = Instant::now();
    while alive(engine) || alive(helper) {
        if started.elapsed() > within {
            // Leave nothing behind for the next test, then fail.
            let _ = signal(engine, "KILL");
            let _ = signal(helper, "KILL");
            return Err(format!(
                "after {within:?} the engine {} and its helper {}",
                if alive(engine) { "still runs" } else { "is gone" },
                if alive(helper) { "still runs" } else { "is gone" },
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(started.elapsed())
}

/// A disk made larger in the settings is larger in the guest at the next start, with everything
/// on it still there. Its filesystem used to be grown with a program the guest didn't have, and
/// the guest then couldn't start at all.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the VM helper, the guest and the Docker CLI; see the top of this file"]
async fn grows_the_data_disk_and_keeps_what_is_on_it() -> Outcome {
    let folder = tempfile::tempdir()?;
    let (engine, docker) = small_engine(folder.path(), 4).await?;
    let outcome = async {
        engine.start().await?;
        let before = data_gib(&docker).await?;
        ensure!((3.5..=4.0).contains(&before), "a 4 GB disk holds {before:.2} GB");
        docker.ok(&["volume", "create", "kept"]).await?;
        docker
            .ok(&[
                "run",
                "--rm",
                "-v",
                "kept:/kept",
                "alpine",
                "sh",
                "-c",
                "echo here > /kept/note",
            ])
            .await?;
        engine.stop().await?;

        let home = engine.home();
        let grown = EngineConfig {
            disk_gib: 6,
            ..EngineConfig::load(&home.config_file())?.ok_or("no settings")?
        };
        grown.save(&home.config_file())?;
        engine.start().await?;
        let status = engine.status().await;
        ensure!(status.phase == Phase::Running, "not running after growing: {status:?}");
        ensure!(status.problem.is_none(), "it started with a problem: {:?}", status.problem);
        let after = data_gib(&docker).await?;
        ensure!((5.5..=6.0).contains(&after), "the grown 6 GB disk holds {after:.2} GB");
        let note =
            docker.ok(&["run", "--rm", "-v", "kept:/kept", "alpine", "cat", "/kept/note"]).await?;
        ensure!(note == "here", "the volume's file came back as {note:?}");
        Ok(())
    }
    .await;
    engine.stop().await?;
    outcome
}

/// SIGTERM stops the engine and its VM even when the VM helper has stopped answering, as a
/// stuck one would: the engine stops what it can and the helper goes with it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the VM helper, the guest and the Docker CLI; see the top of this file"]
async fn sigterm_stops_the_engine_whose_helper_is_stuck() -> Outcome {
    let folder = tempfile::tempdir()?;
    let (engine, _) = small_engine(folder.path(), 4).await?;
    engine.start().await?;
    let (pid, helper) = processes(engine.home())?;
    signal(helper, "STOP")?;
    signal(pid, "TERM")?;
    both_end(pid, helper, Duration::from_secs(90)).await?;
    ensure!(engine.status().await.phase == Phase::Stopped, "the engine still answers");
    Ok(())
}

/// A second SIGTERM while the engine stops ends it and its VM at once.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the VM helper, the guest and the Docker CLI; see the top of this file"]
async fn a_second_sigterm_ends_the_engine_at_once() -> Outcome {
    let folder = tempfile::tempdir()?;
    let (engine, _) = small_engine(folder.path(), 4).await?;
    engine.start().await?;
    let (pid, helper) = processes(engine.home())?;
    // A stuck helper makes the first stop take long enough for a second signal to land.
    signal(helper, "STOP")?;
    signal(pid, "TERM")?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    signal(pid, "TERM")?;
    both_end(pid, helper, Duration::from_secs(5)).await?;
    Ok(())
}

/// Stopping an engine that answers nobody, as quitting the app does, still ends it and its VM.
/// The engine here is frozen, so no signal but SIGKILL reaches it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the VM helper, the guest and the Docker CLI; see the top of this file"]
async fn stopping_an_engine_that_answers_nobody_ends_it() -> Outcome {
    let folder = tempfile::tempdir()?;
    let (engine, _) = small_engine(folder.path(), 4).await?;
    engine.start().await?;
    let (pid, helper) = processes(engine.home())?;
    signal(pid, "STOP")?;
    // Its own limit of 80 s for the stop, then 5 s for each of three signals.
    let Ok(stopped) = tokio::time::timeout(Duration::from_secs(110), engine.stop()).await else {
        let _ = signal(pid, "KILL");
        let _ = signal(helper, "KILL");
        return Err("stopping an engine that answers nobody never ended".into());
    };
    both_end(pid, helper, Duration::from_secs(15)).await?;
    stopped?;
    Ok(())
}

/// A container that publishes a port without naming one gets a port the Mac can listen for, also
/// when the one Docker would choose is taken there, and `docker port` says which it got.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the VM helper, the guest and the Docker CLI; see the top of this file"]
async fn a_port_docker_chooses_is_free_on_the_mac() -> Outcome {
    // Docker's first choice, taken before the engine starts. Whoever holds it, it stays taken.
    let _first = std::net::TcpListener::bind(("127.0.0.1", 32768));
    let folder = tempfile::tempdir()?;
    let (engine, docker) = small_engine(folder.path(), 8).await?;
    engine.start().await?;
    let outcome = chooses_free_ports(&docker).await;
    engine.stop().await?;
    outcome
}

async fn chooses_free_ports(docker: &Docker) -> Outcome {
    let first = published(docker, "first").await?;
    ensure!(first != 32768, "Docker chose 32768, which the Mac has taken");
    // The port Docker would choose next, taken while the engine runs.
    let next = first + 1;
    let _taken = std::net::TcpListener::bind(("127.0.0.1", next));
    tokio::time::sleep(Duration::from_secs(5)).await;
    let second = published(docker, "second").await?;
    ensure!(second != next, "Docker chose {next}, which the Mac has taken");
    docker.ok(&["rm", "-f", "first", "second"]).await?;
    Ok(())
}

/// Starts nginx with its port published on a port Docker chooses, and returns that port once
/// nginx answers on it on the Mac.
async fn published(docker: &Docker, name: &str) -> Outcome<u16> {
    docker.ok(&["run", "-d", "--name", name, "-p", "127.0.0.1::80", "nginx:alpine"]).await?;
    let said = docker.ok(&["port", name, "80/tcp"]).await?;
    let port: u16 = said.rsplit(':').next().ok_or("docker port said nothing")?.parse()?;
    let asked = Instant::now();
    loop {
        let status = tokio::time::timeout(Duration::from_secs(2), http_status(port)).await;
        if matches!(status, Ok(Ok(line)) if line == "HTTP/1.1 200 OK") {
            return Ok(port);
        }
        ensure!(asked.elapsed() < Duration::from_secs(10), "nginx never answered on {port}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A guest that stops answering for longer than a connection is waited for, as one did under
/// load, keeps the clients that connect meanwhile waiting until it answers again, instead of
/// turning them away. The stall is made by stopping the VM's own process for 15 seconds.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the VM helper, the guest and the Docker CLI; see the top of this file"]
async fn clients_wait_through_a_guest_that_stalls() -> Outcome {
    let folder = tempfile::tempdir()?;
    let (engine, docker) = small_engine(folder.path(), 8).await?;
    engine.start().await?;
    docker.ok(&["version"]).await?;
    // The VM's process is the one with this engine's data disk open.
    let disk = engine.home().data_disk();
    let opened = std::process::Command::new("lsof").arg("-t").arg(&disk).output()?;
    let opened: Vec<i32> = String::from_utf8_lossy(&opened.stdout)
        .lines()
        .filter_map(|pid| pid.parse().ok())
        .collect();
    let ours: Vec<i32> = vm_processes()?.into_iter().filter(|pid| opened.contains(pid)).collect();
    let outcome = match ours.as_slice() {
        [vm] => waits_through_a_stall(engine.home().docker_socket(), *vm).await,
        _ => Err(format!("this engine's VM process isn't known among {ours:?}").into()),
    };
    engine.stop().await?;
    outcome
}

/// The process of each VM Apple's framework runs on this Mac.
fn vm_processes() -> Outcome<Vec<i32>> {
    let found = std::process::Command::new("pgrep")
        .args(["-f", "com.apple.Virtualization.VirtualMachine"])
        .output()?;
    Ok(String::from_utf8_lossy(&found.stdout).lines().filter_map(|pid| pid.parse().ok()).collect())
}

async fn waits_through_a_stall(socket: PathBuf, vm: i32) -> Outcome {
    let target = std::sync::Arc::new(Target { socket, port: 0 });
    signal(vm, "STOP")?;
    let mut clients = Vec::new();
    for second in 0..12 {
        let target = std::sync::Arc::clone(&target);
        clients.push(tokio::spawn(async move {
            let asked = Instant::now();
            let answer = tokio::time::timeout(Duration::from_mins(1), target.ask(Probe::Ping));
            (second, matches!(answer.await, Ok(Ok(true))), asked.elapsed())
        }));
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    // Whatever happened, the VM runs again before anything is said about it.
    signal(vm, "CONT")?;
    let mut turned_away = Vec::new();
    for client in clients {
        let (second, answered, took) = client.await?;
        if !answered {
            turned_away.push(format!("the client of second {second} after {took:?}"));
        }
    }
    ensure!(turned_away.is_empty(), "turned away: {}", turned_away.join(", "));
    Ok(())
}

/// A client on the Mac that stops reading a stream, as a test suite that waited for a log line
/// and kept the stream open does, holds up only that stream. Every connection between the Mac and
/// the guest used to wait for it: a Docker ping took as long as the client didn't read.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the VM helper, the guest and the Docker CLI; see the top of this file"]
async fn a_client_that_stops_reading_holds_up_nobody_else() -> Outcome {
    let folder = tempfile::tempdir()?;
    let (engine, docker) = small_engine(folder.path(), 8).await?;
    engine.start().await?;
    let outcome = tokio::time::timeout(Duration::from_mins(3), stalled_streams(&engine, &docker))
        .await
        .unwrap_or_else(|_| Err("the streams never got going within 3 minutes".into()));
    engine.stop().await?;
    outcome
}

async fn stalled_streams(engine: &Engine, docker: &Docker) -> Outcome {
    let port = free_port().await?;
    let publish = format!("127.0.0.1:{port}:8080");
    let spew = "while :; do yes | nc -l -p 8080; done";
    docker.ok(&["run", "-d", "--name", "spew", "-p", &publish, "alpine", "sh", "-c", spew]).await?;
    let chatty = docker.ok(&["run", "-d", "--name", "chatty", "alpine", "yes"]).await?;
    // A published port's stream, read a little and then not at all.
    let mut stream = None;
    for _ in 0..100 {
        if let Ok(mut connected) = TcpStream::connect(("127.0.0.1", port)).await {
            let mut first = [0; 16];
            if connected.read_exact(&mut first).await.is_ok() {
                stream = Some(connected);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _stream = stream.ok_or("the published port never streamed")?;
    // And a container's log, followed over Docker's socket, likewise.
    let mut logs = tokio::net::UnixStream::connect(engine.home().docker_socket()).await?;
    let follow =
        format!("GET /containers/{chatty}/logs?follow=1&stdout=1 HTTP/1.1\r\nHost: docker\r\n\r\n");
    logs.write_all(follow.as_bytes()).await?;
    let mut first = [0; 64];
    logs.read_exact(&mut first).await?;
    let target = Target { socket: engine.home().docker_socket(), port: 0 };
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(20) {
        let asked = Instant::now();
        let answered = tokio::time::timeout(Duration::from_secs(30), target.ask(Probe::Ping)).await;
        let took = asked.elapsed();
        ensure!(matches!(answered, Ok(Ok(true))), "Docker didn't answer while a stream stood");
        ensure!(took < Duration::from_secs(2), "Docker took {took:?} while a stream stood");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    drop(logs);
    docker.ok(&["rm", "-f", "spew", "chatty"]).await?;
    Ok(())
}

/// How long [`connections_stay_quick_under_load`] keeps the guest busy. `CONTENA_LOAD_SECONDS`
/// changes it.
const LOAD: Duration = Duration::from_secs(150);
/// The slowest a connection may be opened while the guest works hard. One that waits behind the
/// load at all takes seconds; a quick one takes milliseconds.
const QUICK_UNDER_LOAD: Duration = Duration::from_secs(2);

/// A way in that the probes open over and over, as Testcontainers does: a new connection each
/// time, one short question, and the time until the first byte of the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// `GET /_ping` on Docker's socket.
    Ping,
    /// `GET /containers/json` on Docker's socket: Docker itself has to work for the answer.
    List,
    /// PostgreSQL's TLS question on a port a database container publishes.
    Published,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    probe: Probe,
    at: Duration,
    took: Duration,
    answered: bool,
}

/// Connections to Docker and to published ports open quickly while the guest works as hard as a
/// test suite makes it: two Kubernetes clusters, databases under load, x86-64 programs under
/// Rosetta and memory that grows fast, right after the VM starts. What it measured is in
/// `target/load-report.txt`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the VM helper, the guest and the Docker CLI, 20 GiB and about five minutes"]
async fn connections_stay_quick_under_load() -> Outcome {
    let folder = tempfile::tempdir()?;
    let home = Home::at(folder.path().join("home"));
    let config = EngineConfig { memory_gib: 20, ..EngineConfig::default() };
    config.save(&home.config_file())?;
    let engine = Engine::locate(home.clone(), Some(&engine_program()?));
    ensure!(engine.status().await.phase == Phase::Stopped, "an engine already runs here");
    let docker = Docker::new(&home);
    let outcome = under_load(&engine, &docker).await;
    engine.stop().await?;
    let samples = outcome?;
    // Listing containers is Docker's own work, which load slows; it only has to be answered.
    let slow: Vec<String> = [Probe::Ping, Probe::List, Probe::Published]
        .into_iter()
        .filter_map(|probe| {
            let mut loaded: Vec<&Sample> =
                samples.iter().filter(|sample| sample.probe == probe).collect();
            loaded.sort_by_key(|sample| sample.took);
            let Some(slowest) = loaded.last().map(|sample| sample.took) else {
                return Some(format!("{probe:?}: nothing was asked under load"));
            };
            let failed = loaded.iter().filter(|sample| !sample.answered).count();
            let too_slow = probe != Probe::List && slowest > QUICK_UNDER_LOAD;
            (failed > 0 || too_slow)
                .then(|| format!("{probe:?}: {failed} failed, the slowest took {slowest:?}"))
        })
        .collect();
    ensure!(slow.is_empty(), "connections were slow under load: {}", slow.join("; "));
    Ok(())
}

async fn under_load(engine: &Engine, docker: &Docker) -> Outcome<Vec<Sample>> {
    engine.start().await?;
    for image in ["rancher/k3s:v1.37.2-k3s1", "postgres:18.7-alpine", "alpine"] {
        docker.ok(&["pull", "-q", image]).await?;
    }
    docker.ok(&["pull", "-q", "--platform", "linux/amd64", "busybox"]).await?;
    // The load starts as the VM does, when the guest has been sized to the little it holds.
    engine.stop().await?;
    engine.start().await?;
    let databases = start_databases(docker).await?;
    let started = Instant::now();
    let memory = std::sync::Mutex::new(String::new());
    let samples = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut probes = Vec::new();
    for worker in 0..16 {
        let probe = match worker % 4 {
            0 | 1 => Probe::Ping,
            2 => Probe::List,
            _ => Probe::Published,
        };
        let target = Target {
            socket: engine.home().docker_socket(),
            port: databases[worker % databases.len()],
        };
        let (samples, stop) = (std::sync::Arc::clone(&samples), std::sync::Arc::clone(&stop));
        probes.push(tokio::spawn(async move {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let asked = Instant::now();
                let answered =
                    tokio::time::timeout(Duration::from_secs(30), target.ask(probe)).await;
                let sample = Sample {
                    probe,
                    at: asked - started,
                    took: asked.elapsed(),
                    answered: matches!(answered, Ok(Ok(true))),
                };
                samples.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(sample);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }));
    }
    tokio::time::sleep(Duration::from_secs(10)).await;
    let loaded = started.elapsed();
    let load = std::env::var("CONTENA_LOAD_SECONDS")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .map_or(LOAD, Duration::from_secs);
    // The load goes on until its time is up; it ends early only when a step of it fails.
    let outcome = tokio::select! {
        outcome = load_the_guest(docker, &databases) => outcome,
        () = note_memory(engine, started, &memory) => Ok(()),
        () = tokio::time::sleep(load) => Ok(()),
    };
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for probe in probes {
        probe.await?;
    }
    let samples =
        std::mem::take(&mut *samples.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    let memory = memory.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    let report = format!("{}{memory}", report(&samples, loaded));
    std::fs::write(repository().join("target/load-report.txt"), report)?;
    outcome?;
    Ok(samples.into_iter().filter(|sample| sample.at >= loaded).collect())
}

/// Four PostgreSQL servers on ports of the Mac, as a test suite starts them, ready to answer.
async fn start_databases(docker: &Docker) -> Outcome<Vec<u16>> {
    let mut ports = Vec::new();
    for number in 0..4 {
        let name = format!("db{number}");
        docker
            .ok(&[
                "run",
                "-d",
                "--name",
                &name,
                "-e",
                "POSTGRES_PASSWORD=load",
                "-p",
                "127.0.0.1::5432",
                "postgres:18.7-alpine",
            ])
            .await?;
        let published = docker.ok(&["port", &name, "5432/tcp"]).await?;
        let port = published.rsplit(':').next().ok_or("no port")?.parse()?;
        ports.push(port);
    }
    for number in 0..4 {
        // Over TCP: while the image sets the database up, its server answers on a socket only.
        let ready = ["exec", &format!("db{number}"), "pg_isready", "-h", "127.0.0.1"];
        let waited = Instant::now();
        while docker.run(&ready, "").await?.status.code() != Some(0) {
            ensure!(waited.elapsed() < Duration::from_mins(1), "db{number} never got ready");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Ok(ports)
}

/// Everything a busy test suite does at once.
async fn load_the_guest(docker: &Docker, databases: &[u16]) -> Outcome {
    for number in 0..2 {
        docker
            .ok(&[
                "run",
                "-d",
                "--privileged",
                "--name",
                &format!("k3s{number}"),
                "--tmpfs",
                "/run",
                "--tmpfs",
                "/var/run",
                "-p",
                "127.0.0.1::6443",
                "rancher/k3s:v1.37.2-k3s1",
                "server",
                "--disable=traefik",
            ])
            .await?;
    }
    // x86-64 programs under Rosetta on every core, as a browser in a test does.
    let spin = "for i in $(seq $(nproc)); do (while :; do :; done) & done; wait";
    docker
        .ok(&[
            "run",
            "-d",
            "--name",
            "rosetta",
            "--platform",
            "linux/amd64",
            "--cpus",
            "6",
            "busybox",
            "sh",
            "-c",
            spin,
        ])
        .await?;
    // Memory that grows by half a GiB a second up to 10 GiB.
    let grow = "for i in $(seq 20); do dd if=/dev/zero of=/fill/$i bs=1M count=512; \
                sleep 1; done 2>/dev/null; sleep 3600";
    docker
        .ok(&[
            "run",
            "-d",
            "--name",
            "grower",
            "--tmpfs",
            "/fill:size=11g",
            "alpine",
            "sh",
            "-c",
            grow,
        ])
        .await?;
    for number in 0..databases.len() {
        let name = format!("db{number}");
        docker
            .ok(&["exec", &name, "pgbench", "-U", "postgres", "-i", "-s", "20", "postgres"])
            .await?;
        let bench =
            ["exec", "-d", &name, "pgbench", "-U", "postgres", "-c", "8", "-T", "900", "postgres"];
        docker.ok(&bench).await?;
    }
    // And containers started and removed again and again.
    loop {
        docker.ok(&["run", "--rm", "alpine", "true"]).await?;
    }
}

/// Notes the guest's memory every five seconds in `log`, for the report.
async fn note_memory(engine: &Engine, started: Instant, log: &std::sync::Mutex<String>) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        if let Some(vm) = engine.status().await.vm {
            let line = format!(
                "{:>5}s  memory used {} MiB, allowed {} MiB\n",
                started.elapsed().as_secs(),
                vm.memory.used_bytes >> 20,
                vm.memory.allowed_bytes >> 20
            );
            log.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push_str(&line);
        }
    }
}

struct Target {
    socket: PathBuf,
    port: u16,
}

impl Target {
    /// Opens a new connection, asks one thing and waits for the answer to start.
    async fn ask(&self, probe: Probe) -> std::io::Result<bool> {
        let mut answer = [0; 12];
        match probe {
            Probe::Ping | Probe::List => {
                let path = if probe == Probe::Ping { "/_ping" } else { "/containers/json" };
                let mut docker = tokio::net::UnixStream::connect(&self.socket).await?;
                let request = format!("GET {path} HTTP/1.1\r\nHost: docker\r\n\r\n");
                docker.write_all(request.as_bytes()).await?;
                docker.read_exact(&mut answer).await?;
                Ok(answer.starts_with(b"HTTP/1.1 200"))
            }
            Probe::Published => {
                let mut database = TcpStream::connect(("127.0.0.1", self.port)).await?;
                database.write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]).await?;
                database.read_exact(&mut answer[..1]).await?;
                Ok(answer[0] == b'N' || answer[0] == b'S')
            }
        }
    }
}

/// Each probe's times before and under load, and every probe's for each ten seconds.
fn report(samples: &[Sample], loaded: Duration) -> String {
    let summary = |label: &str, chosen: Vec<&Sample>| {
        let mut times: Vec<Duration> = chosen.iter().map(|sample| sample.took).collect();
        times.sort();
        let failed = chosen.iter().filter(|sample| !sample.answered).count();
        let at = |per_mille: usize| {
            let index = times.len().saturating_sub(1) * per_mille / 1000;
            times.get(index).map_or(0, Duration::as_millis)
        };
        format!(
            "{label:<28} n={:<6} failed={failed:<4} p50={:>6}ms p95={:>6}ms p99={:>6}ms max={:>6}ms\n",
            times.len(),
            at(500),
            at(950),
            at(990),
            at(1000)
        )
    };
    let mut report = String::new();
    for probe in [Probe::Ping, Probe::List, Probe::Published] {
        let of = |under: bool| {
            samples
                .iter()
                .filter(|sample| sample.probe == probe && (sample.at >= loaded) == under)
                .collect::<Vec<_>>()
        };
        report += &summary(&format!("{probe:?} before load"), of(false));
        report += &summary(&format!("{probe:?} under load"), of(true));
    }
    let end = samples.iter().map(|sample| sample.at).max().unwrap_or_default();
    let mut from = Duration::ZERO;
    while from <= end {
        let window =
            |sample: &&Sample| sample.at >= from && sample.at < from + Duration::from_secs(10);
        let chosen = samples.iter().filter(window).collect();
        report += &summary(&format!("all, {:>3}s..", from.as_secs()), chosen);
        from += Duration::from_secs(10);
    }
    report
}
