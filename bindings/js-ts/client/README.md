# @wardrobe/client

MIT-licensed JavaScript and TypeScript client for Wardrobe servers over TCP or Unix sockets. Current version: `0.26.725`; Node.js 24 or newer is required.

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
const databases = await client.status('Databases');
const schemas = await client.status({ Schemas: { database_name: 'publishing-house' } });
const drawers = await client.status({
  Drawers: { database_name: 'publishing-house', schema_name: 'public' }
});
const records = await client.read(['book', { page_count: 420 }]);
console.log({ databases, schemas, drawers, records });
await client.close();
```

Use `WardrobeClient.openWithProfile` for managed or external mutual-TLS TCP connections. The profile supplies `server_name`, `ca_cert`, `client_cert`, and `client_key`; relative certificate paths resolve from the profile directory. Use `WardrobeClient.open` only for Unix sockets or explicitly unsecured loopback TCP.

Database, schema, and drawer status requests return arrays directly.

This package contains no embedded storage engine. Use `@wardrobe/embedded` when the process should own local Wardrobe files directly.
