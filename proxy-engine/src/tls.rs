use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use std::sync::{Arc, OnceLock};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

static TLS_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();

pub fn get_tls_config() -> Arc<ClientConfig> {
    TLS_CONFIG
        .get_or_init(|| {
            let mut root_store = RootCertStore::empty();
            root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

            let provider = Arc::new(rustls_rustcrypto::provider());
            let config = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("valid TLS protocol versions")
                .with_root_certificates(root_store)
                .with_no_client_auth();

            Arc::new(config)
        })
        .clone()
}

pub async fn tls_connect(
    stream: TcpStream,
    host: &str,
) -> Result<TlsStream<TcpStream>, std::io::Error> {
    let clean_host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let server_name = ServerName::try_from(clean_host)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid TLS host"))?;
    let connector = TlsConnector::from(get_tls_config());
    connector.connect(server_name, stream).await
}
