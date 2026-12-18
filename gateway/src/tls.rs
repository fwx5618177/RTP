//! Shared PEM loading for SIP and media. Each transport has its own trust store.
use std::{env, io, path::PathBuf};
use tokio_rustls::rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
fn path(name: &str) -> io::Result<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other(format!("missing {name}")))
}
pub fn certificates(name: &str) -> io::Result<Vec<CertificateDer<'static>>> {
    let chain = CertificateDer::pem_file_iter(path(name)?)
        .map_err(io::Error::other)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    if chain.is_empty() {
        return Err(io::Error::other(format!(
            "empty certificate file for {name}"
        )));
    }
    Ok(chain)
}
pub fn key(name: &str) -> io::Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_file(path(name)?).map_err(io::Error::other)
}
pub fn roots(name: &str) -> io::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in certificates(name)? {
        roots.add(cert).map_err(io::Error::other)?;
    }
    Ok(roots)
}
