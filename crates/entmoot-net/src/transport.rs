use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use entmoot_proto::{ALPN_BULK_PROTOCOL, ALPN_PROTOCOL};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Endpoint, IdleTimeout, ServerConfig, TransportConfig, VarInt};

use crate::NetError;
use crate::tls::{
    ServerTlsMaterial, TlsTrustMode, TofuCertVerifier, crypto_provider, ensure_crypto_provider,
};

/// Blob uploads and downloads a client may run at once on one connection. Further transfers
/// wait in `open_bi()` until one finishes.
pub const MAX_CONCURRENT_BLOB_STREAMS: u32 = 8;

/// Send priority of blob transfer streams: below the control stream (`0`) and video GOP streams
/// (positive), so file bytes only fill room voice, control and video leave. Voice datagrams
/// always go before any stream data.
pub const BLOB_STREAM_PRIORITY: i32 = i32::MIN;

/// Size of each read and write while moving blob bytes.
pub const BLOB_CHUNK_BYTES: usize = 64 * 1024;

/// Builds the shared client QUIC `TransportConfig` tuned for low-latency voice and high-bitrate
/// gigabit video:
/// - BBR congestion control (avoids CUBIC collapse under application-limited video)
/// - Large flow-control windows (32 MiB conn / 16 MiB stream) for gigabit fiber BDP
/// - RFC 9221 unreliable datagrams enabled for Opus audio
/// - 5s client keepalive + 30s idle timeout
pub fn build_transport_config() -> TransportConfig {
    let mut cfg = build_base_transport_config();
    cfg.keep_alive_interval(Some(Duration::from_secs(5)));
    cfg.datagram_send_buffer_size(16 * 1024);
    cfg
}

/// Builds the bulk-media client QUIC `TransportConfig` for the secondary `entmoot-bulk/1`
/// connection carrying video GOP streams and blob transfers, with RFC 9221 datagrams disabled.
pub fn build_bulk_transport_config() -> TransportConfig {
    let mut cfg = build_base_transport_config();
    cfg.keep_alive_interval(Some(Duration::from_secs(5)));
    cfg.datagram_receive_buffer_size(None);
    cfg
}

/// Builds the server QUIC `TransportConfig`: identical media/BBR tuning without server-initiated
/// keepalives so idle or unauthenticated peers reliably hit the 30s idle timeout.
///
/// Clients may open the control stream plus [`MAX_CONCURRENT_BLOB_STREAMS`] bidirectional
/// streams.
pub fn build_server_transport_config() -> TransportConfig {
    let mut cfg = build_base_transport_config();
    cfg.max_concurrent_bidi_streams(VarInt::from_u32(1 + MAX_CONCURRENT_BLOB_STREAMS));
    cfg.datagram_send_buffer_size(64 * 1024);
    cfg
}

fn build_base_transport_config() -> TransportConfig {
    let mut cfg = TransportConfig::default();

    cfg.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    cfg.receive_window(VarInt::from_u32(32 * 1024 * 1024));
    cfg.stream_receive_window(VarInt::from_u32(16 * 1024 * 1024));
    cfg.send_window(32 * 1024 * 1024);

    cfg.datagram_receive_buffer_size(Some(2 * 1024 * 1024));

    if let Ok(idle) = IdleTimeout::try_from(Duration::from_secs(30)) {
        cfg.max_idle_timeout(Some(idle));
    }

    cfg
}

/// Constructs a Quinn `ServerConfig` backed by TLS 1.3 and `entmoot/1` ALPN.
pub fn build_server_config(tls: &ServerTlsMaterial) -> Result<ServerConfig, NetError> {
    ensure_crypto_provider();
    let provider = Arc::new(crypto_provider());

    let mut rustls_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(tls.cert_chain.clone(), tls.clone_key())?;
    rustls_cfg.alpn_protocols = vec![ALPN_PROTOCOL.to_vec(), ALPN_BULK_PROTOCOL.to_vec()];
    rustls_cfg.max_early_data_size = 0;

    let quic_cfg = QuicServerConfig::try_from(rustls_cfg)?;
    let mut server_cfg = ServerConfig::with_crypto(Arc::new(quic_cfg));
    server_cfg.transport_config(Arc::new(build_server_transport_config()));

    Ok(server_cfg)
}

/// Constructs a Quinn `ClientConfig` for the primary control & voice connection, validating the
/// server via either TOFU pinning or WebPKI.
pub fn build_client_config(trust: TlsTrustMode) -> Result<ClientConfig, NetError> {
    build_client_config_with(trust, ALPN_PROTOCOL, build_transport_config())
}

/// Constructs a Quinn `ClientConfig` for the secondary bulk-media (`entmoot-bulk/1`) connection,
/// validating the server via either TOFU pinning or WebPKI.
pub fn build_bulk_client_config(trust: TlsTrustMode) -> Result<ClientConfig, NetError> {
    build_client_config_with(trust, ALPN_BULK_PROTOCOL, build_bulk_transport_config())
}

fn build_client_config_with(
    trust: TlsTrustMode,
    alpn: &[u8],
    transport: TransportConfig,
) -> Result<ClientConfig, NetError> {
    ensure_crypto_provider();
    let provider = Arc::new(crypto_provider());

    let mut rustls_cfg = match trust {
        TlsTrustMode::Pinned(fp) => rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TofuCertVerifier::new(fp)))
            .with_no_client_auth(),
        TlsTrustMode::WebPki => {
            let verifier = rustls_platform_verifier::Verifier::new(provider.clone())?;
            rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth()
        }
    };
    rustls_cfg.alpn_protocols = vec![alpn.to_vec()];

    let quic_cfg = QuicClientConfig::try_from(rustls_cfg)?;
    let mut client_cfg = ClientConfig::new(Arc::new(quic_cfg));
    client_cfg.transport_config(Arc::new(transport));

    Ok(client_cfg)
}

/// Binds a QUIC server endpoint on a single UDP socket.
pub fn bind_server_endpoint(
    bind_addr: SocketAddr,
    tls: &ServerTlsMaterial,
) -> Result<Endpoint, NetError> {
    let server_cfg = build_server_config(tls)?;
    let endpoint = Endpoint::server(server_cfg, bind_addr)?;
    Ok(endpoint)
}

/// Creates a QUIC client endpoint bound to the given local UDP socket (e.g. `0.0.0.0:0`).
pub fn create_client_endpoint(bind_addr: SocketAddr) -> Result<Endpoint, NetError> {
    ensure_crypto_provider();
    let endpoint = Endpoint::client(bind_addr)?;
    Ok(endpoint)
}

#[cfg(test)]
mod tests {
    use entmoot_proto::invite::CertFingerprint;
    use entmoot_proto::wire::{ClientHello, ServerChallenge};
    use tempfile::tempdir;

    use super::*;
    use crate::framing::{read_proto, write_proto};
    use crate::tls::{load_or_generate_self_signed, negotiated_alpn, peer_leaf_fingerprint};

    #[tokio::test]
    async fn tofu_pinning_accepts_matching_and_rejects_mismatched_cert() {
        let dir = tempdir().unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");

        let tls1 = load_or_generate_self_signed(&cert_path, &key_path, &[]).unwrap();
        let tls2 = load_or_generate_self_signed(&cert_path, &key_path, &[]).unwrap();
        assert_eq!(
            tls1.fingerprint, tls2.fingerprint,
            "reloaded cert must keep identical fingerprint"
        );

        let server_ep = bind_server_endpoint("127.0.0.1:0".parse().unwrap(), &tls1).unwrap();
        let server_addr = server_ep.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            while let Some(incoming) = server_ep.accept().await {
                let Ok(conn) = incoming.await else {
                    continue;
                };
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let hello: ClientHello = read_proto(&mut recv).await.unwrap();
                assert_eq!(hello.protocol_version, entmoot_proto::PROTOCOL_VERSION);

                write_proto(
                    &mut send,
                    &ServerChallenge {
                        protocol_version: entmoot_proto::PROTOCOL_VERSION,
                        server_name: "Test Entmoot".into(),
                        nonce: vec![1u8; 32],
                    },
                )
                .await
                .unwrap();
                send.finish().unwrap();
                conn.closed().await;
                break;
            }
        });

        // 1. Wrong fingerprint must be rejected during TLS handshake.
        let bad_ep = create_client_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let bad_cfg = build_client_config(TlsTrustMode::Pinned(CertFingerprint::from_bytes(
            [0xFF; 32],
        )))
        .unwrap();
        let bad_res = bad_ep
            .connect_with(bad_cfg, server_addr, "localhost")
            .unwrap()
            .await;
        assert!(bad_res.is_err(), "mismatched TOFU fingerprint must fail");

        // 2. Exact fingerprint must succeed and exchange length-prefixed Protobuf frames.
        let good_ep = create_client_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let good_cfg = build_client_config(TlsTrustMode::Pinned(tls1.fingerprint)).unwrap();
        let conn = good_ep
            .connect_with(good_cfg, server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        assert_eq!(peer_leaf_fingerprint(&conn), Some(tls1.fingerprint));

        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        write_proto(
            &mut send,
            &ClientHello {
                protocol_version: entmoot_proto::PROTOCOL_VERSION,
                capabilities: None,
            },
        )
        .await
        .unwrap();
        let challenge: ServerChallenge = read_proto(&mut recv).await.unwrap();
        assert_eq!(challenge.server_name, "Test Entmoot");
        assert_eq!(challenge.nonce.len(), 32);

        conn.close(0u32.into(), b"done");
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn server_multiplexes_primary_and_bulk_alpns_on_one_udp_port() {
        let dir = tempdir().unwrap();
        let tls = load_or_generate_self_signed(
            &dir.path().join("cert.pem"),
            &dir.path().join("key.pem"),
            &[],
        )
        .unwrap();

        let server_ep = bind_server_endpoint("127.0.0.1:0".parse().unwrap(), &tls).unwrap();
        let server_addr = server_ep.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let conn = server_ep.accept().await.unwrap().await.unwrap();
                seen.push((
                    negotiated_alpn(&conn).unwrap(),
                    conn.max_datagram_size().is_some(),
                ));
                conn.closed().await;
            }
            seen
        });

        let client_ep = create_client_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let primary_cfg = build_client_config(TlsTrustMode::Pinned(tls.fingerprint)).unwrap();
        let bulk_cfg = build_bulk_client_config(TlsTrustMode::Pinned(tls.fingerprint)).unwrap();

        let primary = client_ep
            .connect_with(primary_cfg, server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        assert_eq!(negotiated_alpn(&primary).as_deref(), Some(ALPN_PROTOCOL));
        primary.close(0u32.into(), b"done");

        let bulk = client_ep
            .connect_with(bulk_cfg, server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        assert_eq!(negotiated_alpn(&bulk).as_deref(), Some(ALPN_BULK_PROTOCOL));
        bulk.close(0u32.into(), b"done");

        let seen = server_task.await.unwrap();
        assert_eq!(
            seen,
            vec![
                (ALPN_PROTOCOL.to_vec(), true),
                (ALPN_BULK_PROTOCOL.to_vec(), false),
            ]
        );
    }
}
