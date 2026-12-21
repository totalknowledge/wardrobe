use super::cache::{now_unix_ms, CacheCompleteness, PersistentCache};
use super::config::{
    DistributedConfig, EffectiveDrawerConfig, OfflineMode, ReadStrategy, WriteStrategy,
};
use super::discovery::{
    EndpointDiscovery, EndpointSelector, FirstEndpointSelector, RemoteSource,
    StaticEndpointDiscovery,
};
use crate::engine::WardrobeEngine;
use crate::wrdb_lib::core::storage_format::DocumentValue;
use crate::{
    AccessMode, ClientPoolConfig, Command, CommandResult, OperationFilter,
    OperationOptions, ReadResult, StatusRequest,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Error, ErrorKind, Result};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use wardrobe_client::WardrobeClient as RemoteClient;

#[derive(Debug, Clone, Default)]
struct SyncDiagnostics {
    last_success_unix_ms: Option<u64>,
    last_error: Option<String>,
    retry_after: Option<Instant>,
    connection_available: bool,
    last_revision: Option<u64>,
}

struct CoordinatorState {
    cache: PersistentCache,
    diagnostics: SyncDiagnostics,
    inflight: HashMap<String, Arc<(Mutex<bool>, Condvar)>>,
    cancelled: bool,
    remote_reads: u64,
    remote_payload_reads: u64,
    validated_at: HashMap<String, Instant>,
}

struct Inner {
    local: WardrobeEngine,
    config: DistributedConfig,
    access_mode: AccessMode,
    remotes: Mutex<HashMap<String, RemoteClient>>,
    state: Mutex<CoordinatorState>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    remote_transaction: AtomicBool,
}

pub struct DistributedClient {
    inner: Arc<Inner>,
    scheduler: Mutex<Option<JoinHandle<()>>>,
}

impl DistributedClient {
    pub fn open(
        local: WardrobeEngine,
        config: DistributedConfig,
        access_mode: AccessMode,
    ) -> Result<Self> {
        let cache = PersistentCache::open(local_root_placeholder(&local), access_mode == AccessMode::ReadWrite)?;
        let inner = Arc::new(Inner {
            local,
            config,
            access_mode,
            remotes: Mutex::new(HashMap::new()),
            state: Mutex::new(CoordinatorState {
                cache,
                diagnostics: SyncDiagnostics::default(),
                inflight: HashMap::new(),
                cancelled: false,
                remote_reads: 0,
                remote_payload_reads: 0,
                validated_at: HashMap::new(),
            }),
            wake: Arc::new((Mutex::new(false), Condvar::new())),
            remote_transaction: AtomicBool::new(false),
        });
        let client = Self {
            inner,
            scheduler: Mutex::new(None),
        };
        client.start_scheduler();
        Ok(client)
    }

    pub fn local(&self) -> &WardrobeEngine {
        &self.inner.local
    }

    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        self.inner.execute_command(command)
    }

    pub fn execute_bson(&self, command_bson: &[u8]) -> Result<Vec<u8>> {
        self.inner.execute_bson(command_bson)
    }

    pub fn shutdown(&self) {
        self.inner.shutdown();
        if let Ok(mut handle) = self.scheduler.lock() {
            if let Some(handle) = handle.take() {
                let _ = handle.join();
            }
        }
    }

    pub fn remote_payload_reads(&self) -> u64 {
        self.inner.remote_payload_reads()
    }

    fn start_scheduler(&self) {
        let Some(interval) = self.inner.periodic_interval() else {
            return;
        };
        let inner = Arc::clone(&self.inner);
        if let Ok(mut slot) = self.scheduler.lock() {
            *slot = Some(thread::spawn(move || {
                loop {
                    let (lock, cvar) = &*inner.wake;
                    let guard = match lock.lock() {
                        Ok(guard) => guard,
                        Err(_) => break,
                    };
                    let result = cvar.wait_timeout(guard, interval);
                    match result {
                        Ok((flag, _)) if *flag => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                    drop(result);
                    if inner.is_cancelled() {
                        break;
                    }
                    let _ = inner.run_periodic_validation();
                }
            }));
        }
    }
}

impl Inner {
    pub fn execute_command(&self, command: Command) -> Result<CommandResult> {
        self.ensure_running()?;
        match &command {
            Command::BeginTransaction { scope } => {
                let scope = scope.clone();
                self.begin_transaction(scope, command)
            }
            Command::ExecuteInTransaction { .. }
            | Command::CommitTransaction { .. }
            | Command::RollbackTransaction { .. } => self.route_transaction_command(command),
            Command::Batch { commands } => {
                let commands = commands.clone();
                self.execute_batch(&commands, command)
            }
            Command::Status(StatusRequest::Cache { path }) => {
                Ok(CommandResult::Status(self.cache_status(path.as_deref())?))
            }
            Command::Status(StatusRequest::Revisions { path }) => {
                let path = path.clone();
                self.status_revisions(path.as_deref(), command)
            }
            _ => self.route_data_command(command),
        }
    }

    pub fn execute_bson(&self, command_bson: &[u8]) -> Result<Vec<u8>> {
        let command = Command::from_bytes(command_bson)?;
        self.execute_command(command)?.to_bson_vec()
    }

    pub fn shutdown(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.cancelled = true;
        }
        if let Ok(mut flag) = self.wake.0.lock() {
            *flag = true;
            self.wake.1.notify_all();
        }
        if let Ok(remotes) = self.remotes.lock() {
            for remote in remotes.values() {
                remote.shutdown();
            }
        }
    }

    pub fn remote_payload_reads(&self) -> u64 {
        self.state.lock().map(|state| state.remote_payload_reads).unwrap_or(0)
    }

    fn periodic_interval(&self) -> Option<Duration> {
        if let Some(interval) = self
            .config
            .effective(None, None, None)
            .periodic_validation_interval
        {
            return Some(interval);
        }
        self.config.shortest_periodic_interval()
    }

    fn is_cancelled(&self) -> bool {
        self.state.lock().map(|state| state.cancelled).unwrap_or(true)
    }

    fn ensure_running(&self) -> Result<()> {
        let state = self.lock_state()?;
        if state.cancelled {
            return Err(Error::new(
                ErrorKind::Interrupted,
                "distributed persistence client is shut down",
            ));
        }
        Ok(())
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, CoordinatorState>> {
        self.state
            .lock()
            .map_err(|_| Error::other("distributed cache lock was poisoned"))
    }

    fn route_data_command(&self, command: Command) -> Result<CommandResult> {
        let target = command_target(&command);
        let effective = self.effective_for(&target);
        if !effective.is_distributed() {
            return self.local.execute_command(command);
        }
        match command {
            Command::Read { filter, options } => self
                .validate_on_read(target, Command::Read { filter, options }, true)
                .and_then(|result| match result {
                    CommandResult::Read(_) => Ok(result),
                    other => Ok(other),
                }),
            Command::Count { filter, options } => {
                self.validate_on_read(target, Command::Count { filter, options }, false)
            }
            Command::Inspect { filter, options } => {
                self.validate_on_read(target, Command::Inspect { filter, options }, false)
            }
            Command::Upsert { .. }
            | Command::Delete { .. }
            | Command::Create(_)
            | Command::Drop(_)
            | Command::Alter(_)
            | Command::Compact(_) => self.write_around(target, command),
            other => {
                if effective.write_strategy == WriteStrategy::WriteAround {
                    self.write_around(target, other)
                } else {
                    self.local.execute_command(other)
                }
            }
        }
    }

    fn execute_batch(&self, commands: &[Command], original: Command) -> Result<CommandResult> {
        let mut remote = false;
        let mut local = false;
        for command in commands {
            let effective = self.effective_for(&command_target(command));
            if effective.write_strategy == WriteStrategy::WriteAround
                || (is_read(command) && effective.read_strategy == ReadStrategy::ValidateOnRead)
            {
                remote = true;
            } else {
                local = true;
            }
        }
        if remote && local {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "transactions and batches spanning independent authoritative sources are rejected",
            ));
        }
        if remote {
            let result = self.execute_remote(&self.effective_for(&DrawerTarget::default()), original)?;
            self.invalidate_commands(commands)?;
            Ok(result)
        } else {
            self.local.execute_command(original)
        }
    }

    fn begin_transaction(
        &self,
        scope: Option<crate::StorageScope>,
        command: Command,
    ) -> Result<CommandResult> {
        let target = scope
            .as_ref()
            .map(target_from_scope)
            .unwrap_or_default();
        let effective = if target.wardrobe.is_some() {
            self.effective_for(&target)
        } else {
            self.config.effective(None, None, None)
        };
        if effective.write_strategy == WriteStrategy::WriteAround
            || effective.read_strategy == ReadStrategy::ValidateOnRead
            || (scope.is_none() && self.config.is_enabled())
        {
            let result = self.execute_remote(&effective, command);
            if result.is_ok() {
                self.remote_transaction.store(true, Ordering::SeqCst);
            }
            result
        } else {
            self.local.execute_command(command)
        }
    }

    fn route_transaction_command(&self, command: Command) -> Result<CommandResult> {
        if self.remote_transaction.load(Ordering::SeqCst) {
            match &command {
                Command::CommitTransaction { .. } => {
                    let result = self.execute_remote(
                        &self.config.effective(None, None, None),
                        command,
                    );
                    self.remote_transaction.store(false, Ordering::SeqCst);
                    match result {
                        Ok(result) => {
                            self.invalidate_all_distributed()?;
                            Ok(result)
                        }
                        Err(error) if is_ambiguous(&error) => {
                            self.invalidate_all_distributed()?;
                            Err(error)
                        }
                        Err(error) => Err(error),
                    }
                }
                Command::RollbackTransaction { .. } => {
                    let result = self.execute_remote(
                        &self.config.effective(None, None, None),
                        command,
                    );
                    self.remote_transaction.store(false, Ordering::SeqCst);
                    result
                }
                other => {
                    self.execute_remote(&self.config.effective(None, None, None), other.clone())
                }
            }
        } else {
            self.local.execute_command(command)
        }
    }

    fn validate_on_read(
        &self,
        target: DrawerTarget,
        command: Command,
        is_read: bool,
    ) -> Result<CommandResult> {
        let effective = self.effective_for(&target);
        if effective.read_strategy != ReadStrategy::ValidateOnRead {
            return self.local.execute_command(command);
        }
        let cache_key = target.cache_key();
        let query_key = query_fingerprint(&command);
        let pointer = command_pointer(&command);

        if let Some(cached) = self.cached_hit(&cache_key, pointer.as_deref(), &query_key, &effective)?
        {
            return Ok(cached);
        }

        let coalesce_key = format!("{cache_key}:{query_key}");
        let waiter = self.begin_coalesce(&coalesce_key)?;
        if !waiter {
            return self.wait_for_coalesce(&coalesce_key, &cache_key, pointer.as_deref(), &query_key, is_read);
        }

        let result = self.refresh_from_remote(&cache_key, pointer.as_deref(), &query_key, &effective, command, is_read);
        self.finish_coalesce(&coalesce_key);
        result
    }

    fn cached_hit(
        &self,
        cache_key: &str,
        pointer: Option<&str>,
        query_key: &str,
        effective: &EffectiveDrawerConfig,
    ) -> Result<Option<CommandResult>> {
        let snapshot = {
            let state = self.lock_state()?;
            let Some(drawer) = state.cache.drawer(cache_key) else {
                return Ok(None);
            };
            if drawer.requires_validation {
                return Ok(None);
            }
            if let Some(pointer) = pointer {
                match drawer.records.get(pointer) {
                    Some(record) if record.requires_validation => return Ok(None),
                    Some(record) => CachedHitSnapshot::Record {
                        record: record.record.clone(),
                        last_validated_unix_ms: record.last_validated_unix_ms,
                    },
                    None => return Ok(None),
                }
            } else if let Some(query) = drawer.queries.get(query_key) {
                if query.requires_validation {
                    return Ok(None);
                }
                if matches!(
                    query.completeness,
                    CacheCompleteness::Query | CacheCompleteness::Drawer
                ) {
                    CachedHitSnapshot::Query {
                        result_json: query.result_json.clone(),
                        last_validated_unix_ms: query.last_validated_unix_ms,
                    }
                } else {
                    return Ok(None);
                }
            } else {
                return Ok(None);
            }
        };
        match snapshot {
            CachedHitSnapshot::Record {
                record,
                last_validated_unix_ms,
            } => {
                if !self.validation_is_due(
                    &validation_key(cache_key, pointer, query_key),
                    last_validated_unix_ms,
                    effective.validation_interval,
                ) {
                    Ok(Some(CommandResult::Read(ReadResult::Record(Some(record)))))
                } else {
                    Ok(None)
                }
            }
            CachedHitSnapshot::Query {
                result_json,
                last_validated_unix_ms,
            } => {
                if !self.validation_is_due(
                    &validation_key(cache_key, None, query_key),
                    last_validated_unix_ms,
                    effective.validation_interval,
                ) {
                    decode_cached_result(&result_json)
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn refresh_from_remote(
        &self,
        cache_key: &str,
        pointer: Option<&str>,
        query_key: &str,
        effective: &EffectiveDrawerConfig,
        command: Command,
        is_read: bool,
    ) -> Result<CommandResult> {
        let cached_revision = {
            let state = self.lock_state()?;
            state.cache.drawer(cache_key).map(|drawer| {
                if let Some(pointer) = pointer {
                    drawer
                        .records
                        .get(pointer)
                        .map(|record| (record.source_id.clone(), record.revision))
                } else {
                    drawer
                        .queries
                        .get(query_key)
                        .map(|query| (query.source_id.clone(), query.revision))
                        .or_else(|| {
                            if drawer.revision > 0 {
                                Some((drawer.source_id.clone(), drawer.revision))
                            } else {
                                None
                            }
                        })
                }
            }).flatten()
        };

        if let Some((source_id, revision)) = cached_revision.clone() {
            match self.conditional_remote(effective, &command, &source_id, revision) {
                Ok(CommandResult::Read(ReadResult::Unchanged { .. })) => {
                    self.mark_validated(cache_key, pointer, query_key, &source_id, revision)?;
                    if let Some(cached) =
                        self.cached_after_validation(cache_key, pointer, query_key, is_read)?
                    {
                        return Ok(cached);
                    }
                }
                Ok(_) => {}
                Err(error) => return self.offline_read(effective, cache_key, pointer, query_key, is_read, error),
            }
        }

        match self.fetch_payload_with_revision(effective, pointer.unwrap_or(cache_key), command.clone())
        {
            Ok((result, source_id, revision)) => {
                self.store_remote_result(
                    cache_key,
                    pointer,
                    query_key,
                    &command,
                    &result,
                    &source_id,
                    revision,
                )?;
                Ok(result)
            }
            Err(error) => self.offline_read(effective, cache_key, pointer, query_key, is_read, error),
        }
    }

    fn fetch_payload_with_revision(
        &self,
        effective: &EffectiveDrawerConfig,
        revision_path: &str,
        command: Command,
    ) -> Result<(CommandResult, String, u64)> {
        // Payload and revision are separate RPCs. A write between them can stamp
        // an older record with a newer revision; later if_revision checks then
        // treat the stale payload as current. Retry until both observations agree,
        // and if writes keep landing, cache the payload under the earlier revision
        // so the next validation still notices the remote change.
        const ATTEMPTS: usize = 8;
        let mut conservative = None;
        for _ in 0..ATTEMPTS {
            let before = self.remote_revision(effective, revision_path)?;
            let result = self.execute_remote(effective, command.clone())?;
            if let Ok(mut state) = self.state.lock() {
                state.remote_payload_reads = state.remote_payload_reads.saturating_add(1);
            }
            let after = self.remote_revision(effective, revision_path)?;
            if before == after {
                return Ok((result, after.0, after.1));
            }
            conservative = Some((result, before.0, before.1));
        }
        conservative.ok_or_else(|| Error::other("remote payload fetch did not complete"))
    }

    fn remote_revision(
        &self,
        effective: &EffectiveDrawerConfig,
        revision_path: &str,
    ) -> Result<(String, u64)> {
        let revisions = self.execute_remote(
            effective,
            Command::Status(StatusRequest::Revisions {
                path: Some(revision_path.to_string()),
            }),
        )?;
        Ok(revision_from_status(Some(&revisions), effective))
    }

    fn cached_after_validation(
        &self,
        cache_key: &str,
        pointer: Option<&str>,
        query_key: &str,
        is_read: bool,
    ) -> Result<Option<CommandResult>> {
        let state = self.lock_state()?;
        let Some(drawer) = state.cache.drawer(cache_key) else {
            return Ok(None);
        };
        if let Some(pointer) = pointer {
            if let Some(record) = drawer.records.get(pointer) {
                return Ok(Some(CommandResult::Read(ReadResult::Record(Some(
                    record.record.clone(),
                )))));
            }
        } else if let Some(query) = drawer.queries.get(query_key) {
            return decode_cached_result(&query.result_json);
        }
        let _ = is_read;
        Ok(None)
    }

    fn conditional_remote(
        &self,
        effective: &EffectiveDrawerConfig,
        command: &Command,
        source_id: &str,
        revision: u64,
    ) -> Result<CommandResult> {
        let Command::Read { filter, options } = command else {
            return self.execute_remote(effective, command.clone());
        };
        let mut options = options.clone();
        options.if_source_id = Some(source_id.to_string());
        options.if_revision = Some(revision);
        if let Ok(mut state) = self.state.lock() {
            state.remote_reads = state.remote_reads.saturating_add(1);
        }
        self.execute_remote(
            effective,
            Command::Read {
                filter: filter.clone(),
                options,
            },
        )
    }

    fn store_remote_result(
        &self,
        cache_key: &str,
        pointer: Option<&str>,
        query_key: &str,
        command: &Command,
        result: &CommandResult,
        source_id: &str,
        revision: u64,
    ) -> Result<()> {
        if self.access_mode != AccessMode::ReadWrite {
            return Ok(());
        }
        let mut state = self.lock_state()?;
        let incoming_revision = revision;
        {
            let drawer = state.cache.drawer_mut(cache_key);
            if !drawer.source_id.is_empty()
                && drawer.source_id == source_id
                && drawer.revision > incoming_revision
            {
                return Ok(());
            }
            if !drawer.source_id.is_empty() && drawer.source_id != source_id {
                // Revisions from unrelated sources are not comparable; keep the newer observation.
            }
            drawer.source_id = source_id.to_string();
            drawer.revision = incoming_revision;
            drawer.last_validated_unix_ms = now_unix_ms();
            drawer.requires_validation = false;
            match result {
                CommandResult::Read(ReadResult::Record(Some(record))) => {
                    if let Some(pointer) = pointer {
                        insert_cached_record(
                            drawer,
                            pointer,
                            record,
                            source_id,
                            incoming_revision,
                        );
                    }
                }
                CommandResult::Read(ReadResult::Record(None)) => {
                    if let Some(pointer) = pointer {
                        let keep_newer = drawer.records.get(pointer).is_some_and(|cached| {
                            cached.source_id == source_id && cached.revision > incoming_revision
                        });
                        if !keep_newer {
                            drawer.records.remove(pointer);
                        }
                    }
                }
                CommandResult::Read(ReadResult::Records(records)) => {
                    for record in records {
                        if let Some(id) = record_id(record) {
                            let key = format!("{}:{id}", drawer_name_from_key(cache_key));
                            insert_cached_record(
                                drawer,
                                &key,
                                record,
                                source_id,
                                incoming_revision,
                            );
                        }
                    }
                    if is_unfiltered_drawer_read(command) {
                        drawer.completeness = Some(CacheCompleteness::Drawer);
                    }
                }
                CommandResult::Read(ReadResult::Page(page)) => {
                    for record in &page.records {
                        if let Some(id) = record_id(record) {
                            let key = format!("{}:{id}", drawer_name_from_key(cache_key));
                            insert_cached_record(
                                drawer,
                                &key,
                                record,
                                source_id,
                                incoming_revision,
                            );
                        }
                    }
                }
                _ => {}
            }
            let keep_newer_query = drawer.queries.get(query_key).is_some_and(|query| {
                query.source_id == source_id && query.revision > incoming_revision
            });
            if !keep_newer_query {
                let encoded = serde_json::to_string(result).unwrap_or_else(|_| "null".to_string());
                drawer.queries.insert(
                    query_key.to_string(),
                    super::cache::CachedQuery {
                        result_json: encoded,
                        source_id: source_id.to_string(),
                        revision: incoming_revision,
                        last_validated_unix_ms: now_unix_ms(),
                        requires_validation: false,
                        completeness: CacheCompleteness::Query,
                    },
                );
            }
        }
        state.diagnostics.last_success_unix_ms = Some(now_unix_ms());
        state.diagnostics.last_revision = Some(incoming_revision);
        state.diagnostics.connection_available = true;
        state.diagnostics.last_error = None;
        state
            .validated_at
            .insert(validation_key(cache_key, pointer, query_key), Instant::now());
        state.cache.persist()
    }

    fn mark_validated(
        &self,
        cache_key: &str,
        pointer: Option<&str>,
        query_key: &str,
        source_id: &str,
        revision: u64,
    ) -> Result<()> {
        let mut state = self.lock_state()?;
        {
            let drawer = state.cache.drawer_mut(cache_key);
            drawer.last_validated_unix_ms = now_unix_ms();
            drawer.requires_validation = false;
            if drawer.source_id.is_empty()
                || drawer.source_id != source_id
                || revision >= drawer.revision
            {
                drawer.source_id = source_id.to_string();
                drawer.revision = revision;
            }
            if let Some(pointer) = pointer {
                if let Some(record) = drawer.records.get_mut(pointer) {
                    if record.source_id == source_id && record.revision <= revision {
                        record.last_validated_unix_ms = now_unix_ms();
                        record.requires_validation = false;
                    }
                }
            }
            if let Some(query) = drawer.queries.get_mut(query_key) {
                if query.source_id == source_id && query.revision <= revision {
                    query.last_validated_unix_ms = now_unix_ms();
                    query.requires_validation = false;
                }
            }
        }
        state.diagnostics.last_success_unix_ms = Some(now_unix_ms());
        state.diagnostics.connection_available = true;
        state
            .validated_at
            .insert(validation_key(cache_key, pointer, query_key), Instant::now());
        if self.access_mode == AccessMode::ReadWrite {
            state.cache.persist()?;
        }
        Ok(())
    }

    fn offline_read(
        &self,
        effective: &EffectiveDrawerConfig,
        cache_key: &str,
        pointer: Option<&str>,
        query_key: &str,
        is_read: bool,
        error: Error,
    ) -> Result<CommandResult> {
        {
            let mut state = self.lock_state()?;
            state.diagnostics.last_error = Some(error.to_string());
            state.diagnostics.connection_available = false;
            state.diagnostics.retry_after = Some(Instant::now() + effective.retry_delay);
        }
        if effective.offline_mode == OfflineMode::CachedFallback {
            if let Some(cached) =
                self.cached_after_validation(cache_key, pointer, query_key, is_read)?
            {
                return Ok(cached);
            }
        }
        Err(error)
    }

    fn write_around(&self, target: DrawerTarget, command: Command) -> Result<CommandResult> {
        let effective = self.effective_for(&target);
        if effective.write_strategy != WriteStrategy::WriteAround {
            return self.local.execute_command(command);
        }
        match self.execute_remote(&effective, command.clone()) {
            Ok(result) => {
                self.invalidate_target(&target, &command, &result)?;
                Ok(result)
            }
            Err(error) if is_ambiguous(&error) => {
                let _ = self.mark_target_validation(&target);
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    fn invalidate_commands(&self, commands: &[Command]) -> Result<()> {
        for command in commands {
            if !is_read(command) {
                let target = command_target(command);
                self.invalidate_target(&target, command, &CommandResult::Count(0))?;
            }
        }
        Ok(())
    }

    fn invalidate_all_distributed(&self) -> Result<()> {
        let keys: Vec<String> = {
            let state = self.lock_state()?;
            state.cache.metadata().drawers.keys().cloned().collect()
        };
        let mut state = self.lock_state()?;
        for key in keys {
            state.cache.invalidate_drawer(&key)?;
        }
        Ok(())
    }

    fn invalidate_target(
        &self,
        target: &DrawerTarget,
        command: &Command,
        result: &CommandResult,
    ) -> Result<()> {
        let mut keys = HashSet::new();
        keys.insert(target.cache_key());
        if let CommandResult::Upsert(upsert) = result {
            for pointer in upsert.pointers() {
                if let Some(drawer) = crate::wrdb_lib::revisions::drawer_from_pointer(pointer) {
                    keys.insert(drawer);
                }
            }
        }
        if let Command::Upsert { payload, .. } = command {
            collect_related_drawers(payload, &mut keys);
        }
        let mut state = self.lock_state()?;
        for key in keys {
            state.cache.invalidate_drawer(&key)?;
            // Also invalidate drawer-name-only keys used by unscoped commands.
            if let Some((_, drawer)) = key.rsplit_once('/') {
                state.cache.invalidate_drawer(drawer)?;
            }
        }
        Ok(())
    }

    fn mark_target_validation(&self, target: &DrawerTarget) -> Result<()> {
        let mut state = self.lock_state()?;
        state.cache.mark_requires_validation(&target.cache_key())
    }

    fn status_revisions(&self, path: Option<&str>, command: Command) -> Result<CommandResult> {
        let target = path
            .map(DrawerTarget::from_path)
            .unwrap_or_default();
        let effective = self.effective_for(&target);
        if effective.is_distributed() {
            self.execute_remote(&effective, command)
        } else {
            self.local.execute_command(command)
        }
    }

    fn execute_remote(
        &self,
        effective: &EffectiveDrawerConfig,
        command: Command,
    ) -> Result<CommandResult> {
        self.ensure_retry_window(effective)?;
        let remote_source = effective.remote_source.clone().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                "distributed drawers require a configured remote source",
            )
        })?;
        let source = RemoteSource {
            source_id: effective
                .source_id
                .clone()
                .unwrap_or_else(|| remote_source.clone()),
            configured_target: remote_source.clone(),
        };
        let endpoints = StaticEndpointDiscovery.discover(&source)?;
        let endpoint = FirstEndpointSelector.select(&endpoints)?;
        let mut remotes = self
            .remotes
            .lock()
            .map_err(|_| Error::other("remote connection lock was poisoned"))?;
        if !remotes.contains_key(&endpoint.display) {
            let remote = open_remote(&endpoint.display, self.access_mode, effective)?;
            remotes.insert(endpoint.display.clone(), remote);
        }
        let remote = remotes.get(&endpoint.display).expect("remote client");
        match remote.execute_command(command) {
            Ok(result) => {
                if let Ok(mut state) = self.state.lock() {
                    state.diagnostics.connection_available = true;
                }
                Ok(result)
            }
            Err(error) => {
                remotes.remove(&endpoint.display);
                Err(error)
            }
        }
    }

    fn ensure_retry_window(&self, _effective: &EffectiveDrawerConfig) -> Result<()> {
        let state = self.lock_state()?;
        if let Some(retry_after) = state.diagnostics.retry_after {
            if Instant::now() < retry_after && !state.diagnostics.connection_available {
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    "remote retry delay has not elapsed",
                ));
            }
        }
        Ok(())
    }

    fn cache_status(&self, path: Option<&str>) -> Result<Value> {
        let state = self.lock_state()?;
        let target = path.map(DrawerTarget::from_path).unwrap_or_default();
        let effective = self.effective_for(&target);
        let drawer = state.cache.drawer(&target.cache_key());
        Ok(json!({
            "read_strategy": effective.read_strategy.as_str(),
            "write_strategy": effective.write_strategy.as_str(),
            "remote_source": effective.remote_source,
            "source_id": effective.source_id,
            "validation_interval_ms": effective.validation_interval.as_millis() as u64,
            "last_successful_validation_unix_ms": drawer.map(|drawer| drawer.last_validated_unix_ms).or(state.diagnostics.last_success_unix_ms),
            "cached_authoritative_revision": drawer.map(|drawer| drawer.revision).or(state.diagnostics.last_revision),
            "cache_completeness": drawer.and_then(|drawer| drawer.completeness.as_ref().map(|value| format!("{value:?}"))),
            "connection_available": state.diagnostics.connection_available,
            "last_synchronization_error": state.diagnostics.last_error,
            "retry_state": state.diagnostics.retry_after.map(|_| "waiting"),
            "offline_mode": effective.offline_mode.as_str(),
        }))
    }

    fn effective_for(&self, target: &DrawerTarget) -> EffectiveDrawerConfig {
        self.config.effective(
            target.wardrobe.as_deref(),
            target.bay.as_deref(),
            target.drawer.as_deref(),
        )
    }

    fn begin_coalesce(&self, key: &str) -> Result<bool> {
        let mut state = self.lock_state()?;
        if state.inflight.contains_key(key) {
            return Ok(false);
        }
        state
            .inflight
            .insert(key.to_string(), Arc::new((Mutex::new(false), Condvar::new())));
        Ok(true)
    }

    fn wait_for_coalesce(
        &self,
        key: &str,
        cache_key: &str,
        pointer: Option<&str>,
        query_key: &str,
        is_read: bool,
    ) -> Result<CommandResult> {
        let pair = {
            let state = self.lock_state()?;
            state.inflight.get(key).cloned()
        };
        if let Some(pair) = pair {
            let (lock, cvar) = &*pair;
            let mut done = lock.lock().map_err(|_| Error::other("coalesce lock"))?;
            while !*done {
                done = cvar.wait(done).map_err(|_| Error::other("coalesce wait"))?;
            }
        }
        if let Some(cached) = self.cached_after_validation(cache_key, pointer, query_key, is_read)? {
            return Ok(cached);
        }
        let _ = (key, is_read);
        Err(Error::other("coalesced validation completed without a cached result"))
    }

    fn validation_is_due(&self, key: &str, last_validated_unix_ms: u64, interval: Duration) -> bool {
        if interval.is_zero() {
            return true;
        }
        if let Ok(state) = self.state.lock() {
            if let Some(validated_at) = state.validated_at.get(key) {
                return validated_at.elapsed() >= interval;
            }
        }
        validation_due(last_validated_unix_ms, interval)
    }

    fn run_periodic_validation(&self) -> Result<()> {
        self.ensure_running()?;
        let snapshots: Vec<(String, Vec<String>, Vec<String>)> = {
            let state = self.lock_state()?;
            state
                .cache
                .metadata()
                .drawers
                .iter()
                .map(|(key, drawer)| {
                    (
                        key.clone(),
                        drawer.records.keys().cloned().collect(),
                        drawer.queries.keys().cloned().collect(),
                    )
                })
                .collect()
        };
        for (cache_key, pointers, queries) in snapshots {
            if self.is_cancelled() {
                break;
            }
            let target = DrawerTarget::from_path(&cache_key);
            let effective = self.effective_for(&target);
            if effective.read_strategy != ReadStrategy::ValidateOnRead {
                continue;
            }
            if effective
                .periodic_validation_interval
                .is_none()
            {
                continue;
            }
            for pointer in pointers {
                let pointer_filter = if pointer.starts_with('@') {
                    pointer.clone()
                } else {
                    format!("@{pointer}")
                };
                let command = Command::Read {
                    filter: OperationFilter::Pointer(pointer_filter),
                    options: OperationOptions::default(),
                };
                let query_key = query_fingerprint(&command);
                let _ = self.refresh_from_remote(
                    &cache_key,
                    Some(pointer.as_str()),
                    &query_key,
                    &effective,
                    command,
                    true,
                );
            }
            for query_key in queries {
                if let Ok(command) = serde_json::from_str::<Command>(&query_key) {
                    let pointer = command_pointer(&command);
                    let _ = self.refresh_from_remote(
                        &cache_key,
                        pointer.as_deref(),
                        &query_key,
                        &effective,
                        command,
                        true,
                    );
                }
            }
        }
        Ok(())
    }

    fn finish_coalesce(&self, key: &str) {
        let pair = {
            let mut state = match self.state.lock() {
                Ok(state) => state,
                Err(_) => return,
            };
            state.inflight.remove(key)
        };
        if let Some(pair) = pair {
            if let Ok(mut done) = pair.0.lock() {
                *done = true;
                pair.1.notify_all();
            }
        }
    }
}

impl Drop for DistributedClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum CachedHitSnapshot {
    Record {
        record: DocumentValue,
        last_validated_unix_ms: u64,
    },
    Query {
        result_json: String,
        last_validated_unix_ms: u64,
    },
}

fn validation_key(cache_key: &str, pointer: Option<&str>, query_key: &str) -> String {
    match pointer {
        Some(pointer) => format!("{cache_key}|record|{pointer}"),
        None => format!("{cache_key}|query|{query_key}"),
    }
}

fn local_root_placeholder(local: &WardrobeEngine) -> &Path {
    local.root_directory()
}

fn open_remote(
    target: &str,
    access_mode: AccessMode,
    effective: &EffectiveDrawerConfig,
) -> Result<RemoteClient> {
    if let Some(profile) = &effective.certificate_profile {
        return RemoteClient::open_with_profile_and_mode(target, profile, access_mode);
    }
    RemoteClient::open_with_mode_and_pool(target, access_mode, ClientPoolConfig::default())
}

fn validation_due(last_validated_unix_ms: u64, interval: Duration) -> bool {
    if interval.is_zero() {
        return true;
    }
    now_unix_ms().saturating_sub(last_validated_unix_ms) >= interval.as_millis() as u64
}

fn is_ambiguous(error: &Error) -> bool {
    error.to_string().contains("outcome is unknown")
}

fn is_read(command: &Command) -> bool {
    matches!(
        command,
        Command::Read { .. } | Command::Count { .. } | Command::Inspect { .. } | Command::Status(_)
    )
}

fn decode_cached_result(encoded: &str) -> Result<Option<CommandResult>> {
    let result: CommandResult = serde_json::from_str(encoded).map_err(|error| {
        Error::new(
            ErrorKind::InvalidData,
            format!("cached query result is invalid: {error}"),
        )
    })?;
    Ok(Some(result))
}

fn revision_from_status(
    status: Option<&CommandResult>,
    effective: &EffectiveDrawerConfig,
) -> (String, u64) {
    if let Some(CommandResult::Status(value)) = status {
        let source_id = value
            .get("source_id")
            .and_then(Value::as_str)
            .unwrap_or(effective.source_id.as_deref().unwrap_or("remote"))
            .to_string();
        let revision = value
            .get("revision")
            .and_then(Value::as_u64)
            .or_else(|| value.get("wardrobe").and_then(Value::as_u64))
            .unwrap_or(0);
        return (source_id, revision);
    }
    (
        effective
            .source_id
            .clone()
            .unwrap_or_else(|| "remote".to_string()),
        0,
    )
}

#[derive(Debug, Clone, Default)]
struct DrawerTarget {
    wardrobe: Option<String>,
    bay: Option<String>,
    drawer: Option<String>,
}

impl DrawerTarget {
    fn cache_key(&self) -> String {
        match (&self.wardrobe, &self.bay, &self.drawer) {
            (Some(wardrobe), Some(bay), Some(drawer)) if !bay.is_empty() => {
                format!("{wardrobe}/{bay}/{drawer}")
            }
            (Some(wardrobe), _, Some(drawer)) => format!("{wardrobe}//{drawer}"),
            (_, _, Some(drawer)) => drawer.clone(),
            _ => "*".to_string(),
        }
    }

    fn from_path(path: &str) -> Self {
        let parts: Vec<&str> = path.split('/').collect();
        match parts.as_slice() {
            [wardrobe, bay, drawer] => Self {
                wardrobe: Some((*wardrobe).to_string()),
                bay: Some((*bay).to_string()),
                drawer: Some((*drawer).to_string()),
            },
            [wardrobe, drawer] => Self {
                wardrobe: Some((*wardrobe).to_string()),
                bay: Some(String::new()),
                drawer: Some((*drawer).to_string()),
            },
            [drawer] => Self {
                drawer: Some((*drawer).to_string()),
                ..Self::default()
            },
            _ => Self::default(),
        }
    }
}

fn target_from_scope(scope: &crate::StorageScope) -> DrawerTarget {
    match scope {
        crate::StorageScope::Tenant { wardrobe, bay, .. }
        | crate::StorageScope::Bay { wardrobe, bay } => DrawerTarget {
            wardrobe: Some(wardrobe.clone()),
            bay: Some(bay.clone()),
            drawer: None,
        },
        crate::StorageScope::Wardrobe { wardrobe } => DrawerTarget {
            wardrobe: Some(wardrobe.clone()),
            bay: None,
            drawer: None,
        },
        crate::StorageScope::Drawer { namespace } => DrawerTarget::from_path(namespace),
    }
}

fn command_target(command: &Command) -> DrawerTarget {
    match command {
        Command::Read { filter, .. }
        | Command::Count { filter, .. }
        | Command::Inspect { filter, .. }
        | Command::Delete { filter, .. }
        | Command::Upsert { filter, .. } => target_from_filter(filter),
        Command::Execute { coordinate, command } => {
            let mut target = command_target(command);
            target.wardrobe = Some(coordinate.wardrobe().to_string());
            target.bay = Some(coordinate.bay().to_string());
            target
        }
        Command::ExecuteInScope { scope, command } => {
            let mut target = command_target(command);
            let scoped = target_from_scope(scope);
            target.wardrobe = scoped.wardrobe;
            target.bay = scoped.bay;
            target
        }
        Command::ExecuteForTenant {
            wardrobe_name,
            bay_name,
            command,
            ..
        } => {
            let mut target = command_target(command);
            target.wardrobe = Some(wardrobe_name.clone());
            target.bay = Some(bay_name.clone());
            target
        }
        Command::Create(crate::CreateRequest::Drawer {
            wardrobe_name,
            bay_name,
            drawer_name,
        })
        | Command::Drop(crate::DropRequest::Drawer {
            wardrobe_name,
            bay_name,
            drawer_name,
        }) => DrawerTarget {
            wardrobe: Some(wardrobe_name.clone()),
            bay: Some(bay_name.clone()),
            drawer: Some(drawer_name.clone()),
        },
        _ => DrawerTarget::default(),
    }
}

fn target_from_filter(filter: &OperationFilter) -> DrawerTarget {
    match filter {
        OperationFilter::Drawer(drawer) => DrawerTarget::from_path(drawer),
        OperationFilter::Pointer(pointer) => {
            let drawer = crate::wrdb_lib::revisions::drawer_from_pointer(pointer)
                .unwrap_or_else(|| pointer.clone());
            DrawerTarget::from_path(&drawer)
        }
        OperationFilter::Many(filters) => filters
            .iter()
            .map(target_from_filter)
            .find(|target| target.drawer.is_some())
            .unwrap_or_default(),
        OperationFilter::Query(_) | OperationFilter::None => DrawerTarget::default(),
    }
}

fn command_pointer(command: &Command) -> Option<String> {
    let filter = match command {
        Command::Read { filter, .. } | Command::Count { filter, .. } => filter,
        _ => return None,
    };
    match filter {
        OperationFilter::Pointer(pointer) => Some(pointer.trim_start_matches('@').to_string()),
        OperationFilter::Many(filters) => filters.iter().find_map(|filter| match filter {
            OperationFilter::Pointer(pointer) => Some(pointer.trim_start_matches('@').to_string()),
            _ => None,
        }),
        _ => None,
    }
}

fn query_fingerprint(command: &Command) -> String {
    serde_json::to_string(command).unwrap_or_else(|_| format!("{command:?}"))
}

fn record_id(record: &DocumentValue) -> Option<String> {
    record
        .get("_id")
        .and_then(DocumentValue::as_str)
        .map(ToOwned::to_owned)
}

fn insert_cached_record(
    drawer: &mut super::cache::DrawerCacheState,
    key: &str,
    record: &DocumentValue,
    source_id: &str,
    revision: u64,
) {
    if drawer.records.get(key).is_some_and(|cached| {
        cached.source_id == source_id && cached.revision > revision
    }) {
        return;
    }
    drawer.records.insert(
        key.to_string(),
        super::cache::CachedRecord {
            record: record.clone(),
            source_id: source_id.to_string(),
            revision,
            last_validated_unix_ms: now_unix_ms(),
            requires_validation: false,
        },
    );
}

fn drawer_name_from_key(key: &str) -> String {
    key.rsplit('/').next().unwrap_or(key).to_string()
}

fn is_unfiltered_drawer_read(command: &Command) -> bool {
    matches!(
        command,
        Command::Read {
            filter: OperationFilter::Drawer(_),
            options,
        } if options.limit.is_none() && options.page.is_none() && options.cursor.is_none()
    )
}

fn collect_related_drawers(payload: &DocumentValue, keys: &mut HashSet<String>) {
    match payload {
        DocumentValue::Object(map) => {
            for (key, value) in map {
                if key.starts_with('@') || key == "_ref" {
                    if let Some(text) = value.as_str() {
                        if let Some(drawer) = crate::wrdb_lib::revisions::drawer_from_pointer(text) {
                            keys.insert(drawer);
                        }
                    }
                }
                collect_related_drawers(value, keys);
            }
        }
        DocumentValue::Array(items) => {
            for item in items {
                collect_related_drawers(item, keys);
            }
        }
        DocumentValue::String(text) if text.contains(':') => {
            if let Some(drawer) = crate::wrdb_lib::revisions::drawer_from_pointer(text) {
                keys.insert(drawer);
            }
        }
        _ => {}
    }
}

