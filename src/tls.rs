//! TLS 1.2/1.3 client for AirDrop HTTPS over AWDL IPv6 Link-Local.
//! Prioritizes ChaCha20-Poly1305 since ILCE-7C Cortex-A5 lacks ARMv8 AES hardware instructions.

use anyhow::Result;
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{ring as provider, CryptoProvider},
    pki_types::{CertificateDer, ServerName, UnixTime},
    ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned,
};
use std::{
    net::{IpAddr, SocketAddr, TcpStream},
    sync::{Arc, OnceLock},
    time::Duration,
};

pub type Stream = StreamOwned<ClientConnection, TcpStream>;

static CLIENT_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();

#[derive(Debug)]
struct AcceptAnyVerifier {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for AcceptAnyVerifier {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn client_config() -> Result<Arc<ClientConfig>> {
    if let Some(cfg) = CLIENT_CONFIG.get() {
        return Ok(Arc::clone(cfg));
    }
    #[allow(deprecated)]
    let mut crypto = provider::default_provider();
    // Prefer ChaCha20-Poly1305 first (fast on Cortex-A5 without ARMv8 AES/NEON),
    // while retaining AES-GCM suites as fallback for macOS sharingd servers.
    crypto
        .cipher_suites
        .sort_by_key(|suite| !format!("{:?}", suite.suite()).contains("CHACHA20"));
    let crypto = Arc::new(crypto);

    let config = Arc::new(
        ClientConfig::builder_with_provider(Arc::clone(&crypto))
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyVerifier { provider: crypto }))
            .with_no_client_auth(),
    );
    let _ = CLIENT_CONFIG.set(Arc::clone(&config));
    Ok(config)
}

#[cfg(target_os = "linux")]
fn connect_cancellable(
    address: SocketAddr,
    timeout: Duration,
    is_cancelled: &mut dyn FnMut() -> bool,
) -> Result<TcpStream> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let deadline = std::time::Instant::now() + timeout;
    let domain = match address {
        SocketAddr::V6(_) => libc::AF_INET6,
        SocketAddr::V4(_) => libc::AF_INET,
    };
    // SAFETY: creating a non-blocking TCP socket.
    let raw = unsafe { libc::socket(domain, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: raw is a newly created valid fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    let rc = match address {
        SocketAddr::V6(v6) => {
            let mut sin6: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_port = v6.port().to_be();
            sin6.sin6_flowinfo = v6.flowinfo();
            sin6.sin6_addr.s6_addr = v6.ip().octets();
            sin6.sin6_scope_id = v6.scope_id();
            unsafe {
                libc::connect(
                    raw,
                    (&sin6 as *const libc::sockaddr_in6).cast(),
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V4(v4) => {
            let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = v4.port().to_be();
            sin.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
            unsafe {
                libc::connect(
                    raw,
                    (&sin as *const libc::sockaddr_in).cast(),
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
    };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(err.into());
        }
        loop {
            anyhow::ensure!(!is_cancelled(), "已取消");
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                anyhow::bail!("connection timed out");
            }
            let slice_ms = rem.as_millis().min(200) as i32;
            let mut pfd = libc::pollfd {
                fd: raw,
                events: libc::POLLOUT,
                revents: 0,
            };
            let prc = unsafe { libc::poll(&mut pfd, 1, slice_ms) };
            if prc < 0 {
                let pe = std::io::Error::last_os_error();
                if pe.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(pe.into());
            }
            if prc > 0 {
                let mut so_err: libc::c_int = 0;
                let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                let grc = unsafe {
                    libc::getsockopt(
                        raw,
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&mut so_err as *mut libc::c_int).cast(),
                        &mut len,
                    )
                };
                if grc < 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                if so_err != 0 {
                    return Err(std::io::Error::from_raw_os_error(so_err).into());
                }
                break;
            }
        }
    }
    let sock: TcpStream = fd.into();
    sock.set_nonblocking(false)?;
    Ok(sock)
}

pub fn open_cancellable(
    address: SocketAddr,
    timeout: Duration,
    is_cancelled: &mut dyn FnMut() -> bool,
) -> Result<Stream> {
    let config = client_config()?;
    let deadline = std::time::Instant::now() + timeout;

    #[cfg(target_os = "linux")]
    let mut socket = connect_cancellable(address, timeout, is_cancelled)?;
    #[cfg(not(target_os = "linux"))]
    let mut socket = TcpStream::connect_timeout(&address, timeout)?;

    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    socket.set_write_timeout(Some(Duration::from_millis(200)))?;

    // Isolate TLS session tickets per peer IPv6 address so cached PSK tickets from
    // one Apple device (e.g. iPhone) are never sent to another (e.g. Mac Studio).
    let host = match address.ip() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!(
                "{:04x}-{:04x}-{:04x}-{:04x}.airdrop.local",
                s[4], s[5], s[6], s[7]
            )
        }
        IpAddr::V4(_) => "airdrop.local".to_string(),
    };
    let server_name = ServerName::try_from(host)?;
    let mut conn = ClientConnection::new(config, server_name)?;
    while conn.is_handshaking() {
        anyhow::ensure!(!is_cancelled(), "已取消");
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("TLS handshake timed out");
        }
        match conn.complete_io(&mut socket) {
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(err.into()),
        }
    }
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;
    if let Some(cs) = conn.negotiated_cipher_suite() {
        eprintln!("[tls] connected {address} cipher={:?}", cs.suite());
    }
    Ok(StreamOwned::new(conn, socket))
}

#[cfg(target_os = "linux")]
pub fn unsent(stream: &TcpStream) -> u64 {
    use std::os::fd::AsRawFd;
    let mut count: libc::c_int = 0;
    // SAFETY: TIOCOUTQ writes a single c_int.
    let rc = unsafe { libc::ioctl(stream.as_raw_fd(), libc::TIOCOUTQ as _, &mut count) };
    if rc == 0 {
        count.max(0) as u64
    } else {
        0
    }
}

#[cfg(not(target_os = "linux"))]
pub fn unsent(_: &TcpStream) -> u64 {
    0
}
