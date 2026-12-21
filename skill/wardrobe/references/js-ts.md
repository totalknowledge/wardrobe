# Wardrobe JavaScript & TypeScript Reference

Node.js 24+ bindings (`0.26.1221`, MIT): `@wardrobe/client` and `@wardrobe/embedded`.

## Packages & Imports

| Package | Role |
| --- | --- |
| `@wardrobe/client` | Server TCP/mTLS/Unix client + unified `WardrobeClient`, `WardrobeTransaction`, `relationshipRequest`, `classifyConnectionTarget`, `DEFAULT_NETWORK_PORT` |
| `@wardrobe/embedded` | Native Node-API addon for local storage. Re-exports `WardrobeClient`, `WardrobeTransaction`, `relationshipRequest`, and the document, filter, options, status, and transaction types. `classifyConnectionTarget`, `DEFAULT_NETWORK_PORT`, and `WardrobeConnectionTarget` stay on `@wardrobe/client`. |

Install `@wardrobe/client` alone for server-only apps; install `@wardrobe/embedded` (which pulls `@wardrobe/client`) for local storage.

```ts
// TypeScript (embedded or unified)
import {
  PACKAGE_VERSION,
  WardrobeClient,
  relationshipRequest,
  type OperationOptions,
  type StorageInventory,
  type WardrobeDocument,
} from '@wardrobe/embedded';

// CommonJS (server or local)
const { WardrobeClient, relationshipRequest } = require('@wardrobe/client');
```

## Async Lifecycle & Connection Opening

All operations are asynchronous (`Promise`-based) and execute in submission order through an internal per-client command queue:

```ts
// Local embedded (ReadWrite default)
const local = await WardrobeClient.open('./wardrobe');

// Local ReadOnly shared reader
const reader = await WardrobeClient.open('file://./wardrobe', { accessMode: 'read_only' });

// Remote mTLS TCP via profile.toml
const remote = await WardrobeClient.openWithProfile(
  'wardrobe://127.0.0.1:24842',
  './profiles/adminuser/profile.toml'
);
// Or: await WardrobeClient.open('wardrobe://127.0.0.1:24842', { profile: './profile.toml' })

// Explicit TLS paths
const tlsClient = await WardrobeClient.openWithTls('wardrobe://127.0.0.1:24842', {
  caCert: './ca.crt',
  clientCert: './client.crt',
  clientKey: './client.key',
  serverName: 'localhost',
});

// Unix socket
const unixClient = await WardrobeClient.open('wardrobe+unix:///tmp/wardrobe.sock');

// Always close in finally (drains queued commands, rejects any subsequent commands)
await local.close();
```

- Opening a remote target with `{ accessMode: 'read_only' }` succeeds. Writes then reject before the command is sent. Commands on one client run in submission order. `await client.close()` drains that queue, then releases the pool.
- Passing `profile` or `tls` on a local or Unix target throws `TypeError`.

## Return Shapes, Status Arrays & `OperationOptions`

### Direct Status Arrays (Typed Overloads)

```ts
const wardrobes: StorageInventory[] = await client.status('Wardrobes');
const bays: string[] = await client.status({ Bays: { wardrobe_name: 'publishing-house' } });
const drawers: StorageInventory[] = await client.status({
  Drawers: { wardrobe_name: 'publishing-house', bay_name: 'public_ts' },
});
const names: string[] = await client.status('DrawerNames');
const cached: number = await client.status('CachedDrawerCount');
```

No `Wardrobes`/`Bays`/`Drawers` result wrapper keys exist on responses.

### Natural Unwrapped `read()` Results

`@wardrobe/client` automatically **unwraps** `read()` results into natural JS values — do **not** read `.Record` or `.Records` off `client.read(...)`:

```ts
// Single pointer -> object | null
const book = await client.read('@book:book_001');

// Drawer or query -> object[]
const authors = await client.read(['person', { role: 'author' }], {
  orderBy: 'name',
  orderDirection: 'asc',
  offset: 0,
  limit: 10,
});

// Paginated read -> PaginatedReadResult ({ records, pagination })
const page = await client.read(['book', { active: true }], {
  orderBy: 'title',
  page: 1,
  pageSize: 25,
});

// Upsert returns { Pointers: string[] }
const upsertRes = await client.upsert({ _id: 'book_001', title: 'The Quantum Horizon' }, 'book');
const pointer = (upsertRes.Pointers ?? upsertRes.pointers)[0];

// Count returns number directly
const total: number = await client.count('book');
```

- `OperationOptions` uses **camelCase** (`multi`, `atomic`, `createIfMissing`, `returnShape`, `hydrate`, `excludeHydration`, `projection`, `limit`, `offset`, `orderBy`, `orderDirection`, `cursor`, `page`, `pageSize`, `includeDiagnostics`).
- `client.execute(command)` returns the raw canonical `CommandResult` envelope without unwrapping.

## BSON/JSON Intake & Native Binary Payloads

- `upsert`, `read`, `delete`, `inspect`, `count`, and `execute` accept plain JS objects, UTF-8 JSON strings, or `Uint8Array` / `Buffer` / `ArrayBuffer` payloads (auto-detected).
- Explicit string helpers: `upsertJSON`, `readJSON`, `deleteJSON`, `inspectJSON`, `countJSON`, `executeJSON`.
- **Native binary fields (local `@wardrobe/embedded` only)**: Store `Uint8Array`, `Buffer`, or `ArrayBuffer` directly inside document fields (including nested objects/arrays); reads return `Uint8Array`. Ordinary number arrays stay JS arrays.
- **Raw BSON execution (local only)**: `const bsonResult: Uint8Array = await client.executeBson(commandBson)`.
- Remote TCP/Unix clients reject binary payloads and `executeBson` explicitly.

```ts
const doc: WardrobeDocument = {
  _id: '@resource:shader_01',
  contents: new Uint8Array([0x00, 0xff, 0x80, 0x01]),
};
await client.upsert(doc, 'resource');
const loaded = await client.read('@resource:shader_01'); // loaded.contents is Uint8Array
```

## Relationships, Maintenance, Batches & Transactions

```ts
// Relationship rule
await client.alter(relationshipRequest('book', 'author_id', 'person'));

// Compaction (prefer canonical compact(); clean() remains as legacy helper)
await client.compact({ Drawer: { drawer_name: 'book', mode: 'Vacuum' } });

// Atomic batch
const { results } = await client.batch([
  { upsert: { payload: { _id: 'a1', v: 1 }, filter: { Drawer: 'item' }, options: {} } },
  { count: { filter: { Drawer: 'item' }, options: {} } },
]);

// Callback transaction helper (auto-commits on return, auto-rolls back on throw)
const saved = await client.transaction(async (tx) => {
  const res = await tx.upsert({ _id: 'order-1', status: 'pending' }, 'order');
  return res;
});

// Manual transaction control
const tx = await client.beginTransaction();
try {
  await tx.upsert({ _id: 'order-2', status: 'pending' }, 'order');
  await tx.commit();
} catch (err) {
  if (!tx.finished) await tx.rollback();
  throw err;
}
```

## `samples/` Conventions & Gotchas

- `samples/javascript/index.js` and `samples/typescript/index.ts` use repository-root `./wardrobe` with `publishing-house` / `public_js` and `public_ts` bays, opening a root client for structural `create`/`status` and a bay client for drawer operations, closing both in `finally`.
- **JavaScript `Map` gotcha**: `JSON.stringify(new Map(...))` produces `{}`. Convert known `Map` fields explicitly at the entity boundary (`Object.fromEntries(map)`) or model them as plain `Record<string, ...>`. Never stringify ordinary arrays or objects into `*Json` fields.
- **No `Record`/`Records` wrappers in services**: Because `client.read()` already returns `object | null` or `object[]`, do not build defensive `normalizeSingleRead`/`normalizeDrawerRead` wrappers around it.
- **Publish guard**: Validate packaging with `npm publish --dry-run` from `bindings/js-ts/client` or `bindings/js-ts/embedded`; never run `npm publish` without explicit release approval.
