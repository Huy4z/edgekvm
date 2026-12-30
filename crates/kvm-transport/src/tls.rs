//! TLS 1.3 双向认证：不走 CA 体系，而是直接比对对端证书的 SHA-256 指纹。
//!
//! 指纹匹配只证明“对方出示了这张证书”；握手中的签名校验（verify_tls13_signature）
//! 再证明“对方持有这张证书的私钥”。两者缺一不可。

use std::sync::Arc;

use kvm_proto::ALPN_BUSINESS;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use tracing::warn;

use crate::transport_trait::TrustedSet;
use crate::{Fingerprint, Identity, TransportError};

/// 建好的客户端/服务端 TLS 配置，可在多次连接间复用。
#[derive(Clone)]
pub struct TlsSetup {
    pub(crate) server: Arc<ServerConfig>,
    pub(crate) client: Arc<ClientConfig>,
}

impl TlsSetup {
    pub fn new(identity: &Identity, trusted: &[Fingerprint]) -> Result<Self, TransportError> {
        let trusted = TrustedSet::from_fingerprints(trusted.iter().copied());
        let server = business_listener_config(identity, trusted.clone())?;
        let client = business_dialer_config(identity, trusted)?;
        Ok(Self { server, client })
    }
}

/// `ring` 后端在当前 rustls 版本标记了 deprecated（因不含后量子算法），
/// 但它无需 C/CMake 工具链且纯静态构建稳定，局域网 mTLS 场景完全足够。
pub(crate) fn crypto_provider() -> Arc<CryptoProvider> {
    #[allow(deprecated)]
    Arc::new(rustls::crypto::ring::default_provider())
}

/// 指纹校验不看主机名，这里统一提供满足 rustls SNI 接口的占位名。
pub(crate) fn placeholder_server_name() -> Result<ServerName<'static>, TransportError> {
    ServerName::try_from("edgekvm").map_err(|_| TransportError::Handshake("invalid placeholder SNI".to_string()))
}

/// Build a strict `edgekvm/1` TLS 1.3 listener config backed by a live trust set.
pub(crate) fn business_listener_config(
    identity: &Identity,
    trusted: TrustedSet,
) -> Result<Arc<ServerConfig>, TransportError> {
    let provider = crypto_provider();
    let verifier = Arc::new(PinnedVerifier { trusted, algs: provider.signature_verification_algorithms });
    let mut server = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert.clone()], identity.key())?;
    server.alpn_protocols = vec![ALPN_BUSINESS.to_vec()];
    Ok(Arc::new(server))
}

/// Build a strict `edgekvm/1` TLS 1.3 dialer config backed by a live trust set.
pub(crate) fn business_dialer_config(
    identity: &Identity,
    trusted: TrustedSet,
) -> Result<Arc<ClientConfig>, TransportError> {
    let provider = crypto_provider();
    let verifier = Arc::new(PinnedVerifier { trusted, algs: provider.signature_verification_algorithms });
    let mut client = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.cert.clone()], identity.key())?;
    client.alpn_protocols = vec![ALPN_BUSINESS.to_vec()];
    Ok(Arc::new(client))
}

#[derive(Debug)]
struct PinnedVerifier {
    trusted: TrustedSet,
    algs: WebPkiSupportedAlgorithms,
}

impl PinnedVerifier {
    fn check(&self, cert: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        let fp = Fingerprint::of(cert);
        if self.trusted.is_trusted(fp) {
            Ok(())
        } else {
            warn!("rejected untrusted peer certificate {fp}");
            Err(rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure))
        }
    }
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check(end_entity).map(|_| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for PinnedVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity).map(|_| ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// 把握手失败的 I/O 错误细分成“对端不可信 / 被对端拒绝 / 其它”，方便上层给出可操作的提示。
pub(crate) fn classify_handshake_error(e: std::io::Error) -> TransportError {
    if let Some(tls) = e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
        return match tls {
            rustls::Error::InvalidCertificate(_) => TransportError::Untrusted,
            rustls::Error::AlertReceived(alert) => TransportError::RejectedByPeer(format!("{alert:?}")),
            other => TransportError::Handshake(other.to_string()),
        };
    }
    TransportError::Handshake(e.to_string())
}
