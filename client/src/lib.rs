//! Thin network transport library crate for connecting to Wardrobe servers.

pub mod client;
pub mod wrdb_lib;

pub use bson;
pub use bson::{Bson, Document as BsonDocument};
pub use client::{RemoteTransaction, WardrobeClient};
pub use wrdb_lib::command::model;
pub use wrdb_lib::{connection, driver, network, pool, protocol, unix};

pub use connection::{ConnectionTarget, DEFAULT_NETWORK_PORT, DriverKind};
pub use driver::ClientDriver;
pub use model::*;
pub use pool::{
    ClientPoolConfig, DEFAULT_ACQUISITION_TIMEOUT, DEFAULT_CONNECT_TIMEOUT, DEFAULT_IO_TIMEOUT,
    DEFAULT_MAX_CONNECTIONS,
};
pub use protocol::{PROTOCOL_MAGIC, ProtocolFrame, ProtocolOpcode};
