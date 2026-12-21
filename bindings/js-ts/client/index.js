const net = require('net');
const fs = require('node:fs');
const path = require('node:path');
const tls = require('node:tls');

const PACKAGE_NAME = '@wardrobe/client';
const PACKAGE_VERSION = '0.26.1211';
const DEFAULT_NETWORK_PORT = 24842;

function relationshipRequest(drawerName, fieldName, targetDrawer) {
  return {
    SchemaRule: {
      drawer_name: drawerName,
      action: 'add',
      kind: 'relationship',
      field_name: fieldName,
      payload: {
        type: 'M:1',
        target_drawer: targetDrawer
      }
    }
  };
}

const READ_OPERATIONS = new Set(['read', 'inspect', 'count', 'backup', 'status']);
const WRITE_OPERATIONS = new Set([
  'upsert',
  'delete',
  'create',
  'alter',
  'drop',
  'compact',
  'restore',
  'grant',
  'revoke',
  'begin_transaction',
  'commit_transaction',
  'rollback_transaction'
]);

function commandRequiresWrite(command) {
  if (!command || typeof command !== 'object' || Array.isArray(command)) {
    return true;
  }
  const entries = Object.entries(command);
  if (entries.length !== 1) {
    return true;
  }
  const [operation, payload] = entries[0];
  if (READ_OPERATIONS.has(operation)) {
    return false;
  }
  if (WRITE_OPERATIONS.has(operation)) {
    return true;
  }
  if (operation === 'execute' || operation === 'execute_in_scope'
      || operation === 'execute_for_tenant' || operation === 'execute_in_transaction') {
    return commandRequiresWrite(payload && payload.command);
  }
  if (operation === 'batch') {
    const commands = payload && payload.commands;
    return !Array.isArray(commands) || commands.some((item) => commandRequiresWrite(item));
  }
  return true;
}

function writeFrame(socket, opcode, payloadStr) {
  const payload = Buffer.from(payloadStr, 'utf8');
  const header = Buffer.alloc(7);
  header[0] = 0x57; // 'W'
  header[1] = 0x44; // 'D'
  header[2] = opcode;
  header.writeUInt32BE(payload.length, 3);
  socket.write(header);
  socket.write(payload);
}

function sendCommand(socket, command) {
  const payloadStr = JSON.stringify(command);
  return new Promise((resolve, reject) => {
    let buffer = Buffer.alloc(0);

    const onData = (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);
      
      if (buffer.length >= 7) {
        const magic1 = buffer[0];
        const magic2 = buffer[1];
        if (magic1 !== 0x57 || magic2 !== 0x44) {
          cleanup();
          socket.destroy();
          reject(new Error('Invalid Wardrobe protocol magic bytes'));
          return;
        }

        const opcode = buffer[2];
        const payloadLen = buffer.readUInt32BE(3);

        if (buffer.length >= 7 + payloadLen) {
          const payload = buffer.slice(7, 7 + payloadLen);
          const responseStr = payload.toString('utf8');
          cleanup();

          if (opcode === 0x02) { // Result
            try {
              const res = JSON.parse(responseStr);
              resolve(res);
            } catch (err) {
              socket.destroy();
              reject(new Error(`Failed to deserialize Wardrobe command result: ${err.message}`));
            }
          } else if (opcode === 0x03) { // Error
            const serverError = new Error(responseStr);
            serverError.wardrobeServerError = true;
            reject(serverError);
          } else {
            socket.destroy();
            reject(new Error(`Wardrobe server returned unexpected opcode: ${opcode}`));
          }
        }
      }
    };

    const onError = (err) => {
      cleanup();
      reject(err);
    };

    const onClose = () => {
      cleanup();
      reject(new Error('Connection closed'));
    };

    const cleanup = () => {
      socket.off('data', onData);
      socket.off('error', onError);
      socket.off('close', onClose);
    };

    socket.on('data', onData);
    socket.on('error', onError);
    socket.on('close', onClose);
    try {
      writeFrame(socket, 0x01, payloadStr);
    } catch (error) {
      cleanup();
      socket.destroy();
      reject(error);
    }
  });
}

function classifyConnectionTarget(connectionString) {
  if (typeof connectionString !== 'string') {
    throw new TypeError('Wardrobe connection string must be a string');
  }

  const target = connectionString.trim();
  if (target.length === 0) {
    throw new TypeError('Wardrobe connection string cannot be empty');
  }

  if (target.startsWith('wardrobe://local/')) {
    return embeddedTarget(target.slice('wardrobe://local/'.length));
  }

  if (target.startsWith('wardrobe+file://')) {
    return embeddedTarget(target.slice('wardrobe+file://'.length));
  }

  if (target.startsWith('file://')) {
    return embeddedTarget(target.slice('file://'.length));
  }

  if (target.startsWith('wardrobe+unix://')) {
    return unixSocketTarget(target.slice('wardrobe+unix://'.length));
  }

  if (target.startsWith('wardrobe://unix/')) {
    return unixSocketTarget(target.slice('wardrobe://unix/'.length));
  }

  if (target.startsWith('wardrobe://')) {
    return networkTarget(target.slice('wardrobe://'.length));
  }

  if (target.includes('://')) {
    throw new TypeError(`Unsupported Wardrobe connection scheme: ${target}`);
  }

  return embeddedTarget(target);
}

function embeddedTarget(path) {
  const normalizedPath = normalizeUriPath(path);
  if (normalizedPath.length === 0) {
    throw new TypeError('Embedded Wardrobe connection URI requires a file-system path');
  }

  return Object.freeze({
    kind: 'embedded',
    path: normalizedPath,
    requiresEmbeddedEngine: true,
    usesSocketTransport: false
  });
}

function unixSocketTarget(path) {
  const normalizedPath = normalizeUriPath(path);
  if (normalizedPath.length === 0) {
    throw new TypeError('Unix socket Wardrobe connection URI requires a socket path');
  }

  return Object.freeze({
    kind: 'unix-socket',
    path: normalizedPath,
    requiresEmbeddedEngine: false,
    usesSocketTransport: true
  });
}

function networkTarget(authority) {
  const trimmedAuthority = authority.replace(/^\/+|\/+$/g, '');
  if (trimmedAuthority.length === 0) {
    throw new TypeError('Network Wardrobe connection URI requires a host');
  }

  if (trimmedAuthority.includes('/')) {
    throw new TypeError('Network Wardrobe connection URI should not contain a path');
  }

  const separatorIndex = trimmedAuthority.lastIndexOf(':');
  if (separatorIndex === -1) {
    return networkResult(trimmedAuthority, DEFAULT_NETWORK_PORT);
  }

  const host = trimmedAuthority.slice(0, separatorIndex);
  const portText = trimmedAuthority.slice(separatorIndex + 1);
  if (host.length === 0) {
    throw new TypeError('Network Wardrobe connection URI requires a host before the port');
  }

  const port = Number(portText);
  if (!/^\d+$/.test(portText) || port > 65535) {
    throw new TypeError(`Invalid Wardrobe network port '${portText}'`);
  }

  return networkResult(host, port);
}

function networkResult(host, port) {
  return Object.freeze({
    kind: 'network',
    host,
    port,
    requiresEmbeddedEngine: false,
    usesSocketTransport: true
  });
}

function normalizeUriPath(path) {
  const trimmedPath = path.replace(/^\/+/, '');
  if (/^[A-Za-z]:/.test(trimmedPath)) {
    return trimmedPath;
  }

  return path.startsWith('/') ? `/${trimmedPath}` : trimmedPath;
}

function waitForConnection(socket, event) {
  return new Promise((resolve, reject) => {
    const cleanup = () => {
      socket.off(event, onConnect);
      socket.off('error', onError);
      socket.off('close', onClose);
    };
    const onError = (error) => {
      cleanup();
      socket.destroy();
      reject(error);
    };
    const onClose = () => onError(new Error('Wardrobe connection closed during initialization'));
    const onConnect = () => {
      cleanup();
      resolve();
    };
    socket.once('error', onError);
    socket.once('close', onClose);
    socket.once(event, onConnect);
  });
}

function readProfileValue(profile, name) {
  const expression = new RegExp(`^\\s*${name}\\s*=\\s*"([^"]+)"\\s*(?:#.*)?$`, 'm');
  const match = profile.match(expression);
  if (!match) {
    throw new Error(`Wardrobe client profile is missing ${name}`);
  }
  return match[1];
}

function resolveProfilePath(profilePath, value) {
  return path.isAbsolute(value)
    ? value
    : path.resolve(path.dirname(profilePath), value);
}

function readClientProfile(profilePath) {
  const profile = fs.readFileSync(profilePath, 'utf8');
  return {
    caCert: resolveProfilePath(profilePath, readProfileValue(profile, 'ca_cert')),
    clientCert: resolveProfilePath(profilePath, readProfileValue(profile, 'client_cert')),
    clientKey: resolveProfilePath(profilePath, readProfileValue(profile, 'client_key')),
    serverName: readProfileValue(profile, 'server_name')
  };
}

const DEFAULT_MAX_CONNECTIONS = 1;
const DEFAULT_ACQUISITION_TIMEOUT_MS = 30000;
const DEFAULT_CONNECT_TIMEOUT_MS = 10000;
const DEFAULT_IO_TIMEOUT_MS = 30000;
const MAX_POOL_TIMEOUT_MS = 24 * 60 * 60 * 1000;

function validatePoolTimeout(name, value) {
  if (!Number.isFinite(value) || value <= 0) {
    throw new TypeError(`Wardrobe client pool ${name} must be greater than zero`);
  }
  if (value > MAX_POOL_TIMEOUT_MS) {
    throw new TypeError(`Wardrobe client pool ${name} must not exceed 24 hours`);
  }
  return value;
}

function normalizePoolConfig(pool = {}) {
  const maxConnections = pool.maxConnections ?? DEFAULT_MAX_CONNECTIONS;
  if (!Number.isInteger(maxConnections) || maxConnections <= 0) {
    throw new TypeError('Wardrobe client pool maxConnections must be greater than zero');
  }
  return {
    maxConnections,
    acquisitionTimeoutMs: validatePoolTimeout(
      'acquisitionTimeoutMs',
      pool.acquisitionTimeoutMs ?? DEFAULT_ACQUISITION_TIMEOUT_MS
    ),
    connectTimeoutMs: validatePoolTimeout(
      'connectTimeoutMs',
      pool.connectTimeoutMs ?? DEFAULT_CONNECT_TIMEOUT_MS
    ),
    ioTimeoutMs: validatePoolTimeout(
      'ioTimeoutMs',
      pool.ioTimeoutMs ?? DEFAULT_IO_TIMEOUT_MS
    )
  };
}

class RemoteConnectionPool {
  constructor(target, tlsConfig, config) {
    this.target = target;
    this.tlsConfig = tlsConfig;
    this.config = config;
    this.idle = [];
    this.openCount = 0;
    this.closed = false;
    this.waiters = [];
    this.connectionOpens = 0;
    this.ready = this.acquire().then((socket) => {
      this.release(socket, true);
    });
  }

  async acquire() {
    const deadline = Date.now() + this.config.acquisitionTimeoutMs;
    while (true) {
      if (this.closed) {
        throw new Error('Wardrobe client pool is closed');
      }
      const idle = this.idle.pop();
      if (idle) {
        return idle;
      }
      if (this.openCount < this.config.maxConnections) {
        this.openCount += 1;
        try {
          const socket = await this.openSocket();
          this.connectionOpens += 1;
          if (this.closed) {
            this.openCount = Math.max(0, this.openCount - 1);
            socket.destroy();
            this.notify();
            throw new Error('Wardrobe client pool is closed');
          }
          return socket;
        } catch (error) {
          if (error && error.message === 'Wardrobe client pool is closed') {
            throw error;
          }
          this.openCount -= 1;
          this.notify();
          throw error;
        }
      }
      const remaining = deadline - Date.now();
      if (remaining <= 0) {
        throw new Error('Timed out waiting for a Wardrobe client pool connection');
      }
      await new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
          reject(new Error('Timed out waiting for a Wardrobe client pool connection'));
        }, remaining);
        this.waiters.push(() => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
  }

  async openSocket() {
    const address = this.target.kind === 'network'
      ? { host: this.target.host.replace(/^\[|\]$/g, ''), port: this.target.port }
      : { path: this.target.path };
    const socket = this.tlsConfig === undefined
      ? net.createConnection(address)
      : tls.connect({
          ...address,
          servername: this.tlsConfig.serverName,
          ca: fs.readFileSync(this.tlsConfig.caCert),
          cert: fs.readFileSync(this.tlsConfig.clientCert),
          key: fs.readFileSync(this.tlsConfig.clientKey),
          rejectUnauthorized: true
        });
    const timeout = setTimeout(() => {
      socket.destroy();
    }, this.config.connectTimeoutMs);
    try {
      await waitForConnection(socket, this.tlsConfig === undefined ? 'connect' : 'secureConnect');
    } finally {
      clearTimeout(timeout);
    }
    socket.setTimeout(this.config.ioTimeoutMs);
    socket.on('timeout', () => {
      socket.destroy();
    });
    socket.on('error', () => {});
    return socket;
  }

  release(socket, healthy) {
    if (this.closed || !healthy || socket.destroyed) {
      this.openCount = Math.max(0, this.openCount - 1);
      socket.destroy();
    } else {
      this.idle.push(socket);
    }
    this.notify();
  }

  notify() {
    const waiter = this.waiters.shift();
    if (waiter) {
      waiter();
    }
  }

  close() {
    this.closed = true;
    const idle = this.idle;
    this.idle = [];
    this.openCount = Math.max(0, this.openCount - idle.length);
    for (const socket of idle) {
      socket.destroy();
    }
    const waiters = this.waiters.splice(0, this.waiters.length);
    for (const waiter of waiters) {
      waiter();
    }
  }
}

class WardrobeClient {
  constructor(backend, local = false, accessMode = 'read_write') {
    this.backend = backend;
    this.local = local;
    this.accessModeValue = accessMode;
    this.commandQueue = Promise.resolve();
    this.closePromise = undefined;
    this.pinned = new Map();
    if (!local && backend && typeof backend.on === 'function') {
      backend.on('error', () => {});
    }
  }

  static async open(connectionString, { accessMode = 'read_write', tls: config, profile, pool } = {}) {
    if (accessMode !== 'read_write' && accessMode !== 'read_only') {
      throw new TypeError('Invalid Wardrobe access mode. Expected read_only or read_write');
    }
    const target = classifyConnectionTarget(connectionString);
    if (config !== undefined && profile !== undefined) {
      throw new TypeError('Specify one Wardrobe TLS configuration or certificate profile');
    }
    if ((config !== undefined || profile !== undefined) && target.kind !== 'network') {
      throw new TypeError('Certificate profiles apply only to TCP Wardrobe connections');
    }
    if (target.requiresEmbeddedEngine) {
      const native = this.openLocal(connectionString.trim(), accessMode);
      return new this(native, true, accessMode);
    }
    if (profile !== undefined) {
      config = readClientProfile(profile);
    }
    const poolConfig = normalizePoolConfig(pool);
    const remotePool = new RemoteConnectionPool(target, config, poolConfig);
    const client = new this(remotePool, false, accessMode);
    await remotePool.ready;
    return client;
  }

  accessMode() {
    return this.accessModeValue;
  }

  static openLocal(target, accessMode) {
    return require('@wardrobe/embedded').WardrobeClient.openLocal(target, accessMode);
  }

  static async openWithProfile(connectionString, profile) {
    return this.open(connectionString, { profile });
  }

  static async openWithTls(connectionString, tlsConfig) {
    return this.open(connectionString, { tls: tlsConfig });
  }

  async close() {
    if (this.closePromise) {
      return this.closePromise;
    }
    const backend = this.backend;
    this.backend = null;
    this.closePromise = this.commandQueue.then(() => {
      if (this.local) {
        backend.close();
      } else if (backend && typeof backend.close === 'function') {
        backend.close();
      }
    });
    return this.closePromise;
  }

  async execute(command) {
    const backend = this.backend;
    if (!backend) {
      throw new Error('Wardrobe client is closed');
    }
    const normalizedCommand = isBinaryInput(command) || typeof command === 'string'
      ? (this.local && typeof backend.executeValue === 'function'
          ? command
          : normalizePayloadInput(command))
      : command;
    const execution = this.commandQueue.then(() => {
      if (this.local) {
        if (typeof backend.executeValue === 'function') {
          return backend.executeValue(normalizedCommand);
        }
        const localCommand = isBinaryInput(normalizedCommand) || typeof normalizedCommand === 'string'
          ? normalizePayloadInput(normalizedCommand)
          : normalizedCommand;
        if (containsBinaryValue(localCommand)) {
          throw new Error('Loaded @wardrobe/embedded native addon does not support native binary payloads');
        }
        return JSON.parse(backend.execute(JSON.stringify(localCommand)));
      }
      if (this.accessModeValue === 'read_only' && commandRequiresWrite(normalizedCommand)) {
        throw new Error('command requires ReadWrite access but the configured mode is ReadOnly');
      }
      if (containsBinaryValue(normalizedCommand)) {
        throw new Error('Remote Wardrobe transport does not support native binary payloads');
      }
      return this.executeRemote(backend, normalizedCommand);
    });
    this.commandQueue = execution.then(
      () => undefined,
      () => undefined
    );
    return execution;
  }

  async executeRemote(pool, command) {
    const transactionId = command?.execute_in_transaction?.transaction_id
      || command?.commit_transaction?.transaction_id
      || command?.rollback_transaction?.transaction_id;
    const begin = Boolean(command?.begin_transaction);
    const finish = Boolean(command?.commit_transaction || command?.rollback_transaction);
    const pinned = transactionId ? this.pinned.get(transactionId) : undefined;
    if (transactionId) {
      this.pinned.delete(transactionId);
    }
    const socket = pinned || await pool.acquire();
    let healthy = true;
    try {
      const result = await sendCommand(socket, command);
      if (begin && result?.transaction?.transaction_id) {
        this.pinned.set(result.transaction.transaction_id, socket);
        return result;
      }
      if (pinned && !finish) {
        this.pinned.set(transactionId, socket);
        return result;
      }
      pool.release(socket, true);
      return result;
    } catch (error) {
      healthy = Boolean(error.wardrobeServerError);
      if (pinned && healthy && !finish) {
        this.pinned.set(transactionId, socket);
      } else {
        pool.release(socket, healthy);
      }
      if (!error.wardrobeServerError && error.message !== 'Wardrobe client is closed') {
        const wrapped = new Error(
          `Wardrobe remote operation outcome is unknown because the connection failed after transmission began: ${error.message}`
        );
        throw wrapped;
      }
      throw error;
    }
  }

  poolConfig() {
    if (this.local || !this.backend || !this.backend.config) {
      return null;
    }
    return this.backend.config;
  }

  async executeJSON(commandJson) {
    if (typeof commandJson !== 'string') {
      throw new TypeError('commandJson must be a UTF-8 JSON string');
    }
    return this.execute(parseJsonString(commandJson, false));
  }

  async executeBson(commandBson) {
    const backend = this.backend;
    if (!backend) {
      throw new Error('Wardrobe client is closed');
    }
    if (!isBinaryInput(commandBson) && typeof commandBson !== 'string') {
      throw new TypeError('commandBson must be a Uint8Array, Buffer, ArrayBuffer, or JSON string');
    }
    const execution = this.commandQueue.then(() => {
      if (this.local) {
        return backend.executeBson(commandBson);
      }
      throw new Error('Remote Wardrobe transport does not support native BSON execution');
    });
    this.commandQueue = execution.then(
      () => undefined,
      () => undefined
    );
    return execution;
  }

  async upsert(payload, filter, options) {
    const normalizedPayload = isBinaryInput(payload) || typeof payload === 'string'
      ? normalizePayloadInput(payload)
      : payload;
    const res = await this.execute({
      upsert: {
        payload: normalizedPayload,
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'upsert');
  }

  async upsertJSON(payloadJson, filter, options) {
    if (typeof payloadJson !== 'string') {
      throw new TypeError('payloadJson must be a UTF-8 JSON string');
    }
    return this.upsert(parseJsonString(payloadJson, false), filter, options);
  }

  async read(filter, options) {
    const res = await this.execute({
      read: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return unwrapReadResult(commandResult(res, 'read'));
  }

  async readJSON(filterJson, options) {
    return this.read(parseOptionalFilterJson(filterJson), options);
  }

  async delete(filter, options) {
    const res = await this.execute({
      delete: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'delete');
  }

  async deleteJSON(filterJson, options) {
    return this.delete(parseOptionalFilterJson(filterJson), options);
  }

  async inspect(filter, options) {
    const res = await this.execute({
      inspect: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'inspect');
  }

  async inspectJSON(filterJson, options) {
    return this.inspect(parseOptionalFilterJson(filterJson), options);
  }

  async count(filter, options) {
    const res = await this.execute({
      count: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'count');
  }

  async countJSON(filterJson, options) {
    return this.count(parseOptionalFilterJson(filterJson), options);
  }

  async compact(request) {
    const res = await this.execute({ compact: request });
    return commandResult(res, 'compact');
  }

  async clean(request) {
    return this.compact(request || null);
  }

  async create(request) {
    const res = await this.execute({
      create: request
    });
    return commandResult(res, 'create');
  }

  async alter(request) {
    const res = await this.execute({
      alter: request
    });
    return commandResult(res, 'alter');
  }

  async drop(request) {
    const res = await this.execute({
      drop: request
    });
    return commandResult(res, 'drop');
  }

  async backup(sourcePath) {
    const res = await this.execute({
      backup: { source_path: sourcePath }
    });
    return commandResult(res, 'backup');
  }

  async restore(destinationPath, archive) {
    const res = await this.execute({
      restore: { destination_path: destinationPath, archive }
    });
    return commandResult(res, 'restore');
  }

  async grant(request) {
    const res = await this.execute({
      grant: request
    });
    return commandResult(res, 'grant');
  }

  async revoke(request) {
    const res = await this.execute({
      revoke: request
    });
    return commandResult(res, 'revoke');
  }

  async status(request) {
    const res = await this.execute({
      status: request || "Storage"
    });
    return commandResult(res, 'status');
  }

  async batch(commands) {
    if (!Array.isArray(commands)) {
      throw new TypeError('batch commands must be an array');
    }
    const res = await this.execute({
      batch: { commands }
    });
    return commandResult(res, 'batch');
  }

  async beginTransaction(scope) {
    const body = scope === undefined || scope === null ? {} : { scope };
    const res = await this.execute({
      begin_transaction: body
    });
    const tx = commandResult(res, 'transaction');
    return new WardrobeTransaction(this, tx.transaction_id);
  }

  async transaction(fn, scope) {
    if (typeof fn !== 'function') {
      throw new TypeError('transaction callback must be a function');
    }
    const tx = await this.beginTransaction(scope);
    try {
      const value = await fn(tx);
      if (!tx.finished) {
        await tx.commit();
      }
      return value;
    } catch (error) {
      if (!tx.finished) {
        try {
          await tx.rollback();
        } catch {
          // Preserve original error
        }
      }
      throw error;
    }
  }
}

class WardrobeTransaction {
  constructor(client, transactionId) {
    this.client = client;
    this.id = transactionId;
    this.finished = false;
  }

  async execute(command) {
    const normalizedCommand = isBinaryInput(command) || typeof command === 'string'
      ? normalizePayloadInput(command)
      : command;
    return this.client.execute({
      execute_in_transaction: {
        transaction_id: this.id,
        command: normalizedCommand
      }
    });
  }

  async upsert(payload, filter, options) {
    const normalizedPayload = isBinaryInput(payload) || typeof payload === 'string'
      ? normalizePayloadInput(payload)
      : payload;
    const res = await this.execute({
      upsert: {
        payload: normalizedPayload,
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'upsert');
  }

  async upsertJSON(payloadJson, filter, options) {
    if (typeof payloadJson !== 'string') {
      throw new TypeError('payloadJson must be a UTF-8 JSON string');
    }
    return this.upsert(parseJsonString(payloadJson, false), filter, options);
  }

  async read(filter, options) {
    const res = await this.execute({
      read: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return unwrapReadResult(commandResult(res, 'read'));
  }

  async readJSON(filterJson, options) {
    return this.read(parseOptionalFilterJson(filterJson), options);
  }

  async delete(filter, options) {
    const res = await this.execute({
      delete: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'delete');
  }

  async deleteJSON(filterJson, options) {
    return this.delete(parseOptionalFilterJson(filterJson), options);
  }

  async inspect(filter, options) {
    const res = await this.execute({
      inspect: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'inspect');
  }

  async inspectJSON(filterJson, options) {
    return this.inspect(parseOptionalFilterJson(filterJson), options);
  }

  async count(filter, options) {
    const res = await this.execute({
      count: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'count');
  }

  async countJSON(filterJson, options) {
    return this.count(parseOptionalFilterJson(filterJson), options);
  }

  async commit() {
    this.finished = true;
    const res = await this.client.execute({
      commit_transaction: { transaction_id: this.id }
    });
    return commandResult(res, 'transaction');
  }

  async rollback() {
    this.finished = true;
    const res = await this.client.execute({
      rollback_transaction: { transaction_id: this.id }
    });
    return commandResult(res, 'transaction');
  }
}

const utf8Decoder = new TextDecoder('utf-8', { fatal: true });

function isBinaryInput(value) {
  return value instanceof Uint8Array || value instanceof ArrayBuffer;
}

function toUint8Array(value) {
  if (value instanceof Uint8Array) {
    return value;
  }
  if (value instanceof ArrayBuffer) {
    return new Uint8Array(value);
  }
  if (typeof value === 'string') {
    return Buffer.from(value, 'utf8');
  }
  throw new TypeError('Expected Uint8Array, Buffer, ArrayBuffer, or string');
}

function tryDecodeBsonDocument(bytes) {
  if (bytes.length < 5) {
    return { ok: false };
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const declaredLen = view.getInt32(0, true);
  if (declaredLen < 5 || declaredLen !== bytes.length || bytes[bytes.length - 1] !== 0x00) {
    return { ok: false };
  }
  try {
    const decoded = readBsonDocument(bytes, view, 0, bytes.length);
    if (decoded.nextOffset !== bytes.length) {
      return { ok: false };
    }
    return { ok: true, value: decoded.value };
  } catch {
    return { ok: false };
  }
}

function readBsonCString(bytes, offset, end) {
  let cursor = offset;
  while (cursor < end && bytes[cursor] !== 0x00) {
    cursor += 1;
  }
  if (cursor >= end) {
    throw new Error('unterminated BSON cstring');
  }
  const text = utf8Decoder.decode(bytes.subarray(offset, cursor));
  return { value: text, nextOffset: cursor + 1 };
}

function readBsonDocument(bytes, view, start, limit, asArray = false) {
  if (start + 5 > limit) {
    throw new Error('truncated BSON document');
  }
  const docLen = view.getInt32(start, true);
  const end = start + docLen;
  if (docLen < 5 || end > limit || bytes[end - 1] !== 0x00) {
    throw new Error('invalid BSON document length');
  }
  let offset = start + 4;
  const result = asArray ? [] : {};
  let expectedArrayIndex = 0;

  while (offset < end - 1) {
    const elemType = bytes[offset];
    offset += 1;
    const keyRes = readBsonCString(bytes, offset, end - 1);
    offset = keyRes.nextOffset;
    const key = keyRes.value;
    let value;

    switch (elemType) {
      case 0x01: {
        if (offset + 8 > end - 1) throw new Error('truncated BSON double');
        value = view.getFloat64(offset, true);
        if (!Number.isFinite(value)) throw new Error('non-finite BSON double');
        offset += 8;
        break;
      }
      case 0x02: {
        if (offset + 4 > end - 1) throw new Error('truncated BSON string');
        const strLen = view.getInt32(offset, true);
        offset += 4;
        if (strLen < 1 || offset + strLen > end - 1 || bytes[offset + strLen - 1] !== 0x00) {
          throw new Error('invalid BSON string');
        }
        value = utf8Decoder.decode(bytes.subarray(offset, offset + strLen - 1));
        offset += strLen;
        break;
      }
      case 0x03: {
        const nested = readBsonDocument(bytes, view, offset, end - 1, false);
        value = nested.value;
        offset = nested.nextOffset;
        break;
      }
      case 0x04: {
        const nested = readBsonDocument(bytes, view, offset, end - 1, true);
        value = nested.value;
        offset = nested.nextOffset;
        break;
      }
      case 0x05: {
        if (offset + 5 > end - 1) throw new Error('truncated BSON binary');
        const binLen = view.getInt32(offset, true);
        offset += 4;
        const subtype = bytes[offset];
        offset += 1;
        if (binLen < 0 || offset + binLen > end - 1) {
          throw new Error('invalid BSON binary');
        }
        const slice = bytes.subarray(offset, offset + binLen);
        offset += binLen;
        value = {
          $binary: {
            base64: Buffer.from(slice).toString('base64'),
            subType: subtype.toString(16).padStart(2, '0')
          }
        };
        break;
      }
      case 0x08: {
        if (offset + 1 > end - 1) throw new Error('truncated BSON boolean');
        const raw = bytes[offset];
        if (raw !== 0 && raw !== 1) throw new Error('invalid BSON boolean');
        value = raw === 1;
        offset += 1;
        break;
      }
      case 0x0a: {
        value = null;
        break;
      }
      case 0x10: {
        if (offset + 4 > end - 1) throw new Error('truncated BSON int32');
        value = view.getInt32(offset, true);
        offset += 4;
        break;
      }
      case 0x12: {
        if (offset + 8 > end - 1) throw new Error('truncated BSON int64');
        value = Number(view.getBigInt64(offset, true));
        offset += 8;
        break;
      }
      default:
        throw new Error(`unsupported BSON element type 0x${elemType.toString(16)}`);
    }

    if (asArray) {
      if (key !== String(expectedArrayIndex)) {
        throw new Error('invalid BSON array index');
      }
      result.push(value);
      expectedArrayIndex += 1;
    } else {
      result[key] = value;
    }
  }

  if (offset !== end - 1 || bytes[offset] !== 0x00) {
    throw new Error('missing BSON document terminator');
  }
  return { value: result, nextOffset: end };
}

function stripUtf8BomAndWhitespace(bytes) {
  let start = 0;
  if (bytes.length >= 3 && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf) {
    start = 3;
  }
  while (
    start < bytes.length &&
    (bytes[start] === 0x20 || bytes[start] === 0x09 || bytes[start] === 0x0a || bytes[start] === 0x0d)
  ) {
    start += 1;
  }
  return bytes.subarray(start);
}

function startsWithAllowedJsonToken(firstByte, allowScalars) {
  if (firstByte === 0x7b || firstByte === 0x5b) {
    return true;
  }
  if (!allowScalars) {
    return false;
  }
  return (
    firstByte === 0x22 ||
    firstByte === 0x2d ||
    (firstByte >= 0x30 && firstByte <= 0x39) ||
    firstByte === 0x74 ||
    firstByte === 0x66 ||
    firstByte === 0x6e
  );
}

function normalizeExtendedJsonValue(value) {
  if (value === null || value === undefined || typeof value !== 'object') {
    return value;
  }
  if (isBinaryInput(value) || ArrayBuffer.isView(value)) {
    return value;
  }
  if (Array.isArray(value)) {
    return value.map(normalizeExtendedJsonValue);
  }
  const keys = Object.keys(value);
  if (keys.length === 1) {
    const key = keys[0];
    if (key === '$numberInt' && typeof value.$numberInt === 'string') {
      const parsed = Number.parseInt(value.$numberInt, 10);
      if (!Number.isInteger(parsed) || parsed < -2147483648 || parsed > 2147483647) {
        throw new Error(`Invalid Extended JSON $numberInt '${value.$numberInt}'`);
      }
      return parsed;
    }
    if (key === '$numberLong' && typeof value.$numberLong === 'string') {
      const parsed = Number(BigInt(value.$numberLong));
      if (!Number.isFinite(parsed)) {
        throw new Error(`Invalid Extended JSON $numberLong '${value.$numberLong}'`);
      }
      return parsed;
    }
    if (key === '$numberDouble' && typeof value.$numberDouble === 'string') {
      const parsed = Number(value.$numberDouble);
      if (!Number.isFinite(parsed)) {
        throw new Error(`Invalid Extended JSON $numberDouble '${value.$numberDouble}'`);
      }
      return parsed;
    }
    if (key === '$binary') {
      return value;
    }
  }
  const normalized = {};
  for (const key of keys) {
    normalized[key] = normalizeExtendedJsonValue(value[key]);
  }
  return normalized;
}

function normalizeBytesInput(input, allowScalars) {
  const bytes = toUint8Array(input);
  const bsonDecoded = tryDecodeBsonDocument(bytes);
  if (bsonDecoded.ok) {
    return bsonDecoded.value;
  }
  const trimmed = stripUtf8BomAndWhitespace(bytes);
  if (trimmed.length === 0) {
    throw new Error('Invalid BSON or JSON payload: input is empty');
  }
  if (!startsWithAllowedJsonToken(trimmed[0], allowScalars)) {
    throw new Error('Invalid BSON or JSON payload: expected a BSON document or UTF-8 JSON');
  }
  let text;
  try {
    text = utf8Decoder.decode(trimmed);
  } catch (err) {
    throw new Error(`Invalid BSON or JSON payload: invalid UTF-8: ${err.message}`);
  }
  try {
    return normalizeExtendedJsonValue(JSON.parse(text));
  } catch (err) {
    throw new Error(`Invalid BSON or JSON payload: ${err.message}`);
  }
}

function normalizePayloadInput(input) {
  return normalizeBytesInput(input, false);
}

function normalizeFilterBytesInput(input) {
  return normalizeBytesInput(input, true);
}

function parseJsonString(json, allowScalars) {
  const trimmed = stripUtf8BomAndWhitespace(Buffer.from(json, 'utf8'));
  if (trimmed.length === 0) {
    throw new Error('Invalid JSON payload: input is empty');
  }
  if (!startsWithAllowedJsonToken(trimmed[0], allowScalars)) {
    throw new Error('Invalid JSON payload: expected JSON object or array');
  }
  return normalizeExtendedJsonValue(JSON.parse(utf8Decoder.decode(trimmed)));
}

function parseOptionalFilterJson(filterJson) {
  if (filterJson === undefined || filterJson === null) {
    return undefined;
  }
  if (typeof filterJson !== 'string') {
    throw new TypeError('filterJson must be a UTF-8 JSON string');
  }
  const trimmed = stripUtf8BomAndWhitespace(Buffer.from(filterJson, 'utf8'));
  if (trimmed.length === 0) {
    return undefined;
  }
  if (trimmed[0] === 0x7b || trimmed[0] === 0x5b || trimmed[0] === 0x22) {
    return parseJsonString(filterJson, true);
  }
  return filterJson;
}

function startsWithJsonContainerString(value) {
  const trimmed = stripUtf8BomAndWhitespace(Buffer.from(value, 'utf8'));
  return trimmed.length > 0 && (trimmed[0] === 0x7b || trimmed[0] === 0x5b);
}

function containsBinaryValue(value) {
  if (value === null || value === undefined || typeof value !== 'object') {
    return false;
  }
  if (isBinaryInput(value) || ArrayBuffer.isView(value)) {
    return true;
  }
  if (Array.isArray(value)) {
    return value.some(containsBinaryValue);
  }
  return Object.values(value).some(containsBinaryValue);
}

function commandResult(result, operation) {
  if (!result || !Object.hasOwn(result, operation)) {
    throw new Error(`Expected Wardrobe command result '${operation}'`);
  }
  return result[operation];
}

function unwrapReadResult(readResult) {
  if (!readResult || typeof readResult !== 'object' || Array.isArray(readResult)) {
    return readResult;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'Records')) {
    return readResult.Records;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'Page')) {
    return readResult.Page;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'records')) {
    return readResult.records;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'page')) {
    return readResult.page;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'Record')) {
    return readResult.Record;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'record')) {
    return readResult.record;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'Pointers')) {
    return readResult.Pointers;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'pointers')) {
    return readResult.pointers;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'Exists')) {
    return readResult.Exists;
  }
  if (Object.prototype.hasOwnProperty.call(readResult, 'exists')) {
    return readResult.exists;
  }
  return readResult;
}

function normalizeFilter(filter) {
  if (filter === undefined || filter === null) return "None";
  if (isBinaryInput(filter)) {
    return normalizeFilter(normalizeFilterBytesInput(filter));
  }
  if (Array.isArray(filter)) {
    return { Many: filter.map(normalizeFilter) };
  }
  if (typeof filter === 'string') {
    if (filter === 'None') {
      return 'None';
    }
    if (startsWithJsonContainerString(filter)) {
      return normalizeFilter(normalizeFilterBytesInput(filter));
    }
    if (filter.startsWith('@')) {
      if (filter.includes(':')) {
        return { Pointer: filter };
      }
      return { Drawer: filter.slice(1) };
    }
    return { Drawer: filter };
  }
  if (typeof filter === 'object') {
    const keys = Object.keys(filter);
    if (keys.length === 0) {
      return 'None';
    }
    if (keys.length === 1) {
      const key = keys[0];
      if (key === 'Drawer' || key === 'Pointer' || key === 'Query') {
        return filter;
      }
      if (key === 'Many' && Array.isArray(filter.Many)) {
        return { Many: filter.Many.map(normalizeFilter) };
      }
    }
    if (typeof filter._id === 'string') {
      return normalizeFilter(filter._id);
    }
    if (filter.drawer) {
      return { Drawer: filter.drawer };
    }
    if (filter.pointer) {
      return { Pointer: filter.pointer };
    }
    if (filter.query) {
      return { Query: filter.query };
    }
  }
  return { Query: filter };
}

function normalizeOptions(options) {
  if (options === undefined || options === null) return {};
  if (isBinaryInput(options) || typeof options === 'string') {
    options = normalizePayloadInput(options);
  }
  return {
    multi: options.multi !== undefined ? options.multi : null,
    atomic: options.atomic !== undefined ? options.atomic : null,
    create_if_missing: options.createIfMissing !== undefined ? options.createIfMissing : null,
    return_shape: options.returnShape !== undefined ? normalizeReturnShape(options.returnShape) : null,
    hydrate: options.hydrate !== undefined ? options.hydrate : null,
    exclude_hydration: options.excludeHydration ?? options.exclude_hydration,
    projection: options.projection ?? options.select ?? options.fields,
    limit: options.limit !== undefined ? options.limit : null,
    offset: options.offset !== undefined ? options.offset : null,
    order_by: options.orderBy !== undefined ? options.orderBy : null,
    order_direction: options.orderDirection !== undefined ? normalizeOrderDirection(options.orderDirection) : null,
    cursor: options.cursor !== undefined ? options.cursor : null,
    page: options.page !== undefined ? options.page : null,
    page_size: options.pageSize !== undefined ? options.pageSize : null,
    include_diagnostics: options.includeDiagnostics !== undefined ? options.includeDiagnostics : null
  };
}

function normalizeReturnShape(returnShape) {
  const shapes = {
    default: 'Default',
    records: 'Records',
    record: 'Record',
    pointers: 'Pointers',
    exists: 'Exists',
    diagnostics: 'Diagnostics'
  };
  return shapes[returnShape.toLowerCase()] || returnShape;
}

function normalizeOrderDirection(orderDirection) {
  const directions = {
    asc: 'Ascending',
    ascending: 'Ascending',
    desc: 'Descending',
    descending: 'Descending'
  };
  return directions[orderDirection.toLowerCase()] || orderDirection;
}

module.exports = {
  DEFAULT_ACQUISITION_TIMEOUT_MS,
  DEFAULT_CONNECT_TIMEOUT_MS,
  DEFAULT_IO_TIMEOUT_MS,
  DEFAULT_MAX_CONNECTIONS,
  DEFAULT_NETWORK_PORT,
  PACKAGE_NAME,
  PACKAGE_VERSION,
  WardrobeClient,
  WardrobeTransaction,
  classifyConnectionTarget,
  normalizeFilter,
  normalizeFilterBytesInput,
  normalizePayloadInput,
  relationshipRequest
};
