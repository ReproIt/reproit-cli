// Test only. A test loads this file into a fixture app with `--import`. It
// writes the port of the first TCP server that listens to the file that
// REPROIT_TEST_PORT_FILE names. The app listens on port 0, so the system
// picks a free port, and the test reads it from the file. A port that the
// test picks and frees first can be taken by another process before the app
// binds it.
import { renameSync, writeFileSync } from "node:fs";
import { Server } from "node:net";

const file = process.env.REPROIT_TEST_PORT_FILE;

if (file) {
  // Called below with apply, so `this` is the server.
  // eslint-disable-next-line @typescript-eslint/unbound-method
  const realListen = Server.prototype.listen;
  let named = false;
  Server.prototype.listen = function listen(this: Server, ...args: unknown[]): Server {
    this.once("listening", () => {
      const address = this.address();
      if (named || address === null || typeof address !== "object") return;
      named = true;
      // A rename is atomic, so the test never reads a part of the port.
      writeFileSync(`${file}.tmp`, String(address.port));
      renameSync(`${file}.tmp`, file);
    });
    return realListen.apply(this, args as Parameters<typeof realListen>);
  } as typeof realListen;
}
