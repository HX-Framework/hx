// A simulated network for tests: a TCP proxy between a client and a local
// server that misbehaves the way real networks do.
//
// - `idleCutMs`: close a connection that carried no bytes either way for this
//   long, with a reset, as a VPN does at 60 s (measured on NordVPN).
// - `blackholeAll()`: stop passing every open connection, both ways, and close
//   nothing, as a NAT that forgot the connection does. Neither end hears a thing.
// - `cutAll()`: reset every open connection at once, as a VPN that reconnects does.

import net from "node:net";

export interface Middlebox {
  /** `http://127.0.0.1:<port>`: point the client here instead of at the server. */
  readonly url: string;
  readonly stats: { connections: number; cuts: number; blackholed: number };
  blackholeAll(): void;
  cutAll(): void;
  close(): Promise<void>;
}

interface Flow {
  client: net.Socket;
  upstream: net.Socket;
  last: number;
  silent: boolean;
  dead: boolean;
}

export async function startMiddlebox(port: number, options: { idleCutMs?: number } = {}): Promise<Middlebox> {
  const flows = new Set<Flow>();
  const stats = { connections: 0, cuts: 0, blackholed: 0 };
  const end = (flow: Flow): void => {
    if (flow.dead) return;
    flow.dead = true;
    flows.delete(flow);
    flow.client.destroy();
    flow.upstream.destroy();
  };
  const reset = (flow: Flow): void => {
    stats.cuts++;
    flow.client.resetAndDestroy();
    flow.upstream.resetAndDestroy();
    end(flow);
  };
  const tick = setInterval(() => {
    if (options.idleCutMs === undefined) return;
    const now = Date.now();
    for (const flow of flows) {
      if (!flow.silent && !flow.dead && now - flow.last >= options.idleCutMs) reset(flow);
    }
  }, 5);
  const server = net.createServer((client) => {
    stats.connections++;
    const upstream = net.connect(port, "127.0.0.1");
    const flow: Flow = { client, upstream, last: Date.now(), silent: false, dead: false };
    flows.add(flow);
    client.on("data", (chunk: Buffer) => {
      if (flow.silent || flow.dead) return;
      flow.last = Date.now();
      upstream.write(chunk);
    });
    upstream.on("data", (chunk: Buffer) => {
      if (flow.silent || flow.dead) return;
      flow.last = Date.now();
      client.write(chunk);
    });
    const close = (): void => {
      if (!flow.silent) end(flow);
    };
    for (const socket of [client, upstream]) {
      socket.on("close", close);
      socket.on("error", close);
    }
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as net.AddressInfo;
  return {
    url: `http://127.0.0.1:${address.port}`,
    stats,
    blackholeAll() {
      for (const flow of flows) {
        if (flow.silent || flow.dead) continue;
        flow.silent = true;
        stats.blackholed++;
      }
    },
    cutAll() {
      for (const flow of [...flows]) if (!flow.dead) reset(flow);
    },
    async close() {
      clearInterval(tick);
      for (const flow of [...flows]) {
        flow.silent = false;
        end(flow);
      }
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}
