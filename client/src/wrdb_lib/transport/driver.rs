use crate::wrdb_lib::command::*;
use crate::wrdb_lib::connection::ConnectionTarget;
use crate::wrdb_lib::network::NetworkTransport;
use crate::wrdb_lib::unix::UnixSocketTransport;
use serde_json::Value;
use std::io::{Error, ErrorKind, Result};

pub enum ClientDriver {
    Network(NetworkTransport),
    UnixSocket(UnixSocketTransport),
}

impl ClientDriver {
    pub fn open(target: &ConnectionTarget) -> Result<Self> {
        Self::open_with_tls(target, None)
    }

    pub fn open_with_tls(target: &ConnectionTarget, tls: Option<&ClientTlsConfig>) -> Result<Self> {
        Self::open_with_server_name(target, tls, None)
    }

    pub(crate) fn open_with_server_name(
        target: &ConnectionTarget,
        tls: Option<&ClientTlsConfig>,
        server_name: Option<&str>,
    ) -> Result<Self> {
        match target {
            ConnectionTarget::EmbeddedPath(path) => Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Embedded storage path {} requires wardrobe-embedded engine crate",
                    path.display()
                ),
            )),
            ConnectionTarget::Network { host, port } => Ok(Self::Network(
                NetworkTransport::connect_with_server_name(host.clone(), *port, tls, server_name)?,
            )),
            ConnectionTarget::UnixSocket { path } => {
                if tls.is_some() {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "certificate profiles apply only to TCP Wardrobe connections",
                    ));
                }
                Ok(Self::UnixSocket(UnixSocketTransport::connect(
                    path.clone(),
                )?))
            }
        }
    }

    pub fn execute_transport(&self, command: Value) -> Result<Value> {
        match self {
            Self::Network(transport) => transport.execute(&command),
            Self::UnixSocket(transport) => transport.execute(&command),
        }
    }

    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        if command.contains_binary() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "Remote Wardrobe transport does not support native binary payloads",
            ));
        }
        let payload = serde_json::to_value(command).map_err(Error::other)?;
        let response = self.execute_transport(payload)?;
        serde_json::from_value(response).map_err(|error| Error::new(ErrorKind::InvalidData, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_driver_open_embedded_err() {
        let target = ConnectionTarget::EmbeddedPath(PathBuf::from("/tmp/db"));
        assert!(ClientDriver::open(&target).is_err());
    }

    #[test]
    fn test_driver_open_unix_tls_err() {
        let target = ConnectionTarget::UnixSocket {
            path: PathBuf::from("/tmp/sock"),
        };
        let dummy_tls = ClientTlsConfig {
            ca_cert: PathBuf::from("ca.crt"),
            client_cert: PathBuf::from("client.crt"),
            client_key: PathBuf::from("client.key"),
        };
        assert!(ClientDriver::open_with_tls(&target, Some(&dummy_tls)).is_err());
    }
}
