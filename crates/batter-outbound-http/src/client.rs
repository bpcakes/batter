use crate::{
    limits::ConnectTimeout,
    origin::{Origin, Scheme},
    request::RequestDraft,
};
use http::Method;
use rustls_platform_verifier::BuilderVerifierExt;
use std::{fmt, sync::Arc, time::Duration};

/// Unpooled HTTP/1.1 client for a single origin, driving TCP/TLS inside each future.
/// Uses explicit `*ring*` TLS 1.2/1.3 with the OS verifier for HTTPS and an empty store
/// for loopback HTTP; `Clone` shares TLS config only, and `Debug` is redacted.
#[derive(Clone)]
pub struct Client {
    pub(crate) tls: Arc<rustls::ClientConfig>,
    pub(crate) connect_timeout: Duration,
    pub(crate) origin: Origin,
}

impl Client {
    /// Build with `Origin::https` or `Origin::loopback`. Connection setup waits for a send.
    /// Loads the host certificate store for HTTPS on Linux (failing with
    /// [`ClientError::Build`] if empty) and uses the macOS verifier per handshake.
    pub fn new(origin: Origin, connect_timeout: ConnectTimeout) -> Result<Self, ClientError> {
        Ok(Self {
            tls: Arc::new(tls_config(origin.scheme())?),
            connect_timeout: connect_timeout.get(),
            origin,
        })
    }

    /// Build a path under this origin. With `operation`, prepare then use `send_in` or `send_decided_in`.
    /// Segments are percent-encoded; [`RequestDraft::prepare`] rejects empty, `.`, `..`,
    /// `;`-prefixed equivalent segments, and tabs or newlines.
    pub fn request<'a, I>(&self, method: Method, path: I) -> RequestDraft
    where
        I: IntoIterator<Item = &'a str>,
    {
        RequestDraft::new(
            self.clone(),
            self.origin.url().clone(),
            method,
            path.into_iter().map(str::to_owned).collect(),
        )
    }
}

fn tls_config(scheme: Scheme) -> Result<rustls::ClientConfig, ClientError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|_| ClientError::Build)?;
    let mut config = match scheme {
        Scheme::Https => builder
            .with_platform_verifier()
            .map_err(|_| ClientError::Build)?
            .with_no_client_auth(),
        // Plain HTTP only, and every request URL comes from this origin, so no
        // TLS session can start: trusting nothing keeps the host store unread.
        Scheme::LoopbackHttp => builder
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth(),
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

impl fmt::Debug for Client {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Client { .. }")
    }
}

/// Why a client could not be built. The message carries no configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// HTTP client initialization failed, typically due to an empty or unreadable HTTPS
    /// certificate store.
    #[error("the outbound HTTP client could not be built")]
    Build,
}
