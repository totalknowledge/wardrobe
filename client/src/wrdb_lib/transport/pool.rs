use crate::wrdb_lib::command::ClientTlsConfig;
use crate::wrdb_lib::connection::ConnectionTarget;
use crate::wrdb_lib::network::NetworkTransport;
use crate::wrdb_lib::unix::UnixSocketTransport;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Error, ErrorKind, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_CONNECTIONS: usize = 1;
pub const DEFAULT_ACQUISITION_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Shared client connection-pool settings.
///
/// These values belong to the client. They are independent of the server's
/// `--connection-pool-limit`, which caps active server workers rather than
/// per-client reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientPoolConfig {
    pub max_connections: usize,
    pub acquisition_timeout: Duration,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
}

impl Default for ClientPoolConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            acquisition_timeout: DEFAULT_ACQUISITION_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_IO_TIMEOUT,
        }
    }
}

impl ClientPoolConfig {
    pub fn new(
        max_connections: usize,
        acquisition_timeout: Duration,
        connect_timeout: Duration,
    ) -> Result<Self> {
        let config = Self {
            max_connections,
            acquisition_timeout,
            connect_timeout,
            io_timeout: DEFAULT_IO_TIMEOUT,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn with_io_timeout(mut self, io_timeout: Duration) -> Result<Self> {
        self.io_timeout = io_timeout;
        self.validate()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<()> {
        if self.max_connections == 0 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Wardrobe client pool max_connections must be greater than zero",
            ));
        }
        validate_timeout("acquisition_timeout", self.acquisition_timeout)?;
        validate_timeout("connect_timeout", self.connect_timeout)?;
        validate_timeout("io_timeout", self.io_timeout)?;
        Ok(())
    }
}

fn validate_timeout(name: &str, timeout: Duration) -> Result<()> {
    if timeout.is_zero() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Wardrobe client pool {name} must be greater than zero"),
        ));
    }
    if timeout > Duration::from_secs(24 * 60 * 60) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Wardrobe client pool {name} must not exceed 24 hours"),
        ));
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct PoolIdentity {
    pub target: ConnectionTarget,
    pub tls: Option<ClientTlsConfig>,
    pub server_name: Option<String>,
}

impl PoolIdentity {
    fn describe(&self) -> String {
        match &self.target {
            ConnectionTarget::Network { host, port } => {
                let identity = self
                    .tls
                    .as_ref()
                    .map(|tls| tls.client_cert.display().to_string())
                    .unwrap_or_else(|| "unauthenticated".to_string());
                format!("{host}:{port} ({identity})")
            }
            ConnectionTarget::UnixSocket { path } => path.display().to_string(),
            ConnectionTarget::EmbeddedPath(path) => path.display().to_string(),
        }
    }
}

pub(crate) enum PooledConnection {
    Network(NetworkTransport),
    Unix(UnixSocketTransport),
}

impl PooledConnection {
    fn execute(&self, command: &Value) -> Result<Value> {
        match self {
            Self::Network(transport) => transport.execute(command),
            Self::Unix(transport) => transport.execute(command),
        }
    }
}

struct PoolState {
    idle: Vec<PooledConnection>,
    open_count: usize,
    closed: bool,
}

pub(crate) struct ClientConnectionPool {
    identity: PoolIdentity,
    config: ClientPoolConfig,
    state: Mutex<PoolState>,
    available: Condvar,
    connection_opens: AtomicU64,
    closed: AtomicBool,
}

pub(crate) struct ConnectionLease {
    pool: Arc<ClientConnectionPool>,
    connection: Option<PooledConnection>,
    healthy: bool,
}

impl ClientConnectionPool {
    pub(crate) fn open(identity: PoolIdentity, config: ClientPoolConfig) -> Result<Arc<Self>> {
        config.validate()?;
        if matches!(identity.target, ConnectionTarget::EmbeddedPath(_)) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Embedded storage paths require the wardrobe-embedded engine crate",
            ));
        }
        if identity.tls.is_some() && matches!(identity.target, ConnectionTarget::UnixSocket { .. })
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "certificate profiles apply only to TCP Wardrobe connections",
            ));
        }

        let pool = Arc::new(Self {
            identity,
            config,
            state: Mutex::new(PoolState {
                idle: Vec::new(),
                open_count: 0,
                closed: false,
            }),
            available: Condvar::new(),
            connection_opens: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });
        let lease = pool.acquire()?;
        lease.release();
        Ok(pool)
    }

    pub(crate) fn config(&self) -> &ClientPoolConfig {
        &self.config
    }

    pub(crate) fn connection_opens(&self) -> u64 {
        self.connection_opens.load(Ordering::Relaxed)
    }

    pub(crate) fn acquire(self: &Arc<Self>) -> Result<ConnectionLease> {
        let deadline = Instant::now() + self.config.acquisition_timeout;
        let mut state = self.lock_state()?;

        loop {
            if state.closed || self.closed.load(Ordering::SeqCst) {
                return Err(Error::new(
                    ErrorKind::NotConnected,
                    "Wardrobe client pool is closed",
                ));
            }

            if let Some(connection) = state.idle.pop() {
                return Ok(ConnectionLease {
                    pool: Arc::clone(self),
                    connection: Some(connection),
                    healthy: true,
                });
            }
            if state.closed {
                return Err(Error::new(
                    ErrorKind::NotConnected,
                    "Wardrobe client pool is closed",
                ));
            }

            if state.open_count < self.config.max_connections {
                state.open_count += 1;
                drop(state);
                match self.open_connection() {
                    Ok(connection) => {
                        if self.closed.load(Ordering::SeqCst) {
                            drop(connection);
                            let mut state = self.lock_state()?;
                            state.open_count = state.open_count.saturating_sub(1);
                            self.available.notify_one();
                            return Err(Error::new(
                                ErrorKind::NotConnected,
                                "Wardrobe client pool is closed",
                            ));
                        }
                        return Ok(ConnectionLease {
                            pool: Arc::clone(self),
                            connection: Some(connection),
                            healthy: true,
                        });
                    }
                    Err(error) => {
                        let mut state = self.lock_state()?;
                        state.open_count = state.open_count.saturating_sub(1);
                        self.available.notify_one();
                        return Err(error);
                    }
                }
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    format!(
                        "Timed out waiting for a Wardrobe client pool connection to {}",
                        self.identity.describe()
                    ),
                ));
            }

            let remaining = deadline.saturating_duration_since(now);
            let (next_state, wait) = self
                .available
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next_state;
            if wait.timed_out() {
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    format!(
                        "Timed out waiting for a Wardrobe client pool connection to {}",
                        self.identity.describe()
                    ),
                ));
            }
        }
    }

    /// Stop new acquisitions, wake waiters, and drop idle connections.
    ///
    /// In-flight leases may finish. When they return, the pool discards those
    /// connections instead of making them idle again. `open_count` is reduced as
    /// each connection is released.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let idle = if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            let idle = std::mem::take(&mut state.idle);
            state.open_count = state.open_count.saturating_sub(idle.len());
            idle
        } else {
            Vec::new()
        };
        drop(idle);
        self.available.notify_all();
    }

    fn open_connection(&self) -> Result<PooledConnection> {
        self.connection_opens.fetch_add(1, Ordering::Relaxed);
        match &self.identity.target {
            ConnectionTarget::Network { host, port } => Ok(PooledConnection::Network(
                NetworkTransport::connect_with_timeouts(
                    host.clone(),
                    *port,
                    self.identity.tls.as_ref(),
                    self.identity.server_name.as_deref(),
                    self.config.connect_timeout,
                    self.config.io_timeout,
                )?,
            )),
            ConnectionTarget::UnixSocket { path } => Ok(PooledConnection::Unix(
                UnixSocketTransport::connect_with_timeouts(
                    path.clone(),
                    self.config.connect_timeout,
                    self.config.io_timeout,
                )?,
            )),
            ConnectionTarget::EmbeddedPath(path) => Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "Embedded storage path {} requires wardrobe-embedded engine crate",
                    path.display()
                ),
            )),
        }
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, PoolState>> {
        self.state.lock().map_err(|_| {
            Error::other(format!(
                "Wardrobe client pool lock was poisoned for {}",
                self.identity.describe()
            ))
        })
    }

    fn release(&self, connection: PooledConnection, healthy: bool) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.closed || !healthy {
            state.open_count = state.open_count.saturating_sub(1);
            drop(connection);
        } else {
            state.idle.push(connection);
        }
        self.available.notify_one();
    }
}

impl ConnectionLease {
    pub(crate) fn execute(&mut self, command: &Value) -> Result<Value> {
        let connection = self.connection.as_ref().ok_or_else(|| {
            Error::new(
                ErrorKind::NotConnected,
                "Wardrobe client pool lease has no connection",
            )
        })?;
        match connection.execute(command) {
            Ok(value) => Ok(value),
            Err(error) => {
                if is_transport_failure(&error) {
                    self.healthy = false;
                }
                Err(error)
            }
        }
    }

    pub(crate) fn release(mut self) {
        self.return_connection();
    }

    fn return_connection(&mut self) {
        if let Some(connection) = self.connection.take() {
            self.pool.release(connection, self.healthy);
        }
    }
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        self.return_connection();
    }
}

pub(crate) fn is_transport_failure(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::TimedOut
            | ErrorKind::WouldBlock
            | ErrorKind::NotConnected
            | ErrorKind::InvalidData
    )
}

pub(crate) fn ambiguous_outcome_error(error: Error) -> Error {
    Error::new(
        error.kind(),
        format!(
            "Wardrobe remote operation outcome is unknown because the connection failed after transmission began: {error}"
        ),
    )
}

pub(crate) struct PinnedConnections {
    inner: Mutex<HashMap<String, ConnectionLease>>,
}

impl PinnedConnections {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn insert(&self, transaction_id: String, lease: ConnectionLease) -> Result<()> {
        let mut pinned = self
            .inner
            .lock()
            .map_err(|_| Error::other("Wardrobe client transaction pin lock was poisoned"))?;
        pinned.insert(transaction_id, lease);
        Ok(())
    }

    pub(crate) fn take(&self, transaction_id: &str) -> Result<Option<ConnectionLease>> {
        let mut pinned = self
            .inner
            .lock()
            .map_err(|_| Error::other("Wardrobe client transaction pin lock was poisoned"))?;
        Ok(pinned.remove(transaction_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn default_pool_config_uses_one_reusable_connection() {
        let config = ClientPoolConfig::default();
        assert_eq!(config.max_connections, 1);
        assert_eq!(config.acquisition_timeout, DEFAULT_ACQUISITION_TIMEOUT);
        assert_eq!(config.connect_timeout, DEFAULT_CONNECT_TIMEOUT);
        assert_eq!(config.io_timeout, DEFAULT_IO_TIMEOUT);
        config.validate().unwrap();
    }

    #[test]
    fn pool_config_rejects_invalid_limits_and_timeouts() {
        assert!(
            ClientPoolConfig::new(0, DEFAULT_ACQUISITION_TIMEOUT, DEFAULT_CONNECT_TIMEOUT).is_err()
        );
        assert!(ClientPoolConfig::new(1, Duration::ZERO, DEFAULT_CONNECT_TIMEOUT).is_err());
        assert!(ClientPoolConfig::new(1, DEFAULT_ACQUISITION_TIMEOUT, Duration::ZERO).is_err());
        assert!(
            ClientPoolConfig::default()
                .with_io_timeout(Duration::ZERO)
                .is_err()
        );
        assert!(
            ClientPoolConfig::new(
                2,
                Duration::from_secs(25 * 60 * 60),
                DEFAULT_CONNECT_TIMEOUT
            )
            .is_err()
        );
    }

    #[test]
    fn independent_pool_configs_do_not_share_state() {
        let first =
            ClientPoolConfig::new(2, Duration::from_secs(5), Duration::from_secs(3)).unwrap();
        let second = ClientPoolConfig::default();
        assert_ne!(first, second);
        assert_eq!(first.max_connections, 2);
        assert_eq!(second.max_connections, 1);
    }

    #[test]
    fn transport_failures_are_distinct_from_server_command_errors() {
        assert!(is_transport_failure(&Error::new(
            ErrorKind::UnexpectedEof,
            "eof"
        )));
        assert!(!is_transport_failure(&Error::new(
            ErrorKind::Other,
            "server rejected command"
        )));
        let ambiguous = ambiguous_outcome_error(Error::new(ErrorKind::TimedOut, "read timed out"));
        assert!(ambiguous.to_string().contains("outcome is unknown"));
    }

    #[test]
    fn unix_tls_identity_is_rejected() {
        let identity = PoolIdentity {
            target: ConnectionTarget::UnixSocket {
                path: PathBuf::from("/tmp/wardrobe.sock"),
            },
            tls: Some(ClientTlsConfig::new("ca.crt", "client.crt", "client.key")),
            server_name: None,
        };
        assert!(ClientConnectionPool::open(identity, ClientPoolConfig::default()).is_err());
    }
}
