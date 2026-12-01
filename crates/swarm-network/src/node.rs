use crate::{
    admission::{
        application_connection_allowed, auth_challenge_expired, primary_connection_limits, AdmissionController,
    },
    build_peer_hello_proof,
    game_route_control::{
        GameRouteControlEvent, GameRouteControlRequestV1, GameRouteControlResponseV1, GameRouteRefusalV1,
        GameRouteRpcClient, GameRouteRpcCommand, GameRouteRpcError, GAME_ROUTE_CONTROL_EVENT_QUEUE,
        GAME_ROUTE_CONTROL_MAX_OUTSTANDING, GAME_ROUTE_CONTROL_MAX_REQUESTS_PER_WINDOW,
        GAME_ROUTE_CONTROL_MAX_REQUEST_BYTES, GAME_ROUTE_CONTROL_MAX_RESPONSE_BYTES, GAME_ROUTE_CONTROL_PROTOCOL,
    },
    verify_peer_hello, verify_peer_hello_proof,
    wire::WireRequest,
    wire::WireResponse,
    ConnectivityDiagnosticsV1, ConnectivityIssueKindV1, ConnectivityIssueV1, NatStatusV1,
};
use anyhow::{anyhow, Context, Result};
use ed25519_dalek::SigningKey;
use futures::StreamExt;
use libp2p::multiaddr::Protocol;
use libp2p::{
    autonat, connection_limits, dcutr, identify,
    identity::Keypair,
    kad::{self, store::MemoryStore},
    mdns, noise, ping, relay,
    request_response::{self, cbor, ProtocolSupport},
    swarm::{dial_opts::DialOpts, ConnectionId, NetworkBehaviour, SwarmEvent},
    tcp, yamux, Multiaddr, PeerId as TransportPeerId, StreamProtocol, Swarm, SwarmBuilder,
};
use libp2p_stream as stream;
use rand_core::{OsRng, RngCore};
use std::{
    collections::{HashMap, HashSet},
    env,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use swarm_protocol::{PeerHelloV1, PeerId, PROTOCOL_VERSION};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

pub const WIRE_PROTOCOL: &str = "/swarmcraft/1";
pub const BOOTSTRAP_ENV: &str = "SWARMCRAFT_BOOTSTRAP";
pub const RELAY_ENV: &str = "SWARMCRAFT_RELAY";
// Both endpoints must select the same physical connection on simultaneous
// dials. Retry receiver challenges only inside their original deadline.
const AUTH_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const MAX_AUTH_CHALLENGE_ATTEMPTS: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingAuthChallenge {
    connection: ConnectionId,
    nonce: [u8; 32],
    started: Instant,
    last_sent: Instant,
    attempts: u8,
}

impl PendingAuthChallenge {
    fn retry_due(&self, now: Instant) -> bool {
        !auth_challenge_expired(self.started, now)
            && self.attempts < MAX_AUTH_CHALLENGE_ATTEMPTS
            && now.saturating_duration_since(self.last_sent) >= AUTH_RETRY_INTERVAL
    }
}

fn prefer_new_application_connection(
    local: TransportPeerId,
    peer: TransportPeerId,
    old_is_dialer: bool,
    new_is_dialer: bool,
    old_path: ConnectionPathKind,
    new_path: ConnectionPathKind,
) -> bool {
    if old_path != new_path {
        return new_path == ConnectionPathKind::DirectApplication;
    }
    // Keep the same connection at both endpoints for opposing directions.
    // Same-direction replacements (including hard restarts) prefer the new one.
    old_is_dialer == new_is_dialer || new_is_dialer == (local < peer)
}

const GAME_ROUTE_CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const GAME_ROUTE_CONTROL_BUDGET_WINDOW: Duration = Duration::from_secs(2);

// libp2p-swarm-derive 0.36.0 emits unreachable code for an uninhabited
// connection_limits event on Rust 1.100. Only the generated behaviour lives
// under this lint scope; all actual transport/discovery logic remains subject
// to strict workspace Clippy (-D warnings).
#[allow(unreachable_code)]
mod generated_behaviour {
    use super::*;

    #[derive(NetworkBehaviour)]
    pub(super) struct Behaviour {
        // Reject over-limit connections before stateful handlers register
        // them. A denied connection never receives ConnectionClosed.
        pub(super) limits: connection_limits::Behaviour,
        pub(super) request_response: cbor::Behaviour<WireRequest, WireResponse>,
        pub(super) game_route_control: cbor::Behaviour<GameRouteControlRequestV1, GameRouteControlResponseV1>,
        pub(super) game_stream: stream::Behaviour,
        pub(super) mdns: mdns::tokio::Behaviour,
        pub(super) identify: identify::Behaviour,
        pub(super) ping: ping::Behaviour,
        pub(super) kad: kad::Behaviour<MemoryStore>,
        pub(super) relay_client: relay::client::Behaviour,
        pub(super) dcutr: dcutr::Behaviour,
        pub(super) auto_nat: autonat::Behaviour,
    }
}
use generated_behaviour::{Behaviour, BehaviourEvent};

#[derive(Debug)]
pub enum NetworkEvent {
    Listening {
        address: Multiaddr,
    },
    Discovered {
        transport_peer: TransportPeerId,
        address: Multiaddr,
    },
    Connected {
        transport_peer: TransportPeerId,
    },
    Disconnected {
        transport_peer: TransportPeerId,
    },
    Authenticated {
        transport_peer: TransportPeerId,
        application_peer: PeerId,
    },
    InboundRequest {
        transport_peer: TransportPeerId,
        request: WireRequest,
        channel: request_response::ResponseChannel<WireResponse>,
    },
    Response {
        transport_peer: TransportPeerId,
        request_id: request_response::OutboundRequestId,
        response: WireResponse,
    },
    OutboundFailure {
        transport_peer: TransportPeerId,
        request_id: request_response::OutboundRequestId,
        error: String,
    },
}

struct PendingGameRouteControl {
    peer: TransportPeerId,
    connection_id: ConnectionId,
    request: GameRouteControlRequestV1,
    issued_at: Instant,
    rpc_reply: Option<oneshot::Sender<std::result::Result<GameRouteControlResponseV1, GameRouteRpcError>>>,
}

#[derive(Debug, Clone)]
struct RelayFallbackPlan {
    relay_address: Multiaddr,
    attempted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionPathKind {
    DirectApplication,
    RelayedApplication,
    BootstrapInfrastructure,
    RelayInfrastructure,
}

pub struct SwarmNode {
    swarm: Swarm<Behaviour>,
    local_hello: PeerHelloV1,
    application_signing_key: SigningKey,
    authenticated: HashMap<TransportPeerId, (PeerId, ConnectionId, Vec<String>)>,
    game_authenticated: Arc<RwLock<HashMap<TransportPeerId, PeerId>>>,
    game_activity: crate::game_transport::GameTrafficActivity,
    pending_game_route: HashMap<request_response::OutboundRequestId, PendingGameRouteControl>,
    game_route_budgets: HashMap<TransportPeerId, (Instant, u32)>,
    game_route_events_tx: mpsc::Sender<GameRouteControlEvent>,
    game_route_events_rx: Option<mpsc::Receiver<GameRouteControlEvent>>,
    game_route_rpc_tx: mpsc::Sender<GameRouteRpcCommand>,
    game_route_rpc_rx: mpsc::Receiver<GameRouteRpcCommand>,
    pending_challenges: HashMap<TransportPeerId, PendingAuthChallenge>,
    application_connections: HashMap<TransportPeerId, HashMap<ConnectionId, bool>>,
    active_connections: HashMap<TransportPeerId, ConnectionId>,
    connection_counts: HashMap<TransportPeerId, usize>,
    connection_paths: HashMap<ConnectionId, ConnectionPathKind>,
    bootstrap_peers: HashSet<TransportPeerId>,
    relay_peers: HashSet<TransportPeerId>,
    relay_fallbacks: HashMap<TransportPeerId, RelayFallbackPlan>,
    diagnostics: ConnectivityDiagnosticsV1,
    admission: AdmissionController,
}

impl SwarmNode {
    pub fn new(transport_key: Keypair, local_hello: PeerHelloV1, application_signing_key: SigningKey) -> Result<Self> {
        verify_peer_hello(&local_hello).context("local peer hello must be valid before networking starts")?;

        let local_peer = transport_key.public().to_peer_id();
        let self_test =
            build_peer_hello_proof(&local_hello, &application_signing_key, [0; 32], &local_peer, &local_peer)?;
        verify_peer_hello_proof(&self_test, [0; 32], &local_peer, &local_peer)
            .context("application signing key must match the local PeerHello")?;
        // CBOR represents Vec<u8> as up to two bytes per element. Keep the
        // existing 1 MiB limit plus bounded envelope overhead for a maximum
        // sized targeted signed historical proof offer.
        let request_response = request_response::Behaviour::with_codec(
            cbor::codec::Codec::<WireRequest, WireResponse>::default()
                .set_request_size_maximum(2 * swarm_protocol::MAX_REPLAY_PROOF_BYTES as u64 + 1024),
            [(StreamProtocol::new(WIRE_PROTOCOL), ProtocolSupport::Full)],
            request_response::Config::default()
                .with_request_timeout(Duration::from_secs(30))
                .with_max_concurrent_streams(128),
        );
        // Separate from snapshot messages and with independent resource bounds.
        let game_route_control = request_response::Behaviour::with_codec(
            cbor::codec::Codec::<GameRouteControlRequestV1, GameRouteControlResponseV1>::default()
                .set_request_size_maximum(GAME_ROUTE_CONTROL_MAX_REQUEST_BYTES)
                .set_response_size_maximum(GAME_ROUTE_CONTROL_MAX_RESPONSE_BYTES),
            [(StreamProtocol::new(GAME_ROUTE_CONTROL_PROTOCOL), ProtocolSupport::Full)],
            request_response::Config::default()
                .with_request_timeout(GAME_ROUTE_CONTROL_TIMEOUT)
                .with_max_concurrent_streams(16),
        );
        let mdns =
            mdns::tokio::Behaviour::new(mdns::Config::default(), local_peer).context("failed to initialize mDNS")?;
        let identify =
            identify::Behaviour::new(identify::Config::new(WIRE_PROTOCOL.to_owned(), transport_key.public()));
        let mut kad_config = kad::Config::default();
        kad_config.set_query_timeout(Duration::from_secs(30));
        let kad = kad::Behaviour::with_config(local_peer, MemoryStore::new(local_peer), kad_config);
        let dcutr = dcutr::Behaviour::new(local_peer);
        let auto_nat = autonat::Behaviour::new(
            local_peer,
            autonat::Config {
                retry_interval: Duration::from_secs(15),
                refresh_interval: Duration::from_secs(60),
                boot_delay: Duration::from_secs(5),
                ..Default::default()
            },
        );

        let swarm = SwarmBuilder::with_existing_identity(transport_key)
            .with_tokio()
            .with_tcp(tcp::Config::default().nodelay(true), noise::Config::new, yamux::Config::default)?
            .with_quic()
            .with_dns()?
            .with_relay_client(noise::Config::new, yamux::Config::default)?
            .with_behaviour(move |_, relay_client| Behaviour {
                request_response,
                game_route_control,
                game_stream: stream::Behaviour::new(),
                mdns,
                identify,
                ping: ping::Behaviour::default(),
                kad,
                relay_client,
                dcutr,
                auto_nat,
                limits: connection_limits::Behaviour::new(primary_connection_limits()),
            })?
            .build();

        let (game_route_events_tx, game_route_events_rx) = mpsc::channel(GAME_ROUTE_CONTROL_EVENT_QUEUE);
        let (game_route_rpc_tx, game_route_rpc_rx) = mpsc::channel(GAME_ROUTE_CONTROL_MAX_OUTSTANDING);
        let mut node = Self {
            swarm,
            local_hello,
            application_signing_key,
            authenticated: HashMap::new(),
            game_authenticated: Arc::new(RwLock::new(HashMap::new())),
            game_activity: crate::game_transport::GameTrafficActivity::default(),
            pending_game_route: HashMap::new(),
            game_route_budgets: HashMap::new(),
            game_route_events_tx,
            game_route_events_rx: Some(game_route_events_rx),
            game_route_rpc_tx,
            game_route_rpc_rx,
            pending_challenges: HashMap::new(),
            application_connections: HashMap::new(),
            active_connections: HashMap::new(),
            connection_counts: HashMap::new(),
            connection_paths: HashMap::new(),
            bootstrap_peers: HashSet::new(),
            relay_peers: HashSet::new(),
            relay_fallbacks: HashMap::new(),
            diagnostics: ConnectivityDiagnosticsV1::default(),
            admission: AdmissionController::new(),
        };
        node.configure_from_environment()?;
        Ok(node)
    }

    pub fn local_transport_peer_id(&self) -> TransportPeerId {
        *self.swarm.local_peer_id()
    }

    pub fn application_peer(&self, transport_peer: &TransportPeerId) -> Option<PeerId> {
        self.authenticated.get(transport_peer).map(|(peer, _, _)| *peer)
    }

    /// Feature hints are taken only from the current connection-bound
    /// signed PeerHello; they are not membership or authority evidence.
    pub fn application_supports(&self, transport_peer: &TransportPeerId, capability: &str) -> bool {
        self.authenticated
            .get(transport_peer)
            .is_some_and(|(_, _, capabilities)| capabilities.iter().any(|value| value == capability))
    }

    /// Dedicated Noise-authenticated libp2p substreams. Transport identity
    /// does NOT authorize a Minecraft route; recipients must validate fresh
    /// canonical state and application membership before accepting streams.
    pub fn game_traffic_activity(&self) -> crate::game_transport::GameTrafficActivity {
        self.game_activity.clone()
    }

    pub fn game_traffic_active(&self) -> bool {
        self.game_activity.active()
    }

    pub fn game_stream_control(&self) -> stream::Control {
        self.swarm.behaviour().game_stream.new_control()
    }

    /// Read-only dynamic application-authentication registry for stream
    /// handlers. Revoked/rotated connections are removed before new admission.
    /// The receiver must STILL verify canonical world membership separately.
    pub fn game_authenticated_peers(&self) -> Arc<RwLock<HashMap<TransportPeerId, PeerId>>> {
        Arc::clone(&self.game_authenticated)
    }

    /// At most one game-route controller can subscribe. The network driver
    /// MUST keep polling next_event() and drain this receiver concurrently.
    /// Without a subscriber, all route offers/challenges fail closed; the
    /// existing replication daemon remains compatible and unchanged.
    pub fn take_game_route_control_events(&mut self) -> Option<mpsc::Receiver<GameRouteControlEvent>> {
        self.game_route_events_rx.take()
    }

    /// Clone this into a concurrent gateway resolver while the daemon owns
    /// SwarmNode. The connection-bound identity and bounds are enforced by
    /// the node, not by callers of this mailbox.
    pub fn game_route_rpc_client(&self) -> GameRouteRpcClient {
        GameRouteRpcClient { sender: self.game_route_rpc_tx.clone() }
    }

    pub fn connectivity_diagnostics(&self) -> ConnectivityDiagnosticsV1 {
        self.diagnostics.clone()
    }

    pub fn listen(&mut self, address: Multiaddr) -> Result<()> {
        self.swarm.listen_on(address).map(|_| ()).context("failed to listen")
    }

    pub fn dial(&mut self, address: Multiaddr) -> Result<()> {
        // Identity-bearing hints must participate in libp2p's known-peer
        // dial coalescing. Unknown-peer dials bypass the peer condition and
        // can repeatedly replace an authenticated connection during restart.
        let options = if let Some(peer) = transport_peer_from_address(&address) {
            self.swarm.behaviour_mut().kad.add_address(&peer, address.clone());
            DialOpts::peer_id(peer).addresses(vec![address.clone()]).build()
        } else {
            DialOpts::unknown_peer_id().address(address.clone()).build()
        };
        if let Err(error) = self.swarm.dial(options) {
            if matches!(error, libp2p::swarm::DialError::DialPeerConditionFalse(_)) {
                return Ok(());
            }
            self.record_issue(
                ConnectivityIssueKindV1::DirectDialFailed,
                transport_peer_from_address(&address),
                Some(&address),
                error.to_string(),
            );
            return Err(error).context("failed to dial peer");
        }
        Ok(())
    }

    pub fn dial_known_peer(&mut self, peer: TransportPeerId, address: Multiaddr) -> Result<()> {
        self.swarm.behaviour_mut().kad.add_address(&peer, address.clone());
        let options = DialOpts::peer_id(peer).addresses(vec![address.clone()]).build();
        if let Err(error) = self.swarm.dial(options) {
            self.record_issue(ConnectivityIssueKindV1::DirectDialFailed, Some(peer), Some(&address), error.to_string());
            return Err(error).context("failed to dial known peer");
        }
        Ok(())
    }

    /// Prefer direct addresses and make at most one relay fallback attempt if the
    /// direct dial fails. Calling this method again replaces the prior dial plan.
    pub fn dial_with_relay_fallback(
        &mut self,
        remote_peer: TransportPeerId,
        direct_addresses: Vec<Multiaddr>,
        relay_peer: TransportPeerId,
        relay_address: Multiaddr,
    ) -> Result<()> {
        let relay_base = ensure_peer_suffix(relay_address, relay_peer);
        let relay_circuit = relay_base.clone().with(Protocol::P2pCircuit).with(Protocol::P2p(remote_peer));
        self.relay_peers.insert(relay_peer);
        self.diagnostics.record_relay_configured(relay_base.to_string(), self.relay_peers.len());
        self.swarm.behaviour_mut().kad.add_address(&relay_peer, relay_base.clone());
        self.swarm.behaviour_mut().auto_nat.add_server(relay_peer, Some(relay_base));
        self.relay_fallbacks.insert(remote_peer, RelayFallbackPlan { relay_address: relay_circuit, attempted: false });

        let direct_addresses: Vec<_> = direct_addresses
            .into_iter()
            .filter(|address| !address.iter().any(|protocol| matches!(protocol, Protocol::P2pCircuit)))
            .collect();

        if direct_addresses.is_empty() {
            self.record_issue(
                ConnectivityIssueKindV1::DirectDialFailed,
                Some(remote_peer),
                None,
                "no direct address is available; relay fallback is required",
            );
            self.try_relay_fallback(remote_peer)?;
            return Ok(());
        }

        for address in &direct_addresses {
            self.swarm.behaviour_mut().kad.add_address(&remote_peer, address.clone());
        }
        let options = DialOpts::peer_id(remote_peer).addresses(direct_addresses).build();
        if let Err(error) = self.swarm.dial(options) {
            self.record_issue(ConnectivityIssueKindV1::DirectDialFailed, Some(remote_peer), None, error.to_string());
            self.try_relay_fallback(remote_peer)?;
        }
        Ok(())
    }

    pub fn add_bootstrap_peer(&mut self, peer: TransportPeerId, address: Multiaddr) {
        self.bootstrap_peers.insert(peer);
        self.diagnostics.record_bootstrap_configured(self.bootstrap_peers.len());
        self.swarm.behaviour_mut().kad.add_address(&peer, address);
    }

    pub fn add_bootstrap_address(&mut self, address: Multiaddr) -> Result<TransportPeerId> {
        let Some(peer) = transport_peer_from_address(&address) else {
            self.record_issue(
                ConnectivityIssueKindV1::InvalidAddress,
                None,
                Some(&address),
                "bootstrap address must contain /p2p/<peer-id>",
            );
            return Err(anyhow!("bootstrap address must contain /p2p/<peer-id>"));
        };
        self.add_bootstrap_peer(peer, address.clone());
        if !self.swarm.is_connected(&peer) {
            if let Err(error) = self.swarm.dial(address.clone()) {
                self.record_issue(
                    ConnectivityIssueKindV1::BootstrapUnavailable,
                    Some(peer),
                    Some(&address),
                    error.to_string(),
                );
                return Err(error).context("failed to dial bootstrap peer");
            }
        }
        Ok(peer)
    }

    pub fn bootstrap(&mut self) -> Result<()> {
        match self.swarm.behaviour_mut().kad.bootstrap() {
            Ok(_) => Ok(()),
            Err(error) => {
                self.record_issue(ConnectivityIssueKindV1::BootstrapUnavailable, None, None, error.to_string());
                Err(error).context("Kademlia bootstrap failed")
            }
        }
    }

    pub fn configure_relay(&mut self, relay_peer: TransportPeerId, relay_address: Multiaddr) -> Result<()> {
        let relay_address = ensure_peer_suffix(relay_address, relay_peer);
        self.relay_peers.insert(relay_peer);
        self.diagnostics.record_relay_configured(relay_address.to_string(), self.relay_peers.len());
        self.swarm.behaviour_mut().kad.add_address(&relay_peer, relay_address.clone());
        self.swarm.behaviour_mut().auto_nat.add_server(relay_peer, Some(relay_address.clone()));
        // libp2p's relay-client listener dials the relay itself when needed
        // and binds its reservation to THAT exact connection ID. Dialling
        // here as well starts two concurrent connections; connection
        // replacement can then invalidate the listener's pending reservation
        // before it receives a usable /p2p-circuit address.
        self.swarm
            .listen_on(relay_address.with(Protocol::P2pCircuit))
            .map(|_| ())
            .context("failed to request relay reservation")
    }

    pub fn configure_relay_address(&mut self, address: Multiaddr) -> Result<TransportPeerId> {
        let Some(peer) = transport_peer_from_address(&address) else {
            self.record_issue(
                ConnectivityIssueKindV1::InvalidAddress,
                None,
                Some(&address),
                "relay address must contain /p2p/<peer-id>",
            );
            return Err(anyhow!("relay address must contain /p2p/<peer-id>"));
        };
        self.configure_relay(peer, address)?;
        Ok(peer)
    }

    pub fn dial_via_relay(
        &mut self,
        relay_peer: TransportPeerId,
        relay_address: Multiaddr,
        remote_peer: TransportPeerId,
    ) -> Result<()> {
        let relay_base = ensure_peer_suffix(relay_address, relay_peer);
        self.relay_peers.insert(relay_peer);
        self.diagnostics.record_relay_configured(relay_base.to_string(), self.relay_peers.len());
        let address = relay_base.with(Protocol::P2pCircuit).with(Protocol::P2p(remote_peer));
        if let Err(error) = self.swarm.dial(address.clone()) {
            self.record_issue(
                ConnectivityIssueKindV1::RelayUnavailable,
                Some(remote_peer),
                Some(&address),
                error.to_string(),
            );
            return Err(error).context("failed to dial peer through relay");
        }
        Ok(())
    }

    pub fn add_autonat_server(&mut self, peer: TransportPeerId, address: Multiaddr) {
        self.swarm.behaviour_mut().auto_nat.add_server(peer, Some(address));
    }

    pub fn configure_from_environment(&mut self) -> Result<()> {
        let bootstraps = configured_multiaddrs(BOOTSTRAP_ENV)?;
        for address in &bootstraps {
            self.add_bootstrap_address(address.clone())?;
        }
        if !bootstraps.is_empty() {
            self.bootstrap()?;
        }

        for address in configured_multiaddrs(RELAY_ENV)? {
            self.configure_relay_address(address)?;
        }
        Ok(())
    }

    pub fn send_request(
        &mut self,
        peer: &TransportPeerId,
        request: WireRequest,
    ) -> Result<request_response::OutboundRequestId> {
        request.validate_limits()?;
        Ok(self.swarm.behaviour_mut().request_response.send_request(peer, request))
    }

    pub fn respond(
        &mut self,
        channel: request_response::ResponseChannel<WireResponse>,
        response: WireResponse,
    ) -> Result<()> {
        self.swarm
            .behaviour_mut()
            .request_response
            .send_response(channel, response)
            .map_err(|_| anyhow!("response channel closed"))
    }

    /// Only an already application-authenticated peer can receive a game
    /// route control request. The reply is never an authorization capability
    /// until RouteVerifier independently validates live canonical history.
    pub fn send_game_route_request(
        &mut self,
        peer: &TransportPeerId,
        request: GameRouteControlRequestV1,
    ) -> Result<request_response::OutboundRequestId> {
        if self.game_route_events_rx.is_some() || self.game_route_events_tx.is_closed() {
            return Err(anyhow!("game route control events must have a live subscriber"));
        }
        self.send_game_route_request_internal(peer, request, None)
    }

    fn send_game_route_request_internal(
        &mut self,
        peer: &TransportPeerId,
        request: GameRouteControlRequestV1,
        rpc_reply: Option<oneshot::Sender<std::result::Result<GameRouteControlResponseV1, GameRouteRpcError>>>,
    ) -> Result<request_response::OutboundRequestId> {
        request.validate().map_err(|_| anyhow!("invalid game route control request"))?;
        if let GameRouteControlRequestV1::Challenge(ref challenge) = request {
            if challenge.requester_peer_id != self.local_hello.peer_id
                || challenge.requester_transport_peer != self.local_transport_peer_id().to_bytes()
            {
                return Err(anyhow!("game route challenge requester must match the authenticated local identity"));
            }
        }
        let connection_id = self
            .authenticated
            .get(peer)
            .filter(|(_, id, _)| {
                self.active_connections.get(peer) == Some(id) && self.connection_counts.get(peer) == Some(&1)
            })
            .map(|(_, id, _)| *id)
            .ok_or_else(|| anyhow!("game route peer must complete connection-bound application authentication"))?;
        // A successful candidate can finish a multi-host race while slower
        // attempts are cancelled. Do not let abandoned one-shot requests
        // occupy the fixed 32-request budget until their network timeout.
        // Unsolicited late responses are still discarded by request ID.
        self.pending_game_route.retain(|_, pending| {
            pending.issued_at.elapsed() < GAME_ROUTE_CONTROL_TIMEOUT + Duration::from_secs(1)
                && pending.rpc_reply.as_ref().is_none_or(|reply| !reply.is_closed())
        });
        if self.pending_game_route.len() >= GAME_ROUTE_CONTROL_MAX_OUTSTANDING {
            return Err(anyhow!("game route control outstanding request limit reached"));
        }
        let request_id = self.swarm.behaviour_mut().game_route_control.send_request(peer, request.clone());
        self.pending_game_route.insert(
            request_id,
            PendingGameRouteControl { peer: *peer, connection_id, request, issued_at: Instant::now(), rpc_reply },
        );
        Ok(request_id)
    }

    fn handle_game_route_rpc(&mut self, command: GameRouteRpcCommand) {
        let GameRouteRpcCommand { peer, request, reply } = command;
        // No unauthenticated shortcut: use EXACTLY the same validated request
        // path as the subscriber API, with an independent one-shot reply.
        if let Err(error) = self.send_game_route_request_internal(&peer, request, Some(reply)) {
            debug!(%peer, %error, "game route RPC refused at network boundary");
            // The one-shot sender has been dropped and the caller fails closed.
        }
    }

    pub fn respond_game_route(
        &mut self,
        channel: request_response::ResponseChannel<GameRouteControlResponseV1>,
        response: GameRouteControlResponseV1,
    ) -> Result<()> {
        response.validate().map_err(|_| anyhow!("invalid game route control reply"))?;
        self.swarm
            .behaviour_mut()
            .game_route_control
            .send_response(channel, response)
            .map_err(|_| anyhow!("game route control response channel closed"))
    }

    fn admit_game_route_control(&mut self, peer: TransportPeerId) -> bool {
        let now = Instant::now();
        let entry = self.game_route_budgets.entry(peer).or_insert((now, 0));
        if now.duration_since(entry.0) >= GAME_ROUTE_CONTROL_BUDGET_WINDOW {
            *entry = (now, 0);
        }
        if entry.1 >= GAME_ROUTE_CONTROL_MAX_REQUESTS_PER_WINDOW {
            return false;
        }
        entry.1 += 1;
        true
    }

    pub async fn next_event(&mut self) -> Result<NetworkEvent> {
        loop {
            self.drive_auth_challenges();
            let mut command = None;
            let event = tokio::select! {
                received = self.game_route_rpc_rx.recv() => {
                    command = received;
                    None
                }
                event = tokio::time::timeout(AUTH_RETRY_INTERVAL, self.swarm.select_next_some()) => event.ok(),
            };
            if let Some(command) = command {
                self.handle_game_route_rpc(command);
                continue;
            }
            let Some(event) = event else { continue };
            self.drive_auth_challenges();
            match event {
                SwarmEvent::NewListenAddr { address, .. } => {
                    self.diagnostics.record_local_address(address.to_string());
                    info!(%address, "network listening");
                    return Ok(NetworkEvent::Listening { address });
                }
                SwarmEvent::ExpiredListenAddr { address, .. } => {
                    self.diagnostics.remove_local_address(&address.to_string());
                    debug!(%address, "network listen address expired");
                }
                SwarmEvent::ConnectionEstablished { peer_id, connection_id, endpoint, num_established, .. } => {
                    let path_kind = classify_connection_path(
                        self.bootstrap_peers.contains(&peer_id),
                        self.relay_peers.contains(&peer_id),
                        endpoint.is_relayed(),
                    );
                    let application_path = matches!(
                        path_kind,
                        ConnectionPathKind::DirectApplication | ConnectionPathKind::RelayedApplication
                    );
                    let active_application_connections = self
                        .connection_paths
                        .values()
                        .filter(|path| {
                            matches!(
                                path,
                                ConnectionPathKind::DirectApplication | ConnectionPathKind::RelayedApplication
                            )
                        })
                        .count();
                    if application_path
                        && !application_connection_allowed(
                            active_application_connections,
                            self.active_connections.contains_key(&peer_id),
                        )
                    {
                        warn!(transport_peer = %peer_id, %connection_id, "application connection admission limit reached");
                        let _ = self.swarm.close_connection(connection_id);
                        continue;
                    }
                    self.connection_paths.insert(connection_id, path_kind);
                    self.refresh_connectivity_paths();
                    if matches!(
                        path_kind,
                        ConnectionPathKind::DirectApplication | ConnectionPathKind::RelayedApplication
                    ) {
                        self.relay_fallbacks.remove(&peer_id);
                    }
                    self.connection_counts.insert(peer_id, num_established.get() as usize);
                    self.authenticated.remove(&peer_id);
                    self.game_authenticated.write().expect("game auth registry poisoned").remove(&peer_id);
                    self.pending_game_route.retain(|_, pending| pending.peer != peer_id);
                    self.game_route_budgets.remove(&peer_id);
                    self.pending_challenges.remove(&peer_id);
                    debug!(transport_peer = %peer_id, %connection_id, %num_established, relayed = endpoint.is_relayed(), ?path_kind, "peer connected");

                    if application_path {
                        let is_dialer = endpoint.is_dialer();
                        let directions = self.application_connections.entry(peer_id).or_default();
                        directions.insert(connection_id, is_dialer);
                        if let Some(previous) = self.active_connections.get(&peer_id).copied() {
                            if previous != connection_id {
                                if let (Some(&previous_direction), Some(&previous_path)) =
                                    (directions.get(&previous), self.connection_paths.get(&previous))
                                {
                                    let replace = prefer_new_application_connection(
                                        *self.swarm.local_peer_id(),
                                        peer_id,
                                        previous_direction,
                                        is_dialer,
                                        previous_path,
                                        path_kind,
                                    );
                                    let (winner, loser) =
                                        if replace { (connection_id, previous) } else { (previous, connection_id) };
                                    self.active_connections.insert(peer_id, winner);
                                    let _ = self.swarm.close_connection(loser);
                                    // No challenge while request-response can select either link.
                                    return Ok(NetworkEvent::Connected { transport_peer: peer_id });
                                }
                            }
                        }
                        self.active_connections.insert(peer_id, connection_id);
                        if num_established.get() == 1 {
                            self.issue_auth_challenge(peer_id, connection_id)?;
                        }
                    } else {
                        // Relay/bootstrap infrastructure peers can legitimately
                        // have multiple concurrent connections supporting
                        // different reservations/circuits. Closing one simply
                        // because another appeared can tear down live game
                        // circuits and trip libp2p request-response connection
                        // accounting during host failures. NEVER apply the
                        // one-application-connection policy to infrastructure.
                        // Neither connection is authorized as a world member.
                    }
                    return Ok(NetworkEvent::Connected { transport_peer: peer_id });
                }
                SwarmEvent::ConnectionClosed { peer_id, connection_id, num_established, .. } => {
                    self.connection_paths.remove(&connection_id);
                    self.refresh_connectivity_paths();
                    self.connection_counts.insert(peer_id, num_established as usize);
                    if let Some(connections) = self.application_connections.get_mut(&peer_id) {
                        connections.remove(&connection_id);
                        if connections.is_empty() {
                            self.application_connections.remove(&peer_id);
                        }
                    }
                    self.pending_game_route
                        .retain(|_, pending| pending.peer != peer_id || pending.connection_id != connection_id);
                    if self
                        .authenticated
                        .get(&peer_id)
                        .is_some_and(|(_, authenticated_connection, _)| *authenticated_connection == connection_id)
                    {
                        self.authenticated.remove(&peer_id);
                        self.game_authenticated.write().expect("game auth registry poisoned").remove(&peer_id);
                    }
                    if self
                        .pending_challenges
                        .get(&peer_id)
                        .is_some_and(|challenge| challenge.connection == connection_id)
                    {
                        self.pending_challenges.remove(&peer_id);
                    }
                    if num_established == 0 {
                        self.active_connections.remove(&peer_id);
                        self.application_connections.remove(&peer_id);
                        self.connection_counts.remove(&peer_id);
                        self.authenticated.remove(&peer_id);
                        self.game_authenticated.write().expect("game auth registry poisoned").remove(&peer_id);
                        self.pending_challenges.remove(&peer_id);
                        self.admission.forget_peer(peer_id);
                        self.game_route_budgets.remove(&peer_id);
                        return Ok(NetworkEvent::Disconnected { transport_peer: peer_id });
                    }

                    if num_established == 1
                        && !self.bootstrap_peers.contains(&peer_id)
                        && !self.relay_peers.contains(&peer_id)
                    {
                        // A closing canonical link may leave its former duplicate
                        // alive. Re-select the sole physical survivor, but always
                        // require fresh proof before authorizing it.
                        if let Some(active) = self
                            .application_connections
                            .get(&peer_id)
                            .and_then(|connections| connections.keys().next().copied())
                        {
                            self.active_connections.insert(peer_id, active);
                            if !self.pending_challenges.contains_key(&peer_id)
                                && !self.authenticated.contains_key(&peer_id)
                            {
                                self.issue_auth_challenge(peer_id, active)?;
                            }
                        }
                    }
                    debug!(transport_peer = %peer_id, %connection_id, remaining_connections = num_established, "peer connection closed; replacement requires fresh application proof");
                }
                SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                    let error_text = error.to_string();
                    if let Some(peer) = peer_id {
                        if self.relay_fallbacks.get(&peer).is_some_and(|plan| !plan.attempted) {
                            self.record_issue(ConnectivityIssueKindV1::DirectDialFailed, Some(peer), None, error_text);
                            if let Err(fallback_error) = self.try_relay_fallback(peer) {
                                warn!(transport_peer = %peer, error = %fallback_error, "relay fallback could not be started");
                            }
                            continue;
                        }
                        if self.relay_fallbacks.get(&peer).is_some_and(|plan| plan.attempted) {
                            self.record_issue(ConnectivityIssueKindV1::RelayUnavailable, Some(peer), None, error_text);
                            self.diagnostics.record_no_viable_path(format!(
                                "direct and relay paths failed for transport peer {peer}"
                            ));
                            self.relay_fallbacks.remove(&peer);
                            continue;
                        }
                        if self.bootstrap_peers.contains(&peer) {
                            self.record_issue(
                                ConnectivityIssueKindV1::BootstrapUnavailable,
                                Some(peer),
                                None,
                                error_text,
                            );
                        } else if self.relay_peers.contains(&peer) {
                            self.record_issue(ConnectivityIssueKindV1::RelayUnavailable, Some(peer), None, error_text);
                        } else {
                            self.record_issue(ConnectivityIssueKindV1::DirectDialFailed, Some(peer), None, error_text);
                        }
                    } else {
                        self.record_issue(ConnectivityIssueKindV1::DirectDialFailed, None, None, error_text);
                    }
                    warn!(transport_peer = ?peer_id, error = %error, "outgoing connection failed");
                }
                SwarmEvent::Behaviour(BehaviourEvent::Mdns(mdns::Event::Discovered(peers))) => {
                    // mDNS is a LOCAL discovery hint, not an alternate
                    // relay-circuit dialer. A host already advertising its
                    // explicit /p2p-circuit route must not be auto-dialled
                    // through that circuit by an unrelated local peer:
                    // duplicate in-flight dials can disrupt a reservation
                    // or the connection-bound authentication registry during
                    // host crashes. Relay circuits are negotiated only by
                    // the authenticated explicit/known-peer dial flow.
                    if let Some((peer, address)) = peers
                        .into_iter()
                        .find(|(_, address)| !address.iter().any(|p| matches!(p, Protocol::P2pCircuit)))
                    {
                        debug!(transport_peer = %peer, %address, "mDNS discovered peer");
                        self.swarm.behaviour_mut().kad.add_address(&peer, address.clone());
                        // mDNS already supplies a transport identity. Never
                        // start a parallel unknown-peer dial for that identity.
                        let options = DialOpts::peer_id(peer).addresses(vec![address.clone()]).build();
                        if let Err(error) = self.swarm.dial(options) {
                            if !matches!(error, libp2p::swarm::DialError::DialPeerConditionFalse(_)) {
                                self.record_issue(
                                    ConnectivityIssueKindV1::DirectDialFailed,
                                    Some(peer),
                                    Some(&address),
                                    error.to_string(),
                                );
                                warn!(transport_peer = %peer, %address, %error, "mDNS peer dial failed");
                            }
                        }
                        return Ok(NetworkEvent::Discovered { transport_peer: peer, address });
                    }
                }
                SwarmEvent::Behaviour(BehaviourEvent::Mdns(mdns::Event::Expired(peers))) => {
                    for (peer, address) in peers {
                        self.swarm.behaviour_mut().kad.remove_address(&peer, &address);
                    }
                }
                SwarmEvent::Behaviour(BehaviourEvent::Identify(identify::Event::Received {
                    peer_id, info, ..
                })) => {
                    self.diagnostics.record_observed_address(info.observed_addr.to_string());
                    for address in info.listen_addrs {
                        self.swarm.behaviour_mut().kad.add_address(&peer_id, address);
                    }
                }
                SwarmEvent::Behaviour(BehaviourEvent::RequestResponse(event)) => {
                    match event {
                        request_response::Event::Message { peer, connection_id, message } => {
                            match message {
                                request_response::Message::Request { request, channel, .. } => {
                                    let authenticated_request = self.authenticated.get(&peer).is_some_and(
                                        |(_, authenticated_connection, _)| *authenticated_connection == connection_id,
                                    );
                                    if !self.admission.admit_request(peer, authenticated_request, Instant::now()) {
                                        let _ = self.respond(
                                            channel,
                                            WireResponse::Error {
                                                code: "RATE_LIMITED".into(),
                                                message: if authenticated_request {
                                                    "authenticated request budget exceeded; retry after the admission window".into()
                                                } else {
                                                    "pre-authentication request budget exceeded; reconnect later".into()
                                                },
                                            },
                                        );
                                        continue;
                                    }
                                    if let Err(error) = request.validate_limits() {
                                        let response = WireResponse::Error {
                                            code: "REQUEST_LIMIT_EXCEEDED".into(),
                                            message: error.to_string(),
                                        };
                                        if let Err(response_error) = self.respond(channel, response) {
                                            warn!(
                                                transport_peer = %peer,
                                                error = %response_error,
                                                "failed to send request limit error; continuing network loop"
                                            );
                                        }
                                        continue;
                                    }
                                    match request {
                                WireRequest::Hello(_) => {
                                    let _ = self.respond(
                                        channel,
                                        WireResponse::Error {
                                            code: "CONNECTION_PROOF_REQUIRED".into(),
                                            message: "reusable PeerHello is not an authentication proof; wait for a receiver challenge".into(),
                                        },
                                    );
                                }
                                WireRequest::HelloChallenge { challenge } => {
                                    let canonical = self.active_connections.get(&peer).is_some_and(|active| *active == connection_id)
                                        && self.connection_counts.get(&peer).copied() == Some(1);
                                    if !canonical {
                                        let _ = self.respond(
                                            channel,
                                            WireResponse::Error {
                                                code: "AUTH_CONNECTION_RETRY".into(),
                                                message: "authentication challenge arrived on a superseded connection".into(),
                                            },
                                        );
                                        continue;
                                    }
                                    let local_transport = *self.swarm.local_peer_id();
                                    let proof = build_peer_hello_proof(
                                        &self.local_hello,
                                        &self.application_signing_key,
                                        challenge,
                                        &local_transport,
                                        &peer,
                                    )?;
                                    if let Err(response_error) =
                                        self.respond(channel, WireResponse::HelloChallengeAccepted)
                                    {
                                        warn!(
                                            transport_peer = %peer,
                                            error = %response_error,
                                            "peer challenge response channel closed; continuing network loop"
                                        );
                                        continue;
                                    }
                                    self.swarm
                                        .behaviour_mut()
                                        .request_response
                                        .send_request(&peer, WireRequest::HelloProof(Box::new(proof)));
                                }
                                WireRequest::HelloProof(proof) => {
                                    match self.verify_pending_auth_proof(peer, connection_id, &proof) {
                                        Ok(()) => {
                                            self.authenticated.insert(peer, (proof.hello.peer_id, connection_id, proof.hello.capabilities.clone()));
                                            self.game_authenticated.write().expect("game auth registry poisoned").insert(peer, proof.hello.peer_id);
                                            if let Err(response_error) = self.respond(
                                                channel,
                                                WireResponse::HelloAccepted { protocol_version: PROTOCOL_VERSION },
                                            ) {
                                                warn!(
                                                    transport_peer = %peer,
                                                    error = %response_error,
                                                    "peer proof response channel closed; continuing network loop"
                                                );
                                            }
                                            return Ok(NetworkEvent::Authenticated {
                                                transport_peer: peer,
                                                application_peer: proof.hello.peer_id,
                                            });
                                        }
                                        Err(error) => {
                                            let _ = self.respond(
                                                channel,
                                                WireResponse::Error {
                                                    code: "PEER_AUTHENTICATION_FAILED".into(),
                                                    message: error.to_string(),
                                                },
                                            );
                                        }
                                    }
                                }
                                request if self.authenticated.get(&peer).is_some_and(|(_, authenticated_connection, _)| *authenticated_connection == connection_id) => {
                                    return Ok(NetworkEvent::InboundRequest { transport_peer: peer, request, channel });
                                }
                                _ => {
                                    if let Err(response_error) = self.respond(
                                        channel,
                                        WireResponse::Error {
                                            code: "HANDSHAKE_REQUIRED".into(),
                                            message: "complete the connection-bound application proof before other requests".into(),
                                        },
                                    ) {
                                        warn!(
                                            transport_peer = %peer,
                                            error = %response_error,
                                            "handshake-required response channel closed; continuing network loop"
                                        );
                                    }
                                }
                            }
                                }
                                request_response::Message::Response { request_id, response } => {
                                    if !self.response_connection_is_current(peer, connection_id, &response) {
                                        return Ok(NetworkEvent::OutboundFailure {
                                            transport_peer: peer,
                                            request_id,
                                            error: "response from a stale or unauthenticated application connection"
                                                .into(),
                                        });
                                    }
                                    return Ok(NetworkEvent::Response { transport_peer: peer, request_id, response });
                                }
                            }
                        }
                        request_response::Event::OutboundFailure { peer, request_id, error, .. } => {
                            let error = error.to_string();
                            self.record_issue(ConnectivityIssueKindV1::RequestFailed, Some(peer), None, error.clone());
                            return Ok(NetworkEvent::OutboundFailure { transport_peer: peer, request_id, error });
                        }
                        request_response::Event::InboundFailure { peer, error, .. } => {
                            warn!(transport_peer = %peer, %error, "inbound request failed");
                        }
                        request_response::Event::ResponseSent { .. } => {}
                    }
                }
                SwarmEvent::Behaviour(BehaviourEvent::GameRouteControl(event)) => {
                    match event {
                        request_response::Event::Message { peer, connection_id, message } => match message {
                            request_response::Message::Request { request, channel, .. } => {
                                let application_peer = self
                                    .authenticated
                                    .get(&peer)
                                    .filter(|(_, authenticated_connection, _)| {
                                        *authenticated_connection == connection_id
                                            && self.active_connections.get(&peer) == Some(authenticated_connection)
                                            && self.connection_counts.get(&peer) == Some(&1)
                                    })
                                    .map(|(application_peer, _, _)| *application_peer);
                                let Some(application_peer) = application_peer else {
                                    let _ = self.respond_game_route(
                                        channel,
                                        GameRouteControlResponseV1::Refused(GameRouteRefusalV1::Unauthorized),
                                    );
                                    continue;
                                };
                                if request.validate().is_err() {
                                    let _ = self.respond_game_route(
                                        channel,
                                        GameRouteControlResponseV1::Refused(GameRouteRefusalV1::ExpiredOrMalformed),
                                    );
                                    continue;
                                }
                                if let GameRouteControlRequestV1::Challenge(challenge) = &request {
                                    if challenge.requester_peer_id != application_peer
                                        || challenge.requester_transport_peer != peer.to_bytes()
                                    {
                                        let _ = self.respond_game_route(
                                            channel,
                                            GameRouteControlResponseV1::Refused(GameRouteRefusalV1::Unauthorized),
                                        );
                                        continue;
                                    }
                                }
                                if !self.admit_game_route_control(peer) {
                                    let _ = self.respond_game_route(
                                        channel,
                                        GameRouteControlResponseV1::Refused(GameRouteRefusalV1::RateLimited),
                                    );
                                    continue;
                                }
                                if self.game_route_events_rx.is_some() || self.game_route_events_tx.is_closed() {
                                    let _ = self.respond_game_route(
                                        channel,
                                        GameRouteControlResponseV1::Refused(GameRouteRefusalV1::Unavailable),
                                    );
                                    continue;
                                }
                                if self.game_route_events_tx.capacity() == 0 {
                                    let _ = self.respond_game_route(
                                        channel,
                                        GameRouteControlResponseV1::Refused(GameRouteRefusalV1::RateLimited),
                                    );
                                    continue;
                                }
                                // Unsubscribed or overloaded controllers cannot grant access.
                                let _ = self.game_route_events_tx.try_send(GameRouteControlEvent::Inbound {
                                    transport_peer: peer,
                                    application_peer,
                                    request,
                                    channel,
                                });
                            }
                            request_response::Message::Response { request_id, response } => {
                                let Some(mut pending) = self.pending_game_route.remove(&request_id) else {
                                    continue; // Never accept unsolicited or late responses.
                                };
                                let current =
                                    self.authenticated.get(&peer).is_some_and(|(_, authenticated_connection, _)| {
                                        *authenticated_connection == connection_id
                                            && self.connection_counts.get(&peer) == Some(&1)
                                            && self.active_connections.get(&peer) == Some(authenticated_connection)
                                    });
                                if pending.peer != peer
                                    || pending.connection_id != connection_id
                                    || pending.issued_at.elapsed() >= GAME_ROUTE_CONTROL_TIMEOUT
                                    || !current
                                    || response.validate().is_err()
                                    || !pending.request.accepts_response(&response)
                                {
                                    warn!(transport_peer = %peer, "discarded invalid/stale game route control reply");
                                    if let Some(reply) = pending.rpc_reply.take() {
                                        let _ = reply.send(Err(GameRouteRpcError::InvalidResponse));
                                    }
                                    continue;
                                }
                                if let Some(reply) = pending.rpc_reply.take() {
                                    let _ = reply.send(Ok(response));
                                    continue;
                                }
                                if self
                                    .game_route_events_tx
                                    .try_send(GameRouteControlEvent::Response {
                                        transport_peer: peer,
                                        request_id,
                                        response,
                                    })
                                    .is_err()
                                {
                                    warn!(transport_peer = %peer, "game route controller unavailable or overloaded");
                                }
                            }
                        },
                        request_response::Event::OutboundFailure { peer, request_id, error, .. } => {
                            let Some(mut pending) = self.pending_game_route.remove(&request_id) else {
                                continue;
                            };
                            if let Some(reply) = pending.rpc_reply.take() {
                                let _ = reply.send(Err(GameRouteRpcError::Unavailable));
                                continue;
                            }
                            let _ = self.game_route_events_tx.try_send(GameRouteControlEvent::OutboundFailure {
                                transport_peer: peer,
                                request_id,
                                error: error.to_string(),
                            });
                        }
                        request_response::Event::InboundFailure { peer, error, .. } => {
                            debug!(transport_peer = %peer, %error, "game route control request failed");
                        }
                        request_response::Event::ResponseSent { .. } => {}
                    }
                }
                SwarmEvent::Behaviour(BehaviourEvent::RelayClient(event)) => {
                    // Relay reservation/circuit transport events are infrastructure signals.
                    // RelayConnected is derived only from an established relayed application connection.
                    debug!(?event, "relay client event");
                }
                SwarmEvent::Behaviour(BehaviourEvent::Dcutr(event)) => {
                    self.diagnostics.start_hole_punch();
                    match &event.result {
                        Ok(_) => self.diagnostics.finish_hole_punch(Ok::<(), String>(())),
                        Err(error) => self.diagnostics.finish_hole_punch(Err(error.to_string())),
                    }
                    info!(remote_peer = %event.remote_peer_id, result = ?event.result, "DCUtR hole-punch event");
                }
                SwarmEvent::Behaviour(BehaviourEvent::AutoNat(event)) => {
                    if let autonat::Event::StatusChanged { new, .. } = &event {
                        match new {
                            autonat::NatStatus::Public(address) => {
                                self.diagnostics.record_observed_address(address.to_string());
                                self.diagnostics.record_nat_status(NatStatusV1::Public);
                            }
                            autonat::NatStatus::Private => self.diagnostics.record_nat_status(NatStatusV1::Private),
                            autonat::NatStatus::Unknown => self.diagnostics.record_nat_status(NatStatusV1::Unknown),
                        }
                    }
                    debug!(?event, "AutoNAT event");
                }
                SwarmEvent::Behaviour(BehaviourEvent::Kad(_))
                | SwarmEvent::Behaviour(BehaviourEvent::Ping(_))
                | SwarmEvent::Behaviour(BehaviourEvent::GameStream(_))
                | SwarmEvent::Behaviour(BehaviourEvent::Identify(_)) => {}
                other => debug!(event = ?other, "network event"),
            }
        }
    }

    /// Handshake responses can precede the receiver's local authentication;
    /// all application results (including refusals) must come from the exact
    /// authenticated physical session. A replaced session cannot supply a
    /// response for a newly authenticated transport identity.
    fn response_connection_is_current(
        &self,
        peer: TransportPeerId,
        connection: ConnectionId,
        response: &WireResponse,
    ) -> bool {
        self.active_connections.get(&peer) == Some(&connection)
            && self.connection_counts.get(&peer) == Some(&1)
            && (matches!(response, WireResponse::HelloAccepted { .. } | WireResponse::HelloChallengeAccepted)
                || matches!(response, WireResponse::Error { code, .. }
                    if matches!(code.as_str(), "HANDSHAKE_REQUIRED" | "AUTH_CONNECTION_RETRY"
                        | "PEER_AUTHENTICATION_FAILED" | "CONNECTION_PROOF_REQUIRED"
                        | "RATE_LIMITED" | "REQUEST_LIMIT_EXCEEDED"))
                || self.authenticated.get(&peer).is_some_and(|(_, id, _)| *id == connection))
    }

    fn verify_pending_auth_proof(
        &mut self,
        peer: TransportPeerId,
        connection_id: ConnectionId,
        proof: &crate::wire::PeerHelloProofV1,
    ) -> Result<()> {
        let challenge = self
            .pending_challenges
            .get(&peer)
            .copied()
            .ok_or_else(|| anyhow!("no live receiver challenge exists for this proof"))?;
        if challenge.connection != connection_id
            || self.active_connections.get(&peer).is_none_or(|active| *active != connection_id)
            || self.connection_counts.get(&peer).copied() != Some(1)
            || auth_challenge_expired(challenge.started, Instant::now())
        {
            return Err(anyhow!("connection was replaced or challenge expired before proof verification"));
        }
        // Reject stale or invalid proofs without consuming the current
        // challenge or resetting its deadline. Only a verified proof may
        // consume it; silent/invalid peers still expire under existing limits.
        verify_peer_hello_proof(proof, challenge.nonce, &peer, self.swarm.local_peer_id())?;
        self.pending_challenges.remove(&peer);
        Ok(())
    }

    fn issue_auth_challenge(&mut self, peer: TransportPeerId, connection_id: ConnectionId) -> Result<()> {
        let mut challenge = [0_u8; 32];
        OsRng.fill_bytes(&mut challenge);
        self.authenticated.remove(&peer);
        self.game_authenticated.write().expect("game auth registry poisoned").remove(&peer);
        let now = Instant::now();
        self.pending_challenges.insert(
            peer,
            PendingAuthChallenge {
                connection: connection_id,
                nonce: challenge,
                started: now,
                last_sent: now,
                attempts: 1,
            },
        );
        self.swarm.behaviour_mut().request_response.send_request(&peer, WireRequest::HelloChallenge { challenge });
        Ok(())
    }

    fn expire_stale_auth_challenges(&mut self) {
        let now = Instant::now();
        let stale = self
            .pending_challenges
            .iter()
            .filter_map(|(peer, challenge)| {
                auth_challenge_expired(challenge.started, now).then_some((*peer, challenge.connection))
            })
            .collect::<Vec<_>>();
        for (peer, connection_id) in stale {
            self.pending_challenges.remove(&peer);
            self.authenticated.remove(&peer);
            self.game_authenticated.write().expect("game auth registry poisoned").remove(&peer);
            if self.active_connections.get(&peer).is_some_and(|active| *active == connection_id) {
                self.active_connections.remove(&peer);
            }
            let _ = self.swarm.close_connection(connection_id);
            warn!(transport_peer = %peer, %connection_id, "authentication challenge expired; closing silent connection");
        }
    }

    fn drive_auth_challenges(&mut self) {
        self.expire_stale_auth_challenges();
        let now = Instant::now();
        for (peer, challenge) in &mut self.pending_challenges {
            if !challenge.retry_due(now)
                || self.active_connections.get(peer) != Some(&challenge.connection)
                || self.connection_counts.get(peer) != Some(&1)
            {
                continue;
            }
            // Fresh nonce, fixed original deadline, existing admission budget.
            OsRng.fill_bytes(&mut challenge.nonce);
            challenge.attempts += 1;
            challenge.last_sent = now;
            self.swarm
                .behaviour_mut()
                .request_response
                .send_request(peer, WireRequest::HelloChallenge { challenge: challenge.nonce });
        }
    }

    fn refresh_connectivity_paths(&mut self) {
        let (direct_paths, relay_paths, bootstrap_paths) =
            summarize_connection_paths(self.connection_paths.values().copied());
        self.diagnostics.record_active_paths(direct_paths, relay_paths, bootstrap_paths);
    }

    fn try_relay_fallback(&mut self, peer: TransportPeerId) -> Result<bool> {
        let relay_address = {
            let Some(plan) = self.relay_fallbacks.get_mut(&peer) else {
                return Ok(false);
            };
            if plan.attempted {
                return Ok(false);
            }
            plan.attempted = true;
            plan.relay_address.clone()
        };

        if let Err(error) = self.swarm.dial(relay_address.clone()) {
            self.record_issue(
                ConnectivityIssueKindV1::RelayUnavailable,
                Some(peer),
                Some(&relay_address),
                error.to_string(),
            );
            self.diagnostics.record_no_viable_path(format!(
                "direct path failed and relay fallback could not be started for transport peer {peer}"
            ));
            self.relay_fallbacks.remove(&peer);
            return Err(error).context("failed to start relay fallback");
        }
        Ok(true)
    }

    fn record_issue(
        &mut self,
        kind: ConnectivityIssueKindV1,
        peer: Option<TransportPeerId>,
        address: Option<&Multiaddr>,
        detail: impl Into<String>,
    ) {
        self.diagnostics.record_issue(ConnectivityIssueV1 {
            kind,
            peer: peer.map(|peer| peer.to_string()),
            address: address.map(ToString::to_string),
            detail: detail.into(),
        });
    }
}

fn classify_connection_path(bootstrap_peer: bool, relay_peer: bool, relayed_endpoint: bool) -> ConnectionPathKind {
    if bootstrap_peer {
        ConnectionPathKind::BootstrapInfrastructure
    } else if relay_peer {
        ConnectionPathKind::RelayInfrastructure
    } else if relayed_endpoint {
        ConnectionPathKind::RelayedApplication
    } else {
        ConnectionPathKind::DirectApplication
    }
}

fn summarize_connection_paths(paths: impl IntoIterator<Item = ConnectionPathKind>) -> (usize, usize, usize) {
    let mut direct_paths = 0;
    let mut relay_paths = 0;
    let mut bootstrap_paths = 0;
    for path in paths {
        match path {
            ConnectionPathKind::DirectApplication => direct_paths += 1,
            ConnectionPathKind::RelayedApplication => relay_paths += 1,
            ConnectionPathKind::BootstrapInfrastructure => bootstrap_paths += 1,
            ConnectionPathKind::RelayInfrastructure => {}
        }
    }
    (direct_paths, relay_paths, bootstrap_paths)
}

fn configured_multiaddrs(name: &str) -> Result<Vec<Multiaddr>> {
    let Some(value) = env::var_os(name) else {
        return Ok(Vec::new());
    };
    let value = value.to_string_lossy();
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.parse::<Multiaddr>().with_context(|| format!("invalid {name} multiaddress: {value}")))
        .collect()
}

fn ensure_peer_suffix(mut address: Multiaddr, peer: TransportPeerId) -> Multiaddr {
    let has_peer = address.iter().any(|protocol| matches!(protocol, Protocol::P2p(value) if value == peer));
    if !has_peer {
        address.push(Protocol::P2p(peer));
    }
    address
}

fn transport_peer_from_address(address: &Multiaddr) -> Option<TransportPeerId> {
    address
        .iter()
        .filter_map(|protocol| match protocol {
            Protocol::P2p(peer) => Some(peer),
            _ => None,
        })
        .last()
}

#[cfg(test)]
mod connectivity_path_tests {
    use super::*;
    use ed25519_dalek::Signer;
    use swarm_protocol::peer_id_from_public_key;

    fn signed_hello() -> (PeerHelloV1, SigningKey) {
        let key = SigningKey::from_bytes(&[42; 32]);
        let public_key = key.verifying_key().to_bytes();
        let mut hello = PeerHelloV1 {
            peer_id: peer_id_from_public_key(&public_key),
            public_key,
            protocol_versions: vec![PROTOCOL_VERSION],
            capabilities: vec!["snapshot-replication-v1".into()],
            nonce: [7; 32],
            signature: Vec::new(),
        };
        hello.signature = key.sign(&hello.signing_bytes().unwrap()).to_bytes().to_vec();
        (hello, key)
    }

    #[tokio::test]
    async fn rejected_proof_preserves_current_challenge_and_deadline() {
        let (hello, key) = signed_hello();
        let mut node = SwarmNode::new(Keypair::generate_ed25519(), hello.clone(), key.clone()).unwrap();
        let peer = Keypair::generate_ed25519().public().to_peer_id();
        let local = *node.swarm.local_peer_id();
        let active = ConnectionId::new_unchecked(11);
        let superseded = ConnectionId::new_unchecked(10);
        let challenge = [9; 32];
        let issued = Instant::now();
        let pending = PendingAuthChallenge {
            connection: active,
            nonce: challenge,
            started: issued,
            last_sent: issued,
            attempts: 1,
        };
        node.active_connections.insert(peer, active);
        node.connection_counts.insert(peer, 1);
        node.pending_challenges.insert(peer, pending);
        let valid = build_peer_hello_proof(&hello, &key, challenge, &peer, &local).unwrap();
        let stale = build_peer_hello_proof(&hello, &key, [8; 32], &peer, &local).unwrap();
        let mut invalid = valid.clone();
        invalid.signature[0] ^= 1;
        for (connection, proof) in [(superseded, &valid), (active, &stale), (active, &invalid)] {
            assert!(node.verify_pending_auth_proof(peer, connection, proof).is_err());
            assert_eq!(node.pending_challenges.get(&peer), Some(&pending));
            assert!(node.application_peer(&peer).is_none());
        }
        node.verify_pending_auth_proof(peer, active, &valid).unwrap();
        assert!(!node.pending_challenges.contains_key(&peer));
        assert!(node.verify_pending_auth_proof(peer, active, &valid).is_err());

        let expired =
            PendingAuthChallenge { started: Instant::now() - crate::admission::AUTH_CHALLENGE_TIMEOUT, ..pending };
        node.pending_challenges.insert(peer, expired);
        assert!(node.verify_pending_auth_proof(peer, active, &valid).is_err());
        assert_eq!(node.pending_challenges.get(&peer), Some(&expired));
        node.expire_stale_auth_challenges();
        assert!(!node.pending_challenges.contains_key(&peer));
        assert!(!node.active_connections.contains_key(&peer));
    }

    #[tokio::test]
    async fn old_connection_responses_cannot_borrow_new_authentication() {
        let (hello, key) = signed_hello();
        let mut node = SwarmNode::new(Keypair::generate_ed25519(), hello.clone(), key).unwrap();
        let peer = Keypair::generate_ed25519().public().to_peer_id();
        let active = ConnectionId::new_unchecked(11);
        let old = ConnectionId::new_unchecked(10);
        let denial =
            WireResponse::Error { code: "WORLD_ACCESS_DENIED".into(), message: "World access unavailable".into() };
        let accepted = WireResponse::HelloAccepted { protocol_version: PROTOCOL_VERSION };
        let pong = WireResponse::Pong { nonce: 1 };
        node.active_connections.insert(peer, active);
        node.connection_counts.insert(peer, 1);
        assert!(node.response_connection_is_current(peer, active, &accepted));
        assert!(!node.response_connection_is_current(peer, active, &denial));
        node.authenticated.insert(peer, (hello.peer_id, active, vec![]));
        for response in [&denial, &accepted, &pong] {
            assert!(node.response_connection_is_current(peer, active, response));
            assert!(!node.response_connection_is_current(peer, old, response));
        }
        node.connection_counts.insert(peer, 2);
        assert!(!node.response_connection_is_current(peer, active, &denial));
    }

    #[test]
    fn simultaneous_dial_selection_agrees_at_both_endpoints() {
        let a = Keypair::generate_ed25519().public().to_peer_id();
        let b = Keypair::generate_ed25519().public().to_peer_id();
        let path = ConnectionPathKind::DirectApplication;
        for first_is_dialer in [false, true] {
            let replace_a = prefer_new_application_connection(a, b, first_is_dialer, !first_is_dialer, path, path);
            let replace_b = prefer_new_application_connection(b, a, !first_is_dialer, first_is_dialer, path, path);
            assert_eq!(replace_a, replace_b);
        }
        assert!(prefer_new_application_connection(a, b, true, true, path, path));
        assert!(prefer_new_application_connection(a, b, true, false, ConnectionPathKind::RelayedApplication, path));
    }

    #[test]
    fn challenge_retry_is_bounded_by_original_deadline_and_attempts() {
        let started = Instant::now();
        let pending = PendingAuthChallenge {
            connection: ConnectionId::new_unchecked(1),
            nonce: [1; 32],
            started,
            last_sent: started,
            attempts: 1,
        };
        assert!(!pending.retry_due(started));
        assert!(pending.retry_due(started + AUTH_RETRY_INTERVAL));
        assert!(!pending.retry_due(started + crate::admission::AUTH_CHALLENGE_TIMEOUT));
        assert!(!PendingAuthChallenge { attempts: MAX_AUTH_CHALLENGE_ATTEMPTS, ..pending }
            .retry_due(started + AUTH_RETRY_INTERVAL));
    }

    #[test]
    fn bootstrap_and_relay_infrastructure_are_isolated_from_application_paths() {
        assert_eq!(classify_connection_path(true, false, false), ConnectionPathKind::BootstrapInfrastructure);
        assert_eq!(classify_connection_path(false, true, false), ConnectionPathKind::RelayInfrastructure);
        assert_eq!(classify_connection_path(false, false, true), ConnectionPathKind::RelayedApplication);
        assert_eq!(classify_connection_path(false, false, false), ConnectionPathKind::DirectApplication);
    }

    #[test]
    fn path_summary_preserves_multiple_direct_connections() {
        let paths = [
            ConnectionPathKind::DirectApplication,
            ConnectionPathKind::DirectApplication,
            ConnectionPathKind::BootstrapInfrastructure,
            ConnectionPathKind::RelayInfrastructure,
        ];
        assert_eq!(summarize_connection_paths(paths), (2, 0, 1));
        assert_eq!(summarize_connection_paths(paths.into_iter().skip(1)), (1, 0, 1));
        assert_eq!(summarize_connection_paths(paths.into_iter().skip(2)), (0, 0, 1));
    }
}
