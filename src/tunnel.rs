use std::fmt;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use idevice::remote_pairing::{
    RemotePairingClient, RpPairingFile, RpPairingSocket, connect_tls_psk_tunnel_native,
};
use idevice::rsd::RsdHandshake;
use idevice::tcp::handle::AdapterHandle;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// Cap outbound TLS record writes to <= 8192 bytes so packets stay well within
/// iOS CoreDevice tunnel record limits.
const MAX_WRITE_CHUNK: usize = 8192;

/// Cap inner IPv6 TCP MSS to stay comfortably below the 1280-byte WireGuard /
/// Wi-Fi IPv6 minimum MTU (1280 - 40 IPv6 - 20 TCP = 1220).
const MAX_TUNNEL_MTU: usize = 1280;

/// Wrapper adding `Debug` and write chunk capping to [`TlsPskStream`] so it
/// satisfies `jktcp::ReadWrite`.
struct DebugStream<S> {
    inner: S,
}

impl<S> DebugStream<S> {
    fn new(inner: S) -> Self {
        Self { inner }
    }
}

impl<S> fmt::Debug for DebugStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DebugStream(..)")
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for DebugStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for DebugStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let capped = &buf[..buf.len().min(MAX_WRITE_CHUNK)];
        Pin::new(&mut self.inner).poll_write(cx, capped)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub struct TunnelConnection {
    /// Held alive for the lifetime of the tunnel so iOS `remoted` keeps the
    /// TLS-PSK listener / session active.
    _rp_client: RemotePairingClient<RpPairingSocket<TcpStream>>,
    pub adapter: AdapterHandle,
    pub handshake: RsdHandshake,
    pub endpoint: String,
    pub udid: Option<String>,
    pub name: Option<String>,
    pub product_type: Option<String>,
    pub os_version: Option<String>,
}

#[derive(Debug)]
pub struct ConnectError {
    pub code: &'static str,
    pub message: String,
}

impl TunnelConnection {
    /// Connects to the first reachable endpoint in `endpoints`, performs
    /// Remote Pairing pair-verify, opens the TLS-PSK CDTunnel, spins up the
    /// `jktcp` userspace IPv6 TCP/UDP stack, and completes the RSD handshake.
    pub async fn connect(
        pairing_bytes: &[u8],
        endpoints: &[(String, u16)],
        expected_udid: Option<&str>,
        connect_timeout: Duration,
        host_name: &str,
    ) -> Result<Self, ConnectError> {
        if endpoints.is_empty() {
            return Err(ConnectError {
                code: "NO_ENDPOINTS",
                message: "no candidate endpoints provided".into(),
            });
        }
        let base_pairing = crate::pairing::parse_pairing_bytes(pairing_bytes).map_err(|e| {
            ConnectError {
                code: "PAIRING_INVALID",
                message: e,
            }
        })?;

        let mut errors = Vec::new();
        let mut saw_pair_verify_fail = false;

        for (host, port) in endpoints {
            let label = format!("{host}:{port}");
            let mut pf = base_pairing.clone();
            match connect_one(host, *port, &mut pf, connect_timeout, host_name).await {
                Ok(conn) => {
                    if let Some(want) = expected_udid.map(str::trim).filter(|s| !s.is_empty()) {
                        let got = conn.udid.as_deref().unwrap_or("");
                        if !udid_matches(want, got) {
                            return Err(ConnectError {
                                code: "UDID_MISMATCH",
                                message: format!(
                                    "connected device UDID {got:?} does not match expected {want:?}"
                                ),
                            });
                        }
                    }
                    return Ok(conn);
                }
                Err((is_auth_err, msg)) => {
                    if is_auth_err {
                        saw_pair_verify_fail = true;
                    }
                    errors.push(format!("{label}: {msg}"));
                }
            }
        }

        Err(ConnectError {
            code: if saw_pair_verify_fail {
                "PAIR_VERIFY_FAILED"
            } else {
                "CONNECT_FAILED"
            },
            message: format!("all endpoints failed: {}", errors.join("; ")),
        })
    }

    pub async fn close(&mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.adapter.close()).await;
    }
}

async fn connect_one(
    host: &str,
    port: u16,
    pairing: &mut RpPairingFile,
    connect_timeout: Duration,
    host_name: &str,
) -> Result<TunnelConnection, (bool, String)> {
    let rp_tcp = tokio::time::timeout(connect_timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| (false, format!("TCP connect timed out after {}ms", connect_timeout.as_millis())))?
        .map_err(|e| (false, format!("TCP connect: {e}")))?;
    let _ = rp_tcp.set_nodelay(true);
    let peer_ip = rp_tcp
        .peer_addr()
        .map(|a| a.ip())
        .map_err(|e| (false, format!("peer_addr: {e}")))?;

    let mut rp = RemotePairingClient::new(RpPairingSocket::new(rp_tcp), host_name);
    let step_timeout = Duration::from_secs(10);

    tokio::time::timeout(step_timeout, rp.attempt_pair_verify())
        .await
        .map_err(|_| (false, "attemptPairVerify timed out".into()))?
        .map_err(|e| (false, format!("attemptPairVerify: {e}")))?;

    tokio::time::timeout(step_timeout, rp.validate_pairing(pairing))
        .await
        .map_err(|_| (true, "pair-verify timed out".into()))?
        .map_err(|e| (true, format!("pair-verify rejected: {e}")))?;

    let tunnel_port = tokio::time::timeout(step_timeout, rp.create_tcp_listener())
        .await
        .map_err(|_| (false, "createListener timed out".into()))?
        .map_err(|e| (false, format!("createListener: {e}")))?;

    let tunnel_tcp = tokio::time::timeout(connect_timeout, TcpStream::connect((peer_ip, tunnel_port)))
        .await
        .map_err(|_| (false, format!("tunnel TCP connect to port {tunnel_port} timed out")))?
        .map_err(|e| (false, format!("tunnel TCP connect to port {tunnel_port}: {e}")))?;
    let _ = tunnel_tcp.set_nodelay(true);

    let cd_tunnel = tokio::time::timeout(
        step_timeout,
        connect_tls_psk_tunnel_native(tunnel_tcp, rp.encryption_key()),
    )
    .await
    .map_err(|_| (false, "TLS-PSK CDTunnel handshake timed out".into()))?
    .map_err(|e| (false, format!("TLS-PSK CDTunnel handshake: {e}")))?;

    let our_ip: IpAddr = cd_tunnel
        .info
        .client_address
        .parse()
        .map_err(|e| (false, format!("parse client IPv6: {e}")))?;
    let their_ip: IpAddr = cd_tunnel
        .info
        .server_address
        .parse()
        .map_err(|e| (false, format!("parse server IPv6: {e}")))?;
    let rsd_port = cd_tunnel.info.server_rsd_port;
    let mtu = cd_tunnel.info.mtu as usize;

    let stream: Box<dyn jktcp::ReadWrite> = Box::new(DebugStream::new(cd_tunnel.into_inner()));
    let mut adapter = jktcp::adapter::Adapter::new(stream, our_ip, their_ip);
    let mss = mtu.min(MAX_TUNNEL_MTU).saturating_sub(60).max(536);
    adapter.set_mss(mss);
    // Widen TCP receive window to 1 MiB so high-RTT WAN/Tailscale links
    // (100-200ms) aren't throttled by the default 64 KiB window on large
    // RSD payloads (app lists or PNG fallback screenshots).
    adapter.set_recv_window(1024 * 1024);
    let mut handle = adapter.to_async_handle();

    let rsd_stream = tokio::time::timeout(step_timeout, handle.connect(rsd_port))
        .await
        .map_err(|_| (false, format!("RSD TCP connect to port {rsd_port} timed out")))?
        .map_err(|e| (false, format!("RSD TCP connect: {e}")))?;

    let handshake = tokio::time::timeout(step_timeout, RsdHandshake::new(rsd_stream))
        .await
        .map_err(|_| (false, "RSD handshake timed out".into()))?
        .map_err(|e| (false, format!("RSD handshake: {e}")))?;

    let prop_str = |k: &str| {
        handshake
            .properties
            .get(k)
            .and_then(|v| v.as_string())
            .map(|s| s.to_string())
    };
    let udid = prop_str("UniqueDeviceID");
    let name = prop_str("DeviceName");
    let product_type = prop_str("ProductType");
    let os_version = prop_str("OSVersion").or_else(|| prop_str("ProductVersion"));

    Ok(TunnelConnection {
        _rp_client: rp,
        adapter: handle,
        handshake,
        endpoint: format!("{host}:{port}"),
        udid,
        name,
        product_type,
        os_version,
    })
}

fn udid_matches(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.chars()
            .filter(|c| *c != '-')
            .map(|c| c.to_ascii_lowercase())
            .collect::<String>()
    };
    norm(a) == norm(b)
}
