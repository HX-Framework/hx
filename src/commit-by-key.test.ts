// A commit that outlives one request (uploader.ts, commitByKey): every commit
// carries a key, a commit the gateway still runs is followed by asking for its
// answer by that key, and the start is never sent again.
//
// The first half scripts the gateway's answers. The second runs a gateway that
// keeps a commit running for 600 ms behind a simulated network
// (__fixtures__/middlebox.ts) that closes a connection silent for 250 ms, as a
// VPN closes one silent for 60 s. Times are milliseconds where the real ones
// are seconds: the gateway holds a request 100 ms where the real one holds 20 s.

import { afterEach, describe, it } from "bun:test";
import assert from "node:assert/strict";
import type { HxConfig } from "./config.js";
import {
  COMMIT_HEADER,
  HxHttpError,
  commitAgentChunk,
  commitChunk,
  setCommitFollowTimingForTests,
} from "./uploader.js";
import { startMiddlebox, type Middlebox } from "./__fixtures__/middlebox.js";

const realFetch = globalThis.fetch;
const cleanups: Array<() => unknown> = [];
afterEach(async () => {
  globalThis.fetch = realFetch;
  setCommitFollowTimingForTests(null);
  for (const cleanup of cleanups.splice(0).reverse()) await cleanup();
});

const CFG: HxConfig = { gatewayBaseUrl: "https://gw.example/api/hx-gateway", accessToken: "tok" };
const ARGS = { family: "claude-cli" as const, sessionId: "s1", chunkId: "c1", vaultOrgId: null };
const ANSWER = { ok: true, totalBytes: 10, componentCount: 1 };
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

function json(status: number, body: unknown, mark?: string): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", ...(mark ? { [COMMIT_HEADER]: mark } : {}) },
  });
}

/** Answers each fetch with the next scripted answer, and records the calls. */
function scripted(answers: Array<Response | Error>): Array<{ url: string; body: Record<string, unknown> }> {
  const calls: Array<{ url: string; body: Record<string, unknown> }> = [];
  globalThis.fetch = (async (url: string | URL | Request, init?: RequestInit) => {
    calls.push({ url: String(url), body: JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown> });
    const next = answers.shift();
    if (!next) throw new Error("no scripted answer left");
    if (next instanceof Error) throw next;
    return next;
  }) as unknown as typeof fetch;
  return calls;
}

describe("a commit sent with a key", () => {
  it("returns the answer the gateway gives at once, as an older gateway that ignores the key gives it", async () => {
    const calls = scripted([json(200, ANSWER)]);
    assert.deepEqual(await commitChunk(CFG, ARGS), ANSWER);
    assert.equal(calls.length, 1);
    assert.equal(calls[0]?.url, "https://gw.example/api/hx-gateway/sessions/commit");
    assert.match(String(calls[0]?.body.commitKey), UUID);
  });

  it("follows a commit the gateway still runs, asking by the same key until its answer", async () => {
    setCommitFollowTimingForTests({ askSpacingMs: 0 });
    const calls = scripted([
      json(202, { pending: true }, "pending"),
      json(202, { pending: true }, "pending"),
      json(200, ANSWER, "answer"),
    ]);
    assert.deepEqual(await commitChunk(CFG, ARGS), ANSWER);
    assert.equal(calls.length, 3);
    const key = calls[0]?.body.commitKey;
    for (const ask of calls.slice(1)) {
      assert.equal(ask.url, "https://gw.example/api/hx-gateway/sessions/commit/status");
      assert.deepEqual(ask.body, { commitKey: key });
    }
  });

  it("asks again after an ask that was cut, or answered by something other than the gateway", async () => {
    setCommitFollowTimingForTests({ askSpacingMs: 0, retryMinMs: 1, retryMaxMs: 2 });
    const calls = scripted([
      json(202, { pending: true }, "pending"),
      new Error("The socket connection was closed unexpectedly."),
      new Response("<html>proxy error</html>", { status: 503 }),
      json(200, ANSWER, "answer"),
    ]);
    assert.deepEqual(await commitChunk(CFG, ARGS), ANSWER);
    assert.equal(calls.length, 4);
  });

  it("takes a marked refusal as the commit's own answer: a held vault throws as it always did", async () => {
    setCommitFollowTimingForTests({ askSpacingMs: 0 });
    scripted([
      json(202, { pending: true }, "pending"),
      json(503, { error: "vault_offline", destinations: [{ vaultOrgId: "org-1", reason: "vault_offline" }] }, "answer"),
    ]);
    const err = await commitChunk(CFG, ARGS).catch((e: unknown) => e);
    assert.ok(err instanceof HxHttpError);
    assert.equal(err.status, 503);
    assert.equal(err.vaultOffline, true);
    assert.match(err.message, /^commit failed: 503 /);
  });

  it("fails a commit the gateway lost, or whose key it does not know", async () => {
    setCommitFollowTimingForTests({ askSpacingMs: 0 });
    scripted([json(202, { pending: true }, "pending"), json(503, { error: "commit_lost" }, "lost")]);
    const lost = await commitChunk(CFG, ARGS).catch((e: unknown) => e);
    assert.ok(lost instanceof HxHttpError && lost.serverUnavailable && !lost.vaultOffline);

    scripted([json(202, { pending: true }, "pending"), json(404, { error: "commit_unknown" }, "unknown")]);
    const unknown = await commitChunk(CFG, ARGS).catch((e: unknown) => e);
    assert.ok(unknown instanceof HxHttpError && unknown.status === 404);
  });

  it("gives a commit up once it ran past the follow budget", async () => {
    setCommitFollowTimingForTests({ followMs: 60, askSpacingMs: 10 });
    scripted(Array.from({ length: 50 }, () => json(202, { pending: true }, "pending")));
    await assert.rejects(commitChunk(CFG, ARGS), /commit timed out/);
  });

  it("never sends the start again: a start that fails fails the commit, as before", async () => {
    const calls = scripted([new Error("The socket connection was closed unexpectedly.")]);
    await assert.rejects(commitChunk(CFG, ARGS));
    assert.equal(calls.length, 1);
  });

  it("follows a child lane's commit the same way", async () => {
    setCommitFollowTimingForTests({ askSpacingMs: 0 });
    const calls = scripted([json(202, { pending: true }, "pending"), json(200, ANSWER, "answer")]);
    assert.deepEqual(await commitAgentChunk(CFG, { ...ARGS, agentId: "agent-1" }), ANSWER);
    assert.equal(calls[0]?.url, "https://gw.example/api/hx-gateway/sessions/agent-commit");
    assert.equal(calls[1]?.url, "https://gw.example/api/hx-gateway/sessions/commit/status");
  });
});

// ── Through a network that closes silent connections ───────────────────────

const COMMIT_MS = 600;
const HOLD_MS = 100;
const IDLE_CUT_MS = 250;

/** A gateway whose commit takes COMMIT_MS. `keys: false` is an older gateway:
 *  it ignores the key and answers when the commit ends. */
function startGateway(keys: boolean): { url: string; runs: () => number; requests: () => number } {
  let runs = 0;
  let requests = 0;
  const done = new Map<string, Promise<void>>();
  const commit = (): Promise<void> => {
    runs++;
    return new Promise((resolve) => setTimeout(resolve, COMMIT_MS));
  };
  const answerWithin = async (work: Promise<void>): Promise<boolean> =>
    Promise.race([work.then(() => true), new Promise<boolean>((resolve) => setTimeout(() => resolve(false), HOLD_MS))]);
  const marked = (status: number, body: unknown, mark: string): Response =>
    Response.json(body, { status, headers: { [COMMIT_HEADER]: mark } });
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(req) {
      requests++;
      const path = new URL(req.url).pathname;
      const body = (await req.json()) as { commitKey?: string };
      if (path === "/api/hx-gateway/sessions/commit") {
        const work = commit();
        if (!keys || !body.commitKey) {
          await work;
          return Response.json(ANSWER);
        }
        if (await answerWithin(work)) return Response.json(ANSWER);
        done.set(body.commitKey, work);
        return marked(202, { pending: true, commitKey: body.commitKey }, "pending");
      }
      if (path === "/api/hx-gateway/sessions/commit/status") {
        const work = done.get(body.commitKey ?? "");
        if (!work) return marked(404, { error: "commit_unknown" }, "unknown");
        return (await answerWithin(work)) ? marked(200, ANSWER, "answer") : marked(202, { pending: true }, "pending");
      }
      return new Response("not found", { status: 404 });
    },
  });
  cleanups.push(() => server.stop(true));
  return { url: `http://127.0.0.1:${server.port}`, runs: () => runs, requests: () => requests };
}

async function behind(gateway: { url: string }, options: { idleCutMs?: number } = {}): Promise<Middlebox> {
  const box = await startMiddlebox(Number(new URL(gateway.url).port), options);
  cleanups.push(() => box.close());
  return box;
}

const cfgFor = (box: Middlebox): HxConfig => ({ gatewayBaseUrl: `${box.url}/api/hx-gateway`, accessToken: "tok" });

describe("a commit that outlives what the network lets a request stay silent", () => {
  it("an older gateway that answers only when the commit ends loses the answer to the cut, though it committed", async () => {
    const gateway = startGateway(false);
    const box = await behind(gateway, { idleCutMs: IDLE_CUT_MS });
    await assert.rejects(commitChunk(cfgFor(box), ARGS));
    await Bun.sleep(COMMIT_MS);
    assert.equal(box.stats.cuts, 1);
    assert.equal(gateway.runs(), 1);
  });

  it("a gateway that knows keys answers it in requests that each end before the cut, and commits once", async () => {
    setCommitFollowTimingForTests({ askSpacingMs: 0 });
    const gateway = startGateway(true);
    const box = await behind(gateway, { idleCutMs: IDLE_CUT_MS });
    assert.deepEqual(await commitChunk(cfgFor(box), ARGS), ANSWER);
    assert.equal(box.stats.cuts, 0);
    assert.ok(gateway.requests() >= 3, `${gateway.requests()} requests`);
    assert.equal(gateway.runs(), 1);
  });

  it("an ask lost in a silent drop is asked again past its deadline, and commits once", async () => {
    setCommitFollowTimingForTests({ askSpacingMs: 0, retryMinMs: 10, askDeadlineMs: 300 });
    const gateway = startGateway(true);
    const box = await behind(gateway);
    const blackholed = setTimeout(() => box.blackholeAll(), HOLD_MS + 50);
    assert.deepEqual(await commitChunk(cfgFor(box), ARGS), ANSWER);
    clearTimeout(blackholed);
    assert.ok(box.stats.blackholed >= 1);
    assert.equal(gateway.runs(), 1);
  });

  it("every connection cut at once mid-commit: asked again by the key, and commits once", async () => {
    setCommitFollowTimingForTests({ askSpacingMs: 0, retryMinMs: 10 });
    const gateway = startGateway(true);
    const box = await behind(gateway);
    const cut = setTimeout(() => box.cutAll(), HOLD_MS + 50);
    assert.deepEqual(await commitChunk(cfgFor(box), ARGS), ANSWER);
    clearTimeout(cut);
    assert.ok(box.stats.cuts >= 1);
    assert.equal(gateway.runs(), 1);
  });
});
