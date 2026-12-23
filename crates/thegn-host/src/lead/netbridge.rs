//! Host and sandbox loopback bridges for the isolated Lead.

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

const MAX_CONNECTIONS: usize = 256;
const HEADER_LIMIT: usize = 16 * 1024;
const IDLE: Duration = Duration::from_secs(60);
static SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Run the hidden bridge command. It exits with the wrapped process status.
pub(crate) fn run_from_args(args: &[String]) -> anyhow::Result<i32> {
    let rest = args
        .iter()
        .position(|arg| arg == "--")
        .ok_or_else(|| anyhow::anyhow!("__lead-netbridge needs -- before its command"))?;
    let options = &args[..rest];
    let host = options.iter().any(|arg| arg == "--host");
    let direct_proxy = options.iter().any(|arg| arg == "--direct-proxy");
    let dir = value(options, "--dir")?;
    let command = &args[rest + 1..];
    if command.is_empty() {
        anyhow::bail!("__lead-netbridge needs a command");
    }
    if host {
        if direct_proxy {
            let proxy_port = value(options, "--proxy-port")?.parse::<u16>()?;
            let unset_env = options
                .windows(2)
                .filter(|pair| pair[0] == "--unset-env")
                .map(|pair| pair[1].clone())
                .collect::<Vec<_>>();
            return run_host_direct(Path::new(&dir), proxy_port, &unset_env, command);
        }
        let target = value(options, "--control-target")?;
        run_host(Path::new(&dir), &target, command)
    } else {
        let proxy = value(options, "--proxy-port")?.parse::<u16>()?;
        let control = value(options, "--control-port")?.parse::<u16>()?;
        run_sandbox(Path::new(&dir), proxy, control, command)
    }
}

fn value(args: &[String], name: &str) -> anyhow::Result<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("__lead-netbridge missing {name}"))
}

fn run_host(dir: &Path, control_target: &str, command: &[String]) -> anyhow::Result<i32> {
    let _cleanup = RuntimeCleanup {
        dir: dir.to_path_buf(),
        remove_tmp: false,
    };
    thegn_core::fsperm::ensure_private_dir(dir)?;
    let target: SocketAddr = control_target.parse()?;
    if target.ip() != IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
        anyhow::bail!("the Lead control relay target must be 127.0.0.1");
    }
    let proxy_path = dir.join("proxy.sock");
    let control_path = dir.join("control.sock");
    remove_socket(&proxy_path)?;
    remove_socket(&control_path)?;
    let proxy = UnixListener::bind(&proxy_path)?;
    let control = match UnixListener::bind(&control_path) {
        Ok(listener) => listener,
        Err(error) => {
            return Err(error.into());
        }
    };
    let proxy_task = spawn_unix_accept(proxy, true, None);
    let control_task = spawn_unix_accept(control, false, Some(control_target.to_owned()));
    let _signals = SignalHandlers::install();
    let mut child = match Command::new(&command[0]).args(&command[1..]).spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(error.into());
        }
    };
    let status = wait_forwarding_signals(&mut child);
    drop(proxy_task);
    drop(control_task);
    let status = status?;
    Ok(status
        .code()
        .unwrap_or(128 + status_signal(status).unwrap_or(0)))
}

fn run_host_direct(
    dir: &Path,
    proxy_port: u16,
    unset_env: &[String],
    command: &[String],
) -> anyhow::Result<i32> {
    let _cleanup = RuntimeCleanup {
        dir: dir.to_path_buf(),
        remove_tmp: true,
    };
    thegn_core::fsperm::ensure_private_dir(dir)?;
    thegn_core::fsperm::ensure_private_dir(&dir.join("tmp"))?;
    let proxy = TcpListener::bind(("127.0.0.1", proxy_port))?;
    let live_port = proxy.local_addr()?.port();
    proxy.set_nonblocking(true)?;
    let (alive, task) = spawn_direct_proxy(proxy);
    let _signals = SignalHandlers::install();
    let mut child_command = Command::new(&command[0]);
    let port = live_port.to_string();
    for arg in &command[1..] {
        if arg.starts_with("(version 1)") {
            child_command.arg(arg.replace("localhost:0", &format!("localhost:{port}")));
        } else {
            child_command.arg(arg.as_str());
        }
    }
    let proxy_url = format!("http://127.0.0.1:{port}");
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        child_command.env(key, &proxy_url);
    }
    for key in unset_env {
        child_command.env_remove(key);
    }
    let mut child = match child_command.spawn() {
        Ok(child) => child,
        Err(error) => {
            alive.store(false, Ordering::Release);
            if task.join().is_err() {
                tracing::debug!("Lead direct proxy accept loop panicked during cleanup");
            }
            return Err(error.into());
        }
    };
    let status = wait_forwarding_signals(&mut child);
    alive.store(false, Ordering::Release);
    task.join()
        .map_err(|_| anyhow::anyhow!("Lead direct proxy accept loop panicked"))?;
    let status = status?;
    Ok(status
        .code()
        .unwrap_or(128 + status_signal(status).unwrap_or(0)))
}

fn spawn_direct_proxy(listener: TcpListener) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
    let alive = Arc::new(AtomicBool::new(true));
    let worker_alive = alive.clone();
    let task = thegn_core::thread_name::spawn_named("thegn-l-proxy", move || {
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let active = Arc::new(AtomicUsize::new(0));
        while worker_alive.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if let Err(error) = stream.set_nonblocking(false) {
                        tracing::debug!(%error, "could not restore blocking mode on Lead proxy client");
                        continue;
                    }
                    if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                        active.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                    let active = active.clone();
                    thegn_core::thread_name::spawn_named("thegn-l-client", move || {
                        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                        if let Err(error) =
                            serve_proxy_with(&mut stream, thegn_core::lead_net::decide)
                        {
                            tracing::debug!(%error, "Lead direct proxy connection ended with an error");
                        }
                        active.fetch_sub(1, Ordering::AcqRel);
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) if accept_error_is_transient(&error) => {
                    tracing::debug!(%error, "Lead direct proxy accept failed; retrying");
                    thread::sleep(ACCEPT_RETRY);
                }
                Err(error) => {
                    tracing::debug!(%error, "Lead direct proxy accept failed");
                    break;
                }
            }
        }
    });
    (alive, task)
}

struct RuntimeCleanup {
    dir: PathBuf,
    remove_tmp: bool,
}

impl Drop for RuntimeCleanup {
    fn drop(&mut self) {
        cleanup_path(&self.dir.join("proxy.sock"), false);
        cleanup_path(&self.dir.join("control.sock"), false);
        if self.remove_tmp
            && let Err(error) = std::fs::remove_dir_all(self.dir.join("tmp"))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(path = %self.dir.join("tmp").display(), %error, "could not clean Lead temporary directory");
        }
        if let Err(error) = std::fs::remove_dir(&self.dir)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(path = %self.dir.display(), %error, "could not clean Lead network runtime directory");
        }
    }
}

fn cleanup_path(path: &Path, directory: bool) {
    let result = if directory {
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_file(path)
    };
    if let Err(error) = result
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(path = %path.display(), %error, "could not clean Lead network runtime path");
    }
}

fn remove_socket(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// How long an accept loop backs off after a transient failure.
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

/// Whether an accept failure leaves the listener usable. Running out of file
/// descriptors or memory passes once a connection closes, and a client that
/// gave up before the accept is its own loss: ending the loop on these would
/// cut the Lead off its proxy or control relay for the rest of the tab.
fn accept_error_is_transient(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::OutOfMemory
    ) || matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM | libc::EPROTO)
    )
}

fn spawn_unix_accept(
    listener: UnixListener,
    proxy: bool,
    control_target: Option<String>,
) -> thread::JoinHandle<()> {
    thegn_core::thread_name::spawn_named("thegn-l-accept", move || {
        // QoS: background; accepts and dispatches bounded local IPC clients.
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let active = Arc::new(AtomicUsize::new(0));
        loop {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if accept_error_is_transient(&error) => {
                    tracing::debug!(%error, "Lead bridge accept failed; retrying");
                    thread::sleep(ACCEPT_RETRY);
                    continue;
                }
                Err(error) => {
                    tracing::debug!(%error, "Lead bridge accept failed");
                    break;
                }
            };
            if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                active.fetch_sub(1, Ordering::AcqRel);
                continue;
            }
            let active = active.clone();
            let target = control_target.clone();
            thegn_core::thread_name::spawn_named("thegn-l-client", move || {
                // QoS: background; each client performs blocking socket relay I/O.
                crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                if proxy {
                    if let Err(error) = serve_proxy(stream) {
                        tracing::debug!(%error, "Lead proxy connection ended with an error");
                    }
                } else if let Some(target) = target
                    && let Err(error) = relay_control(stream, &target)
                {
                    tracing::debug!(%error, "Lead control relay ended with an error");
                }
                active.fetch_sub(1, Ordering::AcqRel);
            });
        }
    })
}

fn relay_control(unix: UnixStream, target: &str) -> std::io::Result<()> {
    unix.set_read_timeout(Some(IDLE))?;
    unix.set_write_timeout(Some(IDLE))?;
    let tcp = TcpStream::connect(target)?;
    tcp.set_read_timeout(Some(IDLE))?;
    tcp.set_write_timeout(Some(IDLE))?;
    relay_bidirectional(unix, tcp)
}

fn serve_proxy(mut client: UnixStream) -> std::io::Result<()> {
    serve_proxy_with(&mut client, thegn_core::lead_net::decide)
}

fn serve_proxy_with(
    client: &mut impl ProxyStream,
    decide: impl Fn(&str, &[IpAddr], u16) -> thegn_core::lead_net::Decision,
) -> std::io::Result<()> {
    client.set_proxy_blocking()?;
    client.set_proxy_timeouts(Some(IDLE))?;
    let header = match read_header(client) {
        Ok(header) => header,
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            return response(client, "431 Request Header Fields Too Large");
        }
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            return response(client, "400 Bad Request");
        }
        Err(error) => return Err(error),
    };
    let request = match parse_request(&header) {
        Ok(request) => request,
        Err(status) => return response(client, status),
    };
    let addresses = match (request.host.as_str(), request.port).to_socket_addrs() {
        Ok(addresses) => addresses.collect::<Vec<_>>(),
        Err(error) => {
            tracing::debug!(target: "thegn::lead::net", host = %request.host, port = request.port, %error, "refused unresolved Lead proxy destination");
            return response(client, "403 Forbidden");
        }
    };
    let ips = addresses
        .iter()
        .map(SocketAddr::ip)
        .collect::<Vec<IpAddr>>();
    let decision = decide(&request.host, &ips, request.port);
    if decision != thegn_core::lead_net::Decision::Allow {
        tracing::debug!(target: "thegn::lead::net", host = %request.host, port = request.port, ?decision, "refused Lead proxy destination");
        return response(client, "403 Forbidden");
    }
    let Some(address) = addresses.first() else {
        return response(client, "403 Forbidden");
    };
    let mut upstream = match TcpStream::connect(address) {
        Ok(stream) => stream,
        Err(_) => return response(client, "502 Bad Gateway"),
    };
    upstream.set_read_timeout(Some(IDLE))?;
    upstream.set_write_timeout(Some(IDLE))?;
    if request.connect {
        client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
        return relay_bidirectional(client.try_clone_stream()?, upstream);
    }
    upstream.write_all(request.forwarded.as_bytes())?;
    upstream.write_all(&header[request.header_end..])?;
    relay_bidirectional(client.try_clone_stream()?, upstream)
}

struct Request {
    host: String,
    port: u16,
    connect: bool,
    forwarded: String,
    header_end: usize,
}

fn read_header(reader: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    while bytes.len() <= HEADER_LIMIT {
        if reader.read(&mut byte)? == 0 {
            break;
        }
        bytes.push(byte[0]);
        if bytes.len() > HEADER_LIMIT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP proxy header too large",
            ));
        }
        if bytes.ends_with(b"\r\n\r\n") {
            return Ok(bytes);
        }
    }
    // Only EOF ends the loop early: the oversized case returned above.
    Err(std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "HTTP proxy header incomplete",
    ))
}

fn parse_request(header: &[u8]) -> Result<Request, &'static str> {
    let text = std::str::from_utf8(header).map_err(|_| "400 Bad Request")?;
    let line = text
        .lines()
        .next()
        .ok_or("400 Bad Request")?
        .trim_end_matches('\r');
    let mut words = line.split_whitespace();
    let method = words.next().ok_or("400 Bad Request")?;
    let target = words.next().ok_or("400 Bad Request")?;
    let version = words.next().ok_or("400 Bad Request")?;
    if !version.starts_with("HTTP/1.") {
        return Err("400 Bad Request");
    }
    let connect = method.eq_ignore_ascii_case("CONNECT");
    let (host, port, forwarded) = if connect {
        let (host, port) = parse_authority(target, 443)?;
        (host, port, String::new())
    } else {
        let rest = target.strip_prefix("http://").ok_or("400 Bad Request")?;
        let split = rest.find(['/', '?']).unwrap_or(rest.len());
        let authority = &rest[..split];
        let tail = &rest[split..];
        let path = if tail.is_empty() {
            "/"
        } else if tail.starts_with('?') {
            return Err("400 Bad Request");
        } else {
            tail
        };
        let (host, port) = parse_authority(authority, 80)?;
        let end = text.find("\r\n").ok_or("400 Bad Request")?;
        (
            host,
            port,
            format!(
                "{method} {path} {version}\r\n{}\r\n",
                &text[end + 2..text.len() - 2]
            ),
        )
    };
    let header_end = header.len();
    Ok(Request {
        host,
        port,
        connect,
        forwarded,
        header_end,
    })
}

fn parse_authority(raw: &str, default_port: u16) -> Result<(String, u16), &'static str> {
    let (host, port) = if let Some(rest) = raw.strip_prefix('[') {
        let end = rest.find(']').ok_or("400 Bad Request")?;
        let host = &rest[..end];
        let tail = &rest[end + 1..];
        let port = tail
            .strip_prefix(':')
            .map(str::parse)
            .transpose()
            .map_err(|_| "400 Bad Request")?
            .unwrap_or(default_port);
        (host, port)
    } else if let Some((host, port)) = raw.rsplit_once(':') {
        if host.contains(':') {
            return Err("400 Bad Request");
        }
        (host, port.parse().map_err(|_| "400 Bad Request")?)
    } else {
        (raw, default_port)
    };
    if host.is_empty() {
        return Err("400 Bad Request");
    }
    Ok((host.to_owned(), port))
}

fn response(stream: &mut impl Write, status: &str) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    )
}

trait CloneStream: Read + Write + Send + 'static {
    fn try_clone_stream(&self) -> std::io::Result<Self>
    where
        Self: Sized;

    /// Half-close the write side so the peer reads EOF.
    fn shutdown_write(&self) -> std::io::Result<()>;
}

trait ProxyStream: CloneStream {
    fn set_proxy_blocking(&self) -> std::io::Result<()>;
    fn set_proxy_timeouts(&self, timeout: Option<Duration>) -> std::io::Result<()>;
}

impl ProxyStream for TcpStream {
    fn set_proxy_blocking(&self) -> std::io::Result<()> {
        self.set_nonblocking(false)
    }

    fn set_proxy_timeouts(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_read_timeout(timeout)?;
        self.set_write_timeout(timeout)
    }
}

impl ProxyStream for UnixStream {
    fn set_proxy_blocking(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn set_proxy_timeouts(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_read_timeout(timeout)?;
        self.set_write_timeout(timeout)
    }
}

impl CloneStream for TcpStream {
    fn try_clone_stream(&self) -> std::io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_write(&self) -> std::io::Result<()> {
        self.shutdown(std::net::Shutdown::Write)
    }
}

impl CloneStream for UnixStream {
    fn try_clone_stream(&self) -> std::io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_write(&self) -> std::io::Result<()> {
        self.shutdown(std::net::Shutdown::Write)
    }
}

/// When either direction of one relay last moved bytes.
struct Activity {
    start: std::time::Instant,
    last_ms: std::sync::atomic::AtomicU64,
}

impl Activity {
    fn new() -> Self {
        Self {
            start: std::time::Instant::now(),
            last_ms: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn touch(&self) {
        self.last_ms.store(self.now_ms(), Ordering::Release);
    }

    fn idle_for(&self) -> Duration {
        Duration::from_millis(
            self.now_ms()
                .saturating_sub(self.last_ms.load(Ordering::Acquire)),
        )
    }
}

/// Copy until EOF. A read timeout ends the copy only when the whole relay has
/// been idle for `idle`: one silent direction (a client waiting on a long
/// streamed response) must not cut off a relay whose other direction is busy.
fn copy_while_relay_active(
    from: &mut impl Read,
    to: &mut impl Write,
    activity: &Activity,
    idle: Duration,
) -> std::io::Result<u64> {
    let mut buf = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => {
                activity.touch();
                to.write_all(&buf[..n])?;
                activity.touch();
                total = total.saturating_add(n as u64);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && activity.idle_for() < idle => {}
            Err(error) => return Err(error),
        }
    }
}

fn relay_bidirectional<A, B>(mut a: A, mut b: B) -> std::io::Result<()>
where
    A: CloneStream,
    B: CloneStream,
{
    let mut a_read = a.try_clone_stream()?;
    let mut b_write = b.try_clone_stream()?;
    let activity = Arc::new(Activity::new());
    let forward_activity = activity.clone();
    let forward = thegn_core::thread_name::spawn_named("thegn-l-copy", move || {
        // QoS: background; copies bytes for an active socket relay.
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let copied = copy_while_relay_active(&mut a_read, &mut b_write, &forward_activity, IDLE);
        // Pass the EOF on: without it the peer waits for the idle timeout.
        half_close(&b_write);
        copied
    });
    let reverse = copy_while_relay_active(&mut b, &mut a, &activity, IDLE);
    half_close(&a);
    forward
        .join()
        .map_err(|_| std::io::Error::other("Lead relay copy thread panicked"))??;
    reverse.map(|_| ())
}

/// Best-effort write-side shutdown; the peer may already be gone.
fn half_close(stream: &impl CloneStream) {
    if let Err(error) = stream.shutdown_write()
        && error.kind() != std::io::ErrorKind::NotConnected
    {
        tracing::debug!(%error, "could not half-close a Lead relay stream");
    }
}

fn run_sandbox(
    dir: &Path,
    proxy_port: u16,
    control_port: u16,
    command: &[String],
) -> anyhow::Result<i32> {
    let proxy = TcpListener::bind(("127.0.0.1", proxy_port))?;
    let control = TcpListener::bind(("127.0.0.1", control_port))?;
    proxy.set_nonblocking(true)?;
    control.set_nonblocking(true)?;
    let proxy_path = dir.join("proxy.sock");
    let control_path = dir.join("control.sock");
    let (proxy_alive, p) = spawn_tcp_accept(proxy, proxy_path, true);
    let (control_alive, c) = spawn_tcp_accept(control, control_path, false);
    let _signals = SignalHandlers::install();
    let mut child = match Command::new(&command[0]).args(&command[1..]).spawn() {
        Ok(child) => child,
        Err(error) => {
            proxy_alive.store(false, Ordering::Release);
            control_alive.store(false, Ordering::Release);
            if p.join().is_err() {
                tracing::debug!("Lead proxy accept loop panicked during cleanup");
            }
            if c.join().is_err() {
                tracing::debug!("Lead control accept loop panicked during cleanup");
            }
            return Err(error.into());
        }
    };
    let status = wait_forwarding_signals(&mut child);
    proxy_alive.store(false, Ordering::Release);
    control_alive.store(false, Ordering::Release);
    p.join()
        .map_err(|_| anyhow::anyhow!("Lead proxy accept loop panicked"))?;
    c.join()
        .map_err(|_| anyhow::anyhow!("Lead control accept loop panicked"))?;
    let status = status?;
    Ok(status
        .code()
        .unwrap_or(128 + status_signal(status).unwrap_or(0)))
}

fn spawn_tcp_accept(
    listener: TcpListener,
    path: PathBuf,
    proxy: bool,
) -> (Arc<AtomicBool>, thread::JoinHandle<()>) {
    let alive = Arc::new(AtomicBool::new(true));
    let worker_alive = alive.clone();
    let task = thegn_core::thread_name::spawn_named("thegn-l-accept", move || {
        // QoS: background; polls a nonblocking listener and dispatches local clients.
        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
        let active = Arc::new(AtomicUsize::new(0));
        while worker_alive.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                        active.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                    if let Err(error) = stream.set_read_timeout(Some(IDLE)) {
                        tracing::debug!(%error, "could not set Lead relay read timeout");
                        active.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                    if let Err(error) = stream.set_write_timeout(Some(IDLE)) {
                        tracing::debug!(%error, "could not set Lead relay write timeout");
                        active.fetch_sub(1, Ordering::AcqRel);
                        continue;
                    }
                    let active = active.clone();
                    let path = path.clone();
                    thegn_core::thread_name::spawn_named("thegn-l-client", move || {
                        // QoS: background; performs blocking socket relay I/O.
                        crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                        if let Ok(unix) = UnixStream::connect(path) {
                            if proxy {
                                if let Err(error) = serve_tcp_proxy(stream, unix) {
                                    tracing::debug!(%error, "Lead sandbox proxy relay ended with an error");
                                }
                            } else if let Err(error) = relay_bidirectional(stream, unix) {
                                tracing::debug!(%error, "Lead sandbox control relay ended with an error");
                            }
                        }
                        active.fetch_sub(1, Ordering::AcqRel);
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) if accept_error_is_transient(&error) => {
                    tracing::debug!(%error, "Lead sandbox relay accept failed; retrying");
                    thread::sleep(ACCEPT_RETRY);
                }
                Err(error) => {
                    tracing::debug!(%error, "Lead sandbox relay accept failed");
                    break;
                }
            }
        }
    });
    (alive, task)
}

fn serve_tcp_proxy(mut client: TcpStream, mut unix: UnixStream) -> std::io::Result<()> {
    client.set_read_timeout(Some(IDLE))?;
    client.set_write_timeout(Some(IDLE))?;
    let header = match read_header(&mut client) {
        Ok(header) => header,
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
            return response(&mut client, "431 Request Header Fields Too Large");
        }
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
            return response(&mut client, "400 Bad Request");
        }
        Err(error) => return Err(error),
    };
    unix.write_all(&header)?;
    relay_bidirectional(client, unix)
}

struct SignalHandlers {
    term: libc::sighandler_t,
    interrupt: libc::sighandler_t,
    hangup: libc::sighandler_t,
}

impl SignalHandlers {
    fn install() -> Self {
        unsafe extern "C" fn capture(signal: i32) {
            SIGNAL.store(signal, Ordering::Release);
        }
        SIGNAL.store(0, Ordering::Release);
        unsafe {
            Self {
                term: libc::signal(libc::SIGTERM, capture as *const () as libc::sighandler_t),
                interrupt: libc::signal(libc::SIGINT, capture as *const () as libc::sighandler_t),
                hangup: libc::signal(libc::SIGHUP, capture as *const () as libc::sighandler_t),
            }
        }
    }
}

impl Drop for SignalHandlers {
    fn drop(&mut self) {
        unsafe {
            libc::signal(libc::SIGTERM, self.term);
            libc::signal(libc::SIGINT, self.interrupt);
            libc::signal(libc::SIGHUP, self.hangup);
        }
    }
}

fn wait_forwarding_signals(child: &mut Child) -> anyhow::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let signal = SIGNAL.swap(0, Ordering::AcqRel);
        if signal != 0 {
            unsafe {
                libc::kill(child.id() as libc::pid_t, signal);
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn status_signal(status: ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn allowed(_: &str, _: &[IpAddr], _: u16) -> thegn_core::lead_net::Decision {
        thegn_core::lead_net::Decision::Allow
    }

    fn refused(_: &str, _: &[IpAddr], _: u16) -> thegn_core::lead_net::Decision {
        thegn_core::lead_net::Decision::Refuse(thegn_core::lead_net::Refusal::NonPublicAddress)
    }

    #[test]
    fn absolute_http_query_cannot_extend_the_authority() {
        let result =
            parse_request(b"GET http://example.test?a=/b HTTP/1.1\r\nHost: example.test\r\n\r\n");
        assert!(matches!(result, Err("400 Bad Request")));
    }

    #[test]
    fn connect_proxy_tunnels_bytes_both_directions() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = upstream.local_addr().unwrap().port();
        let echo = thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            let mut request = [0; 4];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(&request, b"ping");
            stream.write_all(b"pong").unwrap();
        });
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let proxy = thread::spawn(move || serve_proxy_with(&mut server, allowed).unwrap());
        write!(
            client,
            "CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        )
        .unwrap();
        let mut response = Vec::new();
        let mut byte = [0];
        while !response.ends_with(b"\r\n\r\n") {
            client.read_exact(&mut byte).unwrap();
            response.push(byte[0]);
        }
        assert!(response.starts_with(b"HTTP/1.1 200"));
        client.write_all(b"ping").unwrap();
        let mut pong = [0; 4];
        client.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"pong");
        drop(client);
        echo.join().unwrap();
        proxy.join().unwrap();
    }

    /// Read a proxy response header byte by byte.
    fn read_response_header(client: &mut impl Read) -> Vec<u8> {
        let mut response = Vec::new();
        let mut byte = [0];
        while !response.ends_with(b"\r\n\r\n") {
            client.read_exact(&mut byte).unwrap();
            response.push(byte[0]);
        }
        response
    }

    #[test]
    fn upstream_close_reaches_the_client_without_waiting_for_the_idle_timeout() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = upstream.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            let mut request = [0; 4];
            stream.read_exact(&mut request).unwrap();
            // A close-delimited reply: the body ends when the server closes.
            stream.write_all(b"pong").unwrap();
        });
        let (mut client, mut server_side) = UnixStream::pair().unwrap();
        let proxy = thread::spawn(move || serve_proxy_with(&mut server_side, allowed));
        write!(client, "CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert!(read_response_header(&mut client).starts_with(b"HTTP/1.1 200"));
        client.write_all(b"ping").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut body = Vec::new();
        client
            .read_to_end(&mut body)
            .expect("the client reads EOF once the upstream closes");
        assert_eq!(body, b"pong");
        server.join().unwrap();
        drop(client);
        proxy.join().unwrap().unwrap();
    }

    #[test]
    fn client_half_close_reaches_the_upstream() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = upstream.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            stream
                .read_to_end(&mut request)
                .expect("the upstream reads EOF once the client half-closes");
            assert_eq!(request, b"upload");
            stream.write_all(b"done").unwrap();
        });
        let (mut client, mut server_side) = UnixStream::pair().unwrap();
        let proxy = thread::spawn(move || serve_proxy_with(&mut server_side, allowed));
        write!(client, "CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert!(read_response_header(&mut client).starts_with(b"HTTP/1.1 200"));
        client.write_all(b"upload").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"done");
        server.join().unwrap();
        proxy.join().unwrap().unwrap();
    }

    /// A client silent for longer than the socket read timeout while the
    /// upstream streams (a long streamed response) keeps its client-to-upstream
    /// direction: the relay is not idle, so the upstream sees no EOF and the
    /// client's next bytes still arrive.
    #[test]
    fn a_silent_client_keeps_its_direction_while_the_upstream_streams() {
        let (mut client, relay_a) = UnixStream::pair().unwrap();
        let (relay_b, mut upstream) = UnixStream::pair().unwrap();
        let short = Some(Duration::from_millis(100));
        relay_a.set_read_timeout(short).unwrap();
        relay_b.set_read_timeout(short).unwrap();
        let relay = thread::spawn(move || relay_bidirectional(relay_a, relay_b));
        let server = thread::spawn(move || {
            for _ in 0..10 {
                upstream.write_all(b"x").unwrap();
                thread::sleep(Duration::from_millis(50));
            }
            upstream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut next = [0; 4];
            upstream.read_exact(&mut next).map(|()| next)
        });
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut streamed = [0; 10];
        client.read_exact(&mut streamed).unwrap();
        client.write_all(b"next").unwrap();
        let next = server
            .join()
            .unwrap()
            .expect("the upstream still reads the client after its silence");
        assert_eq!(&next, b"next");
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());
        relay.join().unwrap().unwrap();
    }

    #[test]
    fn a_relay_idle_in_both_directions_still_ends() {
        let (_client, relay_a) = UnixStream::pair().unwrap();
        let (relay_b, _upstream) = UnixStream::pair().unwrap();
        relay_a
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        relay_b
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let activity = Activity::new();
        let mut from = relay_a;
        let mut to = relay_b;
        let error =
            copy_while_relay_active(&mut from, &mut to, &activity, Duration::from_millis(50))
                .expect_err("an idle relay times out");
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
    }

    /// Running out of descriptors or memory, or a client that aborted before
    /// the accept, must not end a bridge accept loop for the rest of the tab.
    #[test]
    fn transient_accept_failures_keep_the_loop_and_fatal_ones_end_it() {
        for errno in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOBUFS,
            libc::ENOMEM,
            libc::ECONNABORTED,
            libc::EINTR,
        ] {
            assert!(
                accept_error_is_transient(&std::io::Error::from_raw_os_error(errno)),
                "errno {errno} is transient"
            );
        }
        for errno in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK] {
            assert!(
                !accept_error_is_transient(&std::io::Error::from_raw_os_error(errno)),
                "errno {errno} is fatal"
            );
        }
    }

    #[test]
    fn absolute_http_request_is_forwarded_and_refusal_closes() {
        let upstream = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = upstream.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            let mut request = [0; 1024];
            let read = stream.read(&mut request).unwrap();
            assert!(
                String::from_utf8_lossy(&request[..read]).starts_with("GET /path HTTP/1.1\r\n")
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
        });
        let (mut client, mut proxy_side) = UnixStream::pair().unwrap();
        let proxy = thread::spawn(move || serve_proxy_with(&mut proxy_side, allowed).unwrap());
        write!(
            client,
            "GET http://127.0.0.1:{port}/path HTTP/1.1\r\nHost: fixture\r\n\r\n"
        )
        .unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK"));
        server.join().unwrap();
        proxy.join().unwrap();

        let (mut client, mut proxy_side) = UnixStream::pair().unwrap();
        let proxy = thread::spawn(move || serve_proxy_with(&mut proxy_side, refused).unwrap());
        client
            .write_all(b"CONNECT 127.0.0.1:443 HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 403 Forbidden"));
        proxy.join().unwrap();
    }

    #[test]
    fn oversized_proxy_header_returns_431() {
        let (mut client, mut proxy_side) = UnixStream::pair().unwrap();
        let proxy = thread::spawn(move || serve_proxy_with(&mut proxy_side, allowed).unwrap());
        client.write_all(&vec![b'A'; HEADER_LIMIT + 1]).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 431"));
        proxy.join().unwrap();
    }

    #[test]
    fn truncated_proxy_header_is_a_bad_request_not_an_oversized_one() {
        let (mut client, mut proxy_side) = UnixStream::pair().unwrap();
        let proxy = thread::spawn(move || serve_proxy_with(&mut proxy_side, allowed).unwrap());
        client.write_all(b"CONNECT 127.0.0.1:").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(
            response.starts_with(b"HTTP/1.1 400"),
            "{}",
            String::from_utf8_lossy(&response)
        );
        proxy.join().unwrap();
    }

    fn tcp_proxy_client() -> (TcpStream, thread::JoinHandle<std::io::Result<()>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let (unix, _peer) = UnixStream::pair().unwrap();
        let proxy = thread::spawn(move || serve_tcp_proxy(server, unix));
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        (client, proxy)
    }

    #[test]
    fn truncated_sandbox_tcp_proxy_header_returns_400() {
        let (mut client, proxy) = tcp_proxy_client();
        client.write_all(b"CONNECT 127.0.0.1:").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(
            response.starts_with(b"HTTP/1.1 400"),
            "{}",
            String::from_utf8_lossy(&response)
        );
        proxy.join().unwrap().unwrap();
    }

    #[test]
    fn oversized_sandbox_tcp_proxy_header_returns_431() {
        let (mut client, proxy) = tcp_proxy_client();
        client.write_all(&vec![b'A'; HEADER_LIMIT + 1]).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 431"));
        proxy.join().unwrap().unwrap();
    }

    #[test]
    fn direct_tcp_accept_handles_split_request_and_refuses_local_destination() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (alive, task) = spawn_direct_proxy(listener);
        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"CONNECT 127.0.0.1:").unwrap();
        thread::sleep(Duration::from_millis(20));
        client
            .write_all(b"443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\n\r\n")
            .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 403 Forbidden"));
        alive.store(false, Ordering::Release);
        task.join().unwrap();
    }

    #[test]
    fn direct_proxy_listener_stays_owned_until_child_exit_then_cleans_runtime() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("launch-runtime");
        let port_file = root.path().join("proxy-url");
        let command = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!(
                "printf %s \"$HTTP_PROXY\" > '{}' ; sleep 0.4",
                port_file.display()
            ),
        ];
        let run_dir = dir.clone();
        let runner = thread::spawn(move || run_host_direct(&run_dir, 0, &[], &command));
        let proxy_url = loop {
            if let Ok(value) = std::fs::read_to_string(&port_file) {
                break value;
            }
            thread::sleep(Duration::from_millis(5));
        };
        let port = proxy_url
            .rsplit(':')
            .next()
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .write_all(b"CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\n\r\n")
            .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 403 Forbidden"));
        assert_eq!(runner.join().unwrap().unwrap(), 0);
        assert!(
            !dir.exists(),
            "the launch runtime is removed after child exit"
        );
    }

    #[test]
    fn relay_child_status_and_tcp_to_unix_forwarding_are_preserved() {
        let temp = tempfile::tempdir().unwrap();
        let first = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let proxy_port = first.local_addr().unwrap().port();
        drop(first);
        let second = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let control_port = second.local_addr().unwrap().port();
        drop(second);
        let code = run_sandbox(
            temp.path(),
            proxy_port,
            control_port,
            &["sh".into(), "-c".into(), "exit 7".into()],
        )
        .unwrap();
        assert_eq!(code, 7);

        let temp = tempfile::tempdir().unwrap();
        let socket_path = temp.path().join("control.sock");
        let unix_listener = UnixListener::bind(&socket_path).unwrap();
        let tcp_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = tcp_listener.local_addr().unwrap();
        tcp_listener.set_nonblocking(true).unwrap();
        let (bridge_alive, bridge) = spawn_tcp_accept(tcp_listener, socket_path, false);
        let mut tcp = TcpStream::connect(addr).unwrap();
        let (mut unix, _) = unix_listener.accept().unwrap();
        tcp.write_all(b"ping").unwrap();
        let mut ping = [0; 4];
        unix.read_exact(&mut ping).unwrap();
        assert_eq!(&ping, b"ping");
        unix.write_all(b"pong").unwrap();
        let mut pong = [0; 4];
        tcp.read_exact(&mut pong).unwrap();
        assert_eq!(&pong, b"pong");
        drop(tcp);
        drop(unix);
        bridge_alive.store(false, Ordering::Release);
        bridge.join().unwrap();
    }
}
