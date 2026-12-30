//! Native Minecraft supervisor. The API only exchanges files with this process.
use api_rd::console::control::{self, PowerAction};
use api_rd::rcon::RconClient;
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use std::{env, thread};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio::signal::unix::{signal, SignalKind};
use tokio::time::{sleep, timeout};

const STOP_GRACE: Duration = Duration::from_secs(180);

fn publish(path: &Path, text: &str) -> io::Result<()> {
    let tmp = path.with_extension(uuid::Uuid::new_v4().to_string());
    use std::io::Write;
    File::create_new(&tmp)?.write_all(text.as_bytes())?;
    fs::rename(tmp, path)
}

struct Server {
    root: PathBuf,
    spool: PathBuf,
    java: PathBuf,
    rcon: std::sync::Arc<RconClient>,
    child: Option<Child>,
}

impl Server {
    fn refresh(&mut self) -> io::Result<()> {
        if let Some(child) = &mut self.child {
            if let Some(exit) = child.try_wait()? {
                eprintln!("Minecraft exited with {exit}");
                self.child = None;
                fs::remove_file(self.spool.join("java.active"))?;
            }
        }
        let state = if self.child.is_some() {
            "running"
        } else {
            "stopped"
        };
        if self.child.is_none() {
            let _ = fs::remove_file(self.spool.join("stats"));
        }
        publish(&self.spool.join("status"), state)
    }

    async fn start(&mut self) -> io::Result<()> {
        if self.child.is_some() {
            return Ok(());
        }
        fs::create_dir_all(self.root.join("logs"))?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.root.join("logs/console.log"))?;
        let mut cmd = Command::new(&self.java);
        cmd.current_dir(&self.root)
            .env_remove("RCON_PASSWORD")
            .args(include_str!("jvm.args").split_whitespace())
            .args(["-jar", "software.jar", "nogui"])
            .stdin(Stdio::piped())
            .stdout(log.try_clone()?)
            .stderr(log);
        // Fail closed after a supervisor crash, even if a JVM survived it.
        let marker = self.spool.join("java.active");
        File::create_new(&marker)?;
        self.child = Some(cmd.spawn().inspect_err(|_| {
            let _ = fs::remove_file(&marker);
        })?);
        sleep(Duration::from_secs(1)).await;
        self.refresh()?;
        if self.child.is_none() {
            return Err(io::Error::other(
                "Minecraft exited during startup. Check logs/console.log",
            ));
        }
        Ok(())
    }

    async fn stop(&mut self, grace: Duration) -> io::Result<()> {
        let Some(child) = &mut self.child else {
            return Ok(());
        };
        // Use the server's own shutdown command. Some modpacks ignore stdin.
        let sent = self.rcon.is_configured()
            && matches!(
                timeout(Duration::from_secs(10), self.rcon.execute("stop")).await,
                Ok(Ok(_))
            );
        if !sent {
            if let Some(input) = &mut child.stdin {
                // A disconnected RCON reply can also mean Java is already exiting.
                let _ = input.write_all(b"stop\n").await;
            }
        }
        // Child::wait closes stdin by default. Keep it open for retries if
        // the server takes longer than our deadline to finish saving.
        let input = child.stdin.take();
        let waited = timeout(grace, child.wait()).await;
        child.stdin = input;
        let exit = waited.map_err(|_| {
            io::Error::other(
                "Minecraft did not exit in time. No forced kill or restart was attempted",
            )
        })??;
        self.child = None;
        fs::remove_file(self.spool.join("java.active"))?;
        if !exit.success() {
            return Err(io::Error::other(format!(
                "Minecraft exited with {exit} during shutdown"
            )));
        }
        Ok(())
    }

    async fn action(&mut self, verb: PowerAction) -> io::Result<()> {
        if verb.saves_first() {
            self.stop(STOP_GRACE).await?;
        }
        if verb != PowerAction::Stop {
            self.start().await?;
        }
        Ok(())
    }

    async fn next(&mut self) -> io::Result<()> {
        let mut jobs = Vec::new();
        for entry in fs::read_dir(self.spool.join("queue"))? {
            let entry = entry?;
            let path = entry.path();
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if path.extension().is_some_and(|ext| ext == "cmd")
                && control::is_job_id(id)
                && entry.file_type()?.is_file()
            {
                jobs.push((entry.metadata()?.modified()?, id.to_owned(), path));
            }
        }
        let Some((created, id, path)) = jobs.into_iter().min() else {
            return Ok(());
        };
        let result = self.spool.join("result").join(id);
        let mut text = String::new();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let valid = file.take(32).read_to_string(&mut text).is_ok() && text.len() < 32;
        // Never replay a destructive command after a supervisor restart.
        fs::remove_file(path)?;
        if result.exists() {
            return Ok(());
        }
        let outcome = if created.elapsed().unwrap_or_default() > Duration::from_secs(60) {
            Err(io::Error::other("Expired power request"))
        } else if let Some(verb) = PowerAction::parse(&text).filter(|_| valid) {
            self.action(verb).await
        } else {
            Err(io::Error::other("Invalid power command"))
        };
        self.refresh()?;
        match outcome {
            Ok(()) => publish(&result, "0\nminecraft\n"),
            Err(e) => publish(&result, &format!("1\n{e}\n")),
        }
    }

    fn stats(&self) -> io::Result<()> {
        let Some(pid) = self.child.as_ref().and_then(Child::id) else {
            return Ok(());
        };
        let sample = std::process::Command::new("/bin/ps")
            .env("LC_ALL", "C")
            .args(["-p", &pid.to_string(), "-o", "pcpu=,rss="])
            .output()?;
        let line = String::from_utf8_lossy(&sample.stdout);
        let mut fields = line.split_whitespace();
        let cpu = fields.next().and_then(|s| s.parse::<f64>().ok());
        let rss = fields.next().and_then(|s| s.parse::<u64>().ok());
        if let (Some(cpu), Some(kib), Some(total)) = (cpu, rss, host_memory()) {
            let bytes = kib * 1024;
            let cores = thread::available_parallelism()?;
            let percent = bytes as f64 * 100.0 / total as f64;
            publish(
                &self.spool.join("stats"),
                &format!("{cpu}%|{bytes}B / {total}B|{percent:.2}%|{cores}"),
            )?;
        }
        Ok(())
    }
}

fn host_memory() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        String::from_utf8(out.stdout).ok()?.trim().parse().ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        // SAFETY: sysconf accepts these constants and takes no pointers.
        let (pages, size) = unsafe {
            (
                libc::sysconf(libc::_SC_PHYS_PAGES),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        Some(u64::try_from(pages).ok()? * u64::try_from(size).ok()?)
    }
}

fn prune(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if control::is_job_id(&entry.file_name().to_string_lossy())
            && entry.metadata()?.modified()?.elapsed().unwrap_or_default()
                > Duration::from_secs(3600)
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let spool = PathBuf::from(env::var("CONTROL_DIR")?);
    let root = PathBuf::from(env::var("MINECRAFT_SERVER_DIR")?).canonicalize()?;
    fs::create_dir_all(spool.join("queue"))?;
    fs::create_dir_all(spool.join("result"))?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(spool.join("controller.lock"))?;
    lock.try_lock_exclusive()?;
    publish(&spool.join("status"), "unknown")?;
    if spool.join("java.active").try_exists()? {
        return Err("Check for a surviving Minecraft process before clearing java.active".into());
    }
    let password = match env::var_os("RCON_PASSWORD_FILE") {
        Some(file) => fs::read_to_string(file)?
            .trim_end_matches(['\r', '\n'])
            .to_owned(),
        None => env::var("RCON_PASSWORD").unwrap_or_default(),
    };
    let mut server = Server {
        root,
        spool,
        java: env::var("JAVA_BIN")
            .unwrap_or_else(|_| "/opt/homebrew/opt/openjdk@21/bin/java".into())
            .into(),
        rcon: RconClient::new(
            env::var("RCON_ADDRESS").unwrap_or_else(|_| "127.0.0.1:29875".into()),
            password,
        ),
        child: None,
    };
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut last_sample = Instant::now();
    loop {
        if let Err(e) = server.refresh() {
            eprintln!("status: {e}");
        }
        if let Err(e) = server.next().await {
            eprintln!("queue: {e}");
        }
        if last_sample.elapsed() >= Duration::from_secs(5) {
            if let Err(e) = server.stats() {
                eprintln!("stats: {e}");
            }
            if let Err(e) = prune(&server.spool.join("result")) {
                eprintln!("cleanup: {e}");
            }
            last_sample = Instant::now();
        }
        tokio::select! {
            _ = term.recv() => break,
            _ = interrupt.recv() => break,
            _ = sleep(Duration::from_millis(500)) => {}
        }
    }
    let stopped = server.stop(STOP_GRACE).await;
    publish(&server.spool.join("status"), "unknown")?;
    stopped?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use api_rd::console::stats;
    use std::os::unix::fs::PermissionsExt;

    fn fixture(script: &str) -> Server {
        let root = env::temp_dir().join(format!("mc-control-{}", control::new_job_id()));
        let spool = root.join("control");
        fs::create_dir_all(spool.join("queue")).unwrap();
        fs::create_dir_all(spool.join("result")).unwrap();
        let java = root.join("fake-java");
        fs::write(&java, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&java, fs::Permissions::from_mode(0o700)).unwrap();
        Server {
            root,
            spool,
            java,
            rcon: RconClient::new(String::new(), String::new()),
            child: None,
        }
    }

    async fn job(server: &mut Server, action: PowerAction) -> control::PowerResult {
        let id = control::new_job_id();
        let dir = server.spool.to_str().unwrap().to_owned();
        control::request(&dir, action, &id).await.unwrap();
        server.next().await.unwrap();
        control::result(&dir, &id).await.unwrap()
    }

    #[tokio::test]
    async fn native_lifecycle_uses_the_panel_protocol() {
        let mut server = fixture("echo started; read line; echo \"$line\"; test \"$line\" = stop");
        let dir = server.spool.to_str().unwrap().to_owned();
        assert!(job(&mut server, PowerAction::Start).await.ok());
        let pid = server.child.as_ref().unwrap().id();
        assert!(job(&mut server, PowerAction::Start).await.ok());
        assert_eq!(pid, server.child.as_ref().unwrap().id());
        assert_eq!(control::status(&dir).await, control::ServerState::Running);
        server.stats().unwrap();
        assert!(stats::read_container_stats(&dir, stats::STATS_MAX_AGE)
            .await
            .is_some());
        assert!(job(&mut server, PowerAction::Restart).await.ok());
        assert_ne!(pid, server.child.as_ref().unwrap().id());
        assert!(job(&mut server, PowerAction::Stop).await.ok());
        assert_eq!(control::status(&dir).await, control::ServerState::Stopped);
        assert!(!server.spool.join("stats").exists());
        assert_eq!(
            fs::read_to_string(server.root.join("logs/console.log")).unwrap(),
            "started\nstop\nstarted\nstop\n"
        );
        fs::remove_dir_all(server.root).unwrap();
    }

    #[tokio::test]
    async fn failed_shutdown_never_launches_another_jvm() {
        let mut server = fixture("echo started; read line; exit 7");
        assert!(job(&mut server, PowerAction::Start).await.ok());
        let verdict = job(&mut server, PowerAction::Restart).await;
        assert!(!verdict.ok());
        assert!(server.child.is_none());
        assert_eq!(
            fs::read_to_string(server.root.join("logs/console.log")).unwrap(),
            "started\n"
        );
        fs::remove_dir_all(server.root).unwrap();
    }

    #[tokio::test]
    async fn timeout_keeps_ownership_of_the_live_child() {
        let mut server = fixture("read first; read second");
        server.start().await.unwrap();
        assert!(server.stop(Duration::from_millis(100)).await.is_err());
        assert!(server.child.as_mut().unwrap().try_wait().unwrap().is_none());
        server.stop(Duration::from_secs(3)).await.unwrap();
        fs::remove_dir_all(server.root).unwrap();
    }

    #[tokio::test]
    async fn rejects_invalid_commands_and_reports_spawn_errors() {
        let mut server = fixture("exit 0");
        let id = control::new_job_id();
        fs::write(
            server.spool.join("queue").join(format!("{id}.cmd")),
            "start; echo bad",
        )
        .unwrap();
        server.next().await.unwrap();
        assert!(!control::result(server.spool.to_str().unwrap(), &id)
            .await
            .unwrap()
            .ok());
        fs::remove_file(&server.java).unwrap();
        assert!(!job(&mut server, PowerAction::Start).await.ok());
        assert!(!server.spool.join("java.active").exists());
        fs::remove_dir_all(server.root).unwrap();
    }
}
