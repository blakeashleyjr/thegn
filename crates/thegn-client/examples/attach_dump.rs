//! Headless attach: list the daemon's sessions, attach one as an observer,
//! print a one-line summary per decoded frame, then detach.
//!
//! ```sh
//! cargo run -p thegn-client --example attach_dump -- --socket "$XDG_RUNTIME_DIR/thegn/…sock"
//! cargo run -p thegn-client --example attach_dump -- --tcp 127.0.0.1:5380 --token "$TOKEN" [SESSION]
//! ```
//!
//! Options: `--frames N` stops after N frames (default 20, 0 = until the
//! session exits). Without a SESSION the first listed session is used.

// A headless dump tool: its stdout IS the product, and it has no host
// `outln!`/tracing setup to route through.
#![allow(clippy::disallowed_macros)]

use std::process::ExitCode;

use thegn_client::{AttachKind, Client, Endpoint, EventFrame, ReconnectPolicy, StreamItem};

struct Args {
    endpoint: Endpoint,
    session: Option<String>,
    frames: usize,
}

fn usage() -> String {
    "usage: attach_dump (--socket PATH | --tcp HOST:PORT --token TOKEN) [--frames N] [SESSION]"
        .into()
}

fn parse() -> Result<Args, String> {
    let mut socket = None;
    let mut tcp = None;
    let mut token = None;
    let mut session = None;
    let mut frames = 20;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{arg} needs a value\n{}", usage()))
        };
        match arg.as_str() {
            "--socket" => socket = Some(value()?),
            "--tcp" => tcp = Some(value()?),
            "--token" => token = Some(value()?),
            "--frames" => frames = value()?.parse().map_err(|e| format!("--frames: {e}"))?,
            "-h" | "--help" => return Err(usage()),
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other}\n{}", usage()));
            }
            other => session = Some(other.to_string()),
        }
    }
    let endpoint = match (socket, tcp, token) {
        (Some(path), None, None) => Endpoint::Unix(path.into()),
        (None, Some(addr), Some(token)) => Endpoint::Tcp { addr, token },
        _ => return Err(usage()),
    };
    Ok(Args {
        endpoint,
        session,
        frames,
    })
}

fn summary(frame: &EventFrame) -> String {
    match frame {
        EventFrame::Hello(h) => format!(
            "hello proto={} server={:?} scopes={:?} features={:?}",
            h.proto, h.server, h.scopes, h.features
        ),
        EventFrame::PaneSnapshot {
            seq,
            cols,
            rows,
            bytes,
            ..
        } => format!("snapshot seq={seq} {cols}x{rows} {} bytes", bytes.len()),
        EventFrame::PaneDelta { seq, bytes, .. } => {
            format!("delta seq={seq} {} bytes", bytes.len())
        }
        EventFrame::SessionExit { code, .. } => format!("exit code={code:?}"),
        EventFrame::Lagged { missed } => format!("lagged missed={missed}"),
        other => other.kind().to_string(),
    }
}

async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::connect(args.endpoint)?.with_reconnect(ReconnectPolicy::default());
    let sessions = client.list_sessions().await?;
    for s in &sessions {
        println!(
            "session {} program={:?} {}x{} attached={}",
            s.id, s.program, s.cols, s.rows, s.attached_clients
        );
    }
    let Some(session) = args
        .session
        .or_else(|| sessions.first().map(|s| s.id.clone()))
    else {
        println!("no sessions");
        return Ok(());
    };
    let mut stream = client
        .attach(&session, AttachKind::Observer, 24, 80)
        .await?;
    let mut seen = 0;
    while let Some(item) = stream.next().await? {
        match item {
            StreamItem::Frame(frame) => {
                println!("{}", summary(&frame));
                seen += 1;
                if args.frames != 0 && seen >= args.frames {
                    break;
                }
            }
            StreamItem::Reconnecting {
                attempt,
                delay,
                cause,
            } => println!("reconnecting attempt={attempt} in {delay:?}: {cause}"),
            StreamItem::Notice { code, message } => {
                println!("notice code={code:?}: {message}");
            }
        }
    }
    println!("discarded {} stale deltas", stream.discarded());
    stream.detach().await?;
    Ok(())
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("attach_dump: {e}");
            ExitCode::FAILURE
        }
    }
}
