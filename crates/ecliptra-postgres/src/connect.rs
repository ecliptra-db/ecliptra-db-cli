//! Connection handling with libpq-compatible `sslmode` semantics.
//!
//! `tokio-postgres` only understands `disable | prefer | require` and does not know
//! `sslrootcert`, so both are pre-processed here:
//!
//! | sslmode              | TLS        | certificate verification              |
//! |----------------------|------------|---------------------------------------|
//! | `disable`            | no         | -                                     |
//! | `prefer` (default)   | if offered | none (like libpq)                     |
//! | `require`            | yes        | none (like libpq)                     |
//! | `verify-ca`/`verify-full` | yes   | system roots + Mozilla roots, or `sslrootcert` |

use ecliptra_core::{Error, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::sync::Arc;
use tokio_postgres::config::SslMode;
use tokio_postgres::{Client, Config, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verify {
    None,
    Full,
}

/// A parsed connection target.
#[derive(Debug, Clone)]
pub struct ConnInfo {
    pub config: Config,
    verify: Verify,
    root_cert: Option<String>,
}

impl ConnInfo {
    pub fn parse(url: &str) -> Result<Self> {
        let mut verify = Verify::None;
        let mut root_cert = None;
        let mut sslmode_override = None;

        let mut handle = |key: &str, value: &str| -> bool {
            match key {
                "sslmode" if value == "verify-ca" || value == "verify-full" => {
                    verify = Verify::Full;
                    sslmode_override = Some(SslMode::Require);
                    true
                }
                "sslrootcert" => {
                    root_cert = Some(value.to_string());
                    true
                }
                _ => false,
            }
        };

        let cleaned = if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            match url.split_once('?') {
                Some((base, query)) => {
                    let kept: Vec<&str> = query
                        .split('&')
                        .filter(|kv| {
                            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                            !handle(k, v)
                        })
                        .collect();
                    if kept.is_empty() {
                        base.to_string()
                    } else {
                        format!("{base}?{}", kept.join("&"))
                    }
                }
                None => url.to_string(),
            }
        } else {
            url.split_whitespace()
                .filter(|kv| {
                    let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                    !handle(k, v.trim_matches('\''))
                })
                .collect::<Vec<_>>()
                .join(" ")
        };

        let mut config: Config =
            cleaned.parse().map_err(|e| Error::Driver(format!("invalid connection string: {e}")))?;
        if let Some(mode) = sslmode_override {
            config.ssl_mode(mode);
        }
        Ok(Self { config, verify, root_cert })
    }

    /// Same server, different database.
    pub fn with_dbname(&self, dbname: &str) -> Self {
        let mut c = self.clone();
        c.config.dbname(dbname);
        c
    }

    pub async fn connect(&self) -> Result<Client> {
        let (client, connection_err) = if self.config.get_ssl_mode() == SslMode::Disable {
            let (client, conn) = self.config.connect(NoTls).await.map_err(driver_err)?;
            (client, tokio::spawn(conn))
        } else {
            let tls = MakeRustlsConnect::new(self.tls_config()?);
            let (client, conn) = self.config.connect(tls).await.map_err(driver_err)?;
            (client, tokio::spawn(conn))
        };
        tokio::spawn(async move {
            if let Ok(Err(e)) = connection_err.await {
                tracing::debug!("connection closed with error: {e}");
            }
        });
        Ok(client)
    }

    fn tls_config(&self) -> Result<ClientConfig> {
        // `ring` keeps cross-compilation (musl, aarch64) free of C toolchain requirements.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Driver(e.to_string()))?;
        let config = match self.verify {
            Verify::None => builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
                .with_no_client_auth(),
            Verify::Full => builder.with_root_certificates(self.roots()?).with_no_client_auth(),
        };
        Ok(config)
    }

    fn roots(&self) -> Result<RootCertStore> {
        let mut roots = RootCertStore::empty();
        if let Some(path) = &self.root_cert {
            let certs = CertificateDer::pem_file_iter(path)
                .and_then(|it| it.collect::<Result<Vec<_>, _>>())
                .map_err(|e| Error::Driver(format!("cannot read sslrootcert {path}: {e}")))?;
            roots.add_parsable_certificates(certs);
        } else {
            roots.add_parsable_certificates(rustls_native_certs_or_empty());
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }
        Ok(roots)
    }
}

fn rustls_native_certs_or_empty() -> Vec<CertificateDer<'static>> {
    rustls_native_certs::load_native_certs().certs
}

pub(crate) fn driver_err(e: tokio_postgres::Error) -> Error {
    Error::Driver(format_db_error(&e))
}

/// Formats a database error with its detail/hint, which tokio-postgres hides by default.
pub(crate) fn format_db_error(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => {
            let mut s = format!("{}: {}", db.severity(), db.message());
            if let Some(d) = db.detail() {
                s.push_str(&format!("\n  detail: {d}"));
            }
            if let Some(h) = db.hint() {
                s.push_str(&format!("\n  hint: {h}"));
            }
            s
        }
        None => {
            let mut s = e.to_string();
            let mut src = std::error::Error::source(e);
            while let Some(inner) = src {
                s.push_str(&format!(": {inner}"));
                src = inner.source();
            }
            s
        }
    }
}

/// Encrypts the connection without verifying the server certificate,
/// matching libpq's `sslmode=prefer|require`.
#[derive(Debug)]
struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_libpq_only_params_from_urls() {
        let c = ConnInfo::parse(
            "postgres://u:p@h:5433/db?sslmode=verify-full&sslrootcert=/ca.pem&application_name=x",
        )
        .unwrap();
        assert_eq!(c.verify, Verify::Full);
        assert_eq!(c.root_cert.as_deref(), Some("/ca.pem"));
        assert_eq!(c.config.get_ssl_mode(), SslMode::Require);
        assert_eq!(c.config.get_application_name(), Some("x"));
        assert_eq!(c.config.get_dbname(), Some("db"));
    }

    #[test]
    fn keyword_value_form() {
        let c = ConnInfo::parse("host=h user=u dbname=db sslmode=disable").unwrap();
        assert_eq!(c.verify, Verify::None);
        assert_eq!(c.config.get_ssl_mode(), SslMode::Disable);
    }
}
