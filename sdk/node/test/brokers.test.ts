// Live broker golden tests: NATS (JetStream), RabbitMQ, and Redpanda (Kafka) in Docker. For each
// broker: record a failing and a sampled passing publish, stop the broker, replay offline, fix,
// keep both checks, check, then drop the publish, which the success check reports as a
// regression.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import { test } from 'node:test';
import { jetstreamManager } from '@nats-io/jetstream';
import { connect } from '@nats-io/transport-node';
import { bin, buildPackage, freePort, newProject, root, runProxy, type Run } from './project.ts';

const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));
const docker = (args: string[]) => spawnSync('docker', args, { encoding: 'utf8' });

type Broker = {
  name: 'nats' | 'amqp' | 'kafka';
  env: string;
  url: (port: number) => string;
  // `docker run` arguments after the port mapping, for a broker on host port `port`.
  image: (port: number) => string[];
  // The port inside the container, or 0 for the same port as on the host.
  containerPort: number;
  // Waits until the broker serves clients and creates what the app expects.
  ready: (id: string, port: number) => Promise<void>;
};

async function until(what: string, check: () => Promise<boolean> | boolean): Promise<void> {
  for (let i = 0; i < 240; i++) {
    if (await check()) return;
    await sleep(500);
  }
  throw new Error(`${what} never became ready`);
}

const brokers: Broker[] = [
  {
    name: 'nats', env: 'NATS_URL', containerPort: 4222,
    url: (port) => `nats://127.0.0.1:${port}`,
    image: () => ['nats:2', '-js'],
    ready: async (_id, port) => {
      await until('nats', async () => {
        try {
          const nc = await connect({ servers: `127.0.0.1:${port}` });
          const manager = await jetstreamManager(nc);
          await manager.streams.add({ name: 'ORDERS', subjects: ['orders.>'] });
          await nc.close();
          return true;
        } catch {
          return false;
        }
      });
    },
  },
  {
    name: 'amqp', env: 'AMQP_URL', containerPort: 5672,
    url: (port) => `amqp://guest:guest@127.0.0.1:${port}`,
    image: () => ['rabbitmq:4'],
    ready: (id) => until('rabbitmq', () => docker(['logs', id]).stdout.includes('Server startup complete')),
  },
  {
    // Redpanda listens on the host port inside the container too, so the advertised address
    // works for rpk inside and for clients outside.
    name: 'kafka', env: 'KAFKA_BROKERS', containerPort: 0,
    url: (port) => `127.0.0.1:${port}`,
    image: (port) => ['redpandadata/redpanda:latest', 'redpanda', 'start', '--mode', 'dev-container',
      '--smp', '1', '--kafka-addr', `0.0.0.0:${port}`, '--advertise-kafka-addr', `127.0.0.1:${port}`],
    ready: (id, port) => until('redpanda', () =>
      docker(['exec', id, 'rpk', 'topic', 'create', 'orders', '-X', `brokers=127.0.0.1:${port}`])
        .status === 0),
  },
];

const portOpen = (port: number): Promise<boolean> => new Promise((r) => {
  const s = net.connect(port, '127.0.0.1', () => (s.destroy(), r(true)));
  s.on('error', () => r(false));
});

function dockerAvailable(t: { skip: (why: string) => void }): boolean {
  if (docker(['info', '--format', '{{.ServerVersion}}']).status === 0) return true;
  assert.equal(process.env['CI'], undefined, 'Docker is required in CI');
  t.skip('Docker is not available');
  return false;
}

// Every proxy on a free port, and one sampled success per route.
function initBrokerProject(run: Run, project: string): void {
  assert.equal(run(['init', '--', 'node', 'app.mjs']).status, 0);
  const cfg = path.join(project, '.reproit/config.toml');
  const toml = fs.readFileSync(cfg, 'utf8').replace(/"127\.0\.0\.1:\d+"/g, '"127.0.0.1:0"');
  fs.writeFileSync(cfg, `${toml}\n[record]\nsample_success_cooldown_secs = 3600\n`);
}

type Row = { id: string; kind: string; target: string };

for (const broker of brokers) {
  test(`${broker.name} golden flow: record, replay offline, fix, keep, check, regression`,
    { timeout: 300_000 }, async (t) => {
      if (!dockerAvailable(t)) return;
      assert.ok(fs.existsSync(bin), `reproit binary missing at ${bin}: cargo build -p reproit-cli`);
      buildPackage();
      const buggy = fs.readFileSync(path.join(root, 'test/fixtures/brokers.mjs'), 'utf8');
      const fixed = buggy.replace('order.price_cents.toFixed(0)', '(order.price_cents ?? 0).toFixed(0)');
      const silent = fixed.replace(/\n {2}await publish\(.*\n/, '\n');
      assert.ok(buggy !== fixed && fixed !== silent);
      const { tmp, project, run } = newProject(`reproit-${broker.name}-`, 'app.mjs', buggy);
      const appFile = path.join(project, 'app.mjs');
      const port = await freePort();
      const inside = broker.containerPort || port;
      const started = docker(['run', '-d', '--rm', '-p', `127.0.0.1:${port}:${inside}`,
        ...broker.image(port)]);
      assert.equal(started.status, 0, started.stderr);
      const id = started.stdout.trim();
      try {
        await broker.ready(id, port);
        initBrokerProject(run, project);
        const env = { ...process.env, BROKER: broker.name, [broker.env]: broker.url(port) };
        await runProxy(project, env, async (appPort) => {
          const post = async (n: number) =>
            (await fetch(`http://127.0.0.1:${appPort}/orders/${n}`, { method: 'POST' })).status;
          assert.equal(await post(7), 500);
          assert.equal(await post(8), 200);
        });
        docker(['stop', '-t', '1', id]);
        await until('the stopped broker port', async () => !(await portOpen(port)));

        const rows: Row[] = JSON.parse(run(['list', '--json']).stdout).bugs;
        const bug = rows.find((r) => r.kind === 'failure');
        const success = rows.find((r) => r.kind === 'success');
        assert.ok(bug && success, JSON.stringify(rows));
        const offline = { ...process.env, BROKER: broker.name };
        const replay = () => JSON.parse(run([bug.id, '--json'], offline).stdout);
        const failing = replay();
        assert.deepEqual([failing.result, failing.upstream_sockets, failing.error?.kind],
          ['still_fails', 0, 'TypeError'], JSON.stringify(failing));
        fs.writeFileSync(appFile, fixed);
        const after = replay();
        assert.deepEqual([after.result, after.upstream_sockets], ['fixed', 0], JSON.stringify(after));
        assert.equal(run(['keep', bug.id], offline).status, 0);
        assert.equal(run(['keep', success.id], offline).status, 0);
        const pass = run(['check'], offline);
        assert.equal(pass.status, 0, pass.stdout + pass.stderr);
        assert.match(pass.stdout, /PASS \(2 checks\)/);

        fs.writeFileSync(appFile, silent);
        const regress = run(['check'], offline);
        assert.equal(regress.status, 1, regress.stdout + regress.stderr);
        assert.match(regress.stdout, /REGRESSION/);
        assert.match(regress.stdout, new RegExp(`missing write: (publish|produce|request) `));
      } finally {
        docker(['stop', '-t', '1', id]);
        fs.rmSync(tmp, { recursive: true, force: true });
      }
    });
}
