use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DurabilityPolicy {
    Strict,
    Grouped {
        commit_window_ms: u64,
        max_batch_size: usize,
    },
}

impl Default for DurabilityPolicy {
    fn default() -> Self {
        Self::Strict
    }
}

use crate::engine::WardrobeEngine;

const NATIVE_COMMAND_WAL_PREFIX: &[u8] = b"\x00WDCB\x01";

pub(crate) fn append_command(
    engine: &WardrobeEngine,
    database_path: &Path,
    schema_name: Option<&str>,
    command: &Command,
) -> Result<()> {
    let Some(operation) = command_operation(command) else {
        return Ok(());
    };

    let scope = schema_name
        .map(|schema_name| format!("schema:{schema_name}"))
        .unwrap_or_else(|| "database".to_string());
    let payload = if command.contains_binary() {
        match command.to_bson_vec() {
            Ok(bson_bytes) => {
                let mut encoded = Vec::with_capacity(NATIVE_COMMAND_WAL_PREFIX.len() + bson_bytes.len());
                encoded.extend_from_slice(NATIVE_COMMAND_WAL_PREFIX);
                encoded.extend_from_slice(&bson_bytes);
                encoded
            }
            Err(_) => serde_json::to_vec(command).map_err(|error| {
                Error::new(
                    ErrorKind::InvalidData,
                    format!("Failed to serialize WAL command payload: {error}"),
                )
            })?,
        }
    } else {
        serde_json::to_vec(command).map_err(|error| {
            Error::new(
                ErrorKind::InvalidData,
                format!("Failed to serialize WAL command payload: {error}"),
            )
        })?
    };

    let journal = engine.logical_wal_journal(database_path)?;
    journal.append(operation, &scope, &payload)?;
    Ok(())
}

fn command_operation(command: &Command) -> Option<WalOperation> {
    match command {
        Command::Upsert { .. } => Some(WalOperation::Upsert),
        Command::Delete { .. } => Some(WalOperation::Delete),
        Command::Compact(_) => Some(WalOperation::Maintenance),
        Command::Create(_) | Command::Alter(_) | Command::Drop(_) => Some(WalOperation::Define),
        Command::Batch { commands } => {
            if commands.iter().any(|c| command_operation(c).is_some()) {
                Some(WalOperation::Upsert)
            } else {
                None
            }
        }
        _ => None,
    }
}
