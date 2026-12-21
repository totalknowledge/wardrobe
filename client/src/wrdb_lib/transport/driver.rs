use crate::wrdb_lib::command::*;
use crate::wrdb_lib::connection::ConnectionTarget;
use crate::wrdb_lib::pool::{
    ClientConnectionPool, ClientPoolConfig, PinnedConnections, PoolIdentity,
};
use serde_json::Value;
use std::io::{Error, ErrorKind, Result};
use std::sync::Arc;

pub struct ClientDriver {
    pool: Arc<ClientConnectionPool>,
    pinned: PinnedConnections,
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
        Self::open_with_pool(target, tls, server_name, ClientPoolConfig::default())
    }

    pub(crate) fn open_with_pool(
        target: &ConnectionTarget,
        tls: Option<&ClientTlsConfig>,
        server_name: Option<&str>,
        pool: ClientPoolConfig,
    ) -> Result<Self> {
        match target {
            ConnectionTarget::EmbeddedPath(path) => Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Embedded storage path {} requires wardrobe-embedded engine crate",
                    path.display()
                ),
            )),
            ConnectionTarget::Network { .. } | ConnectionTarget::UnixSocket { .. } => {
                if tls.is_some() && matches!(target, ConnectionTarget::UnixSocket { .. }) {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "certificate profiles apply only to TCP Wardrobe connections",
                    ));
                }
                let identity = PoolIdentity {
                    target: target.clone(),
                    tls: tls.cloned(),
                    server_name: server_name.map(str::to_owned),
                };
                Ok(Self {
                    pool: ClientConnectionPool::open(identity, pool)?,
                    pinned: PinnedConnections::new(),
                })
            }
        }
    }

    pub fn pool_config(&self) -> &ClientPoolConfig {
        self.pool.config()
    }

    pub fn connection_opens(&self) -> u64 {
        self.pool.connection_opens()
    }

    pub fn close(&self) {
        self.pool.close();
    }

    pub fn execute_transport(&self, command: Value) -> Result<Value> {
        let mut lease = self.pool.acquire()?;
        let result = lease.execute(&command);
        lease.release();
        result
    }

    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        if command.contains_binary() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "Remote Wardrobe transport does not support native binary payloads",
            ));
        }
        let payload = serde_json::to_value(&command).map_err(Error::other)?;
        let response = self.execute_command_value(&command, payload)?;
        serde_json::from_value(response).map_err(|error| Error::new(ErrorKind::InvalidData, error))
    }

    fn execute_command_value(&self, command: &Command, payload: Value) -> Result<Value> {
        match command {
            Command::ExecuteInTransaction { transaction_id, .. }
            | Command::CommitTransaction { transaction_id }
            | Command::RollbackTransaction { transaction_id } => {
                if let Some(mut lease) = self.pinned.take(transaction_id)? {
                    let result = lease.execute(&payload);
                    let finished = matches!(
                        command,
                        Command::CommitTransaction { .. } | Command::RollbackTransaction { .. }
                    );
                    if finished || result.as_ref().err().is_some_and(is_failed_lease) {
                        lease.release();
                    } else {
                        self.pinned.insert(transaction_id.clone(), lease)?;
                    }
                    return result;
                }
                self.execute_transport(payload)
            }
            Command::BeginTransaction { .. } => {
                let mut lease = self.pool.acquire()?;
                let result = lease.execute(&payload);
                match &result {
                    Ok(value) => {
                        if let Some(transaction_id) = transaction_id_from_result(value) {
                            self.pinned.insert(transaction_id, lease)?;
                        } else {
                            lease.release();
                        }
                    }
                    Err(_) => lease.release(),
                }
                result
            }
            _ => self.execute_transport(payload),
        }
    }
}

impl Drop for ClientDriver {
    fn drop(&mut self) {
        self.pool.close();
    }
}

fn is_failed_lease(error: &Error) -> bool {
    crate::wrdb_lib::pool::is_transport_failure(error)
        || error.to_string().contains("outcome is unknown")
}

fn transaction_id_from_result(value: &Value) -> Option<String> {
    value
        .get("transaction")
        .and_then(|transaction| transaction.get("transaction_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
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
