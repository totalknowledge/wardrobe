use crate::ConnectionTarget;
use std::io::{Error, ErrorKind, Result};

/// Logical remote source identity, independent of any one physical endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSource {
    pub source_id: String,
    pub configured_target: String,
}

/// Physical endpoint identity used to open a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub target: ConnectionTarget,
    pub display: String,
}

pub trait EndpointDiscovery {
    fn discover(&self, source: &RemoteSource) -> Result<Vec<Endpoint>>;
}

pub trait EndpointSelector {
    fn select(&self, endpoints: &[Endpoint]) -> Result<Endpoint>;
}

/// Phase I discovery: a single explicitly configured endpoint.
#[derive(Debug, Default, Clone, Copy)]
pub struct StaticEndpointDiscovery;

impl EndpointDiscovery for StaticEndpointDiscovery {
    fn discover(&self, source: &RemoteSource) -> Result<Vec<Endpoint>> {
        let target = ConnectionTarget::parse(&source.configured_target)?;
        if !target.uses_socket_transport() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "distributed remote sources must use an existing Wardrobe TCP or Unix endpoint",
            ));
        }
        Ok(vec![Endpoint {
            display: source.configured_target.clone(),
            target,
        }])
    }
}

/// Phase I selection: the first discovered endpoint.
#[derive(Debug, Default, Clone, Copy)]
pub struct FirstEndpointSelector;

impl EndpointSelector for FirstEndpointSelector {
    fn select(&self, endpoints: &[Endpoint]) -> Result<Endpoint> {
        endpoints.first().cloned().ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                "no remote endpoints are available for the configured source",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_discovery_accepts_socket_targets_and_rejects_local_paths() {
        let source = RemoteSource {
            source_id: "primary".to_string(),
            configured_target: "wardrobe://127.0.0.1:24842".to_string(),
        };
        let endpoints = StaticEndpointDiscovery.discover(&source).unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(
            FirstEndpointSelector.select(&endpoints).unwrap().display,
            source.configured_target
        );
        assert!(FirstEndpointSelector.select(&[]).is_err());
        let local = RemoteSource {
            source_id: "local".to_string(),
            configured_target: "./wardrobe".to_string(),
        };
        assert!(StaticEndpointDiscovery.discover(&local).is_err());
    }
}
