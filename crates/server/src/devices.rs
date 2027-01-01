//! Local-only control plane for the App. Peers only reach a regular RPC Connection.
use super::{Options, Output, connection};
use pie_core::{cancel::Cancel, frontend::LockExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, oneshot},
    time::timeout,
};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;
const DISCOVERY: u16 = 39471;
const OFFER: &[u8] = b"pie/3 discover";
const RELAY: &str = "transit.magic-wormhole.io:4001";
const PROBE: u8 = 3;
const HANDSHAKE: Duration = Duration::from_secs(10);
const MAX: usize = 48 * 1024 * 1024;

// Keep saved host metadata across upgrades, even on Pie-only mobile builds.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct SshHost {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub fingerprint: String,
    pub identity: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Peer {
    #[serde(default)]
    phone: bool,
    name: String,
    address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fallback: Option<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relay: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh: Option<SshHost>,
}
#[derive(Serialize, Deserialize)]
struct Book {
    private: Vec<u8>,
    public: Vec<u8>,
    port: u16,
    peers: BTreeMap<String, Peer>,
}
struct Link {
    generation: u64,
    tx: mpsc::Sender<String>,
    stop: Cancel,
    outgoing: bool,
}
struct Invite {
    code: String,
    expires: Instant,
    tries: u8,
    pending: Option<(String, oneshot::Sender<bool>)>,
    stop: Cancel,
}

impl Drop for Invite {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

enum Route {
    Direct(Option<SocketAddr>),
    Relay,
}

struct State {
    book: Book,
    links: BTreeMap<String, Link>,
    connecting: BTreeSet<String>,
    invite: Option<Invite>,
    pairing: Option<(String, Cancel)>,
}
pub(super) struct Devices {
    options: Arc<Options>,
    out: Output,
    name: String,
    file: PathBuf,
    state: Mutex<State>,
    listener: tokio::sync::Mutex<Vec<SocketAddr>>,
    relay: Option<String>,
    discovery: bool,
}
// Advertise only addresses we can actually listen on. Prefer a global IPv6
// address on a physical interface and keep IPv4 for networks without IPv6.
fn addresses(bound: &[SocketAddr]) -> Result<Vec<SocketAddr>> {
    let mut interfaces = if_addrs::get_if_addrs()?;
    interfaces.retain(|a| {
        !a.is_loopback()
            && !a.is_link_local()
            && !a.ip().is_unspecified()
            && !a.ip().is_multicast()
            && a.is_oper_up()
    });
    interfaces.sort_by_key(|a| {
        (
            a.is_p2p,
            match a.ip() {
                IpAddr::V6(ip) if ip.segments()[0] >> 13 == 1 => 0,
                IpAddr::V4(ip) if ip.is_private() => 1,
                IpAddr::V4(_) => 2,
                _ => 3,
            },
        )
    });
    let mut addrs: Vec<SocketAddr> = vec![];
    for iface in interfaces {
        let same = |addr: &SocketAddr| addr.is_ipv6() == iface.ip().is_ipv6();
        if !addrs.iter().any(same)
            && let Some(addr) = bound.iter().find(|a| same(a))
        {
            addrs.push(SocketAddr::new(iface.ip(), addr.port()));
        }
    }
    if addrs.is_empty() {
        for a in bound {
            addrs.push(SocketAddr::new(
                if a.is_ipv6() {
                    Ipv6Addr::LOCALHOST.into()
                } else {
                    Ipv4Addr::LOCALHOST.into()
                },
                a.port(),
            ));
        }
    }
    Ok(addrs)
}

fn bind(addr: SocketAddr) -> std::io::Result<TcpListener> {
    use socket2::{Domain, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(128)?;
    TcpListener::from_std(socket.into())
}

// The public meeting number has no authentication role. Neither the PAKE
// password nor a device key is ever sent to the transit service.
fn meeting(code: &str) -> String {
    format!("70696501{:0>56}", &code[..6])
}
fn ticket() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

// Magic Wormhole transit-v1 only joins two byte streams. After "ok" the
// socket goes through exactly the same authentication as a LAN socket.
async fn transit(server: &str, token: &str) -> Result<TcpStream> {
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("无效的中继标识".into());
    }
    let mut stream = timeout(HANDSHAKE, TcpStream::connect(server)).await??;
    let side = getrandom::u64()?;
    stream
        .write_all(format!("please relay {token} for side {side:016x}\n").as_bytes())
        .await?;
    let mut reply = [0; 3];
    stream.read_exact(&mut reply).await?;
    if &reply != b"ok\n" {
        return Err("中继未就绪".into());
    }
    Ok(stream)
}

fn random_code() -> Result<String> {
    // Avoid a biased last group.
    loop {
        let n = getrandom::u32()?;
        if n < 4_294_000_000 {
            return Ok(format!("{:06}", n % 1_000_000));
        }
    }
}
fn label(s: &str) -> Result<String> {
    let n = s.trim();
    if n.is_empty() || n.len() > 120 || n.chars().any(char::is_control) {
        return Err("设备名称无效".into());
    }
    Ok(n.to_owned())
}
fn key(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
impl Devices {
    pub fn new(options: Arc<Options>, out: Output) -> Result<Arc<Self>> {
        let file = options.storage.global.join("devices.json");
        let book: Book = match fs::read(&file) {
            Ok(data) => serde_json::from_slice(&data)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let k = snow::Builder::new("Noise_XX_25519_ChaChaPoly_SHA256".parse()?)
                    .generate_keypair()?;
                Book {
                    private: k.private,
                    public: k.public,
                    port: 0,
                    peers: BTreeMap::new(),
                }
            }
            Err(e) => return Err(e.into()),
        };
        if book.private.len() != 32 || book.public.len() != 32 {
            return Err("设备身份文件无效".into());
        }
        let name = if cfg!(target_os = "ios") {
            "iPhone".to_string()
        } else if cfg!(target_os = "android") {
            "Android".to_string()
        } else {
            gethostname::gethostname()
                .to_string_lossy()
                .trim_end_matches(".local")
                .to_owned()
        };
        let this = Arc::new(Self {
            options,
            out,
            name,
            file,
            state: Mutex::new(State {
                book,
                links: Default::default(),
                connecting: Default::default(),
                invite: None,
                pairing: None,
            }),
            listener: Default::default(),
            discovery: std::env::var("PIE_DISCOVERY").as_deref() != Ok("off"),
            relay: match std::env::var("PIE_RELAY").unwrap_or_else(|_| RELAY.into()) {
                s if s.is_empty() || s == "off" => None,
                s => Some(s),
            },
        });
        let d = this.clone();
        tokio::spawn(async move { d.reconnect().await });
        Ok(this)
    }
    fn save(&self, book: &Book) -> Result<()> {
        fs::create_dir_all(self.file.parent().unwrap())?;
        let tmp = self
            .file
            .with_extension(format!("{}.tmp", getrandom::u64()?));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        let result = (|| -> Result<()> {
            f.write_all(&serde_json::to_vec_pretty(book)?)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &self.file)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
    fn list(&self) -> Value {
        let s = self.state.lock_ok();
        let peers: Vec<_> = s.book.peers.iter()
            .filter(|(_, peer)| !cfg!(any(target_os = "ios", target_os = "android")) || peer.ssh.is_none())
            .map(|(id, p)| {
                let link = s.links.get(id);
                json!({
                    "id": id, "phone": p.phone, "name": p.name, "address": p.address,
                    "ssh": p.ssh.is_some(), "key_file": p.ssh.as_ref().is_some_and(|h| !h.identity.is_empty()),
                    "online": link.is_some(), "connecting": s.connecting.contains(id),
                    "generation": link.map(|l| l.generation.to_string())
                })
            })
            .collect();
        json!({"name":self.name,"devices":peers})
    }
    fn update(&self) {
        self.out
            .send(json!({"jsonrpc":"2.0","method":"device/changed","params":self.list()}))
    }
    fn forward(&self, id: &str, line: &str) -> Result<()> {
        let msg: Value = serde_json::from_str(line)?;
        self.out.send(
            json!({"jsonrpc":"2.0","method":"device/message","params":{"device":id,"message":msg}}),
        );
        Ok(())
    }
    pub fn receive(self: &Arc<Self>, req: Value) {
        let m = req["method"].as_str().unwrap_or("");
        let p = &req["params"];
        if m == "device/send" {
            let peer = p["device"].as_str().unwrap_or("");
            let message = &p["message"];
            let s = self.state.lock_ok();
            let ok = s
                .links
                .get(peer)
                .is_some_and(|l| l.tx.try_send(message.to_string()).is_ok());
            if !ok {
                let failure = json!({"jsonrpc":"2.0","id":message["id"],
                    "error":{"code":-32006,"message":"设备离线或连接繁忙"}});
                let _ = self.forward(peer, &failure.to_string());
            }
            return;
        }
        let d = self.clone();
        tokio::spawn(async move {
            let id = req["id"].clone();
            match d
                .handle(req["method"].as_str().unwrap_or(""), &req["params"])
                .await
            {
                Ok(r) => d.out.ok(id, r),
                Err(e) => d.out.error(id, -32006, e),
            }
        });
    }
    async fn handle(self: &Arc<Self>, m: &str, p: &Value) -> Result<Value> {
        match m {
            "device/list" => Ok(self.list()),
            "device/scan" => {
                use base64::Engine;
                let data = p["pixels"]
                    .as_str()
                    .filter(|s| s.len() <= 214000)
                    .ok_or("无效图片")?;
                let pixels = base64::engine::general_purpose::STANDARD.decode(data)?;
                if pixels.len() != 400 * 400 {
                    return Err("无效图片".into());
                }
                let mut scanner = quircs::Quirc::default();
                for grid in scanner.identify(400, 400, &pixels).flatten() {
                    if let Ok(data) = grid.decode() {
                        return Ok(json!(String::from_utf8(data.payload)?));
                    }
                }
                Ok(Value::Null)
            }
            "device/code" => {
                let addrs = addresses(&self.listen().await?)?;
                let address = addrs[0];
                let fallback = addrs.get(1);
                let code = format!("{}{}", random_code()?, random_code()?);
                let public = key(&self.state.lock_ok().book.public);
                let endpoints = addrs
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                let qr = qrcode::QrCode::new(format!("pie://pair/{endpoints}/{code}/{public}"))?;
                let stop = Cancel::new();
                self.state.lock_ok().invite = Some(Invite {
                    code: code.clone(),
                    expires: Instant::now() + Duration::from_secs(120),
                    tries: 0,
                    pending: None,
                    stop: stop.clone(),
                });
                #[cfg(target_vendor = "apple")]
                if self.discovery {
                    let addr = addrs
                        .iter()
                        .find(|a| a.is_ipv4())
                        .copied()
                        .unwrap_or(address);
                    if let Some(service) = super::bonjour::advertise(&code[..6], addr, 0) {
                        let cancel = stop.clone();
                        tokio::spawn(async move {
                            let _ = timeout(Duration::from_secs(120), cancel.cancelled()).await;
                            drop(service);
                        });
                    }
                }
                if self.relay.is_some() {
                    let d = self.clone();
                    let pin = code.clone();
                    tokio::spawn(async move { d.offer(pin, stop).await });
                }
                let cells = qr
                    .to_colors()
                    .into_iter()
                    .map(|c| if c == qrcode::Color::Dark { '1' } else { '0' })
                    .collect::<String>();
                Ok(
                    json!({"address":address,"fallback":fallback,"code":code,"cells":cells,"width":qr.width(),"relay":self.relay.is_some()}),
                )
            }
            "device/expire" => {
                let mut s = self.state.lock_ok();
                if s.invite.as_ref().is_some_and(|i| p["code"] == i.code) {
                    s.invite = None;
                }
                Ok(json!({}))
            }
            "device/confirm" => {
                let mut s = self.state.lock_ok();
                let invite = s
                    .invite
                    .as_mut()
                    .filter(|i| {
                        i.expires > Instant::now()
                            && i.pending
                                .as_ref()
                                .is_some_and(|(id, _)| p["request"] == *id)
                    })
                    .ok_or("配对请求已失效")?;
                let (_, tx) = invite.pending.take().unwrap();
                s.invite = None;
                tx.send(p["allow"] == true).map_err(|_| "配对请求已结束")?;
                Ok(json!({}))
            }
            "device/cancel" => {
                let mut s = self.state.lock_ok();
                if let Some((id, stop)) = &s.pairing
                    && p["request"] == *id
                {
                    stop.cancel();
                    s.pairing = None;
                }
                Ok(json!({}))
            }
            "device/pair" => {
                let code = p["code"].as_str().ok_or("请输入配对码")?;
                if !matches!(code.len(), 6 | 12) || !code.bytes().all(|b| b.is_ascii_digit()) {
                    return Err("请输入六位配对码".into());
                }
                let parse = |s: &str| {
                    s.parse::<SocketAddr>()
                        .ok()
                        .filter(|a| {
                            a.port() != 0 && !a.ip().is_unspecified() && !a.ip().is_multicast()
                        })
                        .ok_or("二维码无效，请重新扫描")
                };
                self.listen().await?;
                // QR carries the public room + the six private digits. For manual
                // pairing only the room travels over discovery, never the PIN.
                let full;
                let (addr, code) = if code.len() == 6 {
                    let (addr, room) = self.discover().await?;
                    full = format!("{room}{code}");
                    (Some(addr), full.as_str())
                } else {
                    (p["address"].as_str().map(parse).transpose()?, code)
                };
                let fallback = p["fallback"].as_str().map(parse).transpose()?;
                let known = p["key"].as_str();
                let direct = match addr {
                    Some(a) => Self::direct(a, fallback).await.ok(),
                    None => None,
                };
                let (mut socket, route) = match direct {
                    Some(d) => d,
                    None => {
                        let server = self
                            .relay
                            .as_deref()
                            .ok_or("未找到正在配对的设备，请检查网络或重新扫码")?;
                        let socket =
                            timeout(Duration::from_secs(18), transit(server, &meeting(code)))
                                .await
                                .map_err(|_| "未找到设备，请确认对方仍停留在配对页，配对码未过期")?
                                .map_err(|_| "无法连接中继，请检查网络或在同一网络扫码")?;
                        (socket, Route::Relay)
                    }
                };
                socket.write_u8(2).await?;
                let id = self
                    .authenticate(socket, true, Some(code), known, route)
                    .await
                    .map_err(|_| "配对未完成，请检查配对码并在出码端确认")?;
                Ok(json!({"device":id}))
            }
            "device/remove" => {
                let id = p["device"].as_str().ok_or("需要设备 ID")?;
                {
                    let mut s = self.state.lock_ok();
                    let peer = s.book.peers.remove(id).ok_or("设备不存在")?;
                    if let Err(e) = self.save(&s.book) {
                        s.book.peers.insert(id.into(), peer);
                        return Err(e);
                    }
                    if let Some(l) = s.links.remove(id) {
                        l.stop.cancel()
                    }
                    s.connecting.remove(id);
                }
                self.update();
                Ok(json!({}))
            }
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            "device/ssh" => self.ssh(p).await,
            _ => Err("未知设备操作".into()),
        }
    }
    async fn listen(self: &Arc<Self>) -> Result<Vec<SocketAddr>> {
        let mut bound = self.listener.lock().await;
        if !bound.is_empty() {
            return Ok(bound.clone());
        }
        let mut port = self.state.lock_ok().book.port;
        let limit = Arc::new(tokio::sync::Semaphore::new(16));
        for ip in [
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        ] {
            let tcp = match bind(SocketAddr::new(ip, port)) {
                Ok(t) => t,
                Err(e) if ip.is_ipv4() && bound.is_empty() => return Err(e.into()),
                Err(_) => continue,
            };
            let addr = tcp.local_addr()?;
            port = addr.port();
            bound.push(addr);
            self.state.lock_ok().book.port = port;
            let d = self.clone();
            let limit = limit.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _=d.out.stop.cancelled()=>break,
                        c=tcp.accept()=>{
                            let Ok((stream,_))=c else{break};
                            let Ok(permit)=limit.clone().try_acquire_owned() else{continue};
                            let dev=d.clone();
                            tokio::spawn(async move{
                                let _permit=permit;
                                let _=dev.accept(stream,None).await;
                            });
                        }
                    }
                }
            });
        }
        if !self.discovery || !bound.iter().any(SocketAddr::is_ipv4) {
            return Ok(bound.clone());
        }
        let d = self.clone();
        tokio::spawn(async move {
            let Ok(socket) = UdpSocket::bind(("0.0.0.0", DISCOVERY)).await else {
                return;
            };
            let mut buf = [0; 64];
            loop {
                tokio::select! {
                    _=d.out.stop.cancelled()=>break,
                    packet=socket.recv_from(&mut buf)=>{
                        let Ok((len,from))=packet else{break};
                        if &buf[..len] != OFFER { continue; }
                        let mut reply = [0; 8];
                        reply[..2].copy_from_slice(&port.to_be_bytes());
                        {
                            let state = d.state.lock_ok();
                            let Some(invite) = state.invite.as_ref().filter(|i|
                                i.expires > Instant::now() && i.tries < 5 && i.pending.is_none()
                            ) else { continue };
                            reply[2..].copy_from_slice(&invite.code.as_bytes()[..6]);
                        }
                        let _ = socket.send_to(&reply, from).await;
                    }
                }
            }
        });
        Ok(bound.clone())
    }
    async fn discover(&self) -> Result<(SocketAddr, String)> {
        let missing = "未找到配对设备，请确认两端连接同一 Wi-Fi，或改用扫码";
        if !self.discovery {
            return Err(missing.into());
        }
        #[cfg(target_vendor = "apple")]
        if let Ok(Some(found)) = timeout(Duration::from_secs(2), super::bonjour::browse(0)).await {
            return Ok(found);
        }
        let socket = UdpSocket::bind(("0.0.0.0", 0)).await?;
        socket.set_broadcast(true)?;
        socket
            .send_to(OFFER, ("255.255.255.255", DISCOVERY))
            .await
            .map_err(|_| missing)?;
        let mut buf = [0; 9];
        let own = self.state.lock_ok().book.port;
        let ips = if_addrs::get_if_addrs()?;
        timeout(Duration::from_millis(900), async {
            loop {
                let (len, mut a) = socket.recv_from(&mut buf).await?;
                let port = u16::from_be_bytes([buf[0], buf[1]]);
                if len == 8
                    && port != 0
                    && buf[2..8].iter().all(u8::is_ascii_digit)
                    && a.port() == DISCOVERY
                    && !(port == own && ips.iter().any(|ip| ip.ip() == a.ip()))
                {
                    a.set_port(port);
                    return Ok((a, std::str::from_utf8(&buf[2..8])?.to_owned()));
                }
            }
        })
        .await
        .map_err(|_| missing)?
    }
    async fn offer(self: Arc<Self>, code: String, stop: Cancel) {
        let Some(server) = self.relay.as_deref() else {
            return;
        };
        let token = meeting(&code);
        loop {
            let remaining = {
                let s = self.state.lock_ok();
                let Some(i) = s
                    .invite
                    .as_ref()
                    .filter(|i| i.code == code && i.tries < 5 && i.pending.is_none())
                else {
                    return;
                };
                i.expires.saturating_duration_since(Instant::now())
            };
            if remaining.is_zero() {
                return;
            }
            let stream = tokio::select! {
                _=self.out.stop.cancelled()=>return,
                _=stop.cancelled()=>return,
                result=timeout(remaining,transit(server,&token))=>result,
            };
            if let Ok(Ok(socket)) = stream {
                let _ = self.accept(socket, Some(&code)).await;
            }
            tokio::select! {_=stop.cancelled()=>return,_=tokio::time::sleep(Duration::from_secs(3))=>{}}
        }
    }

    async fn reconnect(self: Arc<Self>) {
        let mut jobs = BTreeMap::<String, tokio::task::JoinHandle<()>>::new();
        loop {
            let peers: BTreeMap<_, _> = {
                let s = self.state.lock_ok();
                s.book
                    .peers
                    .iter()
                    .filter(|(id, p)| p.ssh.is_none() && !s.links.contains_key(*id))
                    .map(|(id, p)| (id.clone(), p.clone()))
                    .collect()
            };
            jobs.retain(|id, job| {
                if !peers.contains_key(id) {
                    job.abort();
                }
                peers.contains_key(id) && !job.is_finished()
            });
            if !peers.is_empty() && self.listen().await.is_ok() {
                for (id, peer) in peers {
                    if jobs.contains_key(&id) {
                        continue;
                    }
                    let dev = self.clone();
                    jobs.insert(
                        id.clone(),
                        tokio::spawn(async move {
                            let _ = dev.resume(&id, peer).await;
                            dev.connecting(&id, false);
                        }),
                    );
                }
            }
            tokio::select! {_=self.out.stop.cancelled()=>break,_=tokio::time::sleep(Duration::from_secs(12))=>{}}
        }
        for job in jobs.values() {
            job.abort()
        }
    }

    fn connecting(&self, id: &str, active: bool) {
        let mut s = self.state.lock_ok();
        let changed = if active {
            s.book.peers.contains_key(id)
                && !s.links.contains_key(id)
                && s.connecting.insert(id.into())
        } else {
            s.connecting.remove(id)
        };
        drop(s);
        if changed {
            self.update();
        }
    }

    async fn resume(self: &Arc<Self>, id: &str, peer: Peer) -> Result<()> {
        let direct = match peer.address.parse() {
            Ok(a) => {
                self.connecting(id, true);
                Self::direct(a, peer.fallback).await.ok()
            }
            Err(_) => None,
        };
        let (mut stream, outgoing, route) = if let Some((stream, route)) = direct {
            (stream, true, route)
        } else if let (Some(server), Some(token)) = (&self.relay, peer.relay) {
            // Waiting for a peer at the relay is idle time, not a live connection attempt.
            self.connecting(id, false);
            let outgoing = {
                let s = self.state.lock_ok();
                if s.links.contains_key(id) || !s.book.peers.contains_key(id) {
                    return Ok(());
                }
                key(&s.book.public).as_str() < id
            };
            let stream = timeout(Duration::from_secs(55), transit(server, &token)).await??;
            self.connecting(id, true);
            (stream, outgoing, Route::Relay)
        } else {
            return Ok(());
        };
        if outgoing {
            stream.write_u8(0).await?;
        } else if timeout(HANDSHAKE, stream.read_u8()).await?? != 0 {
            return Err("无效的重连请求".into());
        }
        self.authenticate(stream, outgoing, None, Some(id), route)
            .await?;
        Ok(())
    }

    async fn direct(addr: SocketAddr, fallback: Option<SocketAddr>) -> Result<(TcpStream, Route)> {
        // A TCP proxy or an unrelated service may accept a stale address.
        // Check for Pie before choosing a route. Authentication still pins the key.
        let connect = |a: SocketAddr| {
            timeout(Duration::from_secs(2), async move {
                let mut stream = TcpStream::connect(a).await?;
                stream.write_u8(PROBE).await?;
                if stream.read_u8().await? != PROBE {
                    return Err("未检测到 Pie 设备".into());
                }
                Ok::<_, Error>(stream)
            })
        };
        if let Ok(Ok(stream)) = connect(addr).await {
            return Ok((stream, Route::Direct(fallback)));
        }
        let other = fallback.ok_or("设备暂时无法直连")?;
        Ok((connect(other).await??, Route::Direct(Some(addr))))
    }
    async fn accept(
        self: &Arc<Self>,
        mut socket: TcpStream,
        offered: Option<&str>,
    ) -> Result<String> {
        let mut mode = timeout(HANDSHAKE, socket.read_u8()).await??;
        if offered.is_none() && mode == PROBE {
            socket.write_u8(PROBE).await?;
            mode = timeout(HANDSHAKE, socket.read_u8()).await??;
        }
        let code = match mode {
            0 if offered.is_none() => None,
            2 => {
                let mut s = self.state.lock_ok();
                let i = s
                    .invite
                    .as_mut()
                    .filter(|i| {
                        i.expires > Instant::now()
                            && i.tries < 5
                            && i.pending.is_none()
                            && offered.is_none_or(|pin| pin == i.code)
                    })
                    .ok_or("配对码已失效")?;
                i.tries += 1;
                Some(i.code.clone())
            }
            _ => return Err("无效的连接".into()),
        };
        self.authenticate(
            socket,
            false,
            code.as_deref(),
            None,
            if offered.is_some() {
                Route::Relay
            } else {
                Route::Direct(None)
            },
        )
        .await
    }
    async fn authenticate(
        self: &Arc<Self>,
        mut socket: TcpStream,
        outgoing: bool,
        code: Option<&str>,
        known: Option<&str>,
        route: Route,
    ) -> Result<String> {
        let mut addr = socket.peer_addr()?;
        use spake2::{Ed25519Group, Identity, Password, Spake2};
        socket.set_nodelay(true)?;
        let (private, port) = {
            let s = self.state.lock_ok();
            (s.book.private.clone(), s.book.port)
        };
        let (mut cipher, id, request) = timeout(HANDSHAKE, async {
            // Only a PAKE session key, never the pairing code, is a Noise PSK.
            let psk = if let Some(code) = code {
                let (p, msg) = Spake2::<Ed25519Group>::start_symmetric(
                    &Password::new(code.as_bytes()),
                    &Identity::new(b"pie/pair/1"),
                );
                write_packet(&mut socket, &msg).await?;
                Some(
                    p.finish(&read_packet(&mut socket).await?)
                        .map_err(|_| "配对码错误")?,
                )
            } else {
                None
            };
            let pattern = if psk.is_some() {
                "Noise_XXpsk0_25519_ChaChaPoly_SHA256"
            } else {
                "Noise_XX_25519_ChaChaPoly_SHA256"
            };
            let mut builder = snow::Builder::new(pattern.parse()?).local_private_key(&private)?;
            if let Some(k) = &psk {
                builder = builder.psk(0, k.as_slice().try_into()?)?;
            }
            let mut noise = if outgoing {
                builder.build_initiator()?
            } else {
                builder.build_responder()?
            };
            let mut buf = vec![0; 65535];
            while !noise.is_handshake_finished() {
                if noise.is_my_turn() {
                    let n = noise.write_message(&[], &mut buf)?;
                    write_packet(&mut socket, &buf[..n]).await?;
                } else {
                    noise.read_message(&read_packet(&mut socket).await?, &mut buf)?;
                }
            }
            let id = key(noise.get_remote_static().ok_or("没有远端身份")?);
            {
                let s = self.state.lock_ok();
                if id == key(&s.book.public)
                    || known.is_some_and(|k| id != k)
                    || code.is_none() && !s.book.peers.contains_key(&id)
                {
                    return Err("设备未配对或身份已改变".into());
                }
            }
            let request = key(noise.get_handshake_hash());
            Ok::<_, Error>((noise.into_transport_mode()?, id, request))
        })
        .await??;
        let mut buf = vec![0; 65535];
        // Share a fresh, unrelated reconnect ticket only inside the authenticated hello.
        let ticket = if code.is_some() && !outgoing && self.relay.is_some() {
            Some(ticket()?)
        } else {
            None
        };
        let hello = serde_json::to_vec(
            &json!({"name":self.name,"port":port,"phone":cfg!(any(target_os="ios",target_os="android")),"relay":ticket,"transit":self.relay.is_some()}),
        )?;
        // Withhold our encrypted hello until the person displaying the QR approves.
        let approval = !outgoing && code.is_some();
        if !approval {
            let n = cipher.write_message(&hello, &mut buf)?;
            write_packet(&mut socket, &buf[..n]).await?;
        }
        let packet = if outgoing && code.is_some() {
            let stop = Cancel::new();
            {
                let mut s = self.state.lock_ok();
                if let Some((_, old)) = s.pairing.replace((request.clone(), stop.clone())) {
                    old.cancel();
                }
            }
            self.out.send(json!({"jsonrpc":"2.0","method":"device/pairing","params":{"request":request,"outgoing":true}}));
            let response = tokio::select! {
                r=timeout(Duration::from_secs(120),read_packet(&mut socket))=>r,
                _=stop.cancelled()=>return Err("取消配对".into()),
                _=self.out.stop.cancelled()=>return Err("连接已关闭".into())
            };
            let mut s = self.state.lock_ok();
            if !s.pairing.as_ref().is_some_and(|(r, _)| r == &request) || stop.is_cancelled() {
                return Err("取消配对".into());
            }
            s.pairing = None;
            response??
        } else {
            timeout(HANDSHAKE, read_packet(&mut socket)).await??
        };
        let n = cipher.read_message(&packet, &mut buf)?;
        let remote: Value = serde_json::from_slice(&buf[..n])?;
        let name = label(remote["name"].as_str().ok_or("缺少设备名")?)?;
        if !outgoing {
            addr.set_port(
                remote["port"]
                    .as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|n| *n != 0)
                    .ok_or("无效端口")?,
            );
            if let Some(code) = code {
                let (tx, rx) = oneshot::channel();
                let remaining = {
                    let mut s = self.state.lock_ok();
                    let i = s
                        .invite
                        .as_mut()
                        .filter(|i| {
                            i.code == code && i.expires > Instant::now() && i.pending.is_none()
                        })
                        .ok_or("配对码已失效")?;
                    i.pending = Some((request.clone(), tx));
                    i.expires.saturating_duration_since(Instant::now())
                };
                self.out.send(json!({"jsonrpc":"2.0","method":"device/pairing","params":{"request":request,"device":id,"name":name,"address":matches!(route, Route::Direct(_)).then_some(addr),"outgoing":false}}));
                let accepted = tokio::select! {
                    r=timeout(remaining,rx)=>matches!(r,Ok(Ok(true))),
                    _=socket.read_u8()=>false,
                    _=self.out.stop.cancelled()=>false,
                };
                if !accepted {
                    let mut s = self.state.lock_ok();
                    if s.invite
                        .as_ref()
                        .is_some_and(|i| i.pending.as_ref().is_some_and(|(r, _)| r == &request))
                    {
                        s.invite = None;
                    }
                    self.out.send(json!({"jsonrpc":"2.0","method":"device/expired","params":{"request":request}}));
                    return Err("配对已取消".into());
                }
                let n = cipher.write_message(&hello, &mut buf)?;
                write_packet(&mut socket, &buf[..n]).await?;
            }
        }
        let old = self.state.lock_ok().book.peers.get(&id).cloned();
        let relay = if code.is_none() {
            old.as_ref().and_then(|p| p.relay.clone())
        } else if self.relay.is_none() || remote["transit"] != true {
            None
        } else if outgoing {
            remote["relay"]
                .as_str()
                .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(str::to_owned)
        } else {
            ticket
        };
        let (address, fallback) = match route {
            Route::Direct(alternate) => {
                let fallback = alternate.or_else(|| {
                    old.as_ref().and_then(|p| {
                        p.address
                            .parse::<SocketAddr>()
                            .ok()
                            .filter(|a| a.is_ipv6() != addr.is_ipv6())
                            .or(p.fallback)
                    })
                });
                (addr.to_string(), fallback)
            }
            // The relay's address is never a peer's address.
            Route::Relay => old.map(|p| (p.address, p.fallback)).unwrap_or_default(),
        };
        let peer = Peer {
            phone: remote["phone"] == true,
            address,
            fallback,
            relay,
            name,
            ssh: None,
        };
        let (tx, rx) = mpsc::channel(128);
        let stop = Cancel::new();
        {
            let mut s = self.state.lock_ok();
            if code.is_some() {
                if outgoing {
                    s.invite = None;
                }
            } else if !s.book.peers.contains_key(&id) {
                return Err("设备已移除".into());
            }
            if code.is_none()
                && let Some(old) = s.links.get(&id)
            {
                // Both devices may reconnect simultaneously. Keep the same socket on both ends.
                if old.outgoing == outgoing || outgoing != (key(&s.book.public) < id) {
                    return Ok(id);
                }
            }
            if s.book.peers.get(&id).is_none_or(|p| {
                p.address != peer.address
                    || p.name != peer.name
                    || p.fallback != peer.fallback
                    || p.relay != peer.relay
            }) {
                let old = s.book.peers.insert(id.clone(), peer);
                if let Err(e) = self.save(&s.book) {
                    s.book.peers.remove(&id);
                    if let Some(old) = old {
                        s.book.peers.insert(id, old);
                    }
                    return Err(e);
                }
            }
            s.connecting.remove(&id);
            if let Some(l) = s.links.insert(
                id.clone(),
                Link {
                    generation: getrandom::u64()?,
                    tx: tx.clone(),
                    stop: stop.clone(),
                    outgoing,
                },
            ) {
                l.stop.cancel()
            }
        }
        self.update();
        let d = self.clone();
        let peer = id.clone();
        tokio::spawn(async move {
            d.exchange(&peer, socket, cipher, stop, rx).await;
            d.offline(&peer, &tx)
        });
        Ok(id)
    }

    fn offline(&self, id: &str, tx: &mpsc::Sender<String>) {
        let mut s = self.state.lock_ok();
        if s.links.get(id).is_some_and(|link| link.tx.same_channel(tx)) {
            s.links.remove(id);
            drop(s);
            self.update()
        }
    }

    async fn exchange(
        &self,
        id: &str,
        socket: TcpStream,
        cipher: snow::TransportState,
        stop: Cancel,
        mut requests: mpsc::Receiver<String>,
    ) {
        let (mut r, mut w) = socket.into_split();
        let (mut client, mut replies) = connection(self.options.clone());
        let slow = client.output.stop.clone();
        let state = Mutex::new(cipher);
        // Both ends are RPC servers. The direction byte separates requests from responses
        // even if they have identical JSON-RPC IDs or are callbacks from an extension.
        let read = async {
            let mut line = Vec::new();
            let mut buf = vec![0; 65535];
            loop {
                let data = timeout(Duration::from_secs(55), read_packet(&mut r)).await??;
                let n = state.lock_ok().read_message(&data, &mut buf)?;
                if n == 0 {
                    continue;
                }
                if line.len() + n > MAX {
                    return Err::<(), Error>("消息过长".into());
                }
                line.extend_from_slice(&buf[1..n]);
                match buf[0] {
                    0 => continue,
                    1 => client.receive(std::str::from_utf8(&line)?),
                    2 => self.forward(id, std::str::from_utf8(&line)?)?,
                    _ => return Err("无效消息".into()),
                }
                line.clear()
            }
        };
        let write = async {
            let mut buf = vec![0; 65535];
            let mut tick = tokio::time::interval(Duration::from_secs(18));
            loop {
                let (kind, line) = tokio::select! {
                    msg=requests.recv()=>(1,msg),
                    msg=replies.recv()=>(2,msg),
                    _=tick.tick()=>{
                        let n=state.lock_ok().write_message(&[],&mut buf)?;
                        write_packet(&mut w,&buf[..n]).await?;
                        continue
                    }
                };
                let Some(line) = line else {
                    return Ok::<(), Error>(());
                };
                let mut parts = line.as_bytes().chunks(60000).peekable();
                while let Some(part) = parts.next() {
                    let mut block = vec![if parts.peek().is_some() { 0 } else { kind }];
                    block.extend_from_slice(part);
                    let n = state.lock_ok().write_message(&block, &mut buf)?;
                    write_packet(&mut w, &buf[..n]).await?;
                }
            }
        };
        tokio::select! {
            _=stop.cancelled()=>{},
            _=self.out.stop.cancelled()=>{},
            _=slow.cancelled()=>{},
            _=read=>{},
            _=write=>{},
        }
        client.shutdown().await;
    }
}
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
async fn write_packet(w: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> Result<()> {
    w.write_u16(data.len().try_into()?).await?;
    w.write_all(data).await?;
    Ok(())
}
async fn read_packet(r: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let mut buf = vec![0; r.read_u16().await? as usize];
    r.read_exact(&mut buf).await?;
    Ok(buf)
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
impl Devices {
    async fn ssh(self: &Arc<Self>, p: &Value) -> Result<Value> {
        let old = if let Some(id) = p["device"].as_str() {
            Some(
                self.state
                    .lock_ok()
                    .book
                    .peers
                    .get(id)
                    .cloned()
                    .ok_or("设备不存在")?,
            )
        } else {
            None
        };
        let host = if let Some(peer) = &old {
            peer.ssh.clone().ok_or("不是 SSH 主机")?
        } else {
            let mut host: SshHost = serde_json::from_value(p.clone())?;
            host.host = label(&host.host)?;
            host.user = label(&host.user)?;
            if host.fingerprint.is_empty() {
                let fp =
                    timeout(HANDSHAKE, crate::ssh::fingerprint(&host.host, host.port)).await??;
                return Ok(json!({"fingerprint":fp}));
            }
            host
        };
        let id = format!("ssh:{}@{}:{}", host.user, host.host, host.port);
        let name = label(
            old.as_ref()
                .map(|p| p.name.as_str())
                .or(p["name"].as_str())
                .unwrap_or(&host.host),
        )?;
        if self
            .state
            .lock_ok()
            .book
            .peers
            .get(&id)
            .and_then(|p| p.ssh.as_ref())
            .is_some_and(|s| s.fingerprint != host.fingerprint)
        {
            return Err("SSH 主机指纹变更，请核对后移除旧主机".into());
        }
        let (session, channel) = timeout(
            Duration::from_secs(30),
            host.connect(
                p["password"].as_str().unwrap_or(""),
                p["pem"].as_str().unwrap_or(""),
            ),
        )
        .await??;
        let stop = Cancel::new();
        let (tx, mut rx) = mpsc::channel::<String>(128);
        {
            let mut s = self.state.lock_ok();
            if old.is_some() && !s.book.peers.contains_key(&id) {
                return Err("SSH 主机已移除".into());
            }
            let address = format!("{}:{}", host.host, host.port);
            let previous = s.book.peers.insert(
                id.clone(),
                Peer {
                    phone: false,
                    name,
                    address,
                    fallback: None,
                    relay: None,
                    ssh: Some(host),
                },
            );
            if let Err(e) = self.save(&s.book) {
                s.book.peers.remove(&id);
                if let Some(old) = previous {
                    s.book.peers.insert(id, old);
                }
                return Err(e);
            }
            if let Some(old) = s.links.insert(
                id.clone(),
                Link {
                    generation: getrandom::u64()?,
                    tx: tx.clone(),
                    stop: stop.clone(),
                    outgoing: true,
                },
            ) {
                old.stop.cancel()
            }
        }
        self.update();
        let d = self.clone();
        let peer = id.clone();
        tokio::spawn(async move {
            let _session = session;
            let (r, mut w) = tokio::io::split(channel.into_stream());
            let read = async {
                use tokio::io::AsyncBufReadExt;
                let mut r = tokio::io::BufReader::new(r);
                loop {
                    let mut line = String::new();
                    let n = (&mut r).take(MAX as u64 + 1).read_line(&mut line).await?;
                    if n == 0 || n > MAX {
                        return Ok::<(), Error>(());
                    }
                    d.forward(&peer, &line)?;
                }
            };
            let write = async {
                while let Some(line) = rx.recv().await {
                    w.write_all(line.as_bytes()).await?;
                    w.write_all(b"\n").await?;
                    w.flush().await?;
                }
                Ok::<(), Error>(())
            };
            tokio::select! {_=read=>{},_=write=>{},_=stop.cancelled()=>{},_=d.out.stop.cancelled()=>{}}
            d.offline(&peer, &tx)
        });
        Ok(json!({"device":id}))
    }
}
