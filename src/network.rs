use std::{
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, ensure, Result};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpSocket, TcpStream, UdpSocket},
    time::{timeout, Instant},
};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

use crate::{
    identity::{fingerprint, Fingerprint, Identity},
    platform::Input,
    routing::Desktop,
    service::Device,
};

const DISCOVER: &[u8] = b"MS-V/1 DISCOVER";
const MAX_FRAME: usize = 32 * 1024;
const IO_TIMEOUT: Duration = Duration::from_millis(900);
const WRITE_TIMEOUT: Duration = Duration::from_millis(350);
pub(crate) const HEARTBEAT: Duration = Duration::from_millis(250);
pub(crate) const DEADLINE: Duration = Duration::from_millis(1300);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Packet {
    Identify {
        name: String,
    },
    Confirm {
        accepted: bool,
    },
    HostReady {
        #[serde(default)]
        sharing: bool,
        #[serde(default)]
        elevated_input: bool,
    },
    PeerReady {
        #[serde(default)]
        sharing: bool,
        token: [u8; 16],
        desktop: Desktop,
        interactive: bool,
        generation: u32,
        #[serde(default)]
        input_challenge: Option<crate::elevated::Challenge>,
    },
    Desktop {
        desktop: Desktop,
        interactive: bool,
        generation: u32,
        #[serde(default)]
        input_challenge: Option<crate::elevated::Challenge>,
    },
    Audio {
        token: [u8; 16],
    },
    AudioReady,
    Sharing { token: [u8; 16] },
    SharingReady,
    FileData { token: [u8; 16], id: crate::sharing::Id },
    Input {
        event: Input,
        generation: u32,
    },
    ProtectedInput { input: crate::elevated::SignedInput },
    HelperConnect { public_key: Vec<u8> },
    HelperReady { challenge: crate::elevated::Challenge },
    HelperInteractive { interactive: bool },
    Ping,
    Pong,
    Disconnect {
        forget: bool,
    },
    Disconnected,
}

pub(crate) fn nonce() -> Result<[u8; 16]> {
    let mut token = [0; 16];
    SystemRandom::new()
        .fill(&mut token)
        .map_err(|_| anyhow!("无法生成会话标识"))?;
    Ok(token)
}

pub(crate) fn private(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local() || (cfg!(test) && ip.is_loopback())
}

pub(crate) fn lan_address() -> Option<Ipv4Addr> {
    #[cfg(windows)]
    if let Some((address, _)) = crate::platform::lan_interfaces().first() {
        return Some(*address);
    }
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if private(ip) => Some(ip),
        _ => None,
    }
}

fn prefix_for(address: Ipv4Addr) -> Option<u8> {
    #[cfg(windows)]
    return crate::platform::lan_interfaces()
        .into_iter()
        .find_map(|(ip, prefix)| (ip == address).then_some(prefix));
    #[cfg(not(windows))]
    {
        let _ = address;
        None
    }
}

fn prefix_mask(reported: u8) -> u32 {
    u32::MAX << (32 - reported)
}

fn same_subnet(a: Ipv4Addr, b: Ipv4Addr, mask: Option<u32>) -> bool {
    mask.is_none_or(|mask| u32::from(a) & mask == u32::from(b) & mask)
}

pub(crate) struct SecureStream {
    pub io: TlsStream<TcpStream>,
    pub fingerprint: Fingerprint,
    pub public_key: Vec<u8>,
    pub comparison: [u8; 16],
}

fn metadata(io: TlsStream<TcpStream>) -> Result<SecureStream> {
    let (_, state) = io.get_ref();
    ensure!(
        state.alpn_protocol() == Some(b"ms-v/1"),
        "对方协议版本不匹配"
    );
    let key = state
        .peer_certificates()
        .and_then(|certs| certs.first())
        .ok_or_else(|| anyhow!("没有收到设备的公钥"))?;
    let public_key = key.as_ref().to_vec();
    let fingerprint = fingerprint(&public_key);
    let comparison =
        match &io {
            TlsStream::Client(stream) => stream.get_ref().1.export_keying_material(
                [0; 16],
                b"ms-v/1 pair confirmation",
                None,
            ),
            TlsStream::Server(stream) => stream.get_ref().1.export_keying_material(
                [0; 16],
                b"ms-v/1 pair confirmation",
                None,
            ),
        }?;
    Ok(SecureStream {
        io,
        fingerprint,
        public_key,
        comparison,
    })
}

pub(crate) async fn connect(
    addr: SocketAddrV4,
    identity: &Identity,
    pin: Option<Fingerprint>,
    origin: Option<Ipv4Addr>,
) -> Result<SecureStream> {
    let client = TcpSocket::new_v4()?;
    if let Some(ip) = origin {
        client.bind(SocketAddrV4::new(ip, 0).into())?;
    }
    let socket = timeout(IO_TIMEOUT, client.connect(addr.into()))
        .await
        .map_err(|_| anyhow!("连接设备超时"))??;
    socket.set_nodelay(true)?;
    let tls = TlsConnector::from(Arc::new(identity.client(pin)?));
    let stream = timeout(
        IO_TIMEOUT,
        tls.connect(ServerName::try_from("ms-v.invalid")?, socket),
    )
    .await
    .map_err(|_| anyhow!("设备身份验证超时"))??;
    metadata(stream.into())
}

pub(crate) async fn accept(
    socket: TcpStream,
    identity: &Identity,
    pin: Option<Fingerprint>,
) -> Result<SecureStream> {
    socket.set_nodelay(true)?;
    let tls = TlsAcceptor::from(Arc::new(identity.server(pin)?));
    metadata(timeout(IO_TIMEOUT, tls.accept(socket)).await??.into())
}

pub(crate) struct Receiver<R> {
    reader: R,
    pending: Vec<u8>,
    limit: usize,
}

impl<R: AsyncRead + Unpin> Receiver<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            pending: Vec::new(),
            limit: MAX_FRAME,
        }
    }

    pub fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    pub async fn frame(&mut self) -> Result<Vec<u8>> {
        loop {
            if self.pending.len() >= 4 {
                let len = u32::from_be_bytes(self.pending[..4].try_into().unwrap()) as usize;
                ensure!((1..=self.limit).contains(&len), "帧长度超出范围");
                if self.pending.len() >= len + 4 {
                    let payload = self.pending[4..len + 4].to_vec();
                    self.pending.drain(..len + 4);
                    return Ok(payload);
                }
            }
            let mut bytes = [0u8; 8192];
            let read = self.reader.read(&mut bytes).await?;
            if read == 0 {
                return Err(PeerEof.into());
            }
            self.pending.extend_from_slice(&bytes[..read]);
        }
    }

    pub async fn packet(&mut self) -> Result<Packet> {
        Ok(serde_json::from_slice(&self.frame().await?)?)
    }

    pub async fn timed(&mut self) -> Result<Packet> {
        timeout(DEADLINE, self.packet()).await?
    }
}

#[derive(Debug)]
pub(crate) struct PeerEof;

impl std::fmt::Display for PeerEof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("对方已断开连接")
    }
}

impl std::error::Error for PeerEof {}

pub(crate) async fn send_frame(
    writer: &mut (impl AsyncWrite + Unpin),
    payload: &[u8],
) -> Result<()> {
    send_bounded(writer, payload, MAX_FRAME).await
}

pub(crate) async fn send_bounded(
    writer: &mut (impl AsyncWrite + Unpin),
    payload: &[u8],
    limit: usize,
) -> Result<()> {
    ensure!(
        !payload.is_empty() && payload.len() <= limit,
        "帧长度超出范围"
    );
    let mut buffer = Vec::with_capacity(payload.len() + 4);
    buffer.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buffer.extend_from_slice(payload);
    timeout(WRITE_TIMEOUT, async {
        writer.write_all(&buffer).await?;
        writer.flush().await
    })
    .await??;
    Ok(())
}

pub(crate) async fn send(writer: &mut (impl AsyncWrite + Unpin), packet: &Packet) -> Result<()> {
    send_frame(writer, &serde_json::to_vec(packet)?).await
}

#[derive(Serialize, Deserialize)]
struct Advertisement {
    name: String,
    fingerprint: Fingerprint,
    protocol: u8,
}

pub(crate) async fn respond(
    socket: UdpSocket,
    ip: Ipv4Addr,
    name: String,
    fingerprint: Fingerprint,
) -> Result<()> {
    let outbound = UdpSocket::bind((ip, 0)).await?;
    let mask = prefix_for(ip).map(prefix_mask);
    let response = serde_json::to_vec(&Advertisement {
        name,
        fingerprint,
        protocol: 1,
    })?;
    let mut buf = [0; 32];
    loop {
        let (size, source) = socket.recv_from(&mut buf).await?;
        if matches!(source.ip(), std::net::IpAddr::V4(from) if private(from) && from != ip && same_subnet(from, ip, mask))
            && &buf[..size] == DISCOVER
        {
            let _ = outbound.send_to(&response, source).await;
        }
    }
}

pub(crate) async fn discover(
    ip: Option<Ipv4Addr>,
    port: u16,
    wait: Duration,
) -> Result<Vec<Device>> {
    let local = ip
        .or_else(lan_address)
        .ok_or_else(|| anyhow!("未检测到本机局域网 IPv4 地址"))?;
    let mask = prefix_for(local).map(prefix_mask);
    let socket = UdpSocket::bind((local, 0)).await?;
    socket.set_broadcast(true)?;
    let broadcast = mask.map_or(Ipv4Addr::BROADCAST, |mask| {
        Ipv4Addr::from(u32::from(local) | !mask)
    });
    socket
        .send_to(DISCOVER, (broadcast, port))
        .await?;
    let until = Instant::now() + wait;
    let mut found = Vec::<Device>::new();
    let mut buffer = [0; 1024];
    while let Ok(Ok((size, source))) =
        tokio::time::timeout_at(until, socket.recv_from(&mut buffer)).await
    {
        let std::net::IpAddr::V4(address) = source.ip() else {
            continue;
        };
        if !private(address)
            || !same_subnet(local, address, mask)
            || found.iter().any(|d| d.address == address)
        {
            continue;
        }
        if let Ok(msg) = serde_json::from_slice::<Advertisement>(&buffer[..size]) {
            if msg.protocol != 1 || msg.name.len() > 96 {
                continue;
            }
            found.push(Device {
                address,
                name: msg.name,
                fingerprint: msg.fingerprint,
            });
            if found.len() >= 32 {
                break;
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn sharing_capabilities_are_compatible_with_legacy_handshakes() {
        #[derive(Serialize, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Legacy {
            HostReady,
            PeerReady { token: [u8; 16], desktop: Desktop, interactive: bool, generation: u32 },
        }

        let token = [7; 16];
        let desktop = Desktop::default();
        let old = serde_json::to_vec(&Legacy::HostReady).unwrap();
        assert!(matches!(serde_json::from_slice::<Packet>(&old).unwrap(), Packet::HostReady { sharing: false, elevated_input: false }));
        let new = serde_json::to_vec(&Packet::HostReady { sharing: true, elevated_input: true }).unwrap();
        assert!(matches!(serde_json::from_slice::<Legacy>(&new).unwrap(), Legacy::HostReady));

        let old = serde_json::to_vec(&Legacy::PeerReady {
            token, desktop: desktop.clone(), interactive: true, generation: 5,
        }).unwrap();
        assert!(matches!(serde_json::from_slice::<Packet>(&old).unwrap(), Packet::PeerReady { sharing: false, generation: 5, .. }));
        let new = serde_json::to_vec(&Packet::PeerReady {
            sharing: true, token, desktop, interactive: true, generation: 5, input_challenge: Some([8; 16]),
        }).unwrap();
        assert!(matches!(serde_json::from_slice::<Legacy>(&new).unwrap(), Legacy::PeerReady { generation: 5, .. }));
    }

    #[tokio::test]
    async fn tls_authenticates_both_pins_and_agrees_on_pairing_code() {
        let base = std::env::temp_dir().join(format!("ms-v-tls-{}", hex::encode(nonce().unwrap())));
        let host = Identity::open(&base.join("host")).unwrap();
        let peer = Identity::open(&base.join("peer")).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            panic!()
        };
        let (host_stream, peer_stream) = tokio::join!(
            connect(address, &host, Some(peer.fingerprint), None),
            async {
                accept(
                    listener.accept().await.unwrap().0,
                    &peer,
                    Some(host.fingerprint),
                )
                .await
            },
        );
        let host_stream = host_stream.unwrap();
        let peer_stream = peer_stream.unwrap();
        assert_eq!(host_stream.comparison, peer_stream.comparison);
        assert_eq!(host_stream.fingerprint, peer.fingerprint);
        assert_eq!(peer_stream.fingerprint, host.fingerprint);
        let (rejected, _) = tokio::join!(connect(address, &host, Some([0; 32]), None), async {
            accept(
                listener.accept().await.unwrap().0,
                &peer,
                Some(host.fingerprint),
            )
            .await
        },);
        assert!(rejected.is_err());
        std::fs::remove_dir_all(base).unwrap();
    }
}
