use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use alloy_primitives::B256;
use eyre::eyre::{Result, WrapErr, ensure, eyre};
use openraft::{
    BasicNode, Raft, Vote,
    error::{InstallSnapshotError, RPCError, RaftError, RemoteError, Unreachable},
    network::{RPCOption, RaftNetwork, RaftNetworkFactory},
    raft::{
        AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest,
        InstallSnapshotResponse, VoteRequest, VoteResponse,
    },
};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
    server::WebPkiClientVerifier,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
    task::JoinSet,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::sync::CancellationToken;

use super::{
    Types,
    admission::{Admission, Checkpoint, Report},
};

const MAX_RPC_BYTES: usize = 52 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 100 * 1024 * 1024;
const MAX_PEERS: usize = 5;
const MAX_CONNECTIONS: usize = 6;
const RPC_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub id: u64,
    pub listen: SocketAddr,
    pub voters: BTreeSet<u64>,
    pub(super) peers: BTreeMap<u64, Peer>,
    pub state_directory: PathBuf,
    pub ca: PathBuf,
    pub private_key: PathBuf,
    pub admission_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Peer {
    pub address: SocketAddr,
    server_name: String,
    certificate: PathBuf,
}

#[derive(Clone)]
pub(super) struct Network {
    fleet: B256,
    own_id: u64,
    inner: Arc<TlsNetwork>,
}

struct TlsNetwork {
    acceptor: TlsAcceptor,
    connector: TlsConnector,
    peers: watch::Sender<BTreeMap<u64, TrustedPeer>>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TrustedPeer {
    address: SocketAddr,
    name: ServerName<'static>,
    certificate: CertificateDer<'static>,
}

#[derive(Deserialize, Serialize)]
struct Request {
    fleet: B256,
    message: Message,
}

#[derive(Deserialize, Serialize)]
enum Message {
    Append(AppendEntriesRequest<Types>),
    Vote(VoteRequest<u64>),
    Snapshot(InstallSnapshotRequest<Types>),
    Admission(Option<Checkpoint>),
}

impl Message {
    fn vote(&self) -> Option<&Vote<u64>> {
        match self {
            Self::Append(request) => Some(&request.vote),
            Self::Vote(request) => Some(&request.vote),
            Self::Snapshot(request) => Some(&request.vote),
            Self::Admission(_) => None,
        }
    }
}

impl Network {
    pub fn fleet_id(&self) -> B256 {
        self.fleet
    }

    pub fn from_config(config: &Config, base: &Path, fleet: B256) -> Result<Self> {
        ensure!(
            matches!(config.voters.len(), 1 | 3)
                && config.voters.iter().all(|id| config.peers.contains_key(id)),
            "expected one or three bootstrap voters with configured peer identities"
        );
        let peers = Self::load_peers(&BTreeMap::new(), &config.peers, base)?;
        let fleet = if config.voters.len() == 1 {
            let bootstrap_id = config
                .voters
                .first()
                .ok_or_else(|| eyre!("missing bootstrap voter"))?;
            let bootstrap = peers
                .get(bootstrap_id)
                .ok_or_else(|| eyre!("missing bootstrap TLS identity"))?;
            let mut identity = [0; 64];
            identity[..32].copy_from_slice(fleet.as_slice());
            identity[32..]
                .copy_from_slice(alloy_primitives::keccak256(&bootstrap.certificate).as_slice());
            alloy_primitives::keccak256(identity)
        } else {
            fleet
        };
        let local = config
            .peers
            .get(&config.id)
            .ok_or_else(|| eyre!("local quorum peer is missing"))?;
        let chain = load_certificates(&base.join(&local.certificate))?;
        let key = PrivateKeyDer::from_pem_file(base.join(&config.private_key))
            .map_err(|_| eyre!("could not read quorum TLS key"))?;
        let mut roots = RootCertStore::empty();
        for certificate in load_certificates(&base.join(&config.ca))? {
            roots.add(certificate)?;
        }
        ensure!(!roots.is_empty(), "expected a quorum CA");
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let client_verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots.clone()), provider.clone())
                .build()
                .wrap_err("build quorum client verification")?;
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(chain.clone(), key.clone_key())?;
        let client = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)?;

        Ok(Self {
            fleet,
            own_id: config.id,
            inner: Arc::new(TlsNetwork {
                acceptor: Arc::new(server).into(),
                connector: Arc::new(client).into(),
                peers: watch::channel(peers).0,
            }),
        })
    }

    pub fn load_peers(
        current: &BTreeMap<u64, TrustedPeer>,
        additions: &BTreeMap<u64, Peer>,
        base: &Path,
    ) -> Result<BTreeMap<u64, TrustedPeer>> {
        let mut peers = current.clone();
        for (&id, peer) in additions {
            ensure!(id != 0, "Raft node IDs must be positive");
            let certificate = load_certificates(&base.join(&peer.certificate))?
                .into_iter()
                .next()
                .ok_or_else(|| eyre!("empty peer certificate chain"))?;
            let trusted = TrustedPeer {
                address: peer.address,
                name: ServerName::try_from(peer.server_name.clone())
                    .wrap_err("invalid quorum peer TLS name")?,
                certificate,
            };
            ensure!(
                peers.get(&id).is_none_or(|old| *old == trusted),
                "quorum peer {id} identity or address changed"
            );
            peers.insert(id, trusted);
        }
        let mut addresses = BTreeSet::new();
        let mut certs = BTreeSet::new();
        ensure!(
            peers.len() <= MAX_PEERS
                && peers.values().all(|peer| {
                    addresses.insert(peer.address)
                        && certs.insert(alloy_primitives::keccak256(&peer.certificate))
                }),
            "too many peers or duplicate quorum peer address or TLS identity"
        );
        Ok(peers)
    }

    pub fn peers(&self) -> BTreeMap<u64, TrustedPeer> {
        self.inner.peers.borrow().clone()
    }

    pub fn install_peers(&self, peers: BTreeMap<u64, TrustedPeer>) {
        self.inner.peers.send_replace(peers);
    }

    pub fn basic_node(&self, id: u64) -> Option<BasicNode> {
        self.inner
            .peers
            .borrow()
            .get(&id)
            .map(|p| BasicNode::new(p.address.to_string()))
    }

    pub fn roster_identity(
        peers: &BTreeMap<u64, TrustedPeer>,
        voters: &BTreeSet<u64>,
    ) -> Result<B256> {
        let mut members = Vec::new();
        for id in voters {
            let p = peers
                .get(id)
                .ok_or_else(|| eyre!("missing quorum peer {id}"))?;
            let ServerName::DnsName(name) = &p.name else {
                return Err(eyre!("admission peer {id} requires a DNS certificate name"));
            };
            members.push((
                *id,
                p.address,
                name.as_ref(),
                alloy_primitives::keccak256(&p.certificate),
            ));
        }
        Ok(alloy_primitives::keccak256(serde_json::to_vec(&members)?))
    }

    pub async fn serve(
        &self,
        listener: TcpListener,
        raft: Raft<Types>,
        admission: Option<Admission>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let capacity = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let mut handlers = JoinSet::new();
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                done = handlers.join_next(), if !handlers.is_empty() => {
                    if let Some(Err(error)) = done {
                        return Err(eyre!("quorum request task failed: {error}"));
                    }
                }
                accepted = listener.accept() => {
                    let (socket, _) = accepted.wrap_err("accept quorum connection")?;
                    let Ok(permit) = capacity.clone().try_acquire_owned() else {
                        metrics::counter!("worldchain.ha.rpc_rejected").increment(1);
                        continue;
                    };
                    let network = self.clone();
                    let raft = raft.clone();
                    let admission = admission.clone();
                    handlers.spawn(async move {
                        let _permit = permit;
                        match timeout(RPC_TIMEOUT, network.handle(socket, raft, admission)).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => metrics::counter!("worldchain.ha.rpc_failed").increment(1),
                            Err(_) => metrics::counter!("worldchain.ha.rpc_timed_out").increment(1),
                        }
                    });
                }
            }
        }
        handlers.shutdown().await;
        Ok(())
    }

    async fn handle(
        &self,
        socket: TcpStream,
        raft: Raft<Types>,
        admission: Option<Admission>,
    ) -> Result<()> {
        let mut tls = self.inner.acceptor.accept(socket).await?;
        let peer_cert = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first());
        let id = self
            .inner
            .peers
            .borrow()
            .iter()
            .find_map(|(&id, peer)| (peer_cert == Some(&peer.certificate)).then_some(id))
            .filter(|id| *id != self.own_id)
            .ok_or_else(|| eyre!("quorum peer TLS identity not recognized"))?;
        let request: Request = read(&mut tls).await?;
        ensure!(
            request.fleet == self.fleet,
            "quorum request belongs to a different fleet"
        );
        ensure!(
            request
                .message
                .vote()
                .is_none_or(|vote| vote.leader_id().voted_for() == Some(id)),
            "Raft sender does not match TLS identity"
        );
        match request.message {
            Message::Append(request) => {
                write(&mut tls, &raft.append_entries(request).await).await?
            }
            Message::Vote(request) => write(&mut tls, &raft.vote(request).await).await?,
            Message::Snapshot(request) => {
                let length = request
                    .offset
                    .checked_add(u64::try_from(request.data.len())?);
                ensure!(
                    length.is_some_and(|length| length <= MAX_SNAPSHOT_BYTES),
                    "quorum snapshot exceeds its byte limit"
                );
                write(&mut tls, &raft.install_snapshot(request).await).await?;
            }
            Message::Admission(checkpoint) => {
                let admission = admission.ok_or_else(|| eyre!("fleet expansion is disabled"))?;
                write(&mut tls, &admission.report(id, checkpoint, &raft).await?).await?;
            }
        }
        Ok(())
    }

    pub async fn probe(&self, target: u64, checkpoint: Option<Checkpoint>) -> Result<Report> {
        timeout(
            Duration::from_millis(650),
            self.exchange(target, Message::Admission(checkpoint)),
        )
        .await
        .wrap_err("admission peer deadline")?
    }

    async fn exchange<T: DeserializeOwned>(&self, target: u64, message: Message) -> Result<T> {
        let peer = self
            .inner
            .peers
            .borrow()
            .get(&target)
            .cloned()
            .ok_or_else(|| eyre!("Raft peer is not configured"))?;
        let tcp = TcpStream::connect(peer.address).await?;
        tcp.set_nodelay(true)?;
        let mut socket = self.inner.connector.connect(peer.name, tcp).await?;
        let certificate = socket
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first());
        ensure!(
            certificate == Some(&peer.certificate),
            "Raft response TLS peer mismatch"
        );
        write(
            &mut socket,
            &Request {
                fleet: self.fleet,
                message,
            },
        )
        .await?;
        read(&mut socket).await
    }
}

pub(super) struct Connection {
    target: u64,
    network: Network,
}

impl RaftNetworkFactory<Types> for Network {
    type Network = Connection;

    async fn new_client(&mut self, target: u64, _node: &BasicNode) -> Self::Network {
        Connection {
            target,
            network: self.clone(),
        }
    }
}

impl Connection {
    #[expect(
        clippy::result_large_err,
        reason = "matches the OpenRaft network trait error"
    )]
    async fn request<T, E>(
        &self,
        message: Message,
        option: RPCOption,
    ) -> Result<T, RPCError<u64, BasicNode, E>>
    where
        T: DeserializeOwned,
        E: std::error::Error + DeserializeOwned,
    {
        let result = timeout(
            option.hard_ttl().min(RPC_TIMEOUT),
            self.network.exchange::<Result<T, E>>(self.target, message),
        )
        .await
        .map_err(|error| RPCError::Unreachable(Unreachable::new(&error)))?
        .map_err(|error| RPCError::Unreachable(Unreachable::new(&io::Error::other(error))))?;
        result.map_err(|error| RPCError::RemoteError(RemoteError::new(self.target, error)))
    }
}

impl RaftNetwork<Types> for Connection {
    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<Types>,
        option: RPCOption,
    ) -> Result<AppendEntriesResponse<u64>, RPCError<u64, BasicNode, RaftError<u64>>> {
        self.request(Message::Append(rpc), option).await
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<u64>,
        option: RPCOption,
    ) -> Result<VoteResponse<u64>, RPCError<u64, BasicNode, RaftError<u64>>> {
        self.request(Message::Vote(rpc), option).await
    }

    async fn install_snapshot(
        &mut self,
        rpc: InstallSnapshotRequest<Types>,
        option: RPCOption,
    ) -> Result<
        InstallSnapshotResponse<u64>,
        RPCError<u64, BasicNode, RaftError<u64, InstallSnapshotError>>,
    > {
        self.request(Message::Snapshot(rpc), option).await
    }
}

fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    CertificateDer::pem_file_iter(path)
        .wrap_err("read quorum certificate file")?
        .collect::<Result<Vec<_>, _>>()
        .wrap_err("decode quorum certificate file")
}

async fn read<T: DeserializeOwned>(socket: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let len = usize::try_from(socket.read_u32().await?)?;
    ensure!(
        (1..=MAX_RPC_BYTES).contains(&len),
        "Raft frame exceeds its byte limit"
    );
    let mut bytes = vec![0; len];
    socket.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(|_| eyre!("invalid Raft request or response"))
}

async fn write<T: Serialize>(socket: &mut (impl AsyncWrite + Unpin), message: &T) -> Result<()> {
    let bytes = serde_json::to_vec(message).wrap_err("encode Raft request or response")?;
    ensure!(
        (1..=MAX_RPC_BYTES).contains(&bytes.len()),
        "Raft frame exceeds its byte limit"
    );
    socket.write_u32(u32::try_from(bytes.len())?).await?;
    socket.write_all(&bytes).await?;
    socket.flush().await?;
    Ok(())
}
