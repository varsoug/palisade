use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::PortalConfig;

pub const DEFAULT_OPENCONNECT_BIN: &str = "openconnect";
pub const DEFAULT_GPCLIENT_BIN: &str = "gpclient";

/// Handle used to answer prompts (OTP challenge) by writing to openconnect's
/// input. On Unix this is the PTY master; on Windows the piped stdin.
#[cfg(unix)]
type InputHandle = std::fs::File;
#[cfg(windows)]
type InputHandle = tokio::process::ChildStdin;

type InputSlot = Arc<Mutex<Option<InputHandle>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnState {
    Disconnected,
    Authenticating,
    Connecting,
    Connected(TunnelInfo),
    /// User asked to disconnect; the backend teardown (GPConnect service
    /// restart on Windows) can take several seconds — the UI shows this
    /// instead of sitting on "Connected" with no feedback.
    Disconnecting,
    Error(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TunnelInfo {
    /// The portal host the user connected to.
    pub gateway: String,
    pub ip: String,
    /// Address of the gateway, from openconnect's `Connected to <ip>:<port>`.
    pub gateway_ip: String,
    /// "IPsec (ESP)" or "SSL (HTTPS)"; empty when the backend did not say.
    pub transport: String,
    /// HIP report result, None when no HIP line was seen.
    pub hip: Option<bool>,
}

#[derive(Debug)]
pub enum ConnEvent {
    State(ConnState),
    /// One line of OpenConnect output (already trimmed), newest last.
    Log(String),
    /// Connection stage in the official client's wording ("Retrieving
    /// configuration…", "Authenticating…"), emitted while not connected.
    Stage(String),
    /// The portal asks for a one-time code; the GUI should prompt and call
    /// `Session::respond`. Carries the portal's instruction text.
    Challenge(String),
}

/// The shared state and the event channel. Every state change goes through
/// `set`, so `Session::state()` and the GUI never disagree.
#[derive(Clone)]
struct Reporter {
    state: Arc<Mutex<ConnState>>,
    events: mpsc::UnboundedSender<ConnEvent>,
}

impl Reporter {
    fn set(&self, s: ConnState) {
        *self.state.lock().unwrap() = s.clone();
        let _ = self.events.send(ConnEvent::State(s));
    }

    fn send(&self, ev: ConnEvent) {
        let _ = self.events.send(ev);
    }
}

/// Everything one connection needs to run, report and respawn itself.
struct Attempt {
    portal: PortalConfig,
    password: Option<String>,
    bin: PathBuf,
    input_slot: InputSlot,
    report: Reporter,
}

enum Job {
    Connect {
        portal: PortalConfig,
        password: Option<String>,
        openconnect_bin: PathBuf,
    },
    /// Write one response line (OTP challenge) to openconnect's input.
    Respond(String),
    /// Abort the running connection, if any.
    Stop,
}

/// A VPN session driving an OpenConnect child process.
///
/// `spawn` creates a background thread with its own tokio runtime so the GUI
/// does not need to be async itself.
pub struct Session {
    cmd_tx: Option<mpsc::UnboundedSender<Job>>,
    worker: Option<std::thread::JoinHandle<()>>,
    state: Arc<Mutex<ConnState>>,
}

impl Session {
    pub fn spawn(event_tx: mpsc::UnboundedSender<ConnEvent>) -> io::Result<Self> {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Job>();
        let state = Arc::new(Mutex::new(ConnState::Disconnected));
        let state2 = Arc::clone(&state);
        let input_slot: InputSlot = Arc::new(Mutex::new(None));
        let input_slot2 = Arc::clone(&input_slot);

        let worker = std::thread::Builder::new()
            .name("rustyconnect-session".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = event_tx.send(ConnEvent::State(ConnState::Error(format!(
                            "tokio runtime: {e}"
                        ))));
                        return;
                    }
                };
                let report = Reporter {
                    state: state2,
                    events: event_tx,
                };
                rt.block_on(worker_loop(cmd_rx, report, input_slot2));
            })?;

        Ok(Session {
            cmd_tx: Some(cmd_tx),
            worker: Some(worker),
            state,
        })
    }

    pub fn state(&self) -> ConnState {
        self.state.lock().unwrap().clone()
    }

    pub fn connect(
        &self,
        portal: PortalConfig,
        password: Option<String>,
        openconnect_bin: Option<PathBuf>,
    ) -> Result<(), String> {
        let bin = openconnect_bin.unwrap_or_else(|| default_bin_for(&portal.backend).into());
        *self.state.lock().unwrap() = ConnState::Authenticating;
        self.cmd_tx
            .as_ref()
            .ok_or_else(|| "session worker is gone".to_string())?
            .send(Job::Connect {
                portal,
                password,
                openconnect_bin: bin,
            })
            .map_err(|e| format!("session worker is gone: {e}"))
    }

    /// Write one response line to openconnect's input (OTP challenge reply).
    pub fn respond(&self, text: &str) -> Result<(), String> {
        self.cmd_tx
            .as_ref()
            .ok_or_else(|| "session worker is gone".to_string())?
            .send(Job::Respond(text.to_string()))
            .map_err(|e| format!("session worker is gone: {e}"))
    }

    pub fn disconnect(&self) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(Job::Stop);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        tracing::info!("session: dropping");
        // Abort the tunnel and wait for the worker to finish tearing it down
        // before the process goes away: a killed GUI would otherwise leave a
        // root gpclient holding the tun device.
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(Job::Stop);
        }
        // Drop the command channel FIRST: the worker only exits when all
        // senders are gone, and joining while `cmd_tx` is still alive would
        // deadlock (the worker would park on recv forever).
        drop(self.cmd_tx.take());
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        tracing::info!("session: dropped");
    }
}

fn backend_name(backend: &crate::Backend) -> &'static str {
    match backend {
        crate::Backend::Openconnect => "openconnect",
        crate::Backend::Gpclient => "gpclient",
    }
}

/// Keep console backends (gpclient, openconnect) from flashing a console
/// window: the GUI is a windows-subsystem app with no console to share.
#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command) {}

fn default_bin_for(backend: &crate::Backend) -> &'static str {
    match backend {
        crate::Backend::Openconnect => DEFAULT_OPENCONNECT_BIN,
        crate::Backend::Gpclient => DEFAULT_GPCLIENT_BIN,
    }
}

#[cfg(unix)]
fn write_input(slot: &InputSlot, text: &str) {
    use std::io::Write;
    let mut guard = slot.lock().unwrap();
    if let Some(input) = guard.as_mut() {
        let r = input.write_all(text.as_bytes());
        let r2 = input.write_all(b"\n");
        let r3 = input.flush();
        tracing::info!("respond write: {r:?} {r2:?} {r3:?}");
    } else {
        tracing::info!("respond: no input handle!");
    }
}

#[cfg(windows)]
async fn write_input_async(slot: &InputSlot, text: &str) {
    use tokio::io::AsyncWriteExt;
    let mut taken = slot.lock().unwrap().take();
    if let Some(input) = taken.as_mut() {
        let r = input.write_all(text.as_bytes()).await;
        let r2 = input.write_all(b"\n").await;
        let r3 = input.flush().await;
        tracing::info!("respond write: {r:?} {r2:?} {r3:?}");
    } else {
        tracing::info!("respond: no input handle!");
    }
    *slot.lock().unwrap() = taken;
}

async fn worker_loop(
    mut cmd_rx: mpsc::UnboundedReceiver<Job>,
    report: Reporter,
    input_slot: InputSlot,
) {
    let mut pump: Option<JoinHandle<()>> = None;
    // Backend and binary path of the running session, needed to tear it down
    // the way that backend expects.
    let mut active: Option<PortalConfig> = None;
    let mut openconnect_bin = PathBuf::new();
    // Leftover sessions only need clearing once per process, before the first
    // connect; doing it on every reconnect would kill our own tunnel.
    let mut stale_cleared = false;

    while let Some(job) = cmd_rx.recv().await {
        // Connect and Stop end the previous connection: its Child has
        // kill_on_drop set, so aborting the task kills the backend. Respond
        // must leave it running — it answers that very process.
        if !matches!(job, Job::Respond(_)) {
            if let Some(p) = pump.take() {
                p.abort();
            }
        }

        match job {
            Job::Respond(text) => {
                #[cfg(unix)]
                write_input(&input_slot, &text);
                #[cfg(windows)]
                write_input_async(&input_slot, &text).await;
            }
            Job::Stop => {
                // Aborting the pump kills the child, but a root gpclient
                // catches the signal and leaves tun0 and the routes behind.
                // Ask it to tear the session down properly first.
                report.set(ConnState::Disconnecting);
                if let Some(portal) = active.take() {
                    disconnect_cleanup(&portal, &openconnect_bin).await;
                }
                report.set(ConnState::Disconnected);
            }
            Job::Connect {
                portal,
                password,
                openconnect_bin: bin,
            } => {
                report.set(ConnState::Connecting);
                if !stale_cleared {
                    stale_cleared = true;
                    clear_stale_session(&portal, &bin).await;
                }
                openconnect_bin = bin.clone();
                active = Some(portal.clone());
                let spawned = spawn_openconnect(&portal, password.as_deref(), &bin);
                let (child, input) = match spawned {
                    Ok(v) => v,
                    Err(e) => {
                        let bin_name = backend_name(&portal.backend);
                        let msg = if e.kind() == io::ErrorKind::NotFound {
                            format!(
                                "{bin_name} binary not found ({}) — install {bin_name} \
                                 or set its path in Settings",
                                bin.display()
                            )
                        } else {
                            format!("failed to start {bin_name}: {e}")
                        };
                        report.set(ConnState::Error(msg));
                        continue;
                    }
                };
                *input_slot.lock().unwrap() = input;
                let attempt = Attempt {
                    portal,
                    password,
                    bin,
                    input_slot: Arc::clone(&input_slot),
                    report: report.clone(),
                };
                pump = Some(tokio::spawn(pump_output(child, attempt)));
            }
        }
    }
}

/// Tear down what killing the child leaves behind.
///
/// gpclient keeps a root-owned `gpclient connect` process that owns the tun
/// device; SIGTERM is caught and the interface plus routes survive. Its own
/// `disconnect` subcommand signals that process and cleans up, so run it
/// through the same wrapper (which supplies the sudo).
async fn disconnect_cleanup(portal: &PortalConfig, bin: &std::path::Path) {
    if portal.backend != crate::Backend::Gpclient {
        return;
    }
    #[cfg(windows)]
    {
        // The GP Connect 3.x `gpclient` CLI has no `disconnect` subcommand:
        // `connect` hands the tunnel to the GPConnect Windows service, which
        // keeps it up after gpclient.exe exits. The clean way down is the
        // service's own desktop IPC (`Disconnect` request); restarting the
        // service is the fallback when IPC is unavailable — it runs the
        // service's VPN-task cancellation and restores routes/DNS, while
        // killing the child alone leaves the tunnel (and broken internet)
        // behind.
        let _ = bin;
        match crate::gpconnect::request_disconnect().await {
            Ok(()) => tracing::info!("GPConnect service accepted disconnect"),
            Err(e) => {
                tracing::info!("GPConnect IPC disconnect failed ({e}); restarting service");
                restart_gpconnect_service().await;
            }
        }
    }
    #[cfg(not(windows))]
    {
        tracing::info!("running {} disconnect", bin.display());
        match run_disconnect(bin).await {
            None => tracing::info!("disconnect timed out after 15s; continuing"),
            Some(Ok(out)) => {
                let text = String::from_utf8_lossy(&out.stdout);
                let err = String::from_utf8_lossy(&out.stderr);
                tracing::info!(
                    "disconnect finished: {:?} {}{}",
                    out.status,
                    text.trim(),
                    err.trim()
                );
            }
            Some(Err(e)) => tracing::info!("disconnect failed to run: {e}"),
        }
    }
}

/// Stop and restart the GPConnect Windows service so its VPN task shuts down
/// through the vendor's own cleanup path (routes and DNS are restored).
#[cfg(windows)]
async fn restart_gpconnect_service() {
    for verb in ["stop", "start"] {
        let mut cmd = Command::new("net");
        cmd.arg(verb).arg("GPConnect").kill_on_drop(true);
        // `net stop` blocks until the service reports stopped; the VPN task
        // cancellation and route/DNS restore happen inside that window.
        let r = tokio::time::timeout(Duration::from_secs(30), cmd.output()).await;
        match r {
            Ok(Ok(out)) => {
                let text = String::from_utf8_lossy(&out.stdout);
                let err = String::from_utf8_lossy(&out.stderr);
                tracing::info!(
                    "net {verb} GPConnect: {:?} {}{}",
                    out.status,
                    text.trim(),
                    err.trim()
                );
            }
            Ok(Err(e)) => tracing::info!("net {verb} GPConnect failed to run: {e}"),
            Err(_) => tracing::info!("net {verb} GPConnect timed out; continuing"),
        }
    }
}

/// Run `<bin> disconnect` with a 15 s limit (None on timeout). A wrapper that
/// asks for a sudo password would otherwise block forever, and this runs on
/// the worker thread that services every other command.
#[cfg_attr(windows, allow(dead_code))]
async fn run_disconnect(bin: &std::path::Path) -> Option<io::Result<std::process::Output>> {
    let mut cmd = Command::new(bin);
    cmd.arg("disconnect").kill_on_drop(true);
    hide_console(&mut cmd);
    tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .ok()
}

/// Tear down a VPN session left behind by a previous run.
///
/// A killed GUI can leave `gpclient`/`openconnect` running with the tunnel
/// up, which makes every later connect fail with "another instance". Called
/// once before the first connect. Cheap no-op when nothing stale exists.
pub async fn clear_stale_session(portal: &PortalConfig, bin: &std::path::Path) {
    #[cfg(windows)]
    {
        let _ = (portal, bin);
        if !stale_session_present() {
            tracing::info!("no stale VPN session detected; skipping cleanup");
            return;
        }
        tracing::info!("stale VPN session detected; cleaning up");
        kill_orphaned_backends().await;
        // The tunnel lives in the GPConnect service, not in gpclient.exe.
        // Ask the service to disconnect through its desktop IPC first;
        // restart the service only when IPC is unavailable.
        match crate::gpconnect::request_disconnect().await {
            Ok(()) => tracing::info!("stale session: service accepted disconnect"),
            Err(e) => {
                tracing::info!("stale session: IPC disconnect failed ({e}); restarting service");
                restart_gpconnect_service().await;
            }
        }
    }
    #[cfg(not(windows))]
    {
        // Only gpclient has a `disconnect` subcommand; an orphaned
        // openconnect child is already covered by kill_on_drop semantics
        // being absent — there is no supported teardown for it here.
        if portal.backend != crate::Backend::Gpclient {
            return;
        }
        let Some(output) = run_disconnect(bin).await else {
            tracing::info!("startup cleanup timed out after 15s; continuing");
            return;
        };
        match output {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout);
                if text.contains("Found process") || text.contains("No VPN connection") {
                    tracing::info!("startup cleanup: {}", text.trim());
                }
            }
            Err(e) => tracing::info!("startup cleanup skipped: {e}"),
        }
    }
}

/// Does evidence of a leftover VPN session exist? A VPN-ish adapter holding
/// an IPv4 address (tunnel up) or a stray backend process. Deliberately
/// heuristic — a false positive only costs one service restart before a
/// connect that would have conflicted anyway.
#[cfg(windows)]
fn stale_session_present() -> bool {
    tunnel_ip().is_some() || process_running("gpclient.exe") || process_running("openconnect.exe")
}

/// Is `image` (e.g. "openconnect.exe") present in `tasklist` output?
#[cfg(windows)]
fn tasklist_has(text: &str, image: &str) -> bool {
    let needle = image.to_ascii_lowercase();
    text.lines()
        .any(|l| l.to_ascii_lowercase().contains(&needle))
}

#[cfg(windows)]
fn process_running(image: &str) -> bool {
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &format!("IMAGENAME eq {image}"), "/NH"])
        .output()
        .ok();
    match out {
        Some(o) => tasklist_has(&String::from_utf8_lossy(&o.stdout), image),
        None => false,
    }
}

/// Kill stray backend processes left by a crashed/killed GUI. Runs before
/// the service restart so nothing resurrects the session mid-teardown.
#[cfg(windows)]
async fn kill_orphaned_backends() {
    for image in ["openconnect.exe", "gpclient.exe"] {
        if !process_running(image) {
            continue;
        }
        let mut cmd = Command::new("taskkill");
        cmd.args(["/F", "/IM", image]).kill_on_drop(true);
        hide_console(&mut cmd);
        match tokio::time::timeout(Duration::from_secs(10), cmd.output()).await {
            Ok(Ok(out)) => {
                let text = String::from_utf8_lossy(&out.stdout);
                let err = String::from_utf8_lossy(&out.stderr);
                tracing::info!(
                    "taskkill {image}: {:?} {}{}",
                    out.status,
                    text.trim(),
                    err.trim()
                );
            }
            Ok(Err(e)) => tracing::info!("taskkill {image} failed to run: {e}"),
            Err(_) => tracing::info!("taskkill {image} timed out; continuing"),
        }
    }
}

/// Build the openconnect/gpclient command line, portal argument included.
fn build_command(
    portal: &PortalConfig,
    bin: &PathBuf,
    settings: &crate::Settings,
) -> io::Result<Command> {
    if portal.auth == crate::AuthMode::Password && portal.username.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "username required",
        ));
    }

    let mut cmd = Command::new(bin);

    // Direct gateway connect: talk to the gateway itself instead of the
    // portal that would normally hand us its address.
    let target = portal
        .gateway
        .as_deref()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .unwrap_or(&portal.portal);

    match portal.backend {
        crate::Backend::Openconnect => {
            cmd.arg("--protocol=gp")
                // Portals that reject unknown client OSes (this corp portal
                // answers getconfig.esp with HTTP 512 for clientos=Linux)
                // accept Windows; mirrors the gpclient invocation that
                // worked against it.
                .arg("--os=win")
                .arg("--user")
                .arg(&portal.username);

            // HIP (host posture) report: portals that demand one refuse the
            // tunnel without it. Per-portal `hip_report` picks the mode;
            // `Auto` keeps the historical behaviour of submitting the
            // hipreport.sh shipped next to the binary when present.
            let hip = match &portal.hip_report {
                crate::HipReport::Off => None,
                crate::HipReport::Auto | crate::HipReport::BuiltIn => hipreport_script(bin),
                crate::HipReport::CustomScript(p) => {
                    if !p.exists() {
                        tracing::warn!("HIP script {} does not exist", p.display());
                    }
                    Some(p.clone())
                }
            };
            if let Some(hip) = hip {
                cmd.arg(format!("--csd-wrapper={}", hip.display()));
            }
            if portal.auth == crate::AuthMode::Saml {
                // OpenConnect runs a localhost redirect listener and asks this
                // command to open the SSO URL in the user's browser.
                cmd.arg(format!("--external-browser={}", browser_opener()));
            }
            cmd.arg(target);
        }
        crate::Backend::Gpclient => {
            // `gpclient connect <portal> [options]`. It performs the portal
            // login itself over HTTP and submits the HIP report itself. The
            // password is never an argv element — it is typed over the PTY
            // like the login prompts.
            //
            // `--os` takes the full name here (Linux|Windows|Mac), unlike
            // openconnect's `--os=win`.
            if settings.gpclient_ignore_tls_errors {
                cmd.arg("--ignore-tls-errors");
            }
            cmd.arg("connect")
                .arg(target)
                .arg("--os=Windows")
                .arg("--user")
                .arg(&portal.username);
            match &portal.hip_report {
                crate::HipReport::Off => {}
                crate::HipReport::Auto => {
                    if settings.gpclient_hip {
                        cmd.arg("--hip");
                    }
                }
                crate::HipReport::BuiltIn => {
                    cmd.arg("--hip");
                }
                crate::HipReport::CustomScript(_) => {
                    // gpclient's --hip is a bare flag — it has no custom
                    // script option (that lives in the commercial GP Connect
                    // GUI). Submit its built-in report instead.
                    tracing::warn!(
                        "portal '{}': gpclient cannot run a custom HIP script; using --hip",
                        portal.name
                    );
                    cmd.arg("--hip");
                }
            }
            if portal
                .gateway
                .as_deref()
                .map(str::trim)
                .is_some_and(|g| !g.is_empty())
            {
                // `--as-gateway`: the SERVER argument is a gateway, not a
                // portal — no portal discovery step.
                cmd.arg("--as-gateway");
            }
            if portal.auth == crate::AuthMode::Saml {
                // Without this gpclient opens its own embedded webview, which
                // a CLI-spawned process cannot show or drive. `--browser`
                // makes it hand the SSO URL to the desktop browser instead.
                cmd.arg("--browser");
            }
        }
    }

    // Dropping the pump task (abort/replace) must kill the child.
    cmd.kill_on_drop(true);
    hide_console(&mut cmd);
    Ok(cmd)
}

/// The `hipreport.sh` an OpenConnect package ships next to its binary
/// (`<prefix>/libexec/openconnect/hipreport.sh`), when present.
fn hipreport_script(bin: &Path) -> Option<PathBuf> {
    bin.parent()
        .and_then(|d| {
            d.parent()
                .map(|p| p.join("libexec/openconnect/hipreport.sh"))
        })
        .filter(|p| p.exists())
}

#[cfg(unix)]
fn spawn_openconnect(
    portal: &PortalConfig,
    _password: Option<&str>,
    bin: &PathBuf,
) -> io::Result<(Child, Option<InputHandle>)> {
    use nix::pty::openpty;
    use std::os::unix::io::OwnedFd;

    let mut cmd = build_command(portal, bin, &crate::AppConfig::load().settings)?;

    // OpenConnect answers follow-up prompts (OTP challenge) only when its
    // stdin is a TTY, so run it on a PTY and service prompts ourselves via
    // the PTY master. Both the password and challenge replies are written
    // there.
    let winsize = nix::pty::Winsize {
        ws_row: 24,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let ends = openpty(Some(&winsize), None)?;
    let master: OwnedFd = ends.master;
    let slave: OwnedFd = ends.slave;

    // Disable terminal echo BEFORE the child starts: otherwise our password
    // write races openconnect's own echo-off and the secret is echoed into
    // the (logged) output stream.
    let mut term = nix::sys::termios::tcgetattr(&slave)?;
    term.local_flags.remove(nix::sys::termios::LocalFlags::ECHO);
    nix::sys::termios::tcsetattr(&slave, nix::sys::termios::SetArg::TCSANOW, &term)?;

    let slave_file = std::fs::File::from(slave);
    use std::process::Stdio;
    cmd.stdin(Stdio::from(slave_file.try_clone()?))
        .stdout(Stdio::from(slave_file.try_clone()?))
        .stderr(Stdio::from(slave_file));
    // No --passwd-on-stdin / --non-inter here: prompts are answered over the
    // PTY like a human would type them.
    let child = cmd.spawn()?;
    Ok((child, Some(std::fs::File::from(master))))
}

#[cfg(windows)]
fn spawn_openconnect(
    portal: &PortalConfig,
    password: Option<&str>,
    bin: &PathBuf,
) -> io::Result<(Child, Option<InputHandle>)> {
    let mut cmd = build_command(portal, bin, &crate::AppConfig::load().settings)?;
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if portal.auth == crate::AuthMode::Password {
        if password.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "password auth requires a password",
            ));
        }
        match portal.backend {
            crate::Backend::Openconnect => {
                cmd.arg("--passwd-on-stdin").arg("--non-inter");
            }
            crate::Backend::Gpclient => {
                cmd.arg("--passwd-on-stdin");
            }
        }
    } else if portal.backend == crate::Backend::Openconnect {
        cmd.arg("--non-inter");
    }
    let mut child = cmd.spawn()?;
    // Leave stdin on the child: pump_output takes it and writes the password
    // there, so the handle stays available for the whole session.
    let stdin = child.stdin.take();
    Ok((child, stdin))
}

#[cfg(target_os = "windows")]
fn browser_opener() -> &'static str {
    "cmd /c start"
}

#[cfg(target_os = "macos")]
fn browser_opener() -> &'static str {
    "open"
}

#[cfg(all(unix, not(target_os = "macos")))]
fn browser_opener() -> &'static str {
    "xdg-open"
}

#[derive(Default)]
struct Progress {
    connected: bool,
    /// The attempt found a tunnel started by an earlier run instead of
    /// establishing its own. Not a connect: it must not trigger reconnect.
    stale_session: bool,
    /// Credentials were rejected by the portal. Reconnecting in a tight loop
    /// would just reproduce the same failure, so finish with an error instead.
    auth_failed: bool,
    info: TunnelInfo,
    stage: String,
    last_line: String,
    challenge_sent: bool,
}

/// Translate one openconnect output line into state/stage/challenge events.
fn process_line(line: &str, report: &Reporter, progress: &Arc<Mutex<Progress>>, portal: &str) {
    let mut p = progress.lock().unwrap();
    let details_changed = update_details(line, &mut p.info);
    if p.connected {
        if details_changed {
            report.set(ConnState::Connected(p.info.clone()));
        }
        p.last_line = line.to_string();
        return;
    }
    if let Some(ip) = connected_ip(line) {
        p.connected = true;
        p.info.ip = ip;
        p.info.gateway = portal.to_string();
        report.set(ConnState::Connected(p.info.clone()));
        let info = p.info.clone();
        if info.ip.is_empty() {
            // gpclient does not print the tunnel address on its "Connected"
            // line; ask the OS for the VPN interface address instead. The
            // GPConnect service can take several seconds to bring the
            // adapter up after the "Connected" line, so poll for ~15 s and
            // write the result back into `Progress` — otherwise a later
            // details update would re-emit `Connected` with an empty IP.
            let report2 = report.clone();
            let progress2 = progress.clone();
            std::thread::spawn(move || {
                #[cfg(windows)]
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok();
                for _ in 0..30 {
                    #[cfg(windows)]
                    let ip = rt
                        .as_ref()
                        .and_then(|rt| rt.block_on(crate::gpconnect::tunnel_ipv4()).ok().flatten())
                        .or_else(tunnel_ip);
                    #[cfg(not(windows))]
                    let ip = tunnel_ip();
                    if let Some(ip) = ip {
                        let info = {
                            let mut p = progress2.lock().unwrap();
                            p.info.ip = ip;
                            p.info.clone()
                        };
                        report2.set(ConnState::Connected(info));
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
            });
        }
    } else {
        if is_auth_failure(line) {
            p.auth_failed = true;
            report.set(ConnState::Error("authentication failed".into()));
        }
        // A previous session outlived the app (crash, kill, logout) and holds
        // the lock. Report that the tunnel exists, but mark it NOT as a
        // successful connect: `finish_child` treats `connected` as "died
        // unexpectedly, reconnect", which would respawn in a tight loop.
        if is_already_running(line) {
            p.stale_session = true;
            report.set(ConnState::Connected(TunnelInfo {
                gateway: portal.to_string(),
                ..TunnelInfo::default()
            }));
        }
        if let Some(stage) = stage_for_line(line, &p.stage) {
            p.stage = stage.into();
            report.send(ConnEvent::Stage(stage.into()));
        }
        if !p.challenge_sent && is_challenge_prompt(line) {
            p.challenge_sent = true;
            let msg = server_message(&p.last_line);
            report.send(ConnEvent::Challenge(msg));
        }
    }
    p.last_line = line.to_string();
}

/// Does this line announce that the server wants the login again?
///
/// OpenConnect prints "Enter login credentials" whenever it starts a fresh
/// authentication dialog — including after a retry, when the password field is
/// asked for again rather than a one-time code.
#[cfg_attr(windows, allow(dead_code))]
fn is_login_prompt(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    l.contains("enter login credentials") || l.contains("enter your username")
}

/// Pick up details printed around "Connected as": the gateway address, the
/// transport (ESP replaces the initial HTTPS tunnel a moment later) and the
/// HIP result. Returns true when anything changed.
fn update_details(line: &str, info: &mut TunnelInfo) -> bool {
    let before = info.clone();
    if let Some((host, port)) = line
        .trim()
        .strip_prefix("Connected to ")
        .and_then(|rest| rest.rsplit_once(':'))
    {
        if host.parse::<std::net::IpAddr>().is_ok() && port.parse::<u16>().is_ok() {
            info.gateway_ip = host.to_string();
        }
    }
    let l = line.to_ascii_lowercase();
    if l.contains("esp session established") || l.contains("esp tunnel connected") {
        info.transport = "IPsec (ESP)".into();
    } else if l.contains("using https instead")
        || (info.transport.is_empty()
            && (l.contains("connected as") || l.contains("configured as"))
            && (l.contains("using ssl") || l.contains("with ssl")))
    {
        info.transport = "SSL (HTTPS)".into();
    }
    if l.contains("hip report") {
        if l.contains("success") {
            info.hip = Some(true);
        } else if l.contains("fail") || l.contains("error") {
            info.hip = Some(false);
        }
    }
    *info != before
}

/// Recognise a successful tunnel from either backend's wording.
///
/// openconnect: `Connected as 10.1.2.3, using SSL` (8.x) or
///              `Configured as 10.1.2.3, with SSL connected and ESP in progress` (9.x)
/// gpclient:    `Connected to VPN, pipe_fd: 14` (no address on that line, so
///              the tunnel IP is left empty rather than making the state wait)
fn connected_ip(line: &str) -> Option<String> {
    if let Some(rest) = ["Connected as", "Configured as"]
        .iter()
        .find_map(|p| line.split(p).nth(1))
    {
        let ip = rest.split(',').next().unwrap_or("").trim().to_string();
        return Some(ip);
    }
    if line.contains("Connected to VPN") {
        return Some(String::new());
    }
    None
}

/// Best-effort lookup of the VPN tunnel's IPv4 address from the OS.
///
/// gpclient reports "Connected to VPN" without an address, so the UI would
/// otherwise show an empty Tunnel IP field. This shells out to the platform's
/// interface listing and prefers adapters that look like VPN tunnels.
#[cfg(windows)]
fn tunnel_ip() -> Option<String> {
    let out = std::process::Command::new("ipconfig")
        .arg("/all")
        .output()
        .ok()?;
    parse_tunnel_ip(&String::from_utf8_lossy(&out.stdout))
}

/// First IPv4 address found under a VPN-ish adapter section of
/// `ipconfig /all` output (Palo Alto/GlobalProtect/Wintun/PPP/VPN/Tunnel,
/// including Russian "адаптер" headers).
#[cfg(windows)]
fn parse_tunnel_ip(text: &str) -> Option<String> {
    // ipconfig /all puts a blank line between the adapter header and its
    // fields, so blank lines must NOT end the section — only the next
    // adapter header does.
    let mut section_is_vpn = false;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let lower = t.to_lowercase();
        // Adapter headers end with ':' and contain "adapter"/"адаптер"
        // (Russian Windows).
        if (lower.contains("adapter") || lower.contains("адаптер")) && t.ends_with(':') {
            section_is_vpn = [
                "palo alto",
                "globalprotect",
                "gp connect",
                "gp virtual",
                "wintun",
                "tap-windows",
                "openconnect",
                "ppp",
                "vpn",
                "tunnel",
            ]
            .iter()
            .any(|k| lower.contains(k));
            continue;
        }
        if section_is_vpn && lower.contains("ipv4") {
            // "... . . . . . . . . . . . : 10.1.2.3" / "IPv4-адрес ... : 10.1.2.3"
            if let Some(candidate) = t.rsplit(':').next() {
                let ip = candidate.trim();
                if ip.parse::<std::net::Ipv4Addr>().is_ok() {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

#[cfg(all(unix, not(target_os = "macos")))]
fn tunnel_ip() -> Option<String> {
    let out = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut fallback = None;
    for line in text.lines() {
        // "3: tun0    inet 10.0.0.5/32 scope global tun0"
        let mut it = line.split_whitespace();
        let (_idx, dev, kind, cidr) = (it.next()?, it.next()?, it.next()?, it.next()?);
        if kind != "inet" {
            continue;
        }
        let ip = cidr.split('/').next()?.to_string();
        if ["tun", "ppp", "tap", "wg"]
            .iter()
            .any(|p| dev.starts_with(p))
        {
            return Some(ip);
        }
        if fallback.is_none() && ip.parse::<std::net::Ipv4Addr>().is_ok() {
            fallback = Some(ip);
        }
    }
    fallback
}

#[cfg(target_os = "macos")]
fn tunnel_ip() -> Option<String> {
    let out = std::process::Command::new("ifconfig")
        .arg("-a")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut in_vpn = false;
    for line in text.lines() {
        let t = line.trim();
        if t.ends_with(':') && !t.starts_with(' ') {
            in_vpn = t.starts_with("utun") || t.to_lowercase().contains("ipsec");
            continue;
        }
        if in_vpn && t.starts_with("inet ") {
            if let Some(ip) = t.split_whitespace().nth(1) {
                if ip.parse::<std::net::Ipv4Addr>().is_ok() {
                    return Some(ip.to_string());
                }
            }
        }
    }
    None
}

/// Map an openconnect output line to a stage label in the official client's
/// wording. Returns None when nothing new to report.
fn stage_for_line(line: &str, current: &str) -> Option<&'static str> {
    let l = line.to_ascii_lowercase();
    let stage = if l.contains("prelogin") || l.contains("saml") || is_auth_failure(&l) {
        "Authenticating…"
    } else if l.contains("getconfig")
        || l.contains("retrieving configuration")
        || l.contains("config")
    {
        "Retrieving configuration…"
    } else if l.contains("gateway") || l.contains("ssl-tunnel-connect") {
        "Connecting…"
    } else {
        return None;
    };
    if stage == current {
        None
    } else {
        Some(stage)
    }
}

/// Does this openconnect line prompt for an OTP/challenge response?
fn is_challenge_prompt(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    [
        "challenge",
        "one-time",
        "verification code",
        "otp",
        "одноразов",
    ]
    .iter()
    .any(|p| l.contains(p))
}

/// The portal's human instruction usually precedes the "Challenge:" line.
fn server_message(last_line: &str) -> String {
    let l = last_line.to_ascii_lowercase();
    let looks_internal = [
        "post ",
        "get ",
        "connected",
        "ssl",
        "http",
        "prelogin",
        "getconfig",
        "challenge",
        "password",
        "user",
        "openconnect",
        "tunnel",
        "gateway",
    ]
    .iter()
    .any(|p| l.contains(p));
    if last_line.trim().is_empty() || looks_internal {
        "Enter the one-time code".into()
    } else {
        last_line.trim().to_string()
    }
}

/// gpclient refuses to start while another session owns its lock file. That
/// means a tunnel from a previous run is still up, not that this attempt
/// failed.
fn is_already_running(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    l.contains("another instance of the client is already running")
}

fn is_auth_failure(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    [
        "authentication failure",
        "login failed",
        "bad credentials",
        "401",
        "authfailed",
        "auth-failed",
        "status=512",
    ]
    .iter()
    .any(|p| l.contains(p))
}

/// Shared tail: wait for the child, then either reconnect or finalize state.
async fn finish_child(mut child: Child, progress: Arc<Mutex<Progress>>, run: Attempt) {
    let Attempt {
        portal,
        password,
        bin,
        input_slot,
        report,
    } = run;
    let status = child.wait().await.ok();
    let (connected, stale, auth_failed) = {
        let p = progress.lock().unwrap();
        (p.connected, p.stale_session, p.auth_failed)
    };
    *input_slot.lock().unwrap() = None;
    tracing::info!("openconnect exited: {status:?}, connected={connected}, stale={stale}, auth_failed={auth_failed}");

    if stale {
        // "Another instance is already running": our child exits immediately
        // and the tunnel belongs to someone else. Reconnecting would only
        // reproduce the same exit forever, so leave the reported state alone.
        return;
    }

    // Credentials were rejected before a tunnel came up: show the error and
    // stop. Retrying at this point only re-prompts the portal and looks like
    // a hung login. A failure line followed by a successful connect (e.g. a
    // rejected cookie, then a password login) must still allow reconnect.
    if auth_failed && !connected {
        let msg = "authentication failed: check username/password in the portal settings";
        report.set(ConnState::Error(msg.into()));
        return;
    }

    if connected {
        // Unexpected drop (not killed by us): maybe reconnect.
        let want_reconnect = crate::AppConfig::load().settings.reconnect_on_drop;
        if want_reconnect {
            report.set(ConnState::Connecting);
            tokio::time::sleep(Duration::from_secs(3)).await;
            match spawn_openconnect(&portal, password.as_deref(), &bin) {
                Ok((new_child, input)) => {
                    *input_slot.lock().unwrap() = input;
                    let attempt = Attempt {
                        portal,
                        password,
                        bin,
                        input_slot,
                        report,
                    };
                    Box::pin(pump_output(new_child, attempt)).await;
                    return;
                }
                Err(e) => {
                    let name = backend_name(&portal.backend);
                    report.set(ConnState::Error(format!(
                        "reconnect: failed to start {name}: {e}"
                    )));
                    return;
                }
            }
        }
        report.set(ConnState::Disconnected);
    } else {
        let bin_name = backend_name(&portal.backend);
        let msg = format!(
            "{bin_name} exited{}",
            status.map(|s| format!(" with {s}")).unwrap_or_default()
        );
        report.set(ConnState::Error(msg));
    }
}

#[cfg(unix)]
async fn pump_output(child: Child, run: Attempt) {
    let Attempt {
        portal,
        password,
        bin,
        input_slot,
        report,
    } = run;
    let events = report.events.clone();
    // The input handle (PTY master) sits in input_slot; take a writer clone.
    let writer = {
        let guard = input_slot.lock().unwrap();
        guard.as_ref().and_then(|f| f.try_clone().ok())
    };
    let Some(writer) = writer else {
        report.set(ConnState::Error("no PTY master handle".into()));
        return;
    };

    // Feed the password through the PTY like a typed line.
    if portal.auth == crate::AuthMode::Password {
        if let Some(pw) = &password {
            let mut w = writer;
            let pw = pw.clone();
            let _ = tokio::task::spawn_blocking(move || {
                use std::io::Write;
                let r = w.write_all(pw.as_bytes());
                let r2 = w.write_all(b"\n");
                let r3 = w.flush();
                tracing::info!("password write: {r:?} {r2:?} {r3:?}");
            })
            .await;
        }
    }

    let progress = Arc::new(Mutex::new(Progress::default()));

    // Reader: blocking loop on the PTY master; unbounded mpsc::Sender is
    // usable from any thread, so parse lines right here.
    let reader_handle = {
        let events = events.clone();
        let report = report.clone();
        let progress = Arc::clone(&progress);
        let portal_name = portal.portal.clone();
        let username = portal.username.clone();
        let password_auth = portal.auth == crate::AuthMode::Password;
        let reuse = portal.reuse_credentials && password_auth;
        // gpclient gets the username from `--user`, so its prompts ask only for
        // the password; openconnect asks for user first, then password.
        let prompt_wants_user = portal.backend == crate::Backend::Openconnect;
        let needs_interactive_password = portal.backend == crate::Backend::Gpclient;
        let password = password.clone();
        let master = input_slot
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|f| f.try_clone().ok());
        tokio::task::spawn_blocking(move || {
            let Some(master) = master else { return };
            use std::io::{BufRead, BufReader, Write};
            let mut writer = match master.try_clone() {
                Ok(w) => w,
                Err(e) => {
                    tracing::info!("pty reader: cannot clone for writes: {e}");
                    return;
                }
            };
            // Whether the password still has to be typed at a login prompt.
            // openconnect takes `--passwd-on-stdin`, so its password is written
            // before the first prompt and that prompt needs no answer. gpclient
            // asks for it interactively instead, so its FIRST prompt is the one
            // that needs the password — that is the normal connect, not a
            // retry, and must work with or without `reuse_credentials`.
            let mut password_pending = needs_interactive_password;
            let mut reader = BufReader::new(master);
            loop {
                let mut raw = String::new();
                match reader.read_line(&mut raw) {
                    Ok(0) => {
                        tracing::info!("pty reader: EOF");
                        break;
                    }
                    Ok(_) => {
                        let line = raw.trim_end_matches(['\n', '\r']).to_string();
                        if line.is_empty() {
                            continue;
                        }
                        tracing::info!("openconnect: {line}");
                        let _ = events.send(ConnEvent::Log(line.clone()));
                        process_line(&line, &report, &progress, &portal_name);

                        if is_login_prompt(&line) && password_auth && (password_pending || reuse) {
                            let first = password_pending;
                            password_pending = false;
                            if let Some(pw) = password.as_deref() {
                                tracing::info!(
                                    "answering login prompt ({}{})",
                                    if first { "first" } else { "repeat" },
                                    if prompt_wants_user {
                                        ", user+password"
                                    } else {
                                        ", password"
                                    }
                                );
                                let write =
                                    |w: &mut std::fs::File, s: &str| -> std::io::Result<()> {
                                        w.write_all(s.as_bytes())?;
                                        w.write_all(b"\n")?;
                                        w.flush()
                                    };
                                let wrote = if prompt_wants_user {
                                    write(&mut writer, &username)
                                        .and_then(|_| write(&mut writer, pw))
                                } else {
                                    write(&mut writer, pw)
                                };
                                if let Err(e) = wrote {
                                    tracing::info!("reuse write failed: {e}");
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::info!("pty reader: {e}");
                        break;
                    }
                }
            }
        })
    };

    let _ = reader_handle.await;
    let attempt = Attempt {
        portal,
        password,
        bin,
        input_slot,
        report,
    };
    finish_child(child, progress, attempt).await;
}

#[cfg(windows)]
async fn pump_output(mut child: Child, run: Attempt) {
    let Attempt {
        portal,
        password,
        bin,
        input_slot,
        report,
    } = run;
    let events = report.events.clone();
    use tokio::io::AsyncWriteExt;

    // On Windows stdin is a pipe (not a PTY). The handle was taken in
    // spawn_openconnect and stored in input_slot; take it back to write the
    // password, then return it for any follow-up prompts.
    if portal.auth == crate::AuthMode::Password {
        let mut handle = input_slot.lock().unwrap().take();
        if let (Some(input), Some(pw)) = (handle.as_mut(), password.as_deref()) {
            let _ = input.write_all(pw.as_bytes()).await;
            let _ = input.write_all(b"\n").await;
            let _ = input.flush().await;
            tracing::info!("password written to gpclient stdin");
        }
        *input_slot.lock().unwrap() = handle;
    }

    let progress = Arc::new(Mutex::new(Progress::default()));

    use tokio::io::AsyncBufReadExt;
    let stderr = child.stderr.take();
    let stdout = child.stdout.take();
    let readers: [Option<Box<dyn tokio::io::AsyncRead + Unpin + Send>>; 2] = [
        stdout.map(|s| Box::new(s) as _),
        stderr.map(|s| Box::new(s) as _),
    ];
    let mut handles = Vec::new();
    for s in readers.into_iter().flatten() {
        let (events, progress) = (events.clone(), Arc::clone(&progress));
        let report = report.clone();
        let portal_name = portal.portal.clone();
        handles.push(tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(s).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!("openconnect: {line}");
                let _ = events.send(ConnEvent::Log(line.clone()));
                process_line(&line, &report, &progress, &portal_name);
            }
        }));
    }
    for h in handles {
        let _ = h.await;
    }
    let attempt = Attempt {
        portal,
        password,
        bin,
        input_slot,
        report,
    };
    finish_child(child, progress, attempt).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_failure_detection() {
        assert!(is_auth_failure("Authentication failure; please try again"));
        assert!(is_auth_failure("Login failed"));
        assert!(is_auth_failure("HTTP 401"));
        assert!(is_auth_failure(
            "GP response error: reason=auth-failed, status=512"
        ));
        assert!(!is_auth_failure("Connected as 10.0.0.1, using SSL"));
    }

    #[test]
    fn challenge_detection() {
        assert!(is_challenge_prompt("Challenge: "));
        assert!(is_challenge_prompt("Введите одноразовый пароль"));
        assert!(!is_challenge_prompt("Connected as 10.0.0.1"));
        assert_eq!(
            server_message("Введите одноразовый пароль из приложения."),
            "Введите одноразовый пароль из приложения."
        );
        assert_eq!(
            server_message("POST https://x/prelogin.esp"),
            "Enter the one-time code"
        );
    }

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn portal(backend: crate::Backend, auth: crate::AuthMode) -> PortalConfig {
        PortalConfig {
            name: "ETSP".into(),
            portal: "vpn.etsp.ru".into(),
            username: "alice".into(),
            auth,
            backend,
            reuse_credentials: true,
            password: None,
            password_storage: crate::PasswordStorage::Keyring,
            hip_report: crate::HipReport::Auto,
            gateway: None,
        }
    }

    #[test]
    fn default_bin_matches_backend() {
        assert_eq!(
            default_bin_for(&crate::Backend::Openconnect),
            DEFAULT_OPENCONNECT_BIN
        );
        assert_eq!(
            default_bin_for(&crate::Backend::Gpclient),
            DEFAULT_GPCLIENT_BIN
        );
        assert_ne!(DEFAULT_GPCLIENT_BIN, DEFAULT_OPENCONNECT_BIN);
    }

    #[test]
    fn gpclient_argv_is_a_connect_invocation() {
        let p = portal(crate::Backend::Gpclient, crate::AuthMode::Password);
        let cmd = build_command(
            &p,
            &PathBuf::from("/bin/gpclient"),
            &crate::Settings::default(),
        )
        .unwrap();
        assert_eq!(
            args_of(&cmd),
            ["connect", "vpn.etsp.ru", "--os=Windows", "--user", "alice",]
        );
    }

    #[test]
    fn gpclient_tls_and_hip_follow_settings() {
        let p = portal(crate::Backend::Gpclient, crate::AuthMode::Password);
        let settings = crate::Settings {
            gpclient_ignore_tls_errors: true,
            gpclient_hip: true,
            ..crate::Settings::default()
        };
        let args = args_of(&build_command(&p, &PathBuf::from("/bin/gpclient"), &settings).unwrap());
        assert_eq!(args[0], "--ignore-tls-errors");
        assert!(args.contains(&"--hip".to_string()));
    }

    #[test]
    fn per_portal_hip_report_overrides_gpclient_global_toggle() {
        let settings = crate::Settings {
            gpclient_hip: true,
            ..crate::Settings::default()
        };
        let mut p = portal(crate::Backend::Gpclient, crate::AuthMode::Password);
        let bin = PathBuf::from("/bin/gpclient");

        // Portal-level Off wins over the global toggle.
        p.hip_report = crate::HipReport::Off;
        let args = args_of(&build_command(&p, &bin, &settings).unwrap());
        assert!(!args.contains(&"--hip".to_string()));

        // BuiltIn submits the report even with the global toggle off.
        p.hip_report = crate::HipReport::BuiltIn;
        let args = args_of(&build_command(&p, &bin, &crate::Settings::default()).unwrap());
        assert!(args.contains(&"--hip".to_string()));
    }

    #[test]
    fn openconnect_hip_modes_map_to_csd_wrapper() {
        let bin = PathBuf::from("/nonexistent/openconnect");
        let settings = crate::Settings::default();
        let mut p = portal(crate::Backend::Openconnect, crate::AuthMode::Password);

        p.hip_report = crate::HipReport::Off;
        let args = args_of(&build_command(&p, &bin, &settings).unwrap());
        assert!(!args.iter().any(|a| a.starts_with("--csd-wrapper")));

        p.hip_report = crate::HipReport::CustomScript(PathBuf::from("/opt/hip.sh"));
        let args = args_of(&build_command(&p, &bin, &settings).unwrap());
        assert!(args.contains(&"--csd-wrapper=/opt/hip.sh".to_string()));
    }

    #[test]
    fn direct_gateway_replaces_portal_target() {
        let bin = PathBuf::from("/bin/gpclient");
        let settings = crate::Settings::default();
        let mut p = portal(crate::Backend::Gpclient, crate::AuthMode::Password);
        p.gateway = Some("gw.corp.example".into());
        let args = args_of(&build_command(&p, &bin, &settings).unwrap());
        assert!(args.contains(&"--as-gateway".to_string()));
        // The connect target is the gateway, not the portal host.
        assert!(args.contains(&"gw.corp.example".to_string()));
        assert!(!args.contains(&"vpn.etsp.ru".to_string()));

        // openconnect has no --as-gateway flag: the gateway host is simply
        // the positional argument.
        let mut p = portal(crate::Backend::Openconnect, crate::AuthMode::Password);
        p.gateway = Some("gw.corp.example".into());
        let args = args_of(&build_command(&p, &bin, &settings).unwrap());
        assert!(!args.contains(&"--as-gateway".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("gw.corp.example"));

        // Empty gateway string means the normal portal flow.
        let mut p = portal(crate::Backend::Gpclient, crate::AuthMode::Password);
        p.gateway = Some("  ".into());
        let args = args_of(&build_command(&p, &bin, &settings).unwrap());
        assert!(!args.contains(&"--as-gateway".to_string()));
        assert!(args.contains(&"vpn.etsp.ru".to_string()));
    }

    #[test]
    fn each_backend_uses_its_own_os_value() {
        // openconnect takes the short name (`win`); gpclient validates against
        // Linux|Windows|Mac and rejects `win` with a clap error.
        let oc = args_of(
            &build_command(
                &portal(crate::Backend::Openconnect, crate::AuthMode::Password),
                &PathBuf::from("/bin/openconnect"),
                &crate::Settings::default(),
            )
            .unwrap(),
        );
        assert!(oc.contains(&"--os=win".to_string()));
        assert!(!oc.contains(&"--os=Windows".to_string()));

        let gp = args_of(
            &build_command(
                &portal(crate::Backend::Gpclient, crate::AuthMode::Password),
                &PathBuf::from("/bin/gpclient"),
                &crate::Settings::default(),
            )
            .unwrap(),
        );
        assert!(gp.contains(&"--os=Windows".to_string()));
        assert!(!gp.contains(&"--os=win".to_string()));
    }

    #[test]
    fn gpclient_never_receives_the_password_on_argv() {
        // The password travels over the PTY; a secret in argv is readable by
        // any local user via ps or /proc/<pid>/cmdline.
        let p = portal(crate::Backend::Gpclient, crate::AuthMode::Password);
        let args = args_of(
            &build_command(
                &p,
                &PathBuf::from("/bin/gpclient"),
                &crate::Settings::default(),
            )
            .unwrap(),
        );
        for forbidden in ["--passwd-on-stdin", "--password", "-p"] {
            assert!(
                !args.iter().any(|a| a == forbidden),
                "{forbidden} must not be passed"
            );
        }
    }

    #[test]
    fn already_running_is_not_an_error() {
        let line =
            "[2026-11-04T20:58:17Z ERROR] Error: Another instance of the client is already running";
        assert!(is_already_running(line));
        assert!(!is_already_running("Connected to VPN, pipe_fd: 14"));
    }

    #[cfg(windows)]
    #[test]
    fn parse_tunnel_ip_finds_vpn_adapter_address() {
        let ipconfig = r#"
Ethernet adapter Ethernet0:

   Connection-specific DNS Suffix  . : home
   IPv4 Address. . . . . . . . . . . : 192.168.1.10

PPP adapter GP Connect Tunnel:

   IPv4 Address. . . . . . . . . . . : 10.50.11.7
   Subnet Mask . . . . . . . . . . . : 255.255.255.255
"#;
        assert_eq!(parse_tunnel_ip(ipconfig).as_deref(), Some("10.50.11.7"));
        // Russian Windows header wording.
        let ru = "Адаптер PPP PPP-адаптер:\n\n   IPv4-адрес. . . . . . . . . . : 10.0.0.2\n";
        assert_eq!(parse_tunnel_ip(ru).as_deref(), Some("10.0.0.2"));
        // No VPN adapter -> None (the stale-session fast path).
        let plain = "Ethernet adapter Ethernet0:\n\n   IPv4 Address. . . : 192.168.1.10\n";
        assert_eq!(parse_tunnel_ip(plain), None);
    }

    #[cfg(windows)]
    #[test]
    fn tasklist_matching_ignores_other_images() {
        let out = "openconnect.exe              1234 Console                    1     12,345 K\nnotopenconnect.exe         55 Console                    1      1,000 K\n";
        assert!(tasklist_has(out, "openconnect.exe"));
        assert!(!tasklist_has(out, "gpclient.exe"));
        assert!(tasklist_has(
            "gpclient.exe   42 Console  1  5,000 K",
            "gpclient.exe"
        ));
    }

    #[test]
    fn connected_detection_covers_both_backends() {
        // openconnect wording, address present.
        assert_eq!(
            connected_ip("Configured as 10.1.2.3, with SSL connected and ESP in progress"),
            Some("10.1.2.3".into())
        );
        assert_eq!(
            connected_ip("Connected as 10.1.2.3, using SSL"),
            Some("10.1.2.3".to_string())
        );
        // gpclient wording: success arrives without an address.
        assert_eq!(
            connected_ip(
                "[2026-11-04T19:02:40Z INFO  openconnect::vpn] Connected to VPN, pipe_fd: 14"
            ),
            Some(String::new())
        );
        assert_eq!(
            connected_ip("ESP tunnel connected; exiting HTTPS mainloop."),
            None
        );
        assert_eq!(connected_ip("POST https://x/getconfig.esp"), None);
    }

    #[test]
    fn login_prompt_detection() {
        assert!(is_login_prompt("Enter login credentials"));
        assert!(is_login_prompt(
            "Enter login credentials (Portal: vpn.etsp.ru)"
        ));
        assert!(is_login_prompt("Enter your username:"));
        // The gateway form of gpclient is a different protocol path; answering
        // it with a Linux password would be wrong.
        assert!(!is_login_prompt("? Password: "));
        assert!(!is_login_prompt("Challenge: "));
        assert!(!is_login_prompt("Connected as 10.0.0.1"));
    }

    #[test]
    fn gpclient_gets_no_openconnect_only_flags() {
        // The HIP/CSD wrapper and the external-browser hook are openconnect
        // features; gpclient handles both itself and would reject the flags.
        let p = portal(crate::Backend::Gpclient, crate::AuthMode::Saml);
        let args = args_of(
            &build_command(
                &p,
                &PathBuf::from("/bin/gpclient"),
                &crate::Settings::default(),
            )
            .unwrap(),
        );
        assert!(!args.iter().any(|a| a.starts_with("--csd-wrapper")));
        assert!(!args.iter().any(|a| a.starts_with("--external-browser")));
        assert!(!args.iter().any(|a| a == "--protocol=gp"));
    }

    #[test]
    fn gpclient_saml_uses_external_browser() {
        // The embedded webview cannot be driven from a spawned child, so SAML
        // must be delegated to the desktop browser.
        let p = portal(crate::Backend::Gpclient, crate::AuthMode::Saml);
        let args = args_of(
            &build_command(
                &p,
                &PathBuf::from("/bin/gpclient"),
                &crate::Settings::default(),
            )
            .unwrap(),
        );
        assert!(args.contains(&"--browser".to_string()));

        // Password auth must not carry it.
        let p = portal(crate::Backend::Gpclient, crate::AuthMode::Password);
        let args = args_of(
            &build_command(
                &p,
                &PathBuf::from("/bin/gpclient"),
                &crate::Settings::default(),
            )
            .unwrap(),
        );
        assert!(!args.contains(&"--browser".to_string()));
    }

    #[test]
    fn openconnect_argv_keeps_gp_flags_and_portal_last() {
        let p = portal(crate::Backend::Openconnect, crate::AuthMode::Saml);
        let args = args_of(
            &build_command(
                &p,
                &PathBuf::from("/bin/openconnect"),
                &crate::Settings::default(),
            )
            .unwrap(),
        );
        assert_eq!(args[0], "--protocol=gp");
        assert!(args.contains(&"--os=win".to_string()));
        assert!(args.iter().any(|a| a.starts_with("--external-browser")));
        assert_eq!(args.last().map(String::as_str), Some("vpn.etsp.ru"));
    }

    #[test]
    fn password_auth_requires_a_username() {
        let mut p = portal(crate::Backend::Gpclient, crate::AuthMode::Password);
        p.username.clear();
        assert!(build_command(
            &p,
            &PathBuf::from("/bin/gpclient"),
            &crate::Settings::default()
        )
        .is_err());
    }

    #[test]
    fn session_drop_does_not_deadlock() {
        // Dropping a Session closes the command channel and joins the worker;
        // it must terminate promptly. A regression here hangs this test.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
            drop(Session::spawn(event_tx).unwrap());
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("Session::drop deadlocked");
    }

    #[test]
    fn details_from_openconnect_lines() {
        let mut info = TunnelInfo::default();
        assert!(update_details("Connected to 31.13.33.196:443", &mut info));
        assert!(update_details(
            "Connected as 172.16.24.203, using SSL, with ESP in progress",
            &mut info
        ));
        assert_eq!(info.transport, "SSL (HTTPS)");
        let mut v9 = TunnelInfo::default();
        assert!(update_details(
            "Configured as 172.16.24.203, with SSL connected and ESP in progress",
            &mut v9
        ));
        assert_eq!(v9.transport, "SSL (HTTPS)");
        assert!(update_details(
            "ESP session established with server",
            &mut info
        ));
        assert!(update_details(
            "HIP report submitted successfully.",
            &mut info
        ));
        assert!(!update_details("Connected to VPN, pipe_fd: 14", &mut info));
        assert_eq!(info.gateway_ip, "31.13.33.196");
        assert_eq!(info.transport, "IPsec (ESP)");
        assert_eq!(info.hip, Some(true));
    }

    #[test]
    fn connect_line_updates_shared_state() {
        let (events, mut rx) = mpsc::unbounded_channel();
        let report = Reporter {
            state: Arc::new(Mutex::new(ConnState::Connecting)),
            events,
        };
        let progress = Arc::new(Mutex::new(Progress::default()));
        process_line(
            "Connected as 10.0.0.1, using SSL",
            &report,
            &progress,
            "vpn",
        );
        assert!(
            matches!(&*report.state.lock().unwrap(), ConnState::Connected(i) if i.ip == "10.0.0.1")
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(ConnEvent::State(ConnState::Connected(_)))
        ));
    }
}
