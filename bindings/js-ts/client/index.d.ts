export type WardrobeConnectionTarget =
  | {
      readonly kind: 'embedded';
      readonly path: string;
      readonly requiresEmbeddedEngine: true;
      readonly usesSocketTransport: false;
    }
  | {
      readonly kind: 'network';
      readonly host: string;
      readonly port: number;
      readonly requiresEmbeddedEngine: false;
      readonly usesSocketTransport: true;
    }
  | {
      readonly kind: 'unix-socket';
      readonly path: string;
      readonly requiresEmbeddedEngine: false;
      readonly usesSocketTransport: true;
    };

export interface OperationOptions {
  multi?: boolean;
  atomic?: boolean;
  createIfMissing?: boolean;
  returnShape?: string;
  hydrate?: boolean;
  exclude_hydration?: string[];
  excludeHydration?: string[];
  projection?: string[];
  select?: string[];
  fields?: string[];
  limit?: number;
  offset?: number;
  orderBy?: string;
  orderDirection?: string;
  cursor?: string;
  page?: number;
  pageSize?: number;
  includeDiagnostics?: boolean;
}

export interface PaginationMetadata {
  next_cursor: string | null;
  has_more: boolean;
  page: number | null;
  page_size: number;
}

export interface PaginatedReadResult {
  records: any[];
  pagination: PaginationMetadata;
}

export type AccessMode = 'read_only' | 'read_write';

export interface ClientPoolConfig {
  maxConnections?: number;
  acquisitionTimeoutMs?: number;
  connectTimeoutMs?: number;
  ioTimeoutMs?: number;
}

export type ClientOptions = { accessMode?: AccessMode; pool?: ClientPoolConfig } & (
  | { tls?: ClientTlsConfig; profile?: never }
  | { profile?: string; tls?: never }
);

export declare const DEFAULT_MAX_CONNECTIONS: 1;
export declare const DEFAULT_ACQUISITION_TIMEOUT_MS: 30000;
export declare const DEFAULT_CONNECT_TIMEOUT_MS: 10000;
export declare const DEFAULT_IO_TIMEOUT_MS: 30000;

export interface ClientTlsConfig {
  caCert: string;
  clientCert: string;
  clientKey: string;
  serverName: string;
}

export interface CompactRequest {
  Drawer: { drawer_name: string; mode: 'Vacuum' | 'Migrate' };
}

export type OperationFilter =
  | string
  | WardrobeBinaryInput
  | { drawer: string }
  | { pointer: string }
  | { query: any }
  | readonly OperationFilter[]
  | any;

export interface StorageInventory {
  name: string;
  record_count: number;
  disk_size_bytes: number;
  register_file_count: number;
}

export type StatusRequest =
  | 'Tenants'
  | 'Wardrobes'
  | 'Storage'
  | 'DrawerNames'
  | 'CachedDrawerCount'
  | { Revisions: { path?: string | null } }
  | { Cache: { path?: string | null } }
  | { Bays: { wardrobe_name: string } }
  | { Drawers: { wardrobe_name: string; bay_name: string | null } }
  | { Wal: { wardrobe_name?: string | null } }
  | { Path: { path: string } };

export interface RelationshipRequest {
  SchemaRule: {
    drawer_name: string;
    action: 'add';
    kind: 'relationship';
    field_name: string;
    payload: {
      type: 'M:1';
      target_drawer: string;
    };
  };
}

export declare const DEFAULT_NETWORK_PORT: 24842;
export declare function classifyConnectionTarget(connectionString: string): WardrobeConnectionTarget;
export declare const PACKAGE_NAME: '@wardrobe/client';
export declare const PACKAGE_VERSION: '0.26.1211';
export declare function relationshipRequest(
  drawerName: string,
  fieldName: string,
  targetDrawer: string
): RelationshipRequest;

export type WardrobeBinaryInput = Uint8Array | ArrayBuffer;

export type WardrobeDocumentValue =
  | null
  | boolean
  | number
  | string
  | WardrobeBinaryInput
  | WardrobeDocumentValue[]
  | { [key: string]: WardrobeDocumentValue };

export interface WardrobeDocument {
  [key: string]: WardrobeDocumentValue;
}

export class WardrobeClient {
  static open(connectionString: string, options?: ClientOptions): Promise<WardrobeClient>;
  static openWithProfile(
    connectionString: string,
    profilePath: string
  ): Promise<WardrobeClient>;
  static openWithTls(
    connectionString: string,
    tls: ClientTlsConfig
  ): Promise<WardrobeClient>;
  close(): Promise<void>;
  accessMode(): AccessMode;
  poolConfig(): ClientPoolConfig | null;
  execute(command: object | WardrobeBinaryInput | string): Promise<unknown>;
  executeJSON(commandJson: string): Promise<unknown>;
  executeBson(commandBson: WardrobeBinaryInput | string): Promise<Uint8Array>;
  upsert(
    payload: any,
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  upsertJSON(
    payloadJson: string,
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  read(
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  readJSON(
    filterJson?: string,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  delete(
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  deleteJSON(
    filterJson?: string,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  inspect(
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  inspectJSON(
    filterJson?: string,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  count(
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<number>;
  countJSON(
    filterJson?: string,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<number>;
  compact(request: CompactRequest): Promise<unknown>;
  clean(request?: any): Promise<any>;
  create(request: any): Promise<any>;
  alter(request: any): Promise<any>;
  drop(request: any): Promise<any>;
  backup(sourcePath: string): Promise<any>;
  restore(destinationPath: string, archive: any): Promise<any>;
  grant(request: any): Promise<any>;
  revoke(request: any): Promise<any>;
  status(request: 'Tenants' | 'DrawerNames'): Promise<string[]>;
  status(request: 'Wardrobes'): Promise<StorageInventory[]>;
  status(request: { Bays: { wardrobe_name: string } }): Promise<string[]>;
  status(request: {
    Drawers: { wardrobe_name: string; bay_name: string | null };
  }): Promise<StorageInventory[]>;
  status(request: 'CachedDrawerCount'): Promise<number>;
  status(request?: StatusRequest): Promise<unknown>;
  batch(commands: object[]): Promise<{ results: unknown[] }>;
  beginTransaction(scope?: unknown): Promise<WardrobeTransaction>;
  transaction<T>(fn: (tx: WardrobeTransaction) => Promise<T>, scope?: unknown): Promise<T>;
}

export interface TransactionResult {
  transaction_id: string;
  status: 'active' | 'committed' | 'rolled_back';
}

export class WardrobeTransaction {
  readonly id: string;
  readonly finished: boolean;
  execute(command: object | WardrobeBinaryInput | string): Promise<unknown>;
  upsert(
    payload: any,
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  upsertJSON(
    payloadJson: string,
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  read(
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  readJSON(
    filterJson?: string,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  delete(
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  deleteJSON(
    filterJson?: string,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  inspect(
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  inspectJSON(
    filterJson?: string,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<any>;
  count(
    filter?: OperationFilter,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<number>;
  countJSON(
    filterJson?: string,
    options?: OperationOptions | WardrobeBinaryInput | string
  ): Promise<number>;
  commit(): Promise<TransactionResult>;
  rollback(): Promise<TransactionResult>;
}
