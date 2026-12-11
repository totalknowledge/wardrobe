# @wardrobe/embedded

MIT-licensed native JavaScript and TypeScript binding for local Wardrobe storage. Current version: `0.26.1211`; Node.js 24 or newer is required.

```js
const { WardrobeClient, relationshipRequest } = require('@wardrobe/embedded');

const root = await WardrobeClient.open('./wardrobe');
await root.create({ Wardrobe: { wardrobe_name: 'publishing-house' } });
await root.create({
  Bay: { wardrobe_name: 'publishing-house', bay_name: 'public' }
});
await root.create({
  Drawer: {
    wardrobe_name: 'publishing-house',
    bay_name: 'public',
    drawer_name: 'book'
  }
});

const wardrobe = await WardrobeClient.open('./wardrobe/publishing-house/public');
await wardrobe.alter(relationshipRequest('character', 'item_map', 'item'));
await wardrobe.upsert({
  _id: 'hero',
  attributes: { strength: 18, proficiencies: ['athletics'] }
}, 'character');
await wardrobe.upsert({ _id: 'book-01', title: 'The Lantern Index' }, 'book');
const records = await wardrobe.read('book');
const wardrobes = await root.status('Wardrobes');
console.log({ databases, records });
await client.close();
```

Wardrobe, bay, and drawer status requests return arrays directly.

A local client opens the storage files in the caller's process through the Node-API library.

The package installs `@wardrobe/client` and retains the `WardrobeClient` export used by existing local applications. The [client lifecycle examples](../client/README.md) cover local access modes, close, and remote connections.
