use anyhow::{bail, Context, Result};
use colored::Colorize;
use portproxy::config::{GlobalConfig, ProjectConfig};
use portproxy::routes::RouteStore;
use portproxy::{naming, ports, proxy, utils, workspace, worktree};
use std::path::Path;
use std::process::ExitCode;

const RESERVED: &[&str] = &[
    "run", "proxy", "list", "get", "alias", "prune", "clean", "help",
];

const CHILD_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
const CHILD_SHUTDOWN_FORCE: std::time::Duration = std::time::Duration::from_secs(10);

const USAGE: &str = "\
portproxy - stable named URLs for dev servers behind Caddy/Nginx

USAGE:
  portproxy run <cmd...>             run with auto-inferred name
  portproxy <name> <cmd...>          run with explicit name
  portproxy run                      in a package: run its `dev` script
                                     at a workspace root: start ALL packages'
                                     dev scripts (monorepo, names <project>-<pkg>)
  portproxy proxy start [--foreground] [-l ADDR]
  portproxy proxy stop
  portproxy list                     show active routes
  portproxy get <name> [--no-worktree]  print URL (worktree suffix auto-applied)
  portproxy alias <name> <port> [--remove] [--force]
  portproxy prune [--force]          kill orphaned dev servers
  portproxy clean                    stop proxy and remove all state

RUN FLAGS:
  --name <n>      override inferred name (worktree suffix still applies)
  --force         take over a name registered by a live process
  --app-port <p>  fixed backend port instead of random 4000-4999
  --script <s>    package.json script to run when no command given (default dev)

ENV:
  PORTPROXY=0           bypass portproxy, run the command directly
  PORTPROXY_STATE_DIR   state directory (default ~/.portproxy)
  PORTPROXY_LISTEN      proxy listen address (overrides config.toml)
  PORTPROXY_APP_PORT    fixed backend port (same as --app-port)

GLOBAL CONFIG (~/.portproxy/config.toml):
  listen = \"127.0.0.1:1355\"        proxy listen address
  base_domain = \"dev.example.test\"  for printed URLs only; unset prints
                                    http://<name>.localhost:<listen port>
  scheme = \"https\"                 for printed URLs only

PROJECT CONFIG (portproxy.json in project dir, or package.json \"portproxy\" key):
  { \"name\": \"myapp\", \"script\": \"dev\", \"appPort\": 4123, \"proxy\": true,
    \"apps\": { \"packages/web\": { \"name\": \"frontend\" } } }
";

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(args).await {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("{} {e:#}", "portproxy:".red().bold());
            ExitCode::from(1)
        }
    }
}

async fn dispatch(args: Vec<String>) -> Result<i32> {
    let Some(first) = args.first().map(String::as_str) else {
        println!("{USAGE}");
        return Ok(0);
    };
    match first {
        "help" | "-h" | "--help" => {
            println!("{USAGE}");
            Ok(0)
        }
        "-V" | "--version" => {
            println!("portproxy {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        "run" => {
            let (flags, cmd) = split_flags(&args[1..])?;
            cmd_run_entry(flags, cmd).await
        }
        "proxy" => cmd_proxy(&args[1..]).await,
        "list" => cmd_list(),
        "get" => cmd_get(&args[1..]),
        "alias" => cmd_alias(&args[1..]),
        "prune" => cmd_prune(args.iter().any(|a| a == "--force")),
        "clean" => cmd_clean(),
        name if !name.starts_with('-') => {
            // explicit-name form: portproxy <name> [cmd...]
            let (mut flags, cmd) = split_flags(&args[1..])?;
            if flags.name.is_none() {
                flags.name = Some(name.to_string());
            }
            cmd_run_entry(flags, cmd).await
        }
        _ => bail!("unknown option {first} (see `portproxy help`)"),
    }
}

#[derive(Default)]
struct RunFlags {
    name: Option<String>,
    force: bool,
    app_port: Option<u16>,
    script: Option<String>,
}

/// Split leading portproxy flags from the command to execute.
fn split_flags(args: &[String]) -> Result<(RunFlags, Vec<String>)> {
    let mut flags = RunFlags::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => {
                flags.name = Some(args.get(i + 1).context("--name requires a value")?.clone());
                i += 2;
            }
            "--force" => {
                flags.force = true;
                i += 1;
            }
            "--app-port" => {
                flags.app_port = Some(
                    args.get(i + 1)
                        .context("--app-port requires a value")?
                        .parse()
                        .context("--app-port must be a port number")?,
                );
                i += 2;
            }
            "--script" => {
                flags.script = Some(
                    args.get(i + 1)
                        .context("--script requires a value")?
                        .clone(),
                );
                i += 2;
            }
            _ => break,
        }
    }
    Ok((flags, args[i..].to_vec()))
}

/// Entry for `run` / `<name>` forms. Empty command resolves to the package's
/// `dev` script, or — at a workspace root — starts every member package
/// (Vercel portless behavior).
async fn cmd_run_entry(flags: RunFlags, cmd: Vec<String>) -> Result<i32> {
    if !cmd.is_empty() {
        return cmd_run(flags, cmd).await;
    }
    let cwd = std::env::current_dir()?;
    if flags.name.is_none() {
        if let Some(ws) = workspace::find_workspace(&cwd) {
            if cwd == ws.root {
                return run_all(ws, flags).await;
            }
        }
    }
    // script choice: --script > project config `script` > "dev"
    let script = flags
        .script
        .clone()
        .or_else(|| ProjectConfig::load(&cwd).and_then(|c| c.script))
        .unwrap_or_else(|| "dev".into());
    let has_script = std::fs::read_to_string(cwd.join("package.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("scripts").and_then(|s| s.get(&script)).map(|_| ()))
        .is_some();
    if !has_script {
        bail!("no command given and no `{script}` script in package.json (see `portproxy help`)");
    }
    let pm = workspace::detect_package_manager(&cwd);
    cmd_run(flags, vec![pm.to_string(), "run".into(), script]).await
}

async fn cmd_run(flags: RunFlags, cmd: Vec<String>) -> Result<i32> {
    if std::env::var("PORTPROXY").is_ok_and(|v| v == "0" || v == "skip") {
        return exec_passthrough(&cmd).await;
    }
    let cwd = std::env::current_dir()?;
    let pc = ProjectConfig::load(&cwd).unwrap_or_default();
    // proxy: false = never route; true = always route; absent = auto-detect
    match pc.proxy {
        Some(false) => return exec_passthrough(&cmd).await,
        Some(true) => {}
        None => {
            if ports::is_build_command(&cmd) {
                eprintln!(
                    "{} build command detected; running without a route",
                    "portproxy:".dimmed()
                );
                return exec_passthrough(&cmd).await;
            }
        }
    }
    let base = match &flags.name {
        Some(n) => utils::sanitize_label(n),
        None => naming::infer_name(&cwd),
    };
    let label = match worktree::worktree_suffix(&cwd) {
        Some(sfx) => utils::sanitize_label(&format!("{base}-{sfx}")),
        None => base,
    };
    if label.is_empty() {
        bail!("could not infer a usable name; pass --name");
    }
    if RESERVED.contains(&label.as_str()) {
        bail!("\"{label}\" is a reserved subcommand name; pass a different --name");
    }

    let state = utils::state_dir();
    let cfg = GlobalConfig::load(&state);
    ensure_proxy(&state, &cfg).await?;

    // port: --app-port > PORTPROXY_APP_PORT > project config appPort > random
    let fixed_port = flags.app_port.or_else(|| {
        std::env::var("PORTPROXY_APP_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .or(pc.app_port)
    });
    let port = match fixed_port {
        Some(p) => p,
        None => ports::find_free_port().context("no free port in 4000-4999")?,
    };
    let store = RouteStore::new(state.clone());
    store.add_route(&label, port, std::process::id(), flags.force)?;

    let final_cmd = ports::inject_framework_flags(&cmd, port);
    let url = cfg.url_for(&label);
    eprintln!(
        "{} {} -> 127.0.0.1:{}{}",
        "portproxy:".green().bold(),
        label.bold(),
        port,
        url.as_deref()
            .map(|u| format!("  ({u})"))
            .unwrap_or_default()
    );

    let code = run_child(&final_cmd, port, &label, url.as_deref()).await;

    let _ = store.remove_route(&label);
    shutdown_proxy_if_idle(&state, &store);
    code
}

/// Start every workspace package's `dev` script, each with its own port and
/// route. Build-only dev scripts run without a route. One wrapper owns all
/// children; terminal signals fan out to every process group.
async fn run_all(ws: workspace::Workspace, flags: RunFlags) -> Result<i32> {
    let project = workspace::project_name(&ws);
    if project.is_empty() {
        bail!("could not infer a project name for the workspace; set one in portproxy.json");
    }
    let wt = worktree::worktree_suffix(&ws.root);
    let root_cfg = ProjectConfig::load(&ws.root).unwrap_or_default();
    let pm = workspace::detect_package_manager(&ws.root);

    struct Job<'a> {
        pkg: &'a workspace::Package,
        /// None = build-only / proxy:false script, runs without a route.
        label: Option<String>,
        port: u16,
        script: String,
    }

    let mut jobs: Vec<Job> = Vec::new();
    let mut used = std::collections::HashSet::new();
    for pkg in &ws.packages {
        let over = root_cfg.apps.get(&pkg.rel);
        let pkg_cfg = ProjectConfig::load(&pkg.dir).unwrap_or_default();
        // script: --script > root apps override > package's own config > "dev"
        let script_name = flags
            .script
            .clone()
            .or_else(|| over.and_then(|a| a.script.clone()))
            .or_else(|| pkg_cfg.script.clone())
            .unwrap_or_else(|| "dev".into());
        let Some(script) = pkg.scripts.get(&script_name) else {
            continue;
        };
        // proxy: false = route-less; true = always; absent = build auto-detect
        let proxy_mode = over.and_then(|a| a.proxy).or(pkg_cfg.proxy);
        let tokens: Vec<String> = script.split_whitespace().map(String::from).collect();
        let routeless = match proxy_mode {
            Some(false) => true,
            Some(true) => false,
            None => ports::is_build_command(&tokens),
        };
        let mut port = 0;
        let mut label = None;
        if !routeless {
            let fixed = over.and_then(|a| a.app_port).or(pkg_cfg.app_port);
            port = match fixed {
                Some(p) => {
                    used.insert(p);
                    p
                }
                None => loop {
                    let p = ports::find_free_port().context("no free port in 4000-4999")?;
                    if used.insert(p) {
                        break p;
                    }
                },
            };
            let base = over
                .and_then(|a| a.name.clone())
                .map(|n| utils::sanitize_label(&n))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| workspace::package_label(&project, pkg));
            label = Some(match &wt {
                Some(sfx) => utils::sanitize_label(&format!("{base}-{sfx}")),
                None => base,
            });
        }
        jobs.push(Job {
            pkg,
            label,
            port,
            script: script_name,
        });
    }
    if jobs.is_empty() {
        bail!("no workspace package has a runnable script");
    }

    let state = utils::state_dir();
    let cfg = GlobalConfig::load(&state);
    ensure_proxy(&state, &cfg).await?;
    let store = RouteStore::new(state.clone());

    // register everything up front; roll back on the first conflict
    let mut registered: Vec<String> = Vec::new();
    for job in &jobs {
        if let Some(label) = &job.label {
            if let Err(e) = store.add_route(label, job.port, std::process::id(), flags.force) {
                for l in &registered {
                    let _ = store.remove_route(l);
                }
                return Err(e);
            }
            registered.push(label.clone());
        }
    }

    let mut children: Vec<(tokio::process::Child, Option<i32>)> = Vec::new();
    for job in &jobs {
        let mut c = tokio::process::Command::new(pm);
        c.args(["run", &job.script]).current_dir(&job.pkg.dir);
        match &job.label {
            Some(label) => {
                let url = cfg.url_for(label);
                c.env("PORT", job.port.to_string())
                    .env("HOST", "127.0.0.1")
                    .env("PORTPROXY_NAME", label)
                    .env("__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS", ".localhost");
                if let Some(u) = &url {
                    c.env("PORTPROXY_URL", u);
                }
                eprintln!(
                    "{} {} ({}) -> 127.0.0.1:{}{}",
                    "portproxy:".green().bold(),
                    label.bold(),
                    job.pkg.rel,
                    job.port,
                    url.map(|u| format!("  ({u})")).unwrap_or_default()
                );
            }
            None => eprintln!(
                "{} {}: route-less script (build-only or proxy:false)",
                "portproxy:".dimmed(),
                job.pkg.rel
            ),
        }
        unsafe {
            c.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        match c.spawn() {
            Ok(child) => {
                let pgid = child.id().map(|p| p as i32);
                children.push((child, pgid));
            }
            Err(e) => eprintln!("portproxy: failed to start {}: {e}", job.pkg.rel),
        }
    }
    if children.is_empty() {
        for l in &registered {
            let _ = store.remove_route(l);
        }
        bail!("no package could be started");
    }

    let mut relay = SignalRelay::new()?;
    let mut exit = 0i32;
    while !children.is_empty() {
        tokio::select! {
            sig = relay.recv() => deliver_signal(sig, |sig| {
                for (_, pg) in &children {
                    forward(*pg, sig);
                }
            }),
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                if let Some(sig) = relay.escalation() {
                    for (_, pg) in &children {
                        forward(*pg, sig);
                    }
                }
            }
        }
        children.retain_mut(|(child, _)| match child.try_wait() {
            Ok(Some(status)) => {
                let c = exit_code(status);
                if exit == 0 && c != 0 {
                    exit = c;
                }
                false
            }
            Ok(None) => true,
            Err(_) => false,
        });
    }

    for l in &registered {
        let _ = store.remove_route(l);
    }
    shutdown_proxy_if_idle(&state, &store);
    Ok(exit)
}

async fn exec_passthrough(cmd: &[String]) -> Result<i32> {
    let status = tokio::process::Command::new(&cmd[0])
        .args(&cmd[1..])
        .status()
        .await
        .with_context(|| format!("failed to run {:?}", cmd[0]))?;
    Ok(exit_code(status))
}

async fn run_child(cmd: &[String], port: u16, label: &str, url: Option<&str>) -> Result<i32> {
    let mut c = tokio::process::Command::new(&cmd[0]);
    c.args(&cmd[1..])
        .env("PORT", port.to_string())
        .env("HOST", "127.0.0.1")
        .env("PORTPROXY_NAME", label)
        .env("__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS", ".localhost");
    if let Some(u) = url {
        c.env("PORTPROXY_URL", u);
    }
    // own process group so signals reach the whole dev-server tree
    unsafe {
        c.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    let mut child = c
        .spawn()
        .with_context(|| format!("failed to run {:?}", cmd[0]))?;
    let pgid = child.id().map(|p| p as i32);

    let mut relay = SignalRelay::new()?;
    loop {
        tokio::select! {
            status = child.wait() => {
                return Ok(exit_code(status?));
            }
            sig = relay.recv() => deliver_signal(sig, |sig| forward(pgid, sig)),
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                if let Some(sig) = relay.escalation() {
                    forward(pgid, sig);
                }
            }
        }
    }
}

/// Relays terminal signals to child process groups. After a shutdown signal,
/// children that ignore it get SIGTERM at CHILD_SHUTDOWN_GRACE and SIGKILL at
/// CHILD_SHUTDOWN_FORCE so the wrapper (and its route) never lingers.
struct SignalRelay {
    int: tokio::signal::unix::Signal,
    term: tokio::signal::unix::Signal,
    hup: tokio::signal::unix::Signal,
    quit: tokio::signal::unix::Signal,
    tstp: tokio::signal::unix::Signal,
    cont: tokio::signal::unix::Signal,
    shutdown_started: Option<tokio::time::Instant>,
    sent_term: bool,
    sent_kill: bool,
}

impl SignalRelay {
    fn new() -> Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
            hup: signal(SignalKind::hangup())?,
            quit: signal(SignalKind::quit())?,
            tstp: signal(SignalKind::from_raw(libc::SIGTSTP))?,
            cont: signal(SignalKind::from_raw(libc::SIGCONT))?,
            shutdown_started: None,
            sent_term: false,
            sent_kill: false,
        })
    }

    async fn recv(&mut self) -> nix::sys::signal::Signal {
        use nix::sys::signal::Signal::*;
        let sig = tokio::select! {
            _ = self.int.recv() => SIGINT,
            _ = self.term.recv() => SIGTERM,
            _ = self.hup.recv() => SIGHUP,
            _ = self.quit.recv() => SIGQUIT,
            _ = self.tstp.recv() => SIGTSTP,
            _ = self.cont.recv() => SIGCONT,
        };
        if matches!(sig, SIGINT | SIGTERM | SIGHUP | SIGQUIT) {
            self.shutdown_started
                .get_or_insert_with(tokio::time::Instant::now);
        }
        sig
    }

    fn escalation(&mut self) -> Option<nix::sys::signal::Signal> {
        let elapsed = self.shutdown_started?.elapsed();
        if !self.sent_kill && elapsed >= CHILD_SHUTDOWN_FORCE {
            self.sent_kill = true;
            return Some(nix::sys::signal::Signal::SIGKILL);
        }
        if !self.sent_term && elapsed >= CHILD_SHUTDOWN_GRACE {
            self.sent_term = true;
            return Some(nix::sys::signal::Signal::SIGTERM);
        }
        None
    }
}

/// Sends `sig` via `send`; SIGTSTP then stops the wrapper too, since Tokio
/// catches it and the default stop action would otherwise be lost.
fn deliver_signal(sig: nix::sys::signal::Signal, send: impl Fn(nix::sys::signal::Signal)) {
    send(sig);
    if sig == nix::sys::signal::Signal::SIGTSTP {
        unsafe {
            libc::raise(libc::SIGSTOP);
        }
    }
}

fn forward(pgid: Option<i32>, sig: nix::sys::signal::Signal) {
    if let Some(p) = pgid {
        let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(p), sig);
    }
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1))
}

struct ProxyStartLock {
    file: std::fs::File,
}

impl Drop for ProxyStartLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Serialize proxy startup for wrappers sharing a state directory. The socket
/// bind remains the final arbiter for callers using different state dirs, but
/// the common monorepo case no longer spawns a burst of doomed competitors.
async fn acquire_proxy_start_lock(state: &Path) -> Result<ProxyStartLock> {
    use std::os::fd::AsRawFd;

    let path = state.join("proxy.start.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to open proxy start lock at {}", path.display()))?;
    let started = tokio::time::Instant::now();
    let timeout = std::time::Duration::from_secs(8);

    loop {
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(ProxyStartLock { file });
        }

        let error = std::io::Error::last_os_error();
        match error.kind() {
            std::io::ErrorKind::WouldBlock => {
                if started.elapsed() >= timeout {
                    bail!(
                        "timed out waiting for proxy start lock at {}",
                        path.display()
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            std::io::ErrorKind::Interrupted => continue,
            _ => return Err(error).context("failed to lock proxy startup"),
        }
    }
}

fn reap_proxy_child(mut child: tokio::process::Child) {
    // Dropping a JoinHandle detaches the task; the task itself stays alive on
    // this runtime and owns Child until wait() has collected its exit status.
    drop(tokio::spawn(async move {
        let _ = child.wait().await;
    }));
}

async fn ensure_proxy(state: &Path, cfg: &GlobalConfig) -> Result<()> {
    if utils::is_any_proxy_running(&cfg.listen) {
        return Ok(());
    }
    std::fs::create_dir_all(state)?;
    let _start_lock = acquire_proxy_start_lock(state).await?;
    // Another wrapper may have completed startup while this one waited.
    if utils::is_any_proxy_running(&cfg.listen) {
        return Ok(());
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(state.join("proxy.log"))?;
    let exe = std::env::current_exe()?;
    let mut c = tokio::process::Command::new(exe);
    c.args([
        "proxy",
        "start",
        "--foreground",
        "--listen",
        &cfg.listen.join(","),
    ])
    .stdin(std::process::Stdio::null())
    .stdout(log.try_clone()?)
    .stderr(log);
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = c.spawn()?;
    reap_proxy_child(child);
    for _ in 0..20 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if utils::is_any_proxy_running(&cfg.listen) {
            return Ok(());
        }
    }
    bail!(
        "proxy failed to start; see {}",
        state.join("proxy.log").display()
    );
}

fn shutdown_proxy_if_idle(state: &Path, store: &RouteStore) {
    if !store.load().is_empty() {
        return;
    }
    if let Ok(pid) = std::fs::read_to_string(state.join("proxy.pid")) {
        if let Ok(pid) = pid.trim().parse::<i32>() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
    }
    let _ = std::fs::remove_file(state.join("proxy.pid"));
    let _ = std::fs::remove_file(state.join("proxy.port"));
}

async fn cmd_proxy(args: &[String]) -> Result<i32> {
    let state = utils::state_dir();
    let cfg = GlobalConfig::load(&state);
    match args.first().map(String::as_str) {
        Some("start") => {
            // -l/--listen takes comma-separated addresses
            let listen: Vec<String> = args
                .iter()
                .position(|a| a == "--listen" || a == "-l")
                .and_then(|i| args.get(i + 1))
                .map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_else(|| cfg.listen.clone());
            if listen.is_empty() {
                bail!("no listen address given");
            }
            if args.iter().any(|a| a == "--foreground") {
                // bind ALL addresses BEFORE writing pid files: a second racing
                // proxy must die here without ever touching (and later
                // deleting) the healthy proxy's state files
                let mut listeners = Vec::new();
                let mut first_port = 0u16;
                for l in &listen {
                    let addr: std::net::SocketAddr = l
                        .parse()
                        .with_context(|| format!("invalid listen address {l:?}"))?;
                    let listener = tokio::net::TcpListener::bind(addr)
                        .await
                        .with_context(|| format!("failed to bind {addr}"))?;
                    if first_port == 0 {
                        first_port = addr.port();
                    }
                    listeners.push(listener);
                }
                std::fs::create_dir_all(&state)?;
                std::fs::write(state.join("proxy.pid"), std::process::id().to_string())?;
                std::fs::write(state.join("proxy.port"), first_port.to_string())?;
                let store = RouteStore::new(state.clone());
                eprintln!("portproxy proxy listening on {}", listen.join(", "));

                let result = {
                    use tokio::signal::unix::{signal, SignalKind};
                    let mut sigterm = signal(SignalKind::terminate())?;
                    let mut sigint = signal(SignalKind::interrupt())?;
                    tokio::select! {
                        r = proxy::run_proxy(store, listeners, proxy::ProxyOptions::default()) => r,
                        _ = sigterm.recv() => Ok(()),
                        _ = sigint.recv() => Ok(()),
                    }
                };
                let _ = std::fs::remove_file(state.join("proxy.pid"));
                let _ = std::fs::remove_file(state.join("proxy.port"));
                result?;
                eprintln!("portproxy proxy exiting (idle or signalled)");
                Ok(0)
            } else {
                let cfg = GlobalConfig { listen, ..cfg };
                ensure_proxy(&state, &cfg).await?;
                println!("proxy running on {}", cfg.listen.join(", "));
                Ok(0)
            }
        }
        Some("stop") => {
            let pid_file = state.join("proxy.pid");
            match std::fs::read_to_string(&pid_file) {
                Ok(pid) => {
                    if let Ok(pid) = pid.trim().parse::<i32>() {
                        let _ = nix::sys::signal::kill(
                            nix::unistd::Pid::from_raw(pid),
                            nix::sys::signal::Signal::SIGTERM,
                        );
                        println!("stopped proxy (PID {pid})");
                    }
                    let _ = std::fs::remove_file(&pid_file);
                    let _ = std::fs::remove_file(state.join("proxy.port"));
                    Ok(0)
                }
                Err(_) => {
                    println!("proxy not running");
                    Ok(0)
                }
            }
        }
        _ => bail!("usage: portproxy proxy start|stop [--foreground] [-l ADDR]"),
    }
}

fn cmd_list() -> Result<i32> {
    let state = utils::state_dir();
    let cfg = GlobalConfig::load(&state);
    let routes = RouteStore::new(state).load();
    if routes.is_empty() {
        println!("no active routes");
        return Ok(0);
    }
    for r in routes {
        let owner = if r.pid == 0 {
            "alias".dimmed().to_string()
        } else {
            format!("pid {}", r.pid).dimmed().to_string()
        };
        let url = cfg
            .url_for(&r.hostname)
            .map(|u| format!("  {}", u.cyan()))
            .unwrap_or_default();
        println!(
            "{}  127.0.0.1:{}  {}{}",
            r.hostname.bold(),
            r.port,
            owner,
            url
        );
    }
    Ok(0)
}

/// Vercel-portless semantics: apply the cwd's worktree suffix (unless
/// --no-worktree) and construct the URL WITHOUT requiring an active route —
/// cross-service wiring needs app B's URL before B has started.
fn cmd_get(args: &[String]) -> Result<i32> {
    let skip_worktree = args.iter().any(|a| a == "--no-worktree");
    let name = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .context("usage: portproxy get <name> [--no-worktree]")?;
    let name = utils::sanitize_label(name);
    if name.is_empty() {
        bail!("invalid name");
    }
    let effective = if skip_worktree {
        name
    } else {
        match worktree::worktree_suffix(&std::env::current_dir()?) {
            Some(sfx) => utils::sanitize_label(&format!("{name}-{sfx}")),
            None => name,
        }
    };

    let state = utils::state_dir();
    let cfg = GlobalConfig::load(&state);
    let routes = RouteStore::new(state.clone()).load();
    if !routes.iter().any(|r| r.hostname == effective) {
        eprintln!(
            "{} no active route named \"{effective}\" (it may not be running yet)",
            "portproxy:".dimmed()
        );
    }
    // url_for only fails when the listen address has no parsable port
    let url = cfg.url_for(&effective).with_context(|| {
        format!(
            "cannot build a URL: invalid listen address in {}",
            state.join("config.toml").display()
        )
    })?;
    println!("{url}");
    Ok(0)
}

fn cmd_alias(args: &[String]) -> Result<i32> {
    let usage = "usage: portproxy alias <name> <port> [--remove] [--force]";
    let name = args.first().context(usage)?;
    let label = utils::sanitize_label(name);
    if label.is_empty() {
        bail!("invalid alias name {name:?}");
    }
    let store = RouteStore::new(utils::state_dir());
    if args.iter().any(|a| a == "--remove") {
        store.remove_route(&label)?;
        println!("removed alias {label}");
        return Ok(0);
    }
    let port: u16 = args
        .get(1)
        .context(usage)?
        .parse()
        .context("port must be a number")?;
    let force = args.iter().any(|a| a == "--force");
    store.add_route(&label, port, 0, force)?;
    println!("alias {label} -> 127.0.0.1:{port}");
    Ok(0)
}

fn cmd_prune(force: bool) -> Result<i32> {
    let store = RouteStore::new(utils::state_dir());
    let mut killed = 0usize;
    for r in store.load_raw() {
        if r.pid == 0 || utils::pid_alive(r.pid) {
            continue; // alias or healthy
        }
        // wrapper died; kill whatever still squats on its port
        let out = std::process::Command::new("lsof")
            .args(["-ti", &format!("tcp:{}", r.port)])
            .output();
        if let Ok(out) = out {
            for pid in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                if let Ok(pid) = pid.parse::<i32>() {
                    let sig = if force {
                        nix::sys::signal::Signal::SIGKILL
                    } else {
                        nix::sys::signal::Signal::SIGTERM
                    };
                    if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), sig).is_ok() {
                        killed += 1;
                        println!(
                            "killed orphan PID {pid} (route {}, port {})",
                            r.hostname, r.port
                        );
                    }
                }
            }
        }
        store.remove_raw_entry(&r.hostname)?;
    }
    println!("pruned {killed} orphan process(es)");
    Ok(0)
}

fn cmd_clean() -> Result<i32> {
    let state = utils::state_dir();
    if let Ok(pid) = std::fs::read_to_string(state.join("proxy.pid")) {
        if let Ok(pid) = pid.trim().parse::<i32>() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
    }
    if state.exists() {
        std::fs::remove_dir_all(&state)
            .with_context(|| format!("failed to remove {}", state.display()))?;
    }
    println!("removed {}", state.display());
    Ok(0)
}
