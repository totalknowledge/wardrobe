const net = require('net');
const fs = require('node:fs');
const path = require('node:path');
const tls = require('node:tls');

const PACKAGE_NAME = '@wardrobe/client';
const PACKAGE_VERSION = '0.26.725';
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
            reject(new Error(responseStr));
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

class WardrobeClient {
  constructor(backend, local = false) {
    this.backend = backend;
    this.local = local;
    this.commandQueue = Promise.resolve();
    this.closePromise = undefined;
    if (!local) {
      backend.on('error', () => {});
    }
  }

  static async open(connectionString, { accessMode = 'read_write', tls: config, profile } = {}) {
    if (accessMode !== 'read_write' && accessMode !== 'read_only') {
      throw new TypeError('Invalid Wardrobe access mode. Expected read_only or read_write');
    }
    const target = classifyConnectionTarget(connectionString);
    if (!target.requiresEmbeddedEngine && accessMode === 'read_only') {
      throw new Error('Remote ReadOnly access is not supported');
    }
    if (config !== undefined && profile !== undefined) {
      throw new TypeError('Specify one Wardrobe TLS configuration or certificate profile');
    }
    if ((config !== undefined || profile !== undefined) && target.kind !== 'network') {
      throw new TypeError('Certificate profiles apply only to TCP Wardrobe connections');
    }
    if (target.requiresEmbeddedEngine) {
      const native = this.openLocal(connectionString.trim(), accessMode);
      return new this(native, true);
    }
    if (profile !== undefined) {
      config = readClientProfile(profile);
    }
    const address = target.kind === 'network'
      ? { host: target.host.replace(/^\[|\]$/g, ''), port: target.port }
      : { path: target.path };
    if (config === undefined) {
      const socket = net.createConnection(address);
      const client = new this(socket);
      await waitForConnection(socket, 'connect');
      return client;
    }
    const socket = tls.connect({
      ...address,
      servername: config.serverName,
      ca: fs.readFileSync(config.caCert),
      cert: fs.readFileSync(config.clientCert),
      key: fs.readFileSync(config.clientKey),
      rejectUnauthorized: true
    });
    const client = new this(socket);
    await waitForConnection(socket, 'secureConnect');
    return client;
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
      } else if (!backend.closed) {
        return new Promise((resolve) => {
          backend.once('close', resolve);
          backend.destroy();
        });
      }
    });
    return this.closePromise;
  }

  async execute(command) {
    const backend = this.backend;
    if (!backend) {
      throw new Error('Wardrobe client is closed');
    }
    const execution = this.commandQueue.then(() => {
      if (this.local) {
        if (typeof backend.executeValue === 'function') {
          return backend.executeValue(command);
        }
        if (containsBinaryValue(command)) {
          throw new Error('Loaded @wardrobe/embedded native addon does not support native binary payloads');
        }
        return JSON.parse(backend.execute(JSON.stringify(command)));
      }
      if (containsBinaryValue(command)) {
        throw new Error('Remote Wardrobe transport does not support native binary payloads');
      }
      if (backend.destroyed) {
        throw backend.errored || new Error('Wardrobe connection is closed');
      }
      return sendCommand(backend, command);
    });
    this.commandQueue = execution.then(
      () => undefined,
      () => undefined
    );
    return execution;
  }

  async executeBson(commandBson) {
    const backend = this.backend;
    if (!backend) {
      throw new Error('Wardrobe client is closed');
    }
    if (!isBinaryInput(commandBson)) {
      throw new TypeError('commandBson must be a Uint8Array, Buffer, or ArrayBuffer');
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
    const res = await this.execute({
      upsert: {
        payload,
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'upsert');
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

  async delete(filter, options) {
    const res = await this.execute({
      delete: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'delete');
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

  async count(filter, options) {
    const res = await this.execute({
      count: {
        filter: normalizeFilter(filter),
        options: normalizeOptions(options)
      }
    });
    return commandResult(res, 'count');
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
}

function isBinaryInput(value) {
  return value instanceof Uint8Array || value instanceof ArrayBuffer;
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
  if (!filter) return "None";
  if (Array.isArray(filter)) {
    return { Many: filter.map(normalizeFilter) };
  }
  if (typeof filter === 'string') {
    if (filter.startsWith('@')) {
      if (filter.includes(':')) {
        return { Pointer: filter };
      }
      return { Drawer: filter.slice(1) };
    }
    return { Drawer: filter };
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
  return { Query: filter };
}

function normalizeOptions(options) {
  if (!options) return {};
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

module.exports = { DEFAULT_NETWORK_PORT, PACKAGE_NAME, PACKAGE_VERSION, WardrobeClient, classifyConnectionTarget, relationshipRequest };
