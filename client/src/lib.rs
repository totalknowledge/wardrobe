//! Thin network transport library crate for connecting to Wardrobe servers.

pub mod client;
pub mod wrdb_lib;

pub use bson;
pub use bson::{Bson, Document as BsonDocument};
pub use client::{RemoteTransaction, WardrobeClient};
pub use wrdb_lib::command::model;
pub use wrdb_lib::{connection, driver, network, protocol, unix};

pub use connection::{ConnectionTarget, DEFAULT_NETWORK_PORT, DriverKind};
pub use driver::ClientDriver;
pub use model::*;
pub use protocol::{PROTOCOL_MAGIC, ProtocolFrame, ProtocolOpcode};
