//! TURN relay transport for native SimpleX audio calls.
//!
//! The public SimpleX relays expose TURN over TLS/TCP while the allocation
//! itself is UDP. Tokio owns TLS stream framing; the TURN state machine
//! consumes decrypted TCP bytes and handles allocation, permissions, and peer packets.

use std::{collections::VecDeque, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use rustls::{ClientConfig, RootCertStore, pki_types::ServerName};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, lookup_host},
    sync::{Mutex as AsyncMutex, mpsc, oneshot},
    time::{Instant, sleep, timeout, timeout_at},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use turn_client_proto::{api::TurnClientApi, tcp::TurnClientTcp};
use turn_client_proto::{
    api::{
        CreatePermissionError, SendError, Transmit, TurnConfig, TurnEvent, TurnPeerData,
        TurnPollRet, TurnRecvRet,
    },
    types::{AddressFamily, Instant as TurnInstant, TransportType, TurnCredentials},
};

const MAX_HOST_BYTES: usize = 253;
const MAX_USERNAME_BYTES: usize = 512;
const MAX_PASSWORD_BYTES: usize = 1024;
const MAX_UDP_PACKET_BYTES: usize = 65_507;
const MAX_WIRE_READ_BYTES: usize = 64 * 1024;
const MAX_PENDING_PACKETS: usize = 32;
const MAX_RESOLVED_ADDRESSES: usize = 8;
const MAX_TRANSMITS_PER_PUMP: usize = 64;
const MAX_QUEUED_SENDS: usize = 32;

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TLS_ALLOCATION_TIMEOUT: Duration = Duration::from_secs(15);
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_WORKER_WAIT: Duration = Duration::from_secs(60);

type PeerPacket = (SocketAddr, Vec<u8>);

/// One relay-only UDP allocation reached through a TLS/TCP TURN connection.
///
/// A single worker owns the sans-I/O TURN state. `send` and `recv` can be
/// called concurrently from separate audio tasks.
#[derive(Clone)]
pub(super) struct Relay {
    commands: mpsc::Sender<RelayCommand>,
    packets: Arc<AsyncMutex<mpsc::Receiver<PeerPacket>>>,
    /// The address allocated on the TURN server for UDP peers.
    addr: SocketAddr,
    base: SocketAddr,
}

struct RelayCommand {
    peer: SocketAddr,
    data: Vec<u8>,
    response: oneshot::Sender<Result<()>>,
}

impl Relay {
    /// Allocate a public TURN UDP relay over a trusted TLS/TCP connection.
    ///
    /// `host` is both the DNS lookup name and the TLS server name, so a
    /// certificate is always verified against the caller-supplied host.
    pub(super) async fn allocate(
        host: &str,
        port: u16,
        username: String,
        password: String,
    ) -> Result<Self> {
        let host = normalized_host(host);
        validate_host(host)?;
        ensure!(port != 0, "simplex_relay_port_missing");
        validate_credentials(&username, &password)?;
        let server_name = trusted_server_name(host)?;

        let mut wire = Transport::connect(host, port, &username, &password, server_name).await?;
        let (addr, pending) = wire.allocate_udp().await?;
        let (commands, command_rx) = mpsc::channel(MAX_QUEUED_SENDS);
        let (packet_tx, packet_rx) = mpsc::channel(MAX_PENDING_PACKETS);
        let base = wire.base;
        zeroclaw_spawn::spawn!(async move {
            if let Err(error) = wire.run(command_rx, packet_tx, pending).await {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_attrs(serde_json::json!({"error": error.to_string()})),
                    "SimpleX relay worker stopped"
                );
            }
        });
        Ok(Self {
            commands,
            packets: Arc::new(AsyncMutex::new(packet_rx)),
            addr,
            base,
        })
    }

    /// The public UDP address allocated by the TURN server.
    pub(super) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The local TCP address used as the ICE base for the relayed candidate.
    pub(super) fn base(&self) -> SocketAddr {
        self.base
    }

    /// Send one bounded UDP datagram to a peer through the allocation.
    pub(super) async fn send(&self, peer: SocketAddr, data: &[u8]) -> Result<()> {
        ensure!(peer.port() != 0, "simplex_relay_peer_port_missing");
        validate_packet_size(data)?;
        let (response, result) = oneshot::channel();
        match self.commands.try_send(RelayCommand {
            peer,
            data: data.to_vec(),
            response,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                return Err(anyhow::Error::msg("simplex_relay_send_queue_full"));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(anyhow::Error::msg("simplex_relay_worker_closed"));
            }
        }
        timeout(SEND_COMMAND_TIMEOUT, result)
            .await
            .context("simplex_relay_send_timeout")?
            .context("simplex_relay_worker_closed")?
    }

    /// Receive one bounded UDP datagram from a peer through the allocation.
    pub(super) async fn recv(&self) -> Result<(SocketAddr, Vec<u8>)> {
        let mut packets = self.packets.lock().await;
        timeout(RECEIVE_TIMEOUT, packets.recv())
            .await
            .context("simplex_relay_receive_timeout")?
            .context("simplex_relay_worker_closed")
    }
}

struct Transport {
    stream: TlsStream<TcpStream>,
    client: TurnClientTcp,
    base: SocketAddr,
    server: SocketAddr,
    clock: std::time::Instant,
}

impl Transport {
    async fn connect(
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        server_name: ServerName<'static>,
    ) -> Result<Self> {
        let mut addresses = timeout(RESOLVE_TIMEOUT, lookup_host((host, port)))
            .await
            .context("simplex_relay_resolve_timeout")?
            .context("simplex_relay_resolve_failed")?;
        let connect_deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut last_error = None;

        for _ in 0..MAX_RESOLVED_ADDRESSES {
            let Some(server) = addresses.next() else {
                break;
            };
            match timeout_at(connect_deadline, TcpStream::connect(server)).await {
                Ok(Ok(stream)) => {
                    stream
                        .set_nodelay(true)
                        .context("simplex_relay_tcp_options_failed")?;
                    let base = stream
                        .local_addr()
                        .context("simplex_relay_local_address_failed")?;
                    let server = stream
                        .peer_addr()
                        .context("simplex_relay_server_address_failed")?;
                    // The SimpleX public TURN candidates are IPv4. The
                    // control connection to the TURN server remains TLS/TCP.
                    let config = turn_config(username, password, AddressFamily::IPV4);
                    let connector = TlsConnector::from(tls_client_config()?);
                    let stream = timeout(
                        TLS_ALLOCATION_TIMEOUT,
                        connector.connect(server_name, stream),
                    )
                    .await
                    .context("simplex_relay_tls_timeout")?
                    .context("simplex_relay_tls_handshake_failed")?;
                    let client = TurnClientTcp::allocate(base, server, config);
                    return Ok(Self {
                        stream,
                        client,
                        base,
                        server,
                        clock: std::time::Instant::now(),
                    });
                }
                Ok(Err(error)) => last_error = Some(error),
                Err(_) => return Err(anyhow::Error::msg("simplex_relay_tcp_connect_timeout")),
            }

            ensure!(
                Instant::now() < connect_deadline,
                "simplex_relay_tcp_connect_timeout"
            );
        }

        match last_error {
            Some(error) => Err(error).context("simplex_relay_tcp_connect_failed"),
            None => Err(anyhow::Error::msg("simplex_relay_resolve_empty")),
        }
    }

    async fn run(
        mut self,
        mut commands: mpsc::Receiver<RelayCommand>,
        packets: mpsc::Sender<PeerPacket>,
        mut pending: VecDeque<PeerPacket>,
    ) -> Result<()> {
        loop {
            let wait = self.pump(&mut pending).await?;
            self.ensure_alive()?;
            self.flush_peer_packets(&packets, &mut pending)?;

            match commands.try_recv() {
                Ok(command) => {
                    self.handle_send_command(command, &mut pending, &packets)
                        .await?;
                    continue;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => return Ok(()),
                Err(mpsc::error::TryRecvError::Empty) => {}
            }

            if wait.is_zero() {
                tokio::task::yield_now().await;
                continue;
            }
            let wait = wait.min(MAX_WORKER_WAIT);
            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else {
                        return Ok(());
                    };
                    self.handle_send_command(command, &mut pending, &packets)
                        .await?;
                }
                result = self.read_once(wait, &mut pending) => {
                    result?;
                }
            }
        }
    }

    async fn handle_send_command(
        &mut self,
        command: RelayCommand,
        pending: &mut VecDeque<PeerPacket>,
        packets: &mpsc::Sender<PeerPacket>,
    ) -> Result<()> {
        match self.send_peer(command.peer, &command.data, pending).await {
            Ok(()) => {
                let _ = command.response.send(Ok(()));
                self.flush_peer_packets(packets, pending)
            }
            Err(error) => {
                let _ = command.response.send(Err(error));
                Err(anyhow::Error::msg("simplex_relay_worker_stopped"))
            }
        }
    }

    async fn send_peer(
        &mut self,
        peer: SocketAddr,
        data: &[u8],
        pending: &mut VecDeque<PeerPacket>,
    ) -> Result<()> {
        self.ensure_alive()?;
        ensure!(
            self.client
                .relayed_addresses()
                .any(|(transport, _)| transport == TransportType::Udp),
            "simplex_relay_allocation_missing"
        );

        self.ensure_permission(peer, pending).await?;

        let operation_deadline = Instant::now() + SEND_TIMEOUT;
        let mut retried_permission = false;
        loop {
            let now = self.now();
            let transmit = match self.client.send_to(TransportType::Udp, peer, data, now) {
                Ok(transmit) => transmit,
                Err(SendError::NoPermission) if !retried_permission => {
                    ensure!(
                        Instant::now() < operation_deadline,
                        "simplex_relay_permission_retry_timeout"
                    );
                    self.request_permission(peer, pending).await?;
                    retried_permission = true;
                    continue;
                }
                Err(error) => return Err(error).context("simplex_relay_send_failed"),
            };

            if let Some(transmit) = transmit {
                let transmit = transmit.build();
                self.write_wire(
                    transmit.transport,
                    transmit.from,
                    transmit.to,
                    &transmit.data,
                )
                .await?;
            }
            self.flush_transmits().await?;
            self.ensure_alive()?;
            return Ok(());
        }
    }

    fn flush_peer_packets(
        &self,
        packets: &mpsc::Sender<PeerPacket>,
        pending: &mut VecDeque<PeerPacket>,
    ) -> Result<()> {
        while let Some(packet) = pending.front() {
            match packets.try_send(packet.clone()) {
                Ok(()) => {
                    pending.pop_front();
                }
                Err(mpsc::error::TrySendError::Full(_)) => return Ok(()),
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(anyhow::Error::msg("simplex_relay_receive_closed"));
                }
            }
        }
        Ok(())
    }

    async fn allocate_udp(&mut self) -> Result<(SocketAddr, VecDeque<PeerPacket>)> {
        let deadline = Instant::now() + TLS_ALLOCATION_TIMEOUT;
        let mut pending = VecDeque::new();

        loop {
            let wait = self.pump(&mut pending).await?;
            while let Some(event) = self.client.poll_event() {
                match event {
                    TurnEvent::AllocationCreated(TransportType::Udp, addr) => {
                        return Ok((addr, pending));
                    }
                    TurnEvent::AllocationCreated(TransportType::Tcp, _) => {
                        return Err(anyhow::Error::msg(
                            "simplex_relay_tcp_allocation_unsupported",
                        ));
                    }
                    TurnEvent::AllocationCreateFailed(_) => {
                        return Err(anyhow::Error::msg("simplex_relay_allocation_rejected"));
                    }
                    _ => {}
                }
            }

            ensure!(
                Instant::now() < deadline,
                "simplex_relay_allocation_timeout"
            );
            let wait = wait.min(deadline.saturating_duration_since(Instant::now()));
            if wait.is_zero() {
                tokio::task::yield_now().await;
            } else {
                self.read_once(wait, &mut pending).await?;
            }
        }
    }

    fn now(&self) -> TurnInstant {
        TurnInstant::from_std(self.clock)
    }

    async fn pump(&mut self, pending: &mut VecDeque<PeerPacket>) -> Result<Duration> {
        let wait = match self.client.poll(self.now()) {
            TurnPollRet::WaitUntil(until) => until.duration_since(self.now()),
            TurnPollRet::Closed => {
                return Err(anyhow::Error::msg("simplex_relay_connection_closed"));
            }
            TurnPollRet::AllocateTcpSocket { .. } | TurnPollRet::TcpClose { .. } => {
                return Err(anyhow::Error::msg(
                    "simplex_relay_tcp_allocation_unsupported",
                ));
            }
        };
        self.flush_transmits().await?;
        self.drain_packets(pending)?;
        Ok(wait)
    }

    async fn read_once(
        &mut self,
        wait: Duration,
        pending: &mut VecDeque<PeerPacket>,
    ) -> Result<()> {
        let mut buffer = vec![0; MAX_WIRE_READ_BYTES];
        tokio::select! {
            read = self.stream.read(&mut buffer) => {
                let read = read.context("simplex_relay_read_failed")?;
                ensure!(read != 0, "simplex_relay_connection_closed");
                self.feed_incoming(&buffer[..read], pending)?;
                self.drain_packets(pending)?;
                Ok(())
            }
            _ = sleep(wait) => Ok(()),
        }
    }

    fn feed_incoming(&mut self, data: &[u8], pending: &mut VecDeque<PeerPacket>) -> Result<()> {
        let transmit = Transmit::new(data, TransportType::Tcp, self.server, self.base);
        match self.client.recv(transmit, self.now()) {
            TurnRecvRet::Handled => Ok(()),
            TurnRecvRet::PeerData(data) => queue_packet(pending, data),
            TurnRecvRet::PeerIcmp { .. } => Ok(()),
            TurnRecvRet::Ignored(_) => Err(anyhow::Error::msg("simplex_relay_packet_ignored")),
        }
    }

    async fn ensure_permission(
        &mut self,
        peer: SocketAddr,
        pending: &mut VecDeque<PeerPacket>,
    ) -> Result<()> {
        self.pump(pending).await?;
        self.ensure_alive()?;
        if self.client.have_permission(TransportType::Udp, peer.ip()) {
            return Ok(());
        }
        self.request_permission(peer, pending).await
    }

    async fn request_permission(
        &mut self,
        peer: SocketAddr,
        pending: &mut VecDeque<PeerPacket>,
    ) -> Result<()> {
        match self
            .client
            .create_permission(TransportType::Udp, peer.ip(), self.now())
        {
            Ok(()) | Err(CreatePermissionError::AlreadyExists) => {}
            Err(error) => {
                return Err(error).context("simplex_relay_permission_failed");
            }
        }
        self.flush_transmits().await?;

        let deadline = Instant::now() + PERMISSION_TIMEOUT;
        loop {
            let wait = self.pump(pending).await?;
            if self.permission_event(peer)? {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "simplex_relay_permission_timeout"
            );
            let wait = wait.min(deadline.saturating_duration_since(Instant::now()));
            if wait.is_zero() {
                tokio::task::yield_now().await;
            } else {
                self.read_once(wait, pending).await?;
            }
        }
    }

    fn permission_event(&mut self, peer: SocketAddr) -> Result<bool> {
        let mut created = false;
        while let Some(event) = self.client.poll_event() {
            match event {
                TurnEvent::PermissionCreated(TransportType::Udp, ip) if ip == peer.ip() => {
                    created = true;
                }
                TurnEvent::PermissionCreateFailed(TransportType::Udp, ip) if ip == peer.ip() => {
                    return Err(anyhow::Error::msg("simplex_relay_permission_rejected"));
                }
                TurnEvent::ChannelCreated(TransportType::Udp, addr) if addr == peer => {
                    created = true;
                }
                TurnEvent::ChannelCreateFailed(TransportType::Udp, addr) if addr == peer => {
                    return Err(anyhow::Error::msg("simplex_relay_channel_rejected"));
                }
                TurnEvent::AllocationCreateFailed(_) => {
                    return Err(anyhow::Error::msg("simplex_relay_allocation_rejected"));
                }
                _ => {}
            }
        }
        Ok(created || self.client.have_permission(TransportType::Udp, peer.ip()))
    }

    fn ensure_alive(&mut self) -> Result<()> {
        while let Some(event) = self.client.poll_event() {
            if matches!(event, TurnEvent::AllocationCreateFailed(_)) {
                return Err(anyhow::Error::msg("simplex_relay_allocation_rejected"));
            }
        }
        Ok(())
    }

    fn drain_packets(&mut self, pending: &mut VecDeque<PeerPacket>) -> Result<()> {
        while let Some(data) = self.client.poll_recv(self.now()) {
            queue_packet(pending, data)?;
        }
        Ok(())
    }

    async fn flush_transmits(&mut self) -> Result<()> {
        for _ in 0..MAX_TRANSMITS_PER_PUMP {
            let now = self.now();
            let Some(transmit) = self.client.poll_transmit(now) else {
                return Ok(());
            };
            self.write_wire(
                transmit.transport,
                transmit.from,
                transmit.to,
                transmit.data.as_ref(),
            )
            .await?;
        }
        let now = self.now();
        if self.client.poll_transmit(now).is_some() {
            Err(anyhow::Error::msg("simplex_relay_transmit_burst_limit"))
        } else {
            Ok(())
        }
    }

    async fn write_wire(
        &mut self,
        transport: TransportType,
        from: SocketAddr,
        to: SocketAddr,
        data: &[u8],
    ) -> Result<()> {
        ensure!(
            transport == TransportType::Tcp,
            "simplex_relay_wire_transport_invalid"
        );
        ensure!(from == self.base, "simplex_relay_wire_source_invalid");
        ensure!(to == self.server, "simplex_relay_wire_destination_invalid");
        timeout(WRITE_TIMEOUT, self.stream.write_all(data))
            .await
            .context("simplex_relay_write_timeout")?
            .context("simplex_relay_write_failed")
    }
}

fn queue_packet<T: AsRef<[u8]> + core::fmt::Debug>(
    pending: &mut VecDeque<PeerPacket>,
    packet: TurnPeerData<T>,
) -> Result<()> {
    ensure!(
        packet.transport == TransportType::Udp,
        "simplex_relay_peer_transport_invalid"
    );
    validate_packet_size(packet.data())?;
    enqueue_peer_packet(pending, (packet.peer, packet.data().to_vec()));
    Ok(())
}

fn enqueue_peer_packet(pending: &mut VecDeque<PeerPacket>, packet: PeerPacket) {
    // UDP media is time sensitive. Under backpressure, keep the latest
    // datagrams instead of closing the TURN allocation over a receive burst.
    if pending.len() == MAX_PENDING_PACKETS {
        pending.pop_front();
    }
    pending.push_back(packet);
}

fn normalized_host(host: &str) -> &str {
    let host = host.trim().trim_end_matches('.');
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

fn validate_host(host: &str) -> Result<()> {
    ensure!(!host.is_empty(), "simplex_relay_host_missing");
    ensure!(host.len() <= MAX_HOST_BYTES, "simplex_relay_host_too_long");
    ensure!(
        !host
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control()),
        "simplex_relay_host_invalid"
    );
    trusted_server_name(host)?;
    Ok(())
}

fn validate_credentials(username: &str, password: &str) -> Result<()> {
    ensure!(!username.is_empty(), "simplex_relay_username_missing");
    ensure!(
        username.len() <= MAX_USERNAME_BYTES,
        "simplex_relay_username_too_long"
    );
    ensure!(!password.is_empty(), "simplex_relay_password_missing");
    ensure!(
        password.len() <= MAX_PASSWORD_BYTES,
        "simplex_relay_password_too_long"
    );
    Ok(())
}

fn validate_packet_size(data: &[u8]) -> Result<()> {
    ensure!(
        data.len() <= MAX_UDP_PACKET_BYTES,
        "simplex_relay_packet_too_large"
    );
    Ok(())
}

fn trusted_server_name(host: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(host.to_owned()).context("simplex_relay_server_name_invalid")
}

fn turn_config(username: &str, password: &str, family: AddressFamily) -> TurnConfig {
    let credentials = TurnCredentials::new(username, password);
    let mut config = TurnConfig::new(credentials);
    config.set_allocation_transport(TransportType::Udp);
    config.set_address_family(family);
    config.set_request_retransmits(
        Duration::from_secs(1),
        Duration::from_secs(2),
        3,
        Duration::from_secs(3),
    );
    config
}

fn tls_client_config() -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    ensure!(!roots.is_empty(), "simplex_relay_tls_roots_missing");

    let builder =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .context("simplex_relay_tls_versions_invalid")?;
    Ok(Arc::new(
        builder.with_root_certificates(roots).with_no_client_auth(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receive_burst_keeps_latest_packets_in_order() {
        let mut pending = VecDeque::new();
        let peer = "127.0.0.1:9000".parse().unwrap();
        for ordinal in 0..MAX_PENDING_PACKETS + 5 {
            enqueue_peer_packet(&mut pending, (peer, vec![ordinal as u8]));
        }
        assert_eq!(pending.len(), MAX_PENDING_PACKETS);
        assert!(
            pending
                .into_iter()
                .zip(5..)
                .all(|((source, data), ordinal)| { source == peer && data == [ordinal as u8] })
        );
    }

    #[test]
    fn validates_public_relay_inputs_without_echoing_credentials() {
        assert!(validate_host("turn.example.com").is_ok());
        assert!(validate_host("").is_err());
        assert!(validate_host("turn.example.com trailing").is_err());
        assert!(validate_credentials("user", "password").is_ok());
        assert!(validate_credentials("", "password").is_err());
        assert!(validate_credentials("user", "").is_err());

        let secret = "do-not-leak-this-password";
        let error = validate_credentials("user", &secret.repeat(MAX_PASSWORD_BYTES))
            .unwrap_err()
            .to_string();
        assert_eq!(error, "simplex_relay_password_too_long");
        assert!(!error.contains(secret));
    }

    #[test]
    fn normalizes_dns_and_ip_server_names() {
        assert_eq!(normalized_host(" turn.example.com. "), "turn.example.com");
        assert_eq!(normalized_host("[2001:db8::1]"), "2001:db8::1");
        assert!(trusted_server_name(normalized_host("turn.example.com")).is_ok());
        assert!(trusted_server_name(normalized_host("2001:db8::1")).is_ok());
    }

    #[test]
    fn requests_udp_allocation_with_bounded_retransmission() {
        let config = turn_config("user", "password", AddressFamily::IPV4);
        assert_eq!(config.allocation_transport(), TransportType::Udp);
        assert_eq!(config.address_families(), &[AddressFamily::IPV4]);
        assert_eq!(config.credentials().username(), "user");
        assert_eq!(config.credentials().password(), "password");
    }

    #[test]
    fn enforces_udp_packet_bound() {
        assert!(validate_packet_size(&vec![0; MAX_UDP_PACKET_BYTES]).is_ok());
        assert!(validate_packet_size(&vec![0; MAX_UDP_PACKET_BYTES + 1]).is_err());
    }

    #[tokio::test]
    #[ignore = "requires SIMPLEX_TURN_TEST_HOST, SIMPLEX_TURN_TEST_USERNAME, and SIMPLEX_TURN_TEST_PASSWORD"]
    async fn public_turn_allocates_and_exchanges_udp() {
        let host = std::env::var("SIMPLEX_TURN_TEST_HOST").expect("test TURN host");
        let port = std::env::var("SIMPLEX_TURN_TEST_PORT")
            .expect("test TURN port")
            .parse()
            .expect("valid test TURN port");
        let username = std::env::var("SIMPLEX_TURN_TEST_USERNAME").expect("test TURN username");
        let password = std::env::var("SIMPLEX_TURN_TEST_PASSWORD").expect("test TURN password");

        let first = Relay::allocate(&host, port, username.clone(), password.clone())
            .await
            .expect("first allocation");
        let second = Relay::allocate(&host, port, username, password)
            .await
            .expect("second allocation");

        first
            .send(second.addr(), b"relay probe one")
            .await
            .expect("first permission and send");
        second
            .send(first.addr(), b"relay probe two")
            .await
            .expect("second permission and send");
        // Probe one opens the first allocation's permission. It may reach
        // the second allocation if its permission is installed in time.
        // Check delivery in the reverse direction, where no warm-up packet
        // can race the assertion.
        let (peer, packet) = first.recv().await.expect("first relayed packet");
        assert_eq!(peer, second.addr());
        assert_eq!(packet, b"relay probe two");

        let receiver = first.clone();
        let receiving = zeroclaw_spawn::spawn!(async move { receiver.recv().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        second
            .send(first.addr(), b"relay probe three")
            .await
            .expect("send while receive is pending");

        let (peer, packet) = timeout(Duration::from_secs(10), receiving)
            .await
            .expect("receive task timeout")
            .expect("receive task join")
            .expect("second relayed packet");
        assert_eq!(peer, second.addr());
        assert_eq!(packet, b"relay probe three");
    }
}
