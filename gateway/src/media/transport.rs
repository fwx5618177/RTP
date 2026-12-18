//! RTM1 never sends its token before verifying the configured media server.
//! A TLS profile applies to every address, including standby routes.
use crate::tls;
use std::{env, io, sync::Arc};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{self, ClientConfig, pki_types::ServerName},
};

pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}
pub type Connection = Box<dyn Duplex>;

pub(super) struct Security {
    connector: TlsConnector,
    override_name: Option<ServerName<'static>>,
}
impl Security {
    pub(super) fn load() -> io::Result<Option<Self>> {
        if [
            "MEDIA_TLS_CA",
            "MEDIA_TLS_KEY",
            "MEDIA_TLS_CERT",
            "MEDIA_TLS_NAME",
        ]
        .iter()
        .all(|name| env::var_os(name).is_none())
        {
            return Ok(None);
        }
        let roots = tls::roots("MEDIA_TLS_CA")?;
        let config = ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .with_root_certificates(roots)
            .with_client_auth_cert(
                tls::certificates("MEDIA_TLS_CERT")?,
                tls::key("MEDIA_TLS_KEY")?,
            )
            .map_err(io::Error::other)?;
        let override_name = env::var_os("MEDIA_TLS_NAME")
            .map(|name| {
                let value = name
                    .into_string()
                    .map_err(|_| io::Error::other("invalid MEDIA_TLS_NAME"))?;
                ServerName::try_from(value).map_err(io::Error::other)
            })
            .transpose()?;
        Ok(Some(Self {
            connector: TlsConnector::from(Arc::new(config)),
            override_name,
        }))
    }
    pub(super) async fn connect(&self, address: &str, stream: TcpStream) -> io::Result<Connection> {
        let name = match &self.override_name {
            Some(name) => name.clone(),
            None => {
                let (host, _) = address
                    .rsplit_once(':')
                    .ok_or_else(|| io::Error::other("invalid media host"))?;
                ServerName::try_from(host.to_owned()).map_err(io::Error::other)?
            }
        };
        let encrypted = self.connector.connect(name, stream).await?;
        Ok(Box::new(encrypted))
    }
}
