// Load for examples/bench.sh bench-fastify. It also serves the payment API
// that the app calls, in this process, so that work is not the app's CPU.
// Prints the latency percentiles in milliseconds and the throughput in
// requests per second as JSON, like bench.mjs.
//
//   PAYMENTS_PORT=P [LOAD_ROUTE=orders] node load.mjs BASE_URL REQUESTS CONCURRENCY
//
// LOAD_ROUTE=orders sends the trial-shaped write `POST /orders` in place of
// the checkout, through `node:http` with keep-alive: `fetch` costs more CPU
// than the app, so it would set the peak and hide the cost (decision 326).
import http from "node:http";

const [base, total = "4000", concurrency = "8"] = process.argv.slice(2);
const requests = Number(total);
const workers = Number(concurrency);
const payments = http.createServer((request, response) => {
  request.resume();
  request.on("end", () => {
    const body = request.url.startsWith("/status/")
      ? { paid: false }
      : { id: "ch_bench", status: "succeeded", receipt: "rcpt_0001" };
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify(body));
  });
});
await new Promise((resolve) => payments.listen(Number(process.env.PAYMENTS_PORT), "127.0.0.1", resolve));

const orders = process.env.LOAD_ROUTE === "orders";
if (!orders && (process.env.LOAD_ROUTE ?? "") !== "") throw new Error("LOAD_ROUTE must be orders or empty");
const agent = new http.Agent({ keepAlive: true, maxSockets: workers });
const target = new URL(base);

/** One POST /orders. Resolves with the status. */
function order(item) {
  const body = JSON.stringify({ item });
  return new Promise((resolve, reject) => {
    const request = http.request(
      { host: target.hostname, port: target.port, path: "/orders", method: "POST", agent,
        headers: { "content-type": "application/json", "content-length": Buffer.byteLength(body) } },
      (response) => {
        response.resume();
        response.on("end", () => resolve(response.statusCode));
      },
    );
    request.on("error", reject);
    request.end(body);
  });
}

let sent = 0;
const latencies = [];
async function worker(id) {
  while (sent < requests) {
    const n = sent++;
    const started = performance.now();
    if (orders) {
      const status = await order(1 + (n % 1000));
      if (status !== 201) throw new Error(`/orders gave ${status}`);
    } else {
      const body = { item: 1 + (n % 2), quantity: 2, key: `order-${n}`, email: `buyer${id}@example.test` };
      const response = await fetch(`${base}/checkout`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
      });
      await response.arrayBuffer();
      if (response.status !== 200) throw new Error(`checkout gave ${response.status}`);
    }
    latencies.push(performance.now() - started);
  }
}
const started = performance.now();
await Promise.all(Array.from({ length: workers }, (_, id) => worker(id)));
const seconds = (performance.now() - started) / 1000;
payments.close();
agent.destroy();
latencies.sort((a, b) => a - b);
const at = (q) => {
  const index = Math.min(latencies.length - 1, Math.floor(q * latencies.length));
  return Math.round(latencies[index] * 1000) / 1000;
};
console.log(JSON.stringify({ p50: at(0.5), p95: at(0.95), p99: at(0.99), rps: Math.round(requests / seconds) }));
