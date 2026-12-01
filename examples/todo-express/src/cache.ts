import { createClient } from "redis";

// All Redis access lives in this module: sessions, the job queue, and the
// stock summary.
// BRPOP blocks its connection, so the worker gets its own client. A blocked
// connection would stall session reads made on the shared one.

const SESSION_TTL_SECONDS = 3600;
const JOB_QUEUE = "jobs";
const SUMMARY_KEY = "summary";
const SUMMARY_TTL_SECONDS = 60;

type Client = ReturnType<typeof createClient>;

let client: Client | undefined;
let workerClient: Client | undefined;

async function openClient(url: string): Promise<Client> {
  const conn = createClient({ url });
  // Without a listener, a dropped connection would crash the process.
  conn.on("error", (err: unknown) => console.error("redis error:", err));
  await conn.connect();
  return conn;
}

export async function connectCache(url: string): Promise<void> {
  client = await openClient(url);
  workerClient = await openClient(url);
}

function main(): Client {
  if (!client) throw new Error("cache not connected");
  return client;
}

function worker(): Client {
  if (!workerClient) throw new Error("cache not connected");
  return workerClient;
}

export async function setSession(sid: string, userId: number): Promise<void> {
  await main().set(`session:${sid}`, String(userId), { EX: SESSION_TTL_SECONDS });
}

export async function getSession(sid: string): Promise<string | null> {
  return main().get(`session:${sid}`);
}

export async function deleteSession(sid: string): Promise<void> {
  await main().del(`session:${sid}`);
}

// The cached stock summary as JSON, or null on a miss.
export async function getSummary(): Promise<string | null> {
  return main().get(SUMMARY_KEY);
}

export async function setSummary(json: string): Promise<void> {
  await main().set(SUMMARY_KEY, json, { EX: SUMMARY_TTL_SECONDS });
}

export async function deleteSummary(): Promise<void> {
  await main().del(SUMMARY_KEY);
}

export async function enqueueJob(payload: string): Promise<void> {
  await main().lPush(JOB_QUEUE, payload);
}

// Returns the next payload, or null when the wait times out.
export async function popJob(timeoutSeconds: number): Promise<string | null> {
  const reply = await worker().brPop(JOB_QUEUE, timeoutSeconds);
  return reply ? reply.element : null;
}
