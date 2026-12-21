const assert = require('node:assert/strict');
const net = require('node:net');
const { WardrobeClient } = require('./index.js');

function readFrame(socket, buffer) {
  if (buffer.length < 7) {
    return null;
  }
  const length = buffer.readUInt32BE(3);
  if (buffer.length < 7 + length) {
    return null;
  }
  return {
    command: JSON.parse(buffer.slice(7, 7 + length).toString('utf8')),
    rest: buffer.slice(7 + length)
  };
}

function writeResult(socket, result) {
  const payload = Buffer.from(JSON.stringify(result), 'utf8');
  const header = Buffer.alloc(7);
  header[0] = 0x57;
  header[1] = 0x44;
  header[2] = 0x02;
  header.writeUInt32BE(payload.length, 3);
  socket.write(Buffer.concat([header, payload]));
}

function startServer({ hold } = {}) {
  const commands = [];
  let accepts = 0;
  const server = net.createServer((socket) => {
    accepts += 1;
    let buffer = Buffer.alloc(0);
    socket.on('data', async (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);
      while (true) {
        const frame = readFrame(socket, buffer);
        if (!frame) {
          return;
        }
        buffer = frame.rest;
        commands.push(frame.command);
        if (hold) {
          await hold;
        }
        if (frame.command.count) {
          writeResult(socket, { count: 1 });
        } else {
          writeResult(socket, { upsert: { Pointers: ['@books:1'] } });
        }
      }
    });
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({
        port: server.address().port,
        commands,
        get accepts() {
          return accepts;
        },
        close: () => new Promise((done) => server.close(done))
      });
    });
  });
}

async function main() {
  const server = await startServer();
  const reader = await WardrobeClient.open(`wardrobe://127.0.0.1:${server.port}`, {
    accessMode: 'read_only'
  });
  assert.equal(reader.accessMode(), 'read_only');
  const count = await reader.execute({ count: { filter: { Drawer: 'books' }, options: {} } });
  assert.equal(count.count, 1);
  await assert.rejects(
    () => reader.upsert({ _id: '1' }, { Drawer: 'books' }),
    /ReadOnly/
  );
  assert.equal(server.commands.length, 1);
  await reader.close();

  const writer = await WardrobeClient.open(`wardrobe://127.0.0.1:${server.port}`, {
    pool: { maxConnections: 1 }
  });
  assert.equal(writer.accessMode(), 'read_write');
  await writer.upsert({ _id: '1' }, { Drawer: 'books' });
  await writer.execute({ count: { filter: { Drawer: 'books' }, options: {} } });
  assert.equal(writer.poolConfig().maxConnections, 1);
  await writer.close();
  await assert.rejects(() => writer.execute({ count: { filter: { Drawer: 'books' }, options: {} } }));
  await server.close();

  let release;
  const hold = new Promise((resolve) => {
    release = resolve;
  });
  const limited = await startServer({ hold });
  const client = await WardrobeClient.open(`wardrobe://127.0.0.1:${limited.port}`, {
    pool: { maxConnections: 1, acquisitionTimeoutMs: 80 }
  });
  const first = client.execute({ count: { filter: { Drawer: 'books' }, options: {} } });
  await new Promise((resolve) => setTimeout(resolve, 20));
  // A single JS client serializes commands, so pool saturation is covered by Rust tests.
  release();
  await first;
  assert.equal(limited.accepts, 1);
  await client.close();
  await limited.close();

  await assert.rejects(() =>
    WardrobeClient.open('wardrobe://127.0.0.1:1', {
      profile: '/tmp/missing-wardrobe-profile.toml'
    })
  );
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
