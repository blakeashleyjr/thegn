//! Desktop driver for the spike core: pair (or reuse a token), list sessions,
//! print a snapshot, send `echo spike-ok`, and report the network path.
//!
//! Usage: spike-cli <invite-file|-> [--label L] [--token T --key HEX] [--relay-only] [--print-secrets]

// A throwaway stdout tool: the repo's println ban targets the product crates.
#![allow(clippy::disallowed_macros)]

use std::io::Read as _;

use anyhow::{Context as _, Result, bail};
use spike_core::{Client, Path};

struct Args {
    invite: String,
    label: String,
    token: Option<String>,
    key: Option<[u8; 32]>,
    print_secrets: bool,
    relay_only: bool,
}

fn parse_hex_key(hex: &str) -> Result<[u8; 32]> {
    let hex = hex.trim();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("--key must be 64 hex characters");
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)?;
    }
    Ok(out)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_args() -> Result<Args> {
    let mut it = std::env::args().skip(1);
    let mut invite = None;
    let mut args = Args {
        invite: String::new(),
        label: "spike-cli".into(),
        token: None,
        key: None,
        print_secrets: false,
        relay_only: false,
    };
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--label" => args.label = it.next().context("--label needs a value")?,
            "--token" => args.token = Some(it.next().context("--token needs a value")?),
            "--key" => args.key = Some(parse_hex_key(&it.next().context("--key needs a value")?)?),
            "--print-secrets" => args.print_secrets = true,
            "--relay-only" => args.relay_only = true,
            other if invite.is_none() => invite = Some(other.to_owned()),
            other => bail!("unexpected argument {other:?}"),
        }
    }
    let invite = invite.context(
        "usage: spike-cli <invite-file|-> [--label L] [--token T --key HEX] [--relay-only] [--print-secrets]",
    )?;
    let mut text = String::new();
    if invite == "-" {
        std::io::stdin().read_to_string(&mut text)?;
    } else {
        // The CLI may read a file; the library itself never touches disk.
        text = std::fs::read_to_string(&invite).with_context(|| format!("read {invite}"))?;
    }
    args.invite = text;
    Ok(args)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args()?;
    let reuse = args.token.is_some();
    let mut client = if args.relay_only {
        Client::new_relay_only(&args.invite, args.key, args.token).await?
    } else {
        Client::new(&args.invite, args.key, args.token).await?
    };

    if reuse {
        println!("token: reused");
    } else {
        let paired = client.pair(&args.label).await?;
        println!("pairing_id: {}", paired.pairing_id);
        println!("approved: {}", paired.approved);
        if args.print_secrets {
            println!("token: {}", paired.token);
        } else {
            println!("token held in memory (pass --print-secrets to show it)");
        }
    }
    if args.print_secrets {
        println!("key: {}", to_hex(&client.secret_key_bytes()));
    }

    println!("me: {}", client.me().await?);
    let sessions = client.list_sessions().await?;
    println!("sessions: {}", sessions.len());
    for session in &sessions {
        println!("  {}", session["id"].as_str().unwrap_or("?"));
    }
    if let Some(id) = sessions.first().and_then(|s| s["id"].as_str()) {
        let id = id.to_owned();
        println!(
            "--- snapshot {id} ---\n{}",
            client.snapshot_text(&id).await?
        );
        client.send_input(&id, "echo spike-ok", true).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        println!(
            "--- snapshot {id} after input ---\n{}",
            client.snapshot_text(&id).await?
        );
    }

    match client.path() {
        Path::Direct { addr } => println!("path: direct {addr}"),
        Path::Relay { url } => println!("path: relay {url}"),
        Path::None => println!("path: none"),
    }
    if let Some(took) = client.last_reconnect() {
        println!("reconnect: {}ms", took.as_millis());
    }
    client.close().await;
    Ok(())
}
