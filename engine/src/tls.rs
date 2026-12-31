//! TLS terminates before the regular IPC handshake. Reader and writer
//! threads share the verified transport without an intermediate TCP relay.
mod status;
use std::{
    env,
    fs::File,
    io::{self, BufReader},
    net::TcpListener,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::Semaphore,
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{RootCertStore, ServerConfig, server::WebPkiClientVerifier},
};

fn pem(name: &str) -> io::Result<BufReader<File>> {
    let path = env::var_os(name)
        .ok_or_else(|| io::Error::other(format!("{name} must name a PEM file")))?;
    File::open(path).map(BufReader::new)
}
fn verify_client() -> io::Result<bool> {
    match env::var("KX_SSL_VERIFY_CLIENT").as_deref() {
        Ok("YES") => Ok(true),
        Ok("NO") | Err(env::VarError::NotPresent) => Ok(false),
        _ => Err(io::Error::other("KX_SSL_VERIFY_CLIENT must be YES or NO")),
    }
}

/// Effective TLS settings in q's -26! dictionary. The provider and cipher
/// suites describe the TLS stack actually used by this executable.
pub fn settings() -> io::Result<crate::Value> {
    use crate::{Column, Dict, Sym, Value};
    let names = ["SSLEAY_VERSION", "SSL_CERT_FILE", "SSL_CA_CERT_FILE",
        "SSL_CA_CERT_PATH", "SSL_KEY_FILE", "SSL_CIPHER_LIST", "SSL_VERIFY_CLIENT", "SSL_VERIFY_SERVER"];
    let path = |name| Sym::from_bytes(env::var_os(name).unwrap_or_default().as_encoded_bytes());
    let ciphers = ServerConfig::builder().crypto_provider().cipher_suites.iter()
        .map(|s| format!("{:?}", s.suite())).collect::<Vec<_>>().join(":");
    let values = [Sym::new("rustls"), path("KX_SSL_CERT_FILE"), path("KX_SSL_CA_CERT_FILE"),
        Sym::new(""), path("KX_SSL_KEY_FILE"), Sym::new(&ciphers),
        Sym::new(if verify_client()? { "YES" } else { "NO" }), Sym::new("YES")];
    let keys = Value::Vector(Column::Symbols(names.iter().map(|n| Sym::new(n)).collect()));
    let values = Value::Vector(Column::Symbols(values.into_iter().collect()));
    Ok(Value::Dict(Arc::new(Dict::new(keys, values).map_err(io::Error::other)?)))
}

#[derive(Debug)]
pub struct ClientConfigError(io::Error);

impl std::fmt::Display for ClientConfigError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "TLS client configuration: {}", self.0)
    }
}
impl std::error::Error for ClientConfigError {}

/// Parse and publish a new security configuration only when the complete set
/// of certificate, private key and optional client roots changes.
fn reload_config(previous: Option<[u8;32]>) -> io::Result<Option<([u8;32], TlsAcceptor)>> {
    use std::io::Read;
    use sha2::{Digest, Sha256};
    let read = |name| -> io::Result<zeroize::Zeroizing<Vec<u8>>> {
        let mut data = zeroize::Zeroizing::new(Vec::new());
        pem(name)?.read_to_end(&mut data)?;
        Ok(data)
    };
    let cert = read("KX_SSL_CERT_FILE")?;
    let key = read("KX_SSL_KEY_FILE")?;
    let roots = if verify_client()? { Some(read("KX_SSL_CA_CERT_FILE")?) } else { None };
    let mut hash = Sha256::new();
    for data in [&cert,&key].into_iter().chain(roots.iter()) {
        hash.update((data.len() as u64).to_le_bytes());
        hash.update(data.as_slice());
    }
    let identity: [u8;32] = hash.finalize().into();
    if Some(identity) == previous { return Ok(None); }
    let certs = rustls_pemfile::certs(&mut cert.as_slice()).collect::<Result<Vec<_>, _>>()?;
    let key = rustls_pemfile::private_key(&mut key.as_slice())?
        .ok_or_else(|| io::Error::other("missing TLS private key"))?;
    let builder = ServerConfig::builder();
    let builder = if let Some(data) = roots {
        let mut store = RootCertStore::empty();
        for cert in rustls_pemfile::certs(&mut data.as_slice()) {
            store.add(cert?).map_err(io::Error::other)?;
        }
        builder.with_client_cert_verifier(WebPkiClientVerifier::builder(Arc::new(store)).build().map_err(io::Error::other)?)
    } else { builder.with_no_client_auth() };
    let config = builder.with_single_cert(certs, key).map_err(io::Error::other)?;
    Ok(Some((identity,TlsAcceptor::from(Arc::new(config)))))
}

async fn watch_identity(mut identity: [u8;32], active: Arc<std::sync::RwLock<TlsAcceptor>>) {
    let mut last_error = None;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        match tokio::task::spawn_blocking(move || reload_config(Some(identity))).await {
            Ok(Ok(update)) => {
                if let Some((new_id, config)) = update {
                    *active.write().unwrap_or_else(|p| p.into_inner()) = config;
                    identity = new_id;
                }
                last_error = None;
            }
            Ok(Err(err)) => {
                let message = err.to_string();
                if last_error.as_ref() != Some(&message) {
                    eprintln!("TLS reload failed, retaining active certificate: {message}");
                    last_error = Some(message);
                }
            }
            Err(_) => return,
        }
    }
}

fn client_config() -> io::Result<tokio_rustls::rustls::ClientConfig> {
    use tokio_rustls::rustls::ClientConfig;
    let mut roots = RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut pem("KX_SSL_CA_CERT_FILE")?) {
        roots.add(cert?).map_err(io::Error::other)?;
    }
    let builder = ClientConfig::builder().with_root_certificates(roots);
    Ok(match (env::var_os("KX_SSL_CERT_FILE"), env::var_os("KX_SSL_KEY_FILE")) {
        (None, None) => builder.with_no_client_auth(),
        (Some(_), Some(_)) => {
            let certs = rustls_pemfile::certs(&mut pem("KX_SSL_CERT_FILE")?).collect::<Result<Vec<_>, _>>()?;
            let key = rustls_pemfile::private_key(&mut pem("KX_SSL_KEY_FILE")?)?
                .ok_or_else(|| io::Error::other("missing client private key"))?;
            builder.with_client_auth_cert(certs, key).map_err(io::Error::other)?
        }
        _ => return Err(io::Error::other("client certificate and key must be supplied together")),
    })
}

/// Return the application side of an authenticated TLS channel. One shared
/// reactor drives all outbound TLS sockets, including nested synchronous calls.
pub(crate) fn client(host: &str, peer: std::net::TcpStream, deadline: Duration) -> io::Result<(crate::ipc::Stream, crate::Value)> {
    use std::sync::LazyLock;
    use tokio_rustls::{TlsConnector, rustls::pki_types::ServerName};
    static REACTOR: LazyLock<io::Result<tokio::runtime::Runtime>> = LazyLock::new(||
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build());
    let rt = REACTOR.as_ref().map_err(|e| io::Error::other(e.to_string()))?;
    let config = client_config().map_err(|e| io::Error::other(ClientConfigError(e)))?;
    let name = ServerName::try_from(host.to_owned()).map_err(io::Error::other)?;
    peer.set_nonblocking(true)?;
    rt.block_on(async move {
        let socket = TcpStream::from_std(peer.try_clone()?)?;
        let tls = timeout(deadline, TlsConnector::from(Arc::new(config)).connect(name, socket)).await??;
        let status = status::negotiated(tls.get_ref().1)?;
        Ok((crate::ipc::Stream::encrypted(peer, tls.into()), status))
    })
}

type Admission = (std::sync::mpsc::Sender<crate::ipc::Event>, Arc<std::sync::atomic::AtomicI32>, usize);

async fn admit(
    socket: TcpStream,
    acceptor: TlsAcceptor,
    mode: u8,
    admission: Admission,
    slot: tokio::sync::OwnedSemaphorePermit,
) -> io::Result<()> {
    use crate::ipc::Stream;
    let address = Some(socket.peer_addr()?);
    let deadline = Duration::from_secs(10);
    let mut prefix = [0; 1];
    if timeout(deadline, socket.peek(&mut prefix)).await?? == 0 { return Ok(()); }
    let control = socket.into_std()?;
    let (stream, tls) = if prefix[0] == 0x16 {
        let socket = TcpStream::from_std(control.try_clone()?)?;
        let verified = timeout(deadline, acceptor.accept(socket)).await??;
        let status = status::negotiated(verified.get_ref().1)?;
        (Stream::encrypted(control, verified.into()), Some(status))
    } else if mode == 1 {
        control.set_nonblocking(false)?;
        (Stream::plain(control, true), None)
    } else {
        return Ok(());
    };
    let peer = crate::ipc::Peer { address, tls };
    let handle = crate::ipc::reserve_handle(&admission.1)?;
    std::thread::Builder::new().name("krustdb-ipc-tls".into()).spawn(move || {
        let _slot = slot;
        let _ = crate::ipc::admit(stream, peer, handle, &admission.0, admission.2);
    })?;
    Ok(())
}

pub fn serve(listener: TcpListener, mut db: crate::Database, mode: u8) -> io::Result<()> {
    db.set_listening_port(listener.local_addr()?.port());
    if !matches!(mode, 1 | 2) {
        return Err(io::Error::other("TLS mode must be 1 or 2"));
    }
    let (identity, initial) = reload_config(None)?.expect("initial TLS configuration");
    let acceptor = Arc::new(std::sync::RwLock::new(initial));
    let admission = db.hub().acceptor();
    listener.set_nonblocking(true)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    std::thread::Builder::new()
        .name("krustdb-tls".into())
        .spawn(move || {
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener)?;
                tokio::spawn(watch_identity(identity, acceptor.clone()));
                let slots = Arc::new(Semaphore::new(64));
                loop {
                    let (socket, _) = listener.accept().await?;
                    let Ok(slot) = slots.clone().try_acquire_owned() else {
                        continue;
                    };
                    let acceptor = acceptor.read().unwrap_or_else(|p| p.into_inner()).clone();
                    let admission = admission.clone();
                    tokio::spawn(async move {
                        let _ = admit(socket, acceptor, mode, admission, slot).await;
                    });
                }
                #[allow(unreachable_code)]
                Ok::<(), io::Error>(())
            })
        })?;
    db.run();
    Ok(())
}
