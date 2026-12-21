# @wardrobe/client

MIT-licensed JavaScript and TypeScript client for Wardrobe local storage and remote TCP or Unix socket connections. Current version: `0.26.1211`; Node.js 24 or newer is required.

```js
const { WardrobeClient, relationshipRequest } = require('@wardrobe/client');

const client = await WardrobeClient.openWithProfile(
  'wardrobe://127.0.0.1:24842',
  './profiles/nispuk-api/profile.toml'
);
await client.alter(relationshipRequest(
  'publishing-house/public/character',
  'item_map',
  'publishing-house/public/item'
));
await client.upsert({
  _id: 'hero',
  attributes: { strength: 18, proficiencies: ['athletics'] }
}, 'publishing-house/public/character');
const wardrobes = await client.status('Wardrobes');
const bays = await client.status({ Bays: { wardrobe_name: 'publishing-house' } });
const drawers = await client.status({
  Drawers: { wardrobe_name: 'publishing-house', bay_name: 'public' }
});
const records = await client.read(['book', { page_count: 420 }]);
console.log({ databases, schemas, drawers, records });
await client.close();
```

Use `WardrobeClient.openWithProfile` for managed or external mutual-TLS TCP connections. The profile supplies `server_name`, `ca_cert`, `client_cert`, and `client_key`; relative certificate paths resolve from the profile directory. Use `WardrobeClient.open` only for Unix sockets or explicitly unsecured loopback TCP.

Wardrobe, bay, and drawer status requests return arrays directly.

A drawer can also live directly in a wardrobe without a bay. Pass `bay_name: null` in structured requests, for example `{ Drawer: { wardrobe_name: 'publishing-house', bay_name: null, drawer_name: 'book' } }`, and address it as `publishing-house//book` (empty bay component). `{ Drawers: { wardrobe_name: 'publishing-house', bay_name: null } }` lists those drawers.

Install `@wardrobe/embedded` alongside this package for local access. Server-only applications can install this package on its own.

```js
async function inventory(target, options) {
  const client = await WardrobeClient.open(target, options);
  try {
    const [databases, storage] = await Promise.all([
      client.status('Wardrobes'),
      client.status('Storage')
    ]);
    console.log({ databases, storage });
  } finally {
    await client.close();
  }
}

await inventory('./wardrobe');
await inventory('file://./wardrobe', { accessMode: 'read_only' });
await inventory('wardrobe://127.0.0.1:24842', { profile: './profiles/admin/profile.toml' });
```

`open` and command failures reject their promises. Handle errors with `try/catch` or a rejection handler. A client runs commands in submission order. Close releases the connection or engine after queued commands finish and rejects subsequent commands.

The default access mode is `read_write`. Remote `read_only` opens succeed and reject writes before they are sent. `compact(request)` uses the canonical operation name. The existing `clean(request)` method remains available for callers that already use it. A client runs commands in submission order. `close()` waits for queued commands, then releases idle connections and wakes pool waiters.

Remote opens accept `pool: { maxConnections, acquisitionTimeoutMs, connectTimeoutMs, ioTimeoutMs }`. The default pool keeps one reusable connection. A client still runs commands in submission order.

## Native Binary Values and BSON

Local clients (`@wardrobe/embedded`) accept native `Uint8Array`, Node.js `Buffer`, and `ArrayBuffer` values directly inside document fields (including nested objects and arrays) and return `Uint8Array` when reading binary fields, without JSON byte-array or Base64 conversion. Ordinary number arrays remain JavaScript arrays.

Call `await client.executeBson(commandBson)` with a `Uint8Array`, `Buffer`, or `ArrayBuffer` to execute a raw BSON command and receive a `Uint8Array` BSON result (preserving all BSON binary subtypes). Remote TCP and Unix-socket transport currently supports JSON frames only and rejects native binary payloads or `executeBson` explicitly.

```ts
import { WardrobeClient, type WardrobeDocument } from '@wardrobe/client';

const client = await WardrobeClient.open('./wardrobe');
const doc: WardrobeDocument = {
  _id: '@resource:shader_01',
  name: 'water.spv',
  contents: new Uint8Array([0x00, 0xff, 0x80, 0x01])
};
await client.upsert(doc, 'resource');
const record = await client.read('@resource:shader_01');
// record.contents is a Uint8Array with the exact stored bytes.
await client.close();
```
