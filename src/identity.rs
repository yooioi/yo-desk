use std::{fmt, fs, io::Write, path::Path, sync::Arc};

use anyhow::{anyhow, Result};
use ring::signature::Ed25519KeyPair;
use rustls::{
    client::{
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        AlwaysResolvesClientRawPublicKeys, Resumption,
    },
    crypto::{
        ring::default_provider, verify_tls13_signature_with_raw_key, WebPkiSupportedAlgorithms,
    },
    pki_types::{
        CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer,
        UnixTime,
    },
    server::{
        danger::{ClientCertVerified, ClientCertVerifier},
        AlwaysResolvesServerRawPublicKeys,
    },
    sign::CertifiedKey,
    ClientConfig, DigitallySignedStruct, DistinguishedName, Error, ServerConfig, SignatureScheme,
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub(crate) type Fingerprint = [u8; 32];

#[derive(Clone)]
pub(crate) struct Identity {
    key: Arc<CertifiedKey>,
    pub fingerprint: Fingerprint,
}

pub(crate) fn fingerprint(key: &[u8]) -> Fingerprint {
    Sha256::digest(key).into()
}

pub(crate) fn display(fingerprint: &Fingerprint) -> String {
    hex::encode_upper(fingerprint)
        .as_bytes()
        .chunks(4)
        .map(|chunk| std::str::from_utf8(chunk).unwrap())
        .collect::<Vec<_>>()
        .join(" ")
}

impl Identity {
    pub fn open(directory: &Path) -> Result<Self> {
        fs::create_dir_all(directory)?;
        let path = directory.join("identity.pk8");
        match fs::read(&path) {
            Ok(bytes) => Self::from_key(Zeroizing::new(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let bytes = Zeroizing::new(Self::generate()?);
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(path)?;
                file.write_all(&bytes)?;
                file.sync_all()?;
                Self::from_key(bytes)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn generate() -> Result<Vec<u8>> {
        Ok(
            Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .map_err(|_| anyhow!("无法生成设备密钥"))?
                .as_ref()
                .to_vec(),
        )
    }

    fn from_key(bytes: Zeroizing<Vec<u8>>) -> Result<Self> {
        let secret = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(bytes.to_vec()));
        let provider = default_provider();
        let key = provider.key_provider.load_private_key(secret)?;
        let spki = key
            .public_key()
            .ok_or_else(|| anyhow!("设备密钥缺少公钥"))?;
        let fingerprint = fingerprint(spki.as_ref());
        let key = Arc::new(CertifiedKey::new(
            vec![CertificateDer::from(spki.as_ref().to_vec())],
            key,
        ));
        Ok(Self { key, fingerprint })
    }

    #[cfg(test)]
    pub fn public_key(&self) -> &[u8] {
        self.key.cert[0].as_ref()
    }

    pub fn sign(&self, content: &[u8]) -> Result<Vec<u8>> {
        let signer = self.key.key.choose_scheme(&[SignatureScheme::ED25519])
            .ok_or_else(|| anyhow!("Missing Ed25519 device signer"))?;
        Ok(signer.sign(content)?)
    }

    pub fn client(&self, pin: Option<Fingerprint>) -> Result<ClientConfig> {
        let provider = default_provider();
        let mut config = ClientConfig::builder_with_provider(Arc::new(provider.clone()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(VerifyKey {
                pin,
                algorithms: provider.signature_verification_algorithms,
            }))
            .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(
                self.key.clone(),
            )));
        config.resumption = Resumption::disabled();
        config.alpn_protocols = vec![b"ms-v/1".to_vec()];
        Ok(config)
    }

    pub fn server(&self, pin: Option<Fingerprint>) -> Result<ServerConfig> {
        let provider = default_provider();
        let mut config = ServerConfig::builder_with_provider(Arc::new(provider.clone()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(Arc::new(VerifyKey {
                pin,
                algorithms: provider.signature_verification_algorithms,
            }))
            .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(
                self.key.clone(),
            )));
        config.send_tls13_tickets = 0;
        config.alpn_protocols = vec![b"ms-v/1".to_vec()];
        Ok(config)
    }
}

struct VerifyKey {
    pin: Option<Fingerprint>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl fmt::Debug for VerifyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifyKey")
            .field("paired", &self.pin.is_some())
            .finish()
    }
}

impl VerifyKey {
    fn verify_pin(
        &self,
        key: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
    ) -> Result<(), Error> {
        if !chain.is_empty() || self.pin.is_some_and(|pin| pin != fingerprint(key.as_ref())) {
            return Err(Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(())
    }

    fn verify_signature(
        &self,
        message: &[u8],
        key: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(key.as_ref()),
            signature,
            &self.algorithms,
        )
    }
}

impl ServerCertVerifier for VerifyKey {
    fn requires_raw_public_keys(&self) -> bool {
        true
    }

    fn verify_server_cert(
        &self,
        key: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.verify_pin(key, chain)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("only TLS 1.3 is supported".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        key: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.verify_signature(message, key, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

impl ClientCertVerifier for VerifyKey {
    fn requires_raw_public_keys(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        key: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.verify_pin(key, chain)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("only TLS 1.3 is supported".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        key: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.verify_signature(message, key, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}
