use std::{
    env, future, panic,
    path::PathBuf,
    str::{self, FromStr},
};

use anyhow::{Context, Result, anyhow};
use iroh::{
    Endpoint, EndpointId, RelayMap, RelayUrl, SecretKey,
    address_lookup::{DnsAddressLookup, PkarrResolver},
    endpoint::{Connection, RecvStream, RelayMode, SendStream, WriteError, presets},
    protocol::Router,
};
use iroh_services::ApiSecret;
use tokio::{
    io::{self, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tracing::{debug, warn};

use crate::{
    config::Config,
    protocol::PigeonsProtocol,
    ssh::{self, dot_ssh_secret_key},
};

const DEFAULT_RELAY_URLS: [&str; 4] = [
    "https://ee92s2vncvnx9k0vd.euc1.relay.iroh-svc.com/",
    "https://ee92s2vncvnx9k0vd.use1.relay.iroh-svc.com/",
    "https://ee92s2vncvnx9k0vd.usw1.relay.iroh-svc.com/",
    "https://ee92s2vncvnx9k0vd.aps1.relay.iroh-svc.com/",
];

#[derive(Debug)]
pub struct RoostConfig {
    pub ssh_port: u16,
}

impl Default for RoostConfig {
    fn default() -> Self {
        Self { ssh_port: 22 }
    }
}

#[derive(Debug)]
pub struct TunnelBuilder {
    /// optional roost role configuration to expose a local ssh server
    /// through the tunnel
    pub roost: Option<RoostConfig>,
    /// ED25519 key to use to secure tunnel communications, the endpoint ID that
    /// identifies the tunnel is the public half of this keypair
    pub secret_key: SecretKey,
    /// the set of iroh relay urls to use. Empty set will use pigeons' default
    /// relay servers
    pub relay_urls: Vec<RelayUrl>,
    /// iroh services client for telemetry aggregation
    pub isvc_api_secret: Option<ApiSecret>,
    /// The pigeons config loaded from the toml file.
    pub config: Config,
}

impl TunnelBuilder {
    fn new(secret_key: SecretKey, config: Config) -> Result<Self> {
        let isvc_api_secret = iroh_services_api_secret(&config)?;
        Ok(Self {
            roost: None,
            secret_key,
            relay_urls: vec![],
            isvc_api_secret,
            config,
        })
    }

    pub fn api_secret(mut self, secret: Option<ApiSecret>) -> Self {
        self.isvc_api_secret = secret;
        self
    }

    pub async fn build(self) -> Result<Tunnel> {
        tracing::debug!("building tunnel, roost={}", self.roost.is_some());
        let relay_map = if self.relay_urls.is_empty() {
            tracing::debug!("using {} default relay URLs", DEFAULT_RELAY_URLS.len());
            RelayMap::try_from_iter(DEFAULT_RELAY_URLS)
                .context("pigeons contains an invalid default relay URL")?
        } else {
            tracing::debug!("using {} custom relay URLs", self.relay_urls.len());
            self.relay_urls.iter().cloned().collect()
        };

        let builder = if self.roost.is_some() {
            // Clients find a roost by its endpoint ID, so a roost publishes its
            // addresses.
            Endpoint::builder(presets::N0)
        } else {
            // A flying pigeon only dials out, and its ID is thrown away on exit.
            // It resolves the roost's addresses but publishes none of its own.
            Endpoint::builder(presets::Minimal)
                .address_lookup(PkarrResolver::n0_dns())
                .address_lookup(DnsAddressLookup::n0_dns())
        }
        .secret_key(self.secret_key.clone())
        .relay_mode(RelayMode::Custom(relay_map));

        let endpoint = builder.bind().await?;
        tracing::info!("endpoint bound, id={}", endpoint.id());

        let isvc_client = match self.isvc_api_secret {
            Some(secret) => {
                let client = iroh_services::Client::builder(&endpoint)
                    .api_secret(secret)
                    .build()
                    .await?;
                Some(client)
            }
            None => None,
        };

        let mut router = Router::builder(endpoint.clone());

        if let Some(home) = &self.roost {
            tracing::debug!("roost mode: checking for sshd on port {}", home.ssh_port);
            ssh::ensure_local_ssh_server_exists(home.ssh_port).await?;
            let handler = PigeonsProtocol::new(home.ssh_port);
            router = router.accept(PigeonsProtocol::ALPN, handler);
            tracing::info!(
                "roost accepting connections on ALPN {:?}",
                str::from_utf8(PigeonsProtocol::ALPN)
            );
        }

        let router = router.spawn();
        tracing::debug!("router spawned");

        Ok(Tunnel {
            router,
            isvc_client,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Tunnel {
    router: Router,
    #[allow(dead_code, reason = "held to keep the telemetry client alive")]
    isvc_client: Option<iroh_services::Client>,
}

impl Tunnel {
    pub async fn builder_ephemeral() -> Result<TunnelBuilder> {
        let config = Config::load_or_default().await;
        TunnelBuilder::new(SecretKey::generate(), config)
    }

    pub async fn builder_from_ssh_dir(ssh_dir: PathBuf) -> Result<TunnelBuilder> {
        let secret_key = dot_ssh_secret_key(ssh_dir).await?;
        let config = Config::load_or_default().await;
        let builder = TunnelBuilder::new(secret_key, config)?;
        Ok(builder)
    }

    /// Forwards connections to a local port to the roost `remote`.
    ///
    /// Binds a free port on 127.0.0.1 and prints it, so you can connect with ssh.
    pub async fn fly(&self, remote: EndpointId) -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tracing::info!("fly: listening on 127.0.0.1:{port}");
        println!("pigeon is ready on 127.0.0.1:{port}");
        println!();
        println!("  Fly with: ssh -p {port} <user>@127.0.0.1");
        prepare_pigeon(self.endpoint().clone(), listener, remote).await
    }

    /// Bridge stdin/stdout directly to a remote roost via iroh.
    /// Designed for use as an SSH ProxyCommand:
    ///   ProxyCommand pigeons fly --stdio <endpoint_id>
    pub async fn fly_stdio(&self, remote: EndpointId) -> Result<()> {
        tracing::debug!("fly_stdio: connecting to {remote}");
        let conn = self
            .endpoint()
            .connect(remote, PigeonsProtocol::ALPN)
            .await?;
        tracing::debug!("fly_stdio: connected, bridging stdin/stdout");
        fly_session(&conn, io::stdin(), io::stdout(), HalfClose::Unsupported).await
    }

    pub async fn close(&self) -> Result<()> {
        self.router.shutdown().await.context("shutting down router")
    }

    pub async fn close_after(
        self,
        fut: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<()> {
        let ret = tokio::spawn(fut).await;
        if let Err(e) = self.close().await {
            eprintln!("{e:#?}");
        }
        match ret {
            Ok(result) => result,
            Err(e) => match e.try_into_panic() {
                Ok(panic) => panic::resume_unwind(panic),
                Err(e) => Err(e.into()),
            },
        }
    }

    pub fn endpoint(&self) -> &Endpoint {
        self.router.endpoint()
    }
}

async fn prepare_pigeon(
    endpoint: Endpoint,
    listener: TcpListener,
    remote: EndpointId,
) -> Result<()> {
    loop {
        match listener.accept().await {
            Ok((tcp_stream, peer_addr)) => {
                tracing::info!("pigeon departing from {peer_addr}");
                let endpoint = endpoint.clone();
                tokio::spawn(async move {
                    if let Err(e) = bridge_connection(tcp_stream, &endpoint, remote).await {
                        tracing::error!("pigeon lost in transit: {e}");
                    }
                });
            }
            Err(err) => {
                tracing::error!("failed to accept connection: {err}");
                return Err(anyhow!(err));
            }
        }
    }
}

/// Runs one ssh session for a local TCP connection.
///
/// # Errors
///
/// Returns an error if the roost cannot be reached. A session that ends with an
/// error, as it does when either side disconnects abruptly, is only logged.
async fn bridge_connection(
    tcp_stream: TcpStream,
    endpoint: &Endpoint,
    remote_id: EndpointId,
) -> anyhow::Result<()> {
    tcp_stream.set_nodelay(true)?;
    tracing::debug!("bridge_connection: connecting to {remote_id}");
    let conn = endpoint.connect(remote_id, PigeonsProtocol::ALPN).await?;
    tracing::debug!("bridge_connection: connected, bridging the TCP stream");
    let (tcp_read, tcp_write) = tcp_stream.into_split();
    // Logged at the level the roost uses for the same event.
    if let Err(err) = fly_session(&conn, tcp_read, tcp_write, HalfClose::Supported).await {
        debug!("pigeon session ended with an error: {err:#}");
    }
    Ok(())
}

/// Runs one ssh session from a local byte stream to the roost over `conn`.
///
/// Opens a stream pair and bridges it with the local stream. After the bridge
/// ends cleanly, waits until the roost has acknowledged all data, then closes
/// `conn`. Closing earlier would discard data still in flight. A dead roost
/// ends the wait through the connection's idle timeout.
pub(crate) async fn fly_session<R, W>(
    conn: &Connection,
    local_read: R,
    local_write: W,
    half_close: HalfClose,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut iroh_send, iroh_recv) = conn.open_bi().await?;
    let result = bridge_streams(
        local_read,
        local_write,
        &mut iroh_send,
        iroh_recv,
        half_close,
    )
    .await;
    // After a reset there is nothing left to deliver. Also, noq does not wake
    // `stopped()` when the peer acknowledges a reset, so the wait would hang.
    if result.is_ok()
        && let Err(err) = iroh_send.stopped().await
    {
        debug!("send stream ended before delivery was confirmed: {err}");
    }
    conn.close(0u32.into(), b"done");
    Ok(result?)
}

/// Whether the local side of a tunnel can end one direction and keep the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HalfClose {
    /// The local writer can be shut down on its own, as a TCP socket can.
    Supported,
    /// The local writer ends only when the process exits, as standard output does.
    ///
    /// The session then ends as soon as the peer has finished sending. The
    /// local side would never learn otherwise that the peer is done, and would
    /// wait for it forever.
    Unsupported,
}

/// Copies data between a local byte stream and an iroh stream pair.
///
/// Each direction ends on its own, and the bridge returns once both have
/// ended. When the local reader ends, `iroh_send` is finished, and when the
/// peer finishes, `local_write` is shut down, while the other direction keeps
/// copying. With [`HalfClose::Unsupported`], the bridge returns as soon as the
/// peer has finished, and finishes `iroh_send` if it is still open.
///
/// Consumes `local_read`, `local_write`, and `iroh_recv` so they are dropped
/// as soon as the bridge ends: the local socket closes immediately, and an
/// unfinished `iroh_recv` sends `STOP_SENDING` to the peer.
///
/// If the peer stops reading, only the upload ends.
///
/// If a direction fails, the bridge returns the error at once, and resets
/// `iroh_send` unless it is already finished. The peer then sees an error
/// rather than a stream that looks complete but is truncated.
///
/// The caller must keep the connection open until the peer has the data.
/// Dropping it closes the connection and discards data still in flight.
pub(crate) async fn bridge_streams<R, W>(
    mut local_read: R,
    mut local_write: W,
    iroh_send: &mut SendStream,
    mut iroh_recv: RecvStream,
    half_close: HalfClose,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut upload_finished = false;
    let result = {
        let upload = async {
            match copy_flush(&mut local_read, iroh_send).await {
                Ok(_) => iroh_send.finish().map_err(io::Error::other)?,
                // The peer's data may still be on the way.
                Err(err) if is_stopped(&err) => {}
                Err(err) => return Err(err),
            }
            upload_finished = true;
            io::Result::Ok(())
        };
        let download = async {
            copy_flush(&mut iroh_recv, &mut local_write).await?;
            local_write.shutdown().await
        };
        match half_close {
            HalfClose::Supported => tokio::try_join!(upload, download).map(|_| ()),
            HalfClose::Unsupported => tokio::select! {
                result = async {
                    upload.await?;
                    future::pending().await
                } => result,
                result = download => result,
            },
        }
    };
    // Both calls fail only if the stream was already reset, which is harmless
    // here.
    match result {
        Ok(()) if !upload_finished => iroh_send.finish().ok(),
        Err(_) if !upload_finished => iroh_send.reset(0u32.into()).ok(),
        _ => None,
    };
    result
}

/// Size of the buffer for each copy direction of a tunnel.
///
/// SSH sends channel data in packets of up to 32 KiB. A larger buffer moves
/// bulk transfers such as scp in fewer reads and writes, which matters most for
/// stdin and stdout: tokio serves each of their reads and writes on a blocking
/// thread.
const COPY_BUF_SIZE: usize = 64 * 1024;

/// Copies data from reader to writer, flushing after every write.
///
/// Unlike `tokio::io::copy`, which buffers before it flushes, this forwards
/// interactive data such as SSH keystrokes immediately.
async fn copy_flush<R, W>(reader: &mut R, writer: &mut W) -> io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // On the heap: an array this size would make every future that holds a
    // copy direction 64 KiB larger.
    let mut buf = vec![0u8; COPY_BUF_SIZE];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(total);
        }
        writer.write_all(&buf[..n]).await?;
        writer.flush().await?;
        total += n as u64;
    }
}

/// Returns whether `err` means the peer stopped reading the stream.
fn is_stopped(err: &io::Error) -> bool {
    err.get_ref()
        .and_then(|err| err.downcast_ref::<WriteError>())
        .is_some_and(|err| matches!(err, WriteError::Stopped(_)))
}

fn iroh_services_api_secret(config: &Config) -> Result<Option<ApiSecret>> {
    if !config.telemetry_enabled.unwrap_or(false) {
        return Ok(None);
    }

    if let Ok(env_secret) = env::var(iroh_services::API_SECRET_ENV_VAR_NAME) {
        match ApiSecret::from_str(&env_secret) {
            Ok(secret) => return Ok(Some(secret)),
            Err(_) => {
                warn!(
                    "{} is defined but not valid",
                    iroh_services::API_SECRET_ENV_VAR_NAME
                );
            }
        }
    }
    // fall back to the embedded API secret, if one exists
    if let Some(build_secret) = option_env!("BUILD_IROH_SERVICES_API_SECRET") {
        match ApiSecret::from_str(build_secret) {
            Ok(secret) => return Ok(Some(secret)),
            Err(_) => {
                warn!("build-embedded API secret is not valid");
            }
        }
    }
    Ok(None)
}
