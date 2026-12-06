// An app for the segfault test (decision 232). GET /segfault reads a secret
// from the environment and ends the process with SIGSEGV, all in the event
// loop turn of its begin record, before the turn drains the staging buffer.
// GET /wasm reads past the end of a WebAssembly memory: V8 turns the fault
// into an exception through the handler that the addon chains to.
import "../../src/register.ts";
import * as reproit from "../../src/index.ts";
import express from "express";

const app = express();
app.use(reproit.express());
app.get("/ready", (_req, res) => {
  res.send("ready");
});
// (module (memory 1) (func (export "load") (param i32) (result i32)
//   local.get 0 i32.load))
const wasm = Buffer.from("0061736d0100000001060160017f017f030201000503010001070801046c6f616400000a0901070020002802000b", "hex");
const { load } = new WebAssembly.Instance(new WebAssembly.Module(wasm)).exports as { load: (at: number) => number };
app.get("/wasm", (_req, res) => {
  try {
    res.send(String(load(0x7fff_fff0)));
  } catch (error) {
    res.send(error instanceof WebAssembly.RuntimeError ? "trapped" : "other");
  }
});
app.get("/segfault", (_req, res) => {
  res.setHeader("x-length", String(process.env.SEGFAULT_SECRET?.length));
  process.kill(process.pid, "SIGSEGV");
  res.send("not sent");
});
app.listen(Number(process.env.PORT ?? "0"), "127.0.0.1");
