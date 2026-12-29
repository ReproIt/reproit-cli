import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { after, before, test } from 'node:test';
import { useFake } from './fake.ts';

// A real generated client with a driver adapter that keeps each statement and the operation that
// sent it. Prisma needs no database for this.
const fake = await useFake({ mode: 'record' });
const shim = await import('../src/index.ts');
const { als, newCtx } = await import('../src/context.ts');
const root = path.resolve(import.meta.dirname, '..');
const dir = fs.mkdtempSync(path.join(root, '.prisma-test-'));

const SCHEMA = `generator client {
  provider = "prisma-client"
  output   = "./client"
}
datasource db {
  provider = "postgresql"
}
model Item {
  id   Int    @id
  name String
}
`;
interface Item { id: number; name: string }
interface Client {
  item: { findUnique(args: { where: { id: number } }): Promise<Item | null> };
  $extends(extension: object): Client;
}
interface Query { sql: string; args: unknown[] }
let seen: { op: string | undefined; ids: unknown[] }[] = [];
let Prisma: new (options: object) => Client;

const adapter = {
  provider: 'postgres',
  adapterName: 'fake',
  connect: () => Promise.resolve({
    provider: 'postgres',
    adapterName: 'fake',
    queryRaw: ({ args }: Query) => {
      const ids = args.slice(0, -1).filter((v) => Number(v) >= 100);
      seen.push({ op: als.getStore()?.op, ids });
      return Promise.resolve({
        columnNames: ['id', 'name'],
        columnTypes: [0, 7],
        rows: ids.map((id) => [id, `item ${String(id)}`]),
      });
    },
    dispose: () => Promise.resolve(),
  }),
};

before(async () => {
  fs.writeFileSync(path.join(dir, 'schema.prisma'), SCHEMA);
  const cli = path.join(root, 'node_modules/prisma/build/index.js');
  execFileSync(process.execPath, [cli, 'generate', '--schema', path.join(dir, 'schema.prisma')],
    { cwd: dir, stdio: 'pipe', env: { ...process.env, CHECKPOINT_DISABLE: '1' } });
  ({ PrismaClient: Prisma } = await import(path.join(dir, 'client/client.ts')) as
    { PrismaClient: typeof Prisma });
});
after(() => {
  fake.close();
  fs.rmSync(dir, { recursive: true, force: true });
});

/** Two operations that each read two items in the same tick. */
async function overlap(client: Client): Promise<(Item | null)[][]> {
  seen = [];
  const read = (op: string, ids: number[]) => als.run(newCtx(op, 't'), () =>
    Promise.all(ids.map((id) => client.item.findUnique({ where: { id } }))));
  return Promise.all([read('a', [100, 101]), read('b', [200, 201])]);
}
const names = (rows: (Item | null)[][]) => rows.map((r) => r.map((item) => item?.name));
const NAMES = [['item 100', 'item 101'], ['item 200', 'item 201']];

test('without the tagger, Prisma merges the reads of two operations into one query', async () => {
  assert.deepEqual(names(await overlap(new Prisma({ adapter }))), NAMES);
  assert.deepEqual(seen, [{ op: 'a', ids: [100, 101, 200, 201] }]);
});

test('each operation sends its own reads, still as one query', async () => {
  const client = shim.instrumentPrisma(shim.instrumentPrisma(new Prisma({ adapter })));
  const own = [{ op: 'a', ids: [100, 101] }, { op: 'b', ids: [200, 201] }];
  for (const each of [client, client.$extends({})]) {
    assert.deepEqual(names(await overlap(each)), NAMES);
    assert.deepEqual(seen, own);
  }
});

test('a call outside an operation works', async () => {
  seen = [];
  const client = shim.instrumentPrisma(new Prisma({ adapter }));
  assert.equal((await client.item.findUnique({ where: { id: 300 } }))?.name, 'item 300');
  assert.deepEqual(seen, [{ op: undefined, ids: [300] }]);
});

test('an unknown client is returned unchanged, with a warning', (t) => {
  const write = t.mock.method(process.stderr, 'write', () => true);
  const other = { item: {} };
  assert.equal(shim.instrumentPrisma(other), other);
  assert.match(String(write.mock.calls[0]?.arguments[0]), /does not know this Prisma client/);
});
