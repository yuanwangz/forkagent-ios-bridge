mod hid;
mod pairing;
mod screen;
mod session;
mod tunnel;

use std::path::PathBuf;
use std::time::Duration;

use idevice::remote_pairing::{RemotePairingClient, RpPairingFile, RpPairingSocket};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::pairing::parse_endpoints;
use crate::session::BridgeSession;
use crate::tunnel::TunnelConnection;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("version")
        || args.first().map(String::as_str) == Some("--version")
        || args.first().map(String::as_str) == Some("-V")
    {
        println!("forkagent-ios-bridge {VERSION}");
        return;
    }

    if args.first().map(String::as_str) == Some("pair") {
        if let Err(e) = run_pair(&args[1..]).await {
            eprintln!("pair failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    if args.first().map(String::as_str) == Some("--help")
        || args.first().map(String::as_str) == Some("-h")
    {
        print_usage();
        return;
    }

    if let Err(e) = run_bridge(&args).await {
        eprintln!("forkagent-ios-bridge error: {e}");
        std::process::exit(1);
    }
}

fn print_usage() {
    eprintln!(
        "forkagent-ios-bridge {VERSION}\n\n\
        USAGE:\n  \
          forkagent-ios-bridge --pairing <PATH> --endpoints <HOST:PORT,...> [--udid <UDID>] [--connect-timeout-ms 3000]\n  \
          forkagent-ios-bridge pair --host <IP> [--port 49152] [--host-name <NAME>] [--out <PATH>]\n  \
          forkagent-ios-bridge version"
    );
}

fn flag_val(args: &[String], flag: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_string());
        }
        i += 1;
    }
    None
}

async fn run_pair(args: &[String]) -> Result<(), String> {
    let host = flag_val(args, "--host").ok_or("pair requires --host <IP>")?;
    let port: u16 = flag_val(args, "--port")
        .and_then(|s| s.parse().ok())
        .unwrap_or(49152);
    let host_name = flag_val(args, "--host-name").unwrap_or_else(|| "forkagent-ios-bridge".into());
    let out_path = flag_val(args, "--out").map(PathBuf::from);

    let tcp = tokio::time::timeout(Duration::from_secs(10), TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| format!("TCP connect to {host}:{port} timed out"))?
        .map_err(|e| format!("TCP connect to {host}:{port}: {e}"))?;
    let _ = tcp.set_nodelay(true);

    let mut pf = RpPairingFile::generate(&host_name);
    let mut rp = RemotePairingClient::new(RpPairingSocket::new(tcp), &host_name);

    rp.connect(&mut pf, || async {
        eprint!("Enter 6-digit PIN displayed on iPhone: ");
        let mut pin = String::new();
        let mut stdin = BufReader::new(tokio::io::stdin());
        let _ = stdin.read_line(&mut pin).await;
        pin.trim().to_string()
    })
    .await
    .map_err(|e| format!("remote pairing failed: {e}"))?;

    let xml = pf.to_bytes();
    if let Some(path) = out_path {
        tokio::fs::write(&path, &xml)
            .await
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        eprintln!("Saved RpPairingFile (0600) to {}", path.display());
    } else {
        let mut stdout = tokio::io::stdout();
        stdout
            .write_all(&xml)
            .await
            .map_err(|e| format!("write stdout: {e}"))?;
        let _ = stdout.flush().await;
    }
    Ok(())
}

async fn run_bridge(args: &[String]) -> Result<(), String> {
    let pairing_path = flag_val(args, "--pairing").ok_or("missing required --pairing <PATH>")?;
    let endpoints_raw =
        flag_val(args, "--endpoints").ok_or("missing required --endpoints <HOST:PORT,...>")?;
    let expected_udid = flag_val(args, "--udid");
    let host_name = flag_val(args, "--host-name").unwrap_or_else(|| "forkagent-ios-bridge".into());
    let connect_timeout_ms: u64 = flag_val(args, "--connect-timeout-ms")
        .and_then(|s| s.parse().ok())
        .unwrap_or(3000)
        .clamp(500, 30_000);

    // Load pairing material into memory immediately on startup so the caller can
    // unlink the temporary 0600 pairing file right after `hello`.
    let pairing_bytes = std::fs::read(&pairing_path)
        .map_err(|e| format!("read pairing file {pairing_path}: {e}"))?;
    let endpoints = parse_endpoints(&endpoints_raw);

    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut stdout = tokio::io::stdout();
    let mut session: Option<BridgeSession> = None;

    let mut line = String::new();
    loop {
        line.clear();
        let read_res = tokio::select! {
            _ = shutdown_signal() => {
                if let Some(s) = session.as_mut() {
                    s.shutdown().await;
                }
                break;
            }
            r = stdin.read_line(&mut line) => r,
        };

        let n = match read_res {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            // EOF on stdin: caller closed pipe -> tear down cleanly.
            if let Some(s) = session.as_mut() {
                s.shutdown().await;
            }
            break;
        }
        let s = line.trim();
        if s.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(s) {
            Ok(v) => v,
            Err(e) => {
                let _ = write_json(
                    &mut stdout,
                    &json!({ "id": null, "ok": false, "error": { "code": "BAD_JSON", "message": e.to_string() } }),
                )
                .await;
                continue;
            }
        };

        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");

        if op == "close" {
            if let Some(s) = session.as_mut() {
                s.shutdown().await;
            }
            session = None;
            let _ = write_json(&mut stdout, &json!({ "id": id, "ok": true })).await;
            break;
        }

        if op == "hello" {
            if session.is_none() {
                match TunnelConnection::connect(
                    &pairing_bytes,
                    &endpoints,
                    expected_udid.as_deref(),
                    Duration::from_millis(connect_timeout_ms),
                    &host_name,
                )
                .await
                {
                    Ok(conn) => {
                        session = Some(BridgeSession::new(conn));
                    }
                    Err(e) => {
                        let _ = write_json(
                            &mut stdout,
                            &json!({ "id": id, "ok": false, "error": { "code": e.code, "message": e.message } }),
                        )
                        .await;
                        continue;
                    }
                }
            }
            let info = session.as_mut().unwrap().hello_info().await;
            let _ = write_json(&mut stdout, &json!({ "id": id, "ok": true, "data": info })).await;
            continue;
        }

        let Some(sess) = session.as_mut() else {
            let _ = write_json(
                &mut stdout,
                &json!({ "id": id, "ok": false, "error": { "code": "NOT_CONNECTED", "message": "send hello first" } }),
            )
            .await;
            continue;
        };

        let resp = match op {
            "snapshot" => {
                let overlays = req
                    .get("overlays")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                match sess.snapshot(overlays).await {
                    Ok(data) => json!({ "id": id, "ok": true, "data": data }),
                    Err(e) => json!({ "id": id, "ok": false, "error": { "code": "SNAPSHOT_FAILED", "message": e } }),
                }
            }
            "screenshot" => {
                let max_px = req.get("max_px").and_then(|v| v.as_u64()).unwrap_or(960) as u32;
                let format = req.get("format").and_then(|v| v.as_str()).unwrap_or("jpeg");
                let quality = req.get("quality").and_then(|v| v.as_u64()).unwrap_or(82) as u8;
                match sess.screenshot(max_px, format, quality).await {
                    Ok(data) => json!({ "id": id, "ok": true, "data": data }),
                    Err(e) => json!({ "id": id, "ok": false, "error": { "code": "SCREENSHOT_FAILED", "message": e } }),
                }
            }
            "act_and_observe" => match sess.act_and_observe(&req).await {
                Ok(data) => json!({ "id": id, "ok": true, "data": data }),
                Err(e) => json!({ "id": id, "ok": false, "error": { "code": "ACT_FAILED", "message": e } }),
            },
            "tap" | "double_tap" | "long_press" | "swipe" | "type" | "key" | "open_app" => {
                match sess.execute_action(&req).await {
                    Ok(v) => {
                        let mut m = serde_json::Map::new();
                        m.insert("id".into(), id);
                        m.insert("ok".into(), Value::Bool(true));
                        if let Some(d) = v.get("data") {
                            m.insert("data".into(), d.clone());
                        }
                        Value::Object(m)
                    }
                    Err(e) => json!({ "id": id, "ok": false, "error": { "code": "ACTION_FAILED", "message": e } }),
                }
            }
            other => json!({
                "id": id,
                "ok": false,
                "error": { "code": "UNKNOWN_OP", "message": format!("unknown op: {other}") }
            }),
        };

        if write_json(&mut stdout, &resp).await.is_err() {
            if let Some(s) = session.as_mut() {
                s.shutdown().await;
            }
            break;
        }
    }

    Ok(())
}

async fn write_json(stdout: &mut tokio::io::Stdout, val: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_string(val).unwrap_or_else(|_| "{\"ok\":false}".into());
    line.push('\n');
    stdout.write_all(line.as_bytes()).await?;
    stdout.flush().await
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
