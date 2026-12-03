// Load for the record-mode overhead benchmark: a logged-in user reads and
// updates todos with a fixed concurrency. Prints the latency percentiles in
// milliseconds and the throughput in requests per second as JSON.
//
//   node bench.mjs BASE_URL REQUESTS CONCURRENCY [RATE]
//
// Without RATE the load is closed-loop: CONCURRENCY clients send the next
// request when the last one returns. With RATE the load is open-loop:
// requests start at RATE per second whatever the latency, and latency counts
// from the scheduled start, so a slow server cannot hide its queueing.
const [base, total = "4000", concurrency = "8", rateText = "0"] = process.argv.slice(2);
const requests = Number(total);
const workers = Number(concurrency);
const rate = Number(rateText);
const MAX_IN_FLIGHT = 512;

async function call(method, path, token, body) {
  const headers = { "content-type": "application/json" };
  if (token) headers.authorization = `Bearer ${token}`;
  const response = await fetch(`${base}${path}`, { method, headers, body: body && JSON.stringify(body) });
  await response.arrayBuffer();
  return response;
}

const email = `bench-${process.pid}-${Date.now()}@example.test`;
await call("POST", "/register", null, { email, password: "bench-password-1" });
const login = await call("POST", "/login", null, { email, password: "bench-password-1" });
const { token } = await (await fetch(`${base}/login`, {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({ email, password: "bench-password-1" }),
})).json();
void login;
const ids = [];
for (let i = 0; i < 20; i += 1) {
  const response = await fetch(`${base}/todos`, {
    method: "POST",
    headers: { "content-type": "application/json", authorization: `Bearer ${token}` },
    body: JSON.stringify({ title: `todo ${i}` }),
  });
  ids.push((await response.json()).id);
}

// BENCH_ROUTE (for example /health) loads one GET route only, so the cost of
// record mode can be compared between routes with a different number of
// dependency calls.
const route = process.env.BENCH_ROUTE;
if (route !== undefined && !/^\/[A-Za-z0-9/_-]{0,200}$/.test(route)) throw new Error(`bad BENCH_ROUTE: ${route}`);
const mix = route
  ? [() => call("GET", route, token)]
  : [
      () => call("GET", "/todos", token),
      () => call("GET", "/stats", token),
      (i) => call("PATCH", `/todos/${ids[i % ids.length]}`, token, { done: i % 2 === 0 }),
    ];

async function run(count) {
  const latencies = [];
  let next = 0;
  async function worker() {
    for (;;) {
      const i = next;
      next += 1;
      if (i >= count) return;
      const started = process.hrtime.bigint();
      const response = await mix[i % mix.length](i);
      if (!response.ok) throw new Error(`request ${i} failed with ${response.status}`);
      latencies.push(Number(process.hrtime.bigint() - started) / 1e6);
    }
  }
  await Promise.all(Array.from({ length: workers }, worker));
  return latencies.sort((a, b) => a - b);
}

async function runAtRate(count) {
  const latencies = [];
  const started = performance.now();
  let inFlight = 0;
  const pending = [];
  for (let i = 0; i < count; i += 1) {
    const scheduled = started + (i * 1000) / rate;
    const wait = scheduled - performance.now();
    if (wait > 0) await new Promise((resolve) => setTimeout(resolve, wait));
    if (inFlight >= MAX_IN_FLIGHT) throw new Error("the server cannot keep up with the rate");
    inFlight += 1;
    pending.push(
      mix[i % mix.length](i).then((response) => {
        inFlight -= 1;
        if (!response.ok) throw new Error(`request ${i} failed with ${response.status}`);
        latencies.push(performance.now() - scheduled);
      }),
    );
  }
  await Promise.all(pending);
  return latencies.sort((a, b) => a - b);
}

const measure = rate > 0 ? runAtRate : run;
await measure(Math.min(500, requests));
const measuredFrom = performance.now();
const latencies = await measure(requests);
// Requests per second over the measured run. In closed-loop mode at a high
// concurrency, this is the throughput at saturation.
const rps = Math.round((latencies.length * 1000) / (performance.now() - measuredFrom));
const at = (q) => latencies[Math.min(latencies.length - 1, Math.floor(q * latencies.length))];
console.log(JSON.stringify({ p50: at(0.5), p99: at(0.99), requests: latencies.length, rps }));
