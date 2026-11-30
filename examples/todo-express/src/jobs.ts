import { enqueueJob, popJob } from "./cache.ts";
import { findJobTodo } from "./db.ts";
import { sendMail } from "./mail.ts";

// Job payloads are validated on the way out of Redis. A malformed payload
// is logged and dropped, since retrying it could never succeed.
export type Job = { type: "todo_created"; todo_id: number; user_id: number };

const POP_TIMEOUT_SECONDS = 1;
const ERROR_BACKOFF_MS = 1000;

export async function enqueueTodoCreated(todoId: number, userId: number): Promise<void> {
  const job: Job = { type: "todo_created", todo_id: todoId, user_id: userId };
  await enqueueJob(JSON.stringify(job));
}

function parseJob(raw: string): Job | null {
  let value: unknown;
  try {
    value = JSON.parse(raw);
  } catch {
    return null;
  }
  const job = value as Partial<Job> | null;
  if (job?.type !== "todo_created") return null;
  if (!Number.isSafeInteger(job.todo_id) || !Number.isSafeInteger(job.user_id)) return null;
  return job as Job;
}

async function runTodoCreated(job: Job): Promise<void> {
  const todo = await findJobTodo(job.todo_id, job.user_id);
  if (!todo) throw new Error(`todo ${job.todo_id} for user ${job.user_id} not found`);
  await sendMail(todo.email, "New todo", todo.title);
}

async function handlePayload(raw: string): Promise<void> {
  const job = parseJob(raw);
  if (!job) {
    console.error("dropped malformed job:", raw);
    return;
  }
  try {
    await runTodoCreated(job);
  } catch (err) {
    console.error(`job ${job.type} failed:`, err);
  }
}

// Runs for the life of the process. A Redis error backs off briefly before
// the next pop, so an outage does not turn into a busy loop.
async function workerLoop(): Promise<void> {
  for (;;) {
    try {
      const raw = await popJob(POP_TIMEOUT_SECONDS);
      if (raw !== null) await handlePayload(raw);
    } catch (err) {
      console.error("worker pop failed:", err);
      await new Promise((resolve) => setTimeout(resolve, ERROR_BACKOFF_MS));
    }
  }
}

export function startWorker(): void {
  void workerLoop();
}
