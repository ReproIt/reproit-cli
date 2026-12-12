// The database servers of the tests that need Postgres, MySQL, MongoDB, or
// Redis (decision 238). REPROIT_TEST_<KIND>_URL names a shared server, and
// then no container starts. Else the test starts a container with Docker, as
// on macOS and Linux. On both paths each test file gets its own scope, and
// `close` removes it: a new database (Postgres and MySQL), a prefix of each
// database name (MongoDB), or a free logical database (Redis). So a run
// neither needs an empty server nor changes data of other runs.
import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { hostname } from "node:os";

import { MongoClient } from "mongodb";
import mysql from "mysql2/promise.js";
import pg from "pg";
import { createClient } from "redis";

export type Kind = "postgres" | "mysql" | "mongodb" | "redis";

const URL_ENV: Record<Kind, string> = {
  postgres: "REPROIT_TEST_POSTGRES_URL",
  mysql: "REPROIT_TEST_MYSQL_URL",
  mongodb: "REPROIT_TEST_MONGODB_URL",
  redis: "REPROIT_TEST_REDIS_URL",
};

/** Where this machine reaches a port that the Docker engine publishes on its own
 * loopback. The engine of a test VM can run on the VM host, whose loopback the VM
 * reaches at another address (decision 350). */
const DOCKER_ADDRESS = process.env.REPROIT_TEST_DOCKER_ADDRESS ?? "127.0.0.1";

/** The container of each kind, and the admin URL of its published port. */
const IMAGES: Record<Kind, { image: string; port: number; env: string[]; admin: (port: number) => string }> = {
  postgres: {
    image: "postgres:17-alpine", port: 5432,
    // The URL has a password, as a real DATABASE_URL has, so the capture
    // masks it (decision 350). Trust, so seeded replay also reaches the
    // server with no password, as the CLI's seeded server.
    env: ["POSTGRES_USER=reproit", "POSTGRES_DB=reproit", "POSTGRES_HOST_AUTH_METHOD=trust"],
    admin: (port) => `postgres://reproit:reproit-test@${DOCKER_ADDRESS}:${port}/reproit`,
  },
  mysql: { image: "mysql:8", port: 3306, env: ["MYSQL_ALLOW_EMPTY_PASSWORD=yes"], admin: (port) => `mysql://root@${DOCKER_ADDRESS}:${port}/` },
  mongodb: { image: "mongo:7", port: 27017, env: [], admin: (port) => `mongodb://${DOCKER_ADDRESS}:${port}` },
  redis: { image: "redis:7-alpine", port: 6379, env: [], admin: (port) => `redis://${DOCKER_ADDRESS}:${port}` },
};

// Every wait has a limit. A pull of a new image can take minutes. A new
// container accepts connections only after its init scripts.
const DOCKER_MS = 600_000;
const CONTAINER_READY_MS = 180_000;
const SHARED_READY_MS = 30_000;
const CALL_MS = 30_000;
const REDIS_DATABASES = 16;
const REDIS_CLAIM = "reproit-test:claim";

let docker: boolean | undefined;

export function hasDocker(): boolean {
  docker ??= spawnSync("docker", ["info"], { stdio: "ignore", timeout: 30_000 }).status === 0;
  return docker;
}

/** Why the tests that need `kinds` cannot run here, or false. */
export function serversMissing(...kinds: Kind[]): string | false {
  const missing = kinds.filter((kind) => !process.env[URL_ENV[kind]]).map((kind) => URL_ENV[kind]);
  if (missing.length === 0 || hasDocker()) return false;
  return `Docker is absent and ${missing.join(" and ")} ${missing.length > 1 ? "are" : "is"} not set, so these tests have no server`;
}

export interface TestServer {
  /** This run's database (Postgres, MySQL, Redis), or the server (MongoDB). */
  url: string;
  /** The database (Postgres, MySQL), the database name prefix (MongoDB), or
   * the logical database number (Redis). */
  scope: string;
  host: string;
  port: number;
  /** True when the server came from REPROIT_TEST_<KIND>_URL. */
  shared: boolean;
  close(): Promise<void>;
}

interface Scope {
  url: string;
  scope: string;
  drop(): Promise<void>;
}

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

/** `promise`, or an error that names `what` after `ms`. */
async function within<T>(promise: Promise<T>, ms: number, what: string): Promise<T> {
  let timer: NodeJS.Timeout | undefined;
  const limit = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new Error(`timed out after ${ms} ms: ${what}`)), ms);
  });
  try {
    return await Promise.race([promise, limit]);
  } finally {
    clearTimeout(timer);
  }
}

function run(...args: string[]): string {
  const result = spawnSync("docker", args, { encoding: "utf8", timeout: DOCKER_MS });
  if (result.status !== 0) throw new Error(`docker ${args.join(" ")}: ${result.error?.message ?? result.stderr}`);
  return result.stdout.trim();
}

function withPath(url: string, path: string): string {
  const parsed = new URL(url);
  parsed.pathname = `/${path}`;
  return parsed.toString();
}

const unique = (): string => `${process.pid}_${randomBytes(4).toString("hex")}`;

/** Runs `sql` on the Postgres database of `url` and returns the rows. */
export async function pgQuery(url: string, sql: string, params: unknown[] = []): Promise<Record<string, unknown>[]> {
  const client = new pg.Client({ connectionString: url, connectionTimeoutMillis: CALL_MS, query_timeout: CALL_MS });
  await client.connect();
  try {
    return (await client.query<Record<string, unknown>>(sql, params)).rows;
  } finally {
    await client.end();
  }
}

async function mysqlRun(url: string, sql: string): Promise<void> {
  const connection = await mysql.createConnection({ uri: url, connectTimeout: CALL_MS });
  try {
    await connection.query({ sql, timeout: CALL_MS });
  } finally {
    await connection.end();
  }
}

async function withMongo<T>(url: string, use: (client: MongoClient) => Promise<T>): Promise<T> {
  const client = new MongoClient(url, { serverSelectionTimeoutMS: CALL_MS, connectTimeoutMS: CALL_MS });
  try {
    return await use(client);
  } finally {
    await client.close();
  }
}

type Redis = ReturnType<typeof createClient>;

async function withRedis<T>(url: string, use: (client: Redis) => Promise<T>): Promise<T> {
  const client = createClient({ url, socket: { connectTimeout: CALL_MS, reconnectStrategy: false } });
  client.on("error", () => {});
  await client.connect();
  try {
    return await use(client);
  } finally {
    client.destroy();
  }
}

/** Claims the first logical database that holds no key, with a key that
 * no other run can set at the same time. */
async function claimRedis(admin: string): Promise<Scope> {
  const owner = unique();
  const index = await withRedis(admin, async (client) => {
    for (let index = 0; index < REDIS_DATABASES; index += 1) {
      await client.select(index);
      if ((await client.set(REDIS_CLAIM, owner, { condition: "NX", expiration: { type: "EX", value: 7_200 } })) !== "OK") continue;
      if ((await client.dbSize()) === 1) return index;
      await client.del(REDIS_CLAIM);
    }
    throw new Error(`no free Redis database: each of 0 to ${REDIS_DATABASES - 1} holds keys`);
  });
  const url = withPath(admin, String(index));
  return { url, scope: String(index), drop: () => withRedis(url, async (client) => void (await client.flushDb())) };
}

/** Makes this run's scope on the server of `admin`. */
async function makeScope(kind: Kind, admin: string): Promise<Scope> {
  const name = `reproit_test_${unique()}`;
  switch (kind) {
    case "postgres":
      await pgQuery(admin, `CREATE DATABASE ${name}`);
      return { url: withPath(admin, name), scope: name, drop: async () => void (await pgQuery(admin, `DROP DATABASE IF EXISTS ${name} WITH (FORCE)`)) };
    case "mysql":
      await mysqlRun(admin, `CREATE DATABASE ${name}`);
      return { url: withPath(admin, name), scope: name, drop: () => mysqlRun(admin, `DROP DATABASE IF EXISTS ${name}`) };
    case "mongodb": {
      const prefix = `rt_${randomBytes(4).toString("hex")}_`;
      await withMongo(admin, (client) => client.db("admin").command({ ping: 1 }));
      const drop = (): Promise<void> => withMongo(admin, async (client) => {
        const { databases } = await client.db("admin").admin().listDatabases({ nameOnly: true });
        for (const { name: db } of databases) if (db.startsWith(prefix)) await client.db(db).dropDatabase();
      });
      return { url: admin, scope: prefix, drop };
    }
    case "redis":
      return claimRedis(admin);
  }
}

// Each container carries the PID and the host name of its test process, as
// the Rust test helpers do (crates/sdk/tests/common/docker.rs). The first
// container of a process removes the containers of this host whose process
// has ended, as after a killed or timed-out run. A live run keeps its own.
const OWNER_PID = "reproit.test.pid";
const OWNER_HOST = "reproit.test.host";
let swept = false;

/** True unless no process has this PID. */
function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code !== "ESRCH";
  }
}

/** Removes the test containers of this host whose process has ended. */
function sweepEnded(): void {
  if (swept) return;
  swept = true;
  const format = `{{.ID}} {{.Label "${OWNER_PID}"}}`;
  const listed = spawnSync("docker", ["ps", "-a", "--filter", `label=${OWNER_HOST}=${hostname()}`, "--format", format], { encoding: "utf8", timeout: CALL_MS });
  for (const line of (listed.stdout ?? "").split("\n")) {
    const [id, pid] = line.trim().split(" ");
    if (id && pid && /^\d+$/.test(pid) && !alive(Number(pid))) spawnSync("docker", ["rm", "-f", "-v", id], { stdio: "ignore", timeout: CALL_MS });
  }
}

/** Starts a container of `kind` and returns its admin URL. */
function startContainer(kind: Kind, name: string): string {
  const { image, port, env } = IMAGES[kind];
  sweepEnded();
  const owner = ["--label", `${OWNER_PID}=${process.pid}`, "--label", `${OWNER_HOST}=${hostname()}`];
  run("run", "-d", "--rm", ...owner, "--name", name, ...env.flatMap((value) => ["-e", value]), "-p", `127.0.0.1::${port}`, image);
  const published = Number(run("port", name, `${port}/tcp`).split("\n")[0]?.split(":").pop());
  return IMAGES[kind].admin(published);
}

/** The server of `kind` for this test file, with a new scope on it. `own`
 * starts a container also when the shared server of `kind` is set. */
export async function startServer(kind: Kind, { own = false } = {}): Promise<TestServer> {
  const given = own ? undefined : process.env[URL_ENV[kind]];
  const container = given ? undefined : `reproit-test-${kind}-${unique()}`;
  const removeContainer = (): void => {
    if (container) spawnSync("docker", ["rm", "-f", "-v", container], { stdio: "ignore", timeout: DOCKER_MS });
  };
  try {
    const admin = given ?? startContainer(kind, container as string);
    const limit = given ? SHARED_READY_MS : CONTAINER_READY_MS;
    const deadline = Date.now() + limit;
    let made: Scope | undefined;
    while (!made) {
      try {
        made = await within(makeScope(kind, admin), CALL_MS, `a ${kind} scope`);
      } catch (error) {
        if (Date.now() > deadline) throw new Error(`the ${kind} server did not answer within ${limit} ms`, { cause: error });
        await pause(500);
      }
    }
    const scope = made;
    const { hostname, port } = new URL(scope.url);
    const close = async (): Promise<void> => {
      try {
        await within(scope.drop(), CALL_MS, `removing the ${kind} scope ${scope.scope}`);
      } finally {
        removeContainer();
      }
    };
    return { url: scope.url, scope: scope.scope, host: hostname, port: Number(port) || IMAGES[kind].port, shared: Boolean(given), close };
  } catch (error) {
    removeContainer();
    throw error;
  }
}

/** A one-node MongoDB replica set that the tests may share, as the other URLs. */
const MONGO_RS_URL_ENV = "REPROIT_TEST_MONGODB_RS_URL";

/** Why the tests that need a MongoDB replica set cannot run here, or false. */
export const MONGO_RS_SKIP = !process.env[MONGO_RS_URL_ENV] && !hasDocker()
  && `Docker is absent and ${MONGO_RS_URL_ENV} is not set, so these tests have no MongoDB replica set`;

/** A one-node MongoDB replica set, for transactions: the one that
 * `REPROIT_TEST_MONGODB_RS_URL` names, else a container. The shared test
 * server is a standalone server, which has none. On a shared replica set,
 * `close` drops the `databases` of the caller. */
export async function startMongoReplicaSet(databases: string[]): Promise<{ url: string; close: () => Promise<void> }> {
  const given = process.env[MONGO_RS_URL_ENV];
  if (given) {
    await within(withMongo(given, async (client) => {
      if (!(await client.db("admin").command({ hello: 1 })).isWritablePrimary) throw new Error(`${MONGO_RS_URL_ENV} is not the primary of a replica set`);
    }), CALL_MS, "the shared MongoDB replica set");
    // The clients of this caller carry its own appName. A test app killed in
    // a transaction leaves it open, and a drop waits until MongoDB ends it
    // after 60 s, so `close` first ends the sessions of this appName only.
    const appName = `reproit-test-${unique()}`;
    const url = new URL(given);
    url.searchParams.set("appName", appName);
    const drop = (client: MongoClient): Promise<void> => (async () => {
      const admin = client.db("admin");
      const open = await admin.aggregate<{ lsid: unknown }>([
        { $currentOp: { idleSessions: true, allUsers: true } }, { $match: { appName, lsid: { $exists: true } } },
      ]).toArray();
      if (open.length > 0) await admin.command({ killSessions: open.map((op) => op.lsid) });
      for (const database of databases) await client.db(database).dropDatabase();
    })();
    return { url: url.toString(), close: () => within(withMongo(given, drop), CALL_MS, "dropping the test databases") };
  }
  const name = `reproit-test-mongors-${unique()}`;
  sweepEnded();
  const owner = ["--label", `${OWNER_PID}=${process.pid}`, "--label", `${OWNER_HOST}=${hostname()}`];
  const close = (): Promise<void> => {
    spawnSync("docker", ["rm", "-f", "-v", name], { stdio: "ignore", timeout: DOCKER_MS });
    return Promise.resolve();
  };
  try {
    run("run", "-d", "--rm", ...owner, "--name", name, "-p", "127.0.0.1::27017", IMAGES.mongodb.image, "--replSet", "rs0", "--bind_ip_all");
    const port = Number(run("port", name, "27017/tcp").split("\n")[0]?.split(":").pop());
    const url = `mongodb://${DOCKER_ADDRESS}:${port}/?directConnection=true`;
    const primary = (client: MongoClient): Promise<void> => (async () => {
      const admin = client.db("admin");
      const members = [{ _id: 0, host: "127.0.0.1:27017" }];
      await admin.command({ replSetInitiate: { _id: "rs0", members } }).catch((error: unknown) => {
        if (!String(error).includes("already initialized")) throw error;
      });
      if (!(await admin.command({ hello: 1 })).isWritablePrimary) throw new Error("not the primary yet");
    })();
    const deadline = Date.now() + CONTAINER_READY_MS;
    for (;;) {
      try {
        await within(withMongo(url, primary), CALL_MS, "a MongoDB replica set");
        return { url, close };
      } catch (error) {
        if (Date.now() > deadline) throw new Error(`the MongoDB replica set did not start within ${CONTAINER_READY_MS} ms`, { cause: error });
        await pause(500);
      }
    }
  } catch (error) {
    await close();
    throw error;
  }
}
