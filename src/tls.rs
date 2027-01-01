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

pub fn open(address: SocketAddr, timeout: Duration) -> Result<Stream> {
    let config = client_config()?;

    let mut socket = TcpStream::connect_timeout(&address, timeout)?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;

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
        conn.complete_io(&mut socket)?;
    }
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
