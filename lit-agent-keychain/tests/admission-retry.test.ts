import { test } from "node:test";
import assert from "node:assert/strict";
import { jsonFetch } from "../protocol/client-http.ts";

test("busy admission retries unchanged mutation only when explicitly rejected before work", async () => {
  const original = globalThis.fetch;
  let calls = 0;
  globalThis.fetch = async (_url, init) => {
    assert.equal(init?.body, '{"signed":"receipt"}');
    calls++;
    return calls < 3
      ? Response.json({ error: "remote_work_busy_retry" }, { status: 503 })
      : Response.json({ ok: true });
  };
  try {
    assert.deepEqual(
      await jsonFetch("https://keychain.test/auth/login", {
        method: "POST",
        body: '{"signed":"receipt"}',
      }),
      { ok: true },
    );
    assert.equal(calls, 3);
  } finally {
    globalThis.fetch = original;
  }
});

test("ambiguous failures and external execution are never automatically replayed", async () => {
  const original = globalThis.fetch;
  try {
    for (const [url, body] of [
      ["https://keychain.test/api/secrets", { error: "storage_unavailable" }],
      [
        "https://keychain.test/api/secrets",
        { message: "remote_work_busy_retry" },
      ],
      [
        "https://lit.test/core/v1/lit_action",
        { error: "remote_work_busy_retry" },
      ],
    ] as const) {
      let calls = 0;
      globalThis.fetch = async () => {
        calls++;
        return Response.json(body, { status: 503 });
      };
      await assert.rejects(jsonFetch(url, { method: "POST", body: "{}" }));
      assert.equal(calls, 1);
    }
    let calls = 0;
    globalThis.fetch = async () => {
      calls++;
      throw new Error("connection lost after commit");
    };
    await assert.rejects(
      jsonFetch("https://keychain.test/api/secrets", {
        method: "POST",
        body: "{}",
      }),
    );
    assert.equal(calls, 1);
  } finally {
    globalThis.fetch = original;
  }
});

test("admission retry is bounded and respects caller cancellation", async () => {
  const original = globalThis.fetch;
  let calls = 0;
  globalThis.fetch = async () => {
    calls++;
    return Response.json({ error: "remote_work_busy_retry" }, { status: 503 });
  };
  try {
    await assert.rejects(
      jsonFetch(
        "https://keychain.test/api/secrets",
        { method: "POST", body: "{}" },
        5000,
      ),
    );
    assert.equal(calls, 4);
    calls = 0;
    const controller = new AbortController();
    const promise = jsonFetch("https://keychain.test/api/secrets", {
      method: "POST",
      body: "{}",
      signal: controller.signal,
    });
    setTimeout(() => controller.abort(new Error("cancelled")), 20);
    await assert.rejects(promise, /cancelled/);
    assert.equal(calls, 1);
  } finally {
    globalThis.fetch = original;
  }
});

test("relative browser routes are fetched unchanged and retain admission retry semantics", async () => {
  const original = globalThis.fetch;
  try {
    for (const url of ["/api/config", "/auth/login"]) {
      let calls = 0;
      globalThis.fetch = async (requested, init) => {
        assert.equal(
          requested,
          url,
          "classification must not rewrite the fetch origin",
        );
        if (url === "/auth/login") assert.equal(init?.body, "{}");
        calls++;
        return calls === 1 && url === "/auth/login"
          ? Response.json({ error: "remote_work_busy_retry" }, { status: 503 })
          : Response.json({ ok: true });
      };
      assert.deepEqual(
        await jsonFetch(
          url,
          url === "/auth/login" ? { method: "POST", body: "{}" } : {},
        ),
        { ok: true },
      );
      assert.equal(calls, url === "/auth/login" ? 2 : 1);
    }
    let calls = 0;
    globalThis.fetch = async (requested) => {
      assert.equal(requested, "/core/v1/lit_action");
      calls++;
      return Response.json(
        { error: "remote_work_busy_retry" },
        { status: 503 },
      );
    };
    await assert.rejects(
      jsonFetch("/core/v1/lit_action", { method: "POST", body: "{}" }),
    );
    assert.equal(calls, 1, "relative external execution must not be replayed");
  } finally {
    globalThis.fetch = original;
  }
});
