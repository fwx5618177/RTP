//! Publish immutable generations so a discovery change cannot remap a
//! capacity index while another task is opening a socket.
use super::{Engine, capacity::Capacity};
use serde::Deserialize;
use std::{
    collections::HashSet,
    io,
    path::PathBuf,
    sync::{Arc, RwLock},
};

#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub address: String,
    #[serde(default)]
    pub region: String,
}
#[derive(Default)]
pub(super) struct Pool {
    pub nodes: Vec<Node>,
    pub draining: HashSet<String>,
    pub capacity: Capacity,
}
pub(super) struct Registry {
    pub file: Option<PathBuf>,
    pub region: String,
    current: RwLock<Arc<Pool>>,
}

fn parse(data: &[u8]) -> io::Result<Vec<Node>> {
    let nodes: Vec<Node> = serde_json::from_slice(data).map_err(io::Error::other)?;
    let mut seen = HashSet::new();
    if nodes.is_empty()
        || nodes.len() > 512
        || nodes.iter().any(|node| {
            let address = &node.address;
            let valid = address.rsplit_once(':').is_some_and(|(host, port)| {
                !host.is_empty()
                    && host.len() <= 253
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
                    && port.parse::<u16>().is_ok_and(|p| p > 0)
            });
            !valid || !seen.insert(address) || node.region.len() > 64
        })
    {
        return Err(io::Error::other(
            "expected 1..512 distinct media hosts with ports",
        ));
    }
    Ok(nodes)
}

impl Registry {
    pub fn new(addresses: &[String], hot: bool) -> io::Result<Self> {
        let file = std::env::var_os("MEDIA_NODES_FILE").map(PathBuf::from);
        let nodes = if let Some(path) = &file {
            if hot {
                return Err(io::Error::other(
                    "MEDIA_HOT_STANDBY uses the fixed MEDIA_ADDR pair",
                ));
            }
            parse(&std::fs::read(path)?)?
        } else {
            addresses
                .iter()
                .map(|address| Node {
                    address: address.clone(),
                    region: String::new(),
                })
                .collect()
        };
        Ok(Self {
            file,
            region: std::env::var("RTP_REGION").unwrap_or_default(),
            current: RwLock::new(Arc::new(Pool {
                nodes,
                ..Default::default()
            })),
        })
    }
}
impl Engine {
    pub(super) fn pool(&self) -> Arc<Pool> {
        self.registry.current.read().unwrap().clone()
    }
    pub fn dynamic(&self) -> bool {
        self.registry.file.is_some()
    }
    pub fn registered(&self) -> Vec<String> {
        self.pool()
            .nodes
            .iter()
            .map(|n| n.address.clone())
            .collect()
    }
    pub async fn reload(
        &self,
        draining: HashSet<String>,
        occupied: &HashSet<String>,
    ) -> io::Result<()> {
        let old = self.pool();
        let update = if let Some(path) = &self.registry.file {
            match tokio::fs::read(path).await {
                Ok(data) => parse(&data),
                Err(e) => Err(e),
            }
        } else {
            Ok(old.nodes.clone())
        };
        let mut error = None;
        let mut nodes = match update {
            Ok(list)
                if old.nodes.iter().any(|n| {
                    occupied.contains(&n.address) && !list.iter().any(|x| x.address == n.address)
                }) =>
            {
                error = Some(io::Error::other("drain active nodes before removing them"));
                old.nodes.clone()
            }
            Ok(list) => list,
            Err(e) => {
                error = Some(e);
                old.nodes.clone()
            }
        };
        if nodes.iter().all(|n| draining.contains(&n.address)) {
            // An invalid file must not mask a drain committed on another gateway.
            error = Some(io::Error::other("no active media node in registry"));
            nodes = old.nodes.clone();
        }
        if nodes != old.nodes || draining != old.draining {
            *self.registry.current.write().unwrap() = Arc::new(Pool {
                nodes,
                draining,
                ..Default::default()
            });
        }
        error.map_or(Ok(()), Err)
    }
    pub fn draining(&self) -> bool {
        let pool = self.pool();
        pool.nodes
            .iter()
            .any(|node| pool.draining.contains(&node.address))
    }
}
