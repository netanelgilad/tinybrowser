use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, BufRead as _, Read as _, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use browser::{
    AgentOptions, Browser, BrowserError, BrowserHandle, BrowserOpenError, BrowserOptions,
    ProcessCarrier, Profile, ProfileName, ProfilePersistence, RendererSandbox, RendererState,
    TabError, private_fs,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use server::{Method, Request, Response, Shutdown, StatusCode};

const START_TIMEOUT: Duration = Duration::from_secs(15);
const START_LOCK_TIMEOUT: Duration = Duration::from_secs(16);
const STOP_GRACE: Duration = Duration::from_secs(2);
const STOP_KILL_TIMEOUT: Duration = Duration::from_secs(2);
const ENDPOINT_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const HANDSHAKE_ENV: &str = "TINYBROWSER_START_HANDSHAKE";
const CONTROL_STATUS_PATH: &str = "/_tinybrowser/status";
const CONTROL_STOP_PATH: &str = "/_tinybrowser/stop";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "DaemonEndpointWire", into = "DaemonEndpointWire")]
pub(crate) struct DaemonEndpoint {
    pid: u32,
    addr: SocketAddr,
}

#[derive(Serialize, Deserialize)]
struct DaemonEndpointWire {
    pid: u32,
    host: String,
    port: u16,
}

impl TryFrom<DaemonEndpointWire> for DaemonEndpoint {
    type Error = io::Error;

    fn try_from(wire: DaemonEndpointWire) -> io::Result<Self> {
        let ip: IpAddr = wire.host.parse().map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid daemon host {}: {error}", wire.host),
            )
        })?;
        Ok(Self {
            pid: wire.pid,
            addr: SocketAddr::new(ip, wire.port),
        })
    }
}

impl From<DaemonEndpoint> for DaemonEndpointWire {
    fn from(endpoint: DaemonEndpoint) -> Self {
        Self {
            pid: endpoint.pid,
            host: endpoint.addr.ip().to_string(),
            port: endpoint.addr.port(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DaemonReady {
    profile: String,
    pid: u32,
    host: String,
    port: u16,
    url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "ReadinessWire", into = "ReadinessWire")]
pub(crate) enum Readiness {
    Ready,
    Unavailable(String),
}

#[derive(Serialize, Deserialize)]
struct ReadinessWire {
    ready: bool,
    message: String,
}

impl From<ReadinessWire> for Readiness {
    fn from(wire: ReadinessWire) -> Self {
        if wire.ready {
            Self::Ready
        } else {
            Self::Unavailable(wire.message)
        }
    }
}

impl From<Readiness> for ReadinessWire {
    fn from(readiness: Readiness) -> Self {
        match readiness {
            Readiness::Ready => Self {
                ready: true,
                message: "ready".to_owned(),
            },
            Readiness::Unavailable(message) => Self {
                ready: false,
                message,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DaemonStatusState {
    Stopped,
    Starting,
    Running,
    Crashed,
}

pub(crate) enum DaemonStatus {
    Stopped,
    Starting,
    Running {
        endpoint: DaemonEndpoint,
        readiness: Readiness,
    },
    Crashed {
        endpoint: DaemonEndpoint,
        crash_log: Option<PathBuf>,
    },
}

#[derive(Serialize)]
struct DaemonStatusOutput {
    running: bool,
    state: DaemonStatusState,
    #[serde(flatten)]
    readiness: Option<Readiness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    crash_log: Option<PathBuf>,
    profile: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

impl DaemonStatus {
    fn output(&self, profile: &ProfileName) -> DaemonStatusOutput {
        let mut output = DaemonStatusOutput {
            running: false,
            state: DaemonStatusState::Stopped,
            readiness: None,
            crash_log: None,
            profile: profile.as_str().to_owned(),
            pid: None,
            host: None,
            port: None,
            url: None,
        };
        match self {
            Self::Stopped => {}
            Self::Starting => {
                output.running = true;
                output.state = DaemonStatusState::Starting;
                output.readiness = Some(Readiness::Unavailable("daemon is starting".to_owned()));
            }
            Self::Crashed {
                endpoint,
                crash_log,
            } => {
                output.state = DaemonStatusState::Crashed;
                output.readiness =
                    Some(Readiness::Unavailable(crash_message(crash_log.as_deref())));
                output.crash_log.clone_from(crash_log);
                output.pid = Some(endpoint.pid);
                output.host = Some(endpoint.addr.ip().to_string());
                output.port = Some(endpoint.addr.port());
                output.url = Some(endpoint.url());
            }
            Self::Running {
                endpoint,
                readiness,
            } => {
                output.running = true;
                output.state = DaemonStatusState::Running;
                output.readiness = Some(readiness.clone());
                output.pid = Some(endpoint.pid);
                output.host = Some(endpoint.addr.ip().to_string());
                output.port = Some(endpoint.addr.port());
                output.url = Some(endpoint.url());
            }
        }
        output
    }
}

fn crash_message(crash_log: Option<&Path>) -> String {
    match crash_log {
        Some(path) => format!("daemon crashed; see {}", path.display()),
        None => "daemon crashed".to_owned(),
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DaemonError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Open(#[from] BrowserOpenError),
    #[error("bind failed")]
    Bind(#[source] io::Error),
    #[error("renderer failed to start")]
    Renderer(#[source] io::Error),
    #[error("create tab failed")]
    CreateTab(#[source] BrowserError),
    #[error("load initial page failed")]
    LoadInitialPage(#[source] TabError),
    #[error("invalid daemon startup response")]
    Handshake(#[source] serde_json::Error),
    #[error("daemon exited before completing startup handshake ({0})")]
    ChildExited(ExitStatus),
    #[error("{message}")]
    Startup { message: String },
}

#[derive(Debug)]
enum DaemonState {
    Running(DaemonEndpoint),
    Starting,
    Crashed {
        endpoint: DaemonEndpoint,
        crash_log: Option<PathBuf>,
    },
    Stopped,
}

#[derive(Clone, Copy)]
enum TerminateSignal {
    Graceful,
    Force,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StartHandshake {
    Ready(DaemonReady),
    Failed { message: String },
}

pub struct HandshakeChannel {
    writer: Box<dyn Write + Send>,
}

impl HandshakeChannel {
    pub fn from_env() -> Option<Self> {
        std::env::var_os(HANDSHAKE_ENV)?;
        #[cfg(unix)]
        {
            use std::os::fd::AsFd as _;
            use std::os::unix::net::UnixStream;

            let fd = io::stdin().as_fd().try_clone_to_owned().ok()?;
            let stream = UnixStream::from(fd);
            Some(Self {
                writer: Box::new(stream),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                writer: Box::new(io::stdout()),
            })
        }
    }

    fn send_ready(mut self, ready: &DaemonReady) {
        if let Ok(line) = serde_json::to_string(&StartHandshake::Ready(ready.clone())) {
            let _ = writeln!(self.writer, "{line}");
            let _ = self.writer.flush();
        }
    }

    pub fn send_failed(mut self, message: &str) {
        let payload = StartHandshake::Failed {
            message: message.to_owned(),
        };
        if let Ok(line) = serde_json::to_string(&payload) {
            let _ = writeln!(self.writer, "{line}");
            let _ = self.writer.flush();
        }
    }
}

impl DaemonEndpoint {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn to_ready(&self, profile: &ProfileName) -> DaemonReady {
        DaemonReady {
            profile: profile.as_str().to_owned(),
            pid: self.pid,
            host: self.addr.ip().to_string(),
            port: self.addr.port(),
            url: self.url(),
        }
    }
}

pub(crate) async fn serve(
    profile: &Profile,
    data_home: &Path,
    port: Option<u16>,
    network: AgentOptions,
    sandbox: RendererSandbox,
    mut handshake: Option<HandshakeChannel>,
) -> Result<(), DaemonError> {
    let result = serve_inner(profile, data_home, port, network, sandbox, &mut handshake).await;
    if let Err(ref error) = result
        && let Some(channel) = handshake.take()
    {
        channel.send_failed(&crate::error_chain(error));
    }
    result
}

async fn serve_inner(
    profile: &Profile,
    data_home: &Path,
    port: Option<u16>,
    network: AgentOptions,
    sandbox: RendererSandbox,
    handshake: &mut Option<HandshakeChannel>,
) -> Result<(), DaemonError> {
    let runtime = profile_runtime_dir(profile.name(), data_home);
    private_fs::create_dir(&runtime)?;
    let Some(_lock) = acquire_lock(&runtime)? else {
        let existing = wait_for_endpoint(&runtime, ENDPOINT_WAIT_TIMEOUT)?;
        check_port_conflict(profile.name(), port, &existing)?;
        logging::info!(
            target: "daemon",
            "profile {} already has a running daemon on {}",
            profile.name().as_str(),
            existing.addr
        );
        announce_ready(handshake, &existing.to_ready(profile.name()));
        return Ok(());
    };
    remove_endpoint(&runtime);
    logging::debug!(target: "daemon", "runtime dir {}", runtime.display());
    let listener =
        TcpListener::bind(("127.0.0.1", port.unwrap_or(0))).map_err(DaemonError::Bind)?;
    let addr = listener.local_addr()?;
    logging::info!(
        target: "daemon",
        "serving profile {} on 127.0.0.1:{}",
        profile.name().as_str(),
        addr.port()
    );
    let signals = ShutdownSignals::register()?;
    let browser = Browser::new(BrowserOptions {
        persistence: ProfilePersistence::File {
            data_home: Some(data_home.to_path_buf()),
        },
        profile: profile.clone(),
        network,
        carrier: Arc::new(ProcessCarrier::new(sandbox)),
        ..BrowserOptions::default()
    })?;
    let result = start_serving(&browser, &runtime, &listener, profile, handshake, signals).await;
    remove_endpoint(&runtime);
    let close = browser.close().await.map_err(DaemonError::from);
    result.and(close)
}

async fn start_serving(
    browser: &Browser,
    runtime: &Path,
    listener: &TcpListener,
    profile: &Profile,
    handshake: &mut Option<HandshakeChannel>,
    signals: ShutdownSignals,
) -> Result<(), DaemonError> {
    browser
        .handle()
        .ensure_renderer_ready()
        .await
        .map_err(DaemonError::Renderer)?;
    let initial = browser
        .handle()
        .create_tab()
        .await
        .map_err(DaemonError::CreateTab)?;
    initial
        .load_html("<!doctype html><title></title>")
        .await
        .map_err(DaemonError::LoadInitialPage)?;
    let endpoint = DaemonEndpoint {
        pid: std::process::id(),
        addr: listener.local_addr()?,
    };
    write_endpoint(runtime, &endpoint)?;
    announce_ready(handshake, &endpoint.to_ready(profile.name()));
    serve_http(listener, browser.handle(), signals).await?;
    Ok(())
}

fn announce_ready(handshake: &mut Option<HandshakeChannel>, ready: &DaemonReady) {
    if let Some(channel) = handshake.take() {
        channel.send_ready(ready);
    } else {
        emit_serialized(ready);
    }
}

pub(crate) fn start(
    profile: &Profile,
    data_home: &Path,
    port: Option<u16>,
    serve_args: &[OsString],
) -> Result<(), DaemonError> {
    let runtime = profile_runtime_dir(profile.name(), data_home);
    private_fs::create_dir(&runtime)?;
    let _start = acquire_start_lock(&runtime)?;
    match daemon_state(&runtime, data_home, profile.name())? {
        DaemonState::Running(existing) => {
            check_port_conflict(profile.name(), port, &existing)?;
            probe_control_status(&existing)?;
            emit_serialized(&existing.to_ready(profile.name()));
            return Ok(());
        }
        DaemonState::Starting => {
            let existing = wait_for_endpoint(&runtime, START_TIMEOUT)?;
            check_port_conflict(profile.name(), port, &existing)?;
            probe_control_status(&existing)?;
            emit_serialized(&existing.to_ready(profile.name()));
            return Ok(());
        }
        DaemonState::Crashed {
            endpoint,
            crash_log,
        } => {
            remove_endpoint(&runtime);
            match crash_log {
                Some(path) => eprintln!(
                    "warning: daemon for profile '{}' (pid {}) crashed; crash log: {}",
                    profile.name().as_str(),
                    endpoint.pid,
                    path.display()
                ),
                None => eprintln!(
                    "warning: daemon for profile '{}' (pid {}) crashed",
                    profile.name().as_str(),
                    endpoint.pid
                ),
            }
        }
        DaemonState::Stopped => {}
    }
    let mut command = Command::new(std::env::current_exe()?);
    command.args(serve_args).env(HANDSHAKE_ENV, "1");
    detach_command(&mut command);
    spawn_and_await_handshake(command)
}

struct ChildGuard {
    child: std::process::Child,
    armed: bool,
}

impl ChildGuard {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        Ok(Self {
            child: command.spawn()?,
            armed: true,
        })
    }

    #[cfg(not(unix))]
    fn child(&mut self) -> &mut std::process::Child {
        &mut self.child
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(unix)]
fn spawn_and_await_handshake(mut command: Command) -> Result<(), DaemonError> {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let (parent_end, child_end) = UnixStream::pair()?;
    command
        .stdin(Stdio::from(OwnedFd::from(child_end)))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = ChildGuard::spawn(&mut command)?;
    parent_end.set_read_timeout(Some(START_TIMEOUT))?;
    let mut reader = io::BufReader::new(parent_end);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => {
            let status = child.wait()?;
            Err(DaemonError::ChildExited(status))
        }
        Ok(_) => decode_handshake_line(line.trim(), &mut child),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for daemon to start",
            )
            .into())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(unix))]
fn spawn_and_await_handshake(mut command: Command) -> Result<(), DaemonError> {
    use std::sync::mpsc;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard::spawn(&mut command)?;
    let stdout = child
        .child()
        .stdout
        .take()
        .expect("stdout is piped after a successful spawn");
    let (ready_tx, ready_rx) = mpsc::channel();
    let _reader = thread::spawn(move || {
        let mut reader = io::BufReader::new(stdout);
        let mut line = String::new();
        let result = reader.read_line(&mut line).map(|_| line);
        let _ = ready_tx.send(result);
    });
    match ready_rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(line)) if !line.trim().is_empty() => decode_handshake_line(line.trim(), &mut child),
        Ok(Ok(_) | Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            let status = child.wait()?;
            Err(DaemonError::ChildExited(status))
        }
        Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for daemon to start",
        )
        .into()),
    }
}

fn decode_handshake_line(trimmed: &str, child: &mut ChildGuard) -> Result<(), DaemonError> {
    let parsed: StartHandshake = serde_json::from_str(trimmed).map_err(DaemonError::Handshake)?;
    match parsed {
        StartHandshake::Ready(ready) => {
            emit_serialized(&ready);
            child.disarm();
            Ok(())
        }
        StartHandshake::Failed { message } => {
            let _status = child.wait()?;
            Err(DaemonError::Startup { message })
        }
    }
}

pub(crate) fn status(profile: &Profile, data_home: &Path) -> Result<DaemonStatus, DaemonError> {
    let runtime = profile_runtime_dir(profile.name(), data_home);
    Ok(match daemon_state(&runtime, data_home, profile.name())? {
        DaemonState::Stopped => DaemonStatus::Stopped,
        DaemonState::Crashed {
            endpoint,
            crash_log,
        } => DaemonStatus::Crashed {
            endpoint,
            crash_log,
        },
        DaemonState::Starting => DaemonStatus::Starting,
        DaemonState::Running(endpoint) => {
            let readiness = probe_control_status(&endpoint)
                .unwrap_or_else(|error| Readiness::Unavailable(crate::error_chain(&error)));
            DaemonStatus::Running {
                endpoint,
                readiness,
            }
        }
    })
}

pub(crate) fn publish_status(status: &DaemonStatus, profile: &Profile) {
    emit_serialized(&status.output(profile.name()));
}

pub(crate) fn stop(profile: &Profile, data_home: &Path) -> Result<(), DaemonError> {
    let runtime = profile_runtime_dir(profile.name(), data_home);
    if !runtime.exists() {
        emit_json(&json!({
            "stopped": false,
            "state": "stopped",
            "profile": profile.name().as_str(),
        }));
        return Ok(());
    }
    match daemon_state(&runtime, data_home, profile.name())? {
        DaemonState::Stopped => {
            emit_json(&json!({
                "stopped": false,
                "state": "stopped",
                "profile": profile.name().as_str(),
            }));
            Ok(())
        }
        DaemonState::Crashed {
            endpoint,
            crash_log,
        } => {
            remove_endpoint(&runtime);
            emit_json(&json!({
                "stopped": false,
                "state": "crashed",
                "profile": profile.name().as_str(),
                "pid": endpoint.pid,
                "crash_log": crash_log.as_ref().map(|path| path.display().to_string()),
            }));
            Ok(())
        }
        DaemonState::Starting => {
            if let Some(endpoint) = wait_for_endpoint_while_locked(&runtime, START_TIMEOUT)? {
                Ok(stop_live(&runtime, profile.name(), &endpoint)?)
            } else {
                remove_endpoint(&runtime);
                emit_json(&json!({
                    "stopped": false,
                    "state": "stopped",
                    "profile": profile.name().as_str(),
                }));
                Ok(())
            }
        }
        DaemonState::Running(endpoint) => Ok(stop_live(&runtime, profile.name(), &endpoint)?),
    }
}

fn stop_live(runtime: &Path, profile: &ProfileName, endpoint: &DaemonEndpoint) -> io::Result<()> {
    let _ = request_control_stop(endpoint);
    if wait_for_lock_release(runtime, STOP_GRACE)? {
        finish_stop(runtime, profile, endpoint);
        return Ok(());
    }
    terminate_process(endpoint.pid, TerminateSignal::Graceful)?;
    if wait_for_lock_release(runtime, STOP_KILL_TIMEOUT)? {
        finish_stop(runtime, profile, endpoint);
        return Ok(());
    }
    terminate_process(endpoint.pid, TerminateSignal::Force)?;
    if wait_for_lock_release(runtime, STOP_KILL_TIMEOUT)? {
        finish_stop(runtime, profile, endpoint);
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "daemon for profile '{}' (pid {}) survived SIGTERM and SIGKILL",
            profile.as_str(),
            endpoint.pid
        ),
    ))
}

fn finish_stop(runtime: &Path, profile: &ProfileName, endpoint: &DaemonEndpoint) {
    remove_endpoint(runtime);
    emit_json(&json!({
        "stopped": true,
        "state": "stopped",
        "profile": profile.as_str(),
        "pid": endpoint.pid,
    }));
}

fn wait_for_lock_release(runtime: &Path, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(lock) = acquire_lock(runtime)? {
            drop(lock);
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_endpoint_while_locked(
    runtime: &Path,
    timeout: Duration,
) -> io::Result<Option<DaemonEndpoint>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(lock) = acquire_lock(runtime)? {
            drop(lock);
            return Ok(None);
        }
        match read_endpoint(runtime) {
            Ok(endpoint) => return Ok(Some(endpoint)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "daemon is starting but published no endpoint within {}s",
                    timeout.as_secs()
                ),
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn terminate_process(pid: u32, signal: TerminateSignal) -> io::Result<()> {
    let pid = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    let signal = match signal {
        TerminateSignal::Graceful => rustix::process::Signal::TERM,
        TerminateSignal::Force => rustix::process::Signal::KILL,
    };
    match rustix::process::kill_process(pid, signal) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn terminate_process(pid: u32, _signal: TerminateSignal) -> io::Result<()> {
    const PROCESS_NOT_FOUND: i32 = 128;
    let status = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .status()?;
    if status.success() || status.code() == Some(PROCESS_NOT_FOUND) {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "taskkill failed for pid {pid}: {status}"
    )))
}

#[cfg(unix)]
fn detach_command(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    command.process_group(0);
}

#[cfg(windows)]
fn detach_command(command: &mut Command) {
    use std::os::windows::process::CommandExt as _;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(any(unix, windows)))]
fn detach_command(_command: &mut Command) {}

fn emit_serialized<T: Serialize>(value: &T) {
    if let Ok(line) = serde_json::to_string(value) {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn emit_json(value: &Value) {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn check_port_conflict(
    profile: &ProfileName,
    requested: Option<u16>,
    existing: &DaemonEndpoint,
) -> io::Result<()> {
    if let Some(port) = requested
        && port != 0
        && port != existing.addr.port()
    {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "profile '{}' is already running on {} (stop it first or use --profile <NAME>)",
                profile.as_str(),
                existing.addr
            ),
        ));
    }
    Ok(())
}

fn control_http_request(
    endpoint: &DaemonEndpoint,
    method: &str,
    path: &str,
) -> io::Result<Vec<u8>> {
    let mut stream = TcpStream::connect_timeout(&endpoint.addr, PROBE_TIMEOUT)?;
    stream.set_read_timeout(Some(PROBE_TIMEOUT))?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT))?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid control response"))?;
    Ok(response[split + 4..].to_vec())
}

fn probe_control_status(endpoint: &DaemonEndpoint) -> io::Result<Readiness> {
    let body = control_http_request(endpoint, "GET", CONTROL_STATUS_PATH)?;
    serde_json::from_slice(&body).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn request_control_stop(endpoint: &DaemonEndpoint) -> io::Result<()> {
    let _ = control_http_request(endpoint, "POST", CONTROL_STOP_PATH)?;
    Ok(())
}

#[derive(Clone)]
struct CombinedRouter {
    browser: BrowserHandle,
    shutdown: Shutdown,
    cdp: cdp::Router,
    webdriver: webdriver::Router,
}

async fn serve_http(
    listener: &TcpListener,
    browser: &BrowserHandle,
    signals: ShutdownSignals,
) -> io::Result<()> {
    let bound = listener.local_addr()?;
    let shutdown = Shutdown::new();
    spawn_signal_watcher(shutdown.clone(), signals);
    let router = CombinedRouter {
        browser: browser.clone(),
        shutdown: shutdown.clone(),
        cdp: cdp::Router::new(browser.clone(), bound, shutdown.clone()),
        webdriver: webdriver::Router::with_endpoint(browser.clone(), bound, shutdown.clone()),
    };
    server::serve(listener, shutdown, router, serve_request).await
}

#[cfg(unix)]
struct ShutdownSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl ShutdownSignals {
    fn register() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

#[cfg(windows)]
struct ShutdownSignals {
    ctrl_c: tokio::signal::windows::CtrlC,
}

#[cfg(windows)]
impl ShutdownSignals {
    fn register() -> io::Result<Self> {
        Ok(Self {
            ctrl_c: tokio::signal::windows::ctrl_c()?,
        })
    }

    async fn recv(&mut self) {
        let _ = self.ctrl_c.recv().await;
    }
}

fn spawn_signal_watcher(shutdown: Shutdown, mut signals: ShutdownSignals) {
    tokio::spawn(async move {
        tokio::select! {
            () = signals.recv() => shutdown.request(),
            () = shutdown.wait() => {}
        }
    });
}

async fn serve_request(request: Request, router: CombinedRouter) -> Response {
    match request.uri().path() {
        CONTROL_STATUS_PATH => serve_control_status(&request, &router.browser).await,
        CONTROL_STOP_PATH => serve_control_stop(&request, &router.shutdown),
        path if is_webdriver_path(path) => router.webdriver.handle(request).await,
        _ => router.cdp.handle(request).await,
    }
}

fn check_control_guards(request: &Request) -> Option<Response> {
    if !server::is_loopback_host(request) {
        return Some(server::text(
            StatusCode::FORBIDDEN,
            "non-loopback Host header rejected",
        ));
    }
    if server::has_origin(request) {
        return Some(server::text(
            StatusCode::FORBIDDEN,
            "Origin header rejected",
        ));
    }
    if server::has_browser_fetch_metadata(request) {
        return Some(server::text(
            StatusCode::FORBIDDEN,
            "Sec-Fetch-* header rejected",
        ));
    }
    None
}

async fn serve_control_status(request: &Request, browser: &BrowserHandle) -> Response {
    if let Some(rejected) = check_control_guards(request) {
        return rejected;
    }
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return server::method_not_allowed("GET,HEAD");
    }
    let status = control_status(browser.renderer_health().await);
    match serde_json::to_value(&status) {
        Ok(value) => server::json(StatusCode::OK, &value),
        Err(_) => server::text(StatusCode::INTERNAL_SERVER_ERROR, "status encode failed"),
    }
}

fn control_status(state: RendererState) -> Readiness {
    match state {
        RendererState::Live | RendererState::Starting => Readiness::Ready,
        RendererState::NoneLive => Readiness::Unavailable("no live renderer".to_owned()),
        RendererState::Failed(error) => Readiness::Unavailable(error.to_string()),
    }
}

fn serve_control_stop(request: &Request, shutdown: &Shutdown) -> Response {
    if let Some(rejected) = check_control_guards(request) {
        return rejected;
    }
    if request.method() != Method::POST {
        return server::method_not_allowed("POST");
    }
    shutdown.request();
    server::json(StatusCode::OK, &json!({ "stopping": true }))
}

fn is_webdriver_path(path: &str) -> bool {
    matches!(
        path.split('/').find(|segment| !segment.is_empty()),
        Some("status" | "session")
    )
}

fn profile_runtime_dir(name: &ProfileName, data_home: &Path) -> PathBuf {
    if let Some(dir) = env_runtime_dir() {
        return dir.join("tinybrowser").join(name.as_str());
    }
    data_home
        .join("tinybrowser")
        .join("run")
        .join(name.as_str())
}

pub(crate) fn profile_log_file(name: &ProfileName, data_home: &Path) -> PathBuf {
    data_home
        .join("tinybrowser")
        .join("logs")
        .join(format!("{}.log", name.as_str()))
}

fn daemon_state(
    runtime: &Path,
    data_home: &Path,
    profile: &ProfileName,
) -> io::Result<DaemonState> {
    if !runtime.exists() {
        return Ok(DaemonState::Stopped);
    }
    match acquire_lock(runtime)? {
        Some(lock) => {
            drop(lock);
            match read_endpoint(runtime) {
                Ok(endpoint) => {
                    let log = profile_log_file(profile, data_home);
                    let crash_log = log.exists().then_some(log);
                    Ok(DaemonState::Crashed {
                        endpoint,
                        crash_log,
                    })
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(DaemonState::Stopped),
                Err(error) => Err(error),
            }
        }
        None => match read_endpoint(runtime) {
            Ok(endpoint) => Ok(DaemonState::Running(endpoint)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(DaemonState::Starting),
            Err(error) => Err(error),
        },
    }
}

fn env_runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn acquire_lock(runtime: &Path) -> io::Result<Option<File>> {
    let file = private_fs::file_options()
        .create(true)
        .open(runtime.join("lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn acquire_start_lock(runtime: &Path) -> io::Result<File> {
    let file = private_fs::file_options()
        .create(true)
        .open(runtime.join("start.lock"))?;
    let deadline = Instant::now() + START_LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "another daemon start held the profile startup lock for {}s",
                        START_LOCK_TIMEOUT.as_secs()
                    ),
                ));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

fn read_endpoint(runtime: &Path) -> io::Result<DaemonEndpoint> {
    let path = runtime.join("daemon.json");
    let text = fs::read_to_string(&path)?;
    serde_json::from_str(&text).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn wait_for_endpoint(runtime: &Path, timeout: Duration) -> io::Result<DaemonEndpoint> {
    let deadline = Instant::now() + timeout;
    loop {
        match read_endpoint(runtime) {
            Ok(endpoint) => return Ok(endpoint),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn remove_endpoint(runtime: &Path) {
    let _ = fs::remove_file(runtime.join("daemon.json"));
}

fn write_endpoint(runtime: &Path, endpoint: &DaemonEndpoint) -> io::Result<()> {
    let body = serde_json::to_string(endpoint).map_err(io::Error::other)?;
    private_fs::write_atomically(runtime, "daemon.json", 0, &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tinybrowser-{prefix}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn endpoint() -> DaemonEndpoint {
        DaemonEndpoint {
            pid: 4242,
            addr: SocketAddr::from(([127, 0, 0, 1], 4242)),
        }
    }

    #[test]
    fn profile_lock_is_exclusive() {
        let dir = TempDir::new("daemon-lock");
        let runtime = dir.path().join("run");
        private_fs::create_dir(&runtime).expect("runtime");
        let first = acquire_lock(&runtime).expect("lock").expect("first lock");
        assert!(
            acquire_lock(&runtime).expect("second lock").is_none(),
            "a second daemon must not take the held profile lock"
        );
        drop(first);
        assert!(
            acquire_lock(&runtime).expect("third lock").is_some(),
            "the profile lock must be reusable after release"
        );
    }

    #[test]
    fn endpoint_without_a_held_lock_is_a_crash() {
        let dir = TempDir::new("daemon-crashed");
        let runtime = dir.path().join("run");
        let data = dir.path().join("data");
        private_fs::create_dir(&runtime).expect("runtime");
        private_fs::create_dir(&data).expect("data");
        write_endpoint(&runtime, &endpoint()).expect("endpoint");
        let name = Profile::default_named().name().clone();
        let log = profile_log_file(&name, &data);
        private_fs::create_dir(log.parent().expect("log parent")).expect("log dir");
        std::fs::write(&log, "crash\n").expect("log");
        match daemon_state(&runtime, &data, &name).expect("state") {
            DaemonState::Crashed {
                endpoint: crashed,
                crash_log,
            } => {
                assert_eq!(crashed.pid, endpoint().pid);
                assert_eq!(crash_log.as_ref(), Some(&log));
            }
            other => panic!("expected crashed, got {other:?}"),
        }
    }

    #[test]
    fn held_lock_with_an_endpoint_is_running() {
        let dir = TempDir::new("daemon-running");
        let runtime = dir.path().join("run");
        let data = dir.path().join("data");
        private_fs::create_dir(&runtime).expect("runtime");
        private_fs::create_dir(&data).expect("data");
        let lock = acquire_lock(&runtime).expect("lock").expect("held");
        write_endpoint(&runtime, &endpoint()).expect("endpoint");
        let name = Profile::default_named().name().clone();
        match daemon_state(&runtime, &data, &name).expect("state") {
            DaemonState::Running(running) => assert_eq!(running.pid, endpoint().pid),
            other => panic!("expected running, got {other:?}"),
        }
        drop(lock);
    }

    #[test]
    fn held_lock_without_an_endpoint_is_starting() {
        let dir = TempDir::new("daemon-starting");
        let runtime = dir.path().join("run");
        let data = dir.path().join("data");
        private_fs::create_dir(&runtime).expect("runtime");
        private_fs::create_dir(&data).expect("data");
        let lock = acquire_lock(&runtime).expect("lock").expect("held");
        let name = Profile::default_named().name().clone();
        match daemon_state(&runtime, &data, &name).expect("state") {
            DaemonState::Starting => {}
            other => panic!("expected starting, got {other:?}"),
        }
        drop(lock);
    }

    #[test]
    fn no_live_renderer_is_not_ready() {
        assert_eq!(
            control_status(RendererState::NoneLive),
            Readiness::Unavailable("no live renderer".to_owned())
        );
    }

    #[cfg(unix)]
    #[test]
    fn endpoint_file_and_runtime_dir_are_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new("daemon-private");
        let runtime = dir.path().join("run");
        private_fs::create_dir(&runtime).expect("runtime");
        write_endpoint(&runtime, &endpoint()).expect("endpoint");

        let dir_mode = std::fs::metadata(&runtime)
            .expect("runtime metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "runtime dir mode");
        let file_mode = std::fs::metadata(runtime.join("daemon.json"))
            .expect("endpoint metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "daemon.json mode");
    }
}
