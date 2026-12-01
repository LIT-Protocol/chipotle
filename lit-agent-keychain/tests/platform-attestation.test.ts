import { test } from "node:test";
import assert from "node:assert/strict";
import {
  attestPlatform,
  boundedEvidenceFetch,
  PLATFORM_POLICIES,
} from "../sdk/src/platform-attestation.ts";
import { ATTESTED_ORIGINS, LitConnection } from "../sdk/src/index.ts";
const origin = "https://api2.chipotle.litprotocol.com";
const policy = PLATFORM_POLICIES[origin];

test("AMD endpoints and equivalent hostnames select a built-in policy", () => {
  for (const host of [origin, "https://test2.chipotle.litprotocol.com"]) {
    assert.ok(ATTESTED_ORIGINS[host]);
    assert.equal(
      new LitConnection(`${host}.`).attestationPolicy,
      ATTESTED_ORIGINS[host],
    );
  }
});

test("AMD verification requires TLS binding and pins exactly the authenticated key", async () => {
  const calls: unknown[] = [];
  const transport: typeof fetch = async () => Response.json({ ok: true });
  const report: any = {
    origin,
    platform: "sev-snp",
    tlsBinding: "verified",
    tlsKeySha256: "ab".repeat(32),
  };
  const result = await attestPlatform(origin, policy, 1234, {
    verifyAttestation: async (url, options) => {
      calls.push([url, options]);
      return report;
    },
    createPinnedTransport: async (pin) => {
      calls.push(pin);
      return transport;
    },
  });
  assert.equal(result.transport, transport);
  assert.deepEqual(calls, [
    [
      origin,
      {
        appId: policy.appId,
        kmsContract: policy.kmsContract,
        rpcUrls: [policy.rpcUrl, ...policy.fallbackRpcUrls!],
        tlsBinding: "require",
        timeoutMs: 1234,
      },
    ],
    report.tlsKeySha256,
  ]);
});

test("failed or unbound AMD verification never creates a credential transport", async () => {
  let pins = 0;
  for (const binding of ["unsupported", "unavailable", "skipped", "verified"]) {
    await assert.rejects(
      attestPlatform(origin, policy, 1234, {
        verifyAttestation: async () =>
          ({ tlsBinding: binding, tlsKeySha256: null }) as any,
        createPinnedTransport: async () => {
          pins++;
          return fetch;
        },
      }),
      /verified TLS binding/,
    );
  }
  await assert.rejects(
    attestPlatform(origin, policy, 1234, {
      verifyAttestation: async () => {
        throw new Error("invalid evidence");
      },
      createPinnedTransport: async () => {
        pins++;
        return fetch;
      },
    }),
    /invalid evidence/,
  );
  assert.equal(pins, 0);
});

test("AMD credentials use the pinned transport and a changed key is never replayed", async () => {
  const client = new LitConnection(origin, 1000, "private-usage-key");
  const state = client as any;
  state.attested = Promise.resolve({
    platform: "sev-snp",
    tlsBinding: "verified",
  });
  state.attestedAt = Date.now();
  let attempts = 0;
  state.transport = async (_url: string, init: RequestInit) => {
    attempts++;
    assert.equal(
      new Headers(init.headers).get("X-Api-Key"),
      "private-usage-key",
    );
    throw Object.assign(new Error("changed TLS key"), {
      code: "ERR_LIT_TLS_PIN_MISMATCH",
    });
  };
  const original = globalThis.fetch;
  globalThis.fetch = async () => {
    throw new Error("unpinned request must never run");
  };
  try {
    await assert.rejects(client.publicKey("cid"), /changed TLS key/);
    assert.equal(attempts, 1);
    assert.equal(state.attested, undefined);
    assert.equal(state.transport, undefined);
    client.attest = async () => {
      throw new Error("invalid fresh evidence");
    };
    await assert.rejects(client.publicKey("cid"), /invalid fresh evidence/);
    assert.equal(attempts, 1);
  } finally {
    globalThis.fetch = original;
  }
});

test("concurrent invalidation after attestation cannot fall back to ambient fetch", async () => {
  const client = new LitConnection(origin, 1000, "private-usage-key");
  const state = client as any;
  let release!: () => void;
  const proof = new Promise<void>((resolve) => {
    release = resolve;
  });
  let entered!: () => void;
  const waiting = new Promise<void>((resolve) => {
    entered = resolve;
  });
  state.transport = async () =>
    Response.json({ has_error: false, response: { ok: true } });
  client.attest = async () => {
    entered();
    await proof;
    return { platform: "sev-snp" } as any;
  };
  let ambient = 0;
  const original = globalThis.fetch;
  globalThis.fetch = async () => {
    ambient++;
    return Response.json({});
  };
  try {
    const pending = client.publicKey("cid");
    await waiting;
    // A second request's pin mismatch (or refresh) invalidates shared state
    // while this one waits for the same proof to finish.
    state.transport = undefined;
    release();
    await assert.rejects(pending, /pinned transport invalidated/);
    assert.equal(ambient, 0);
  } finally {
    globalThis.fetch = original;
  }
});

test("browser attestation fetch caps streamed public evidence and cancels oversized responses", async () => {
  let cancelled = false;
  const response = () =>
    new Response(
      new ReadableStream({
        start(controller) {
          controller.enqueue(new Uint8Array(8));
          controller.enqueue(new Uint8Array(8));
        },
        cancel() {
          cancelled = true;
        },
      }),
    );
  await assert.rejects(
    boundedEvidenceFetch(
      origin,
      {},
      async (_input, init) => {
        assert.equal(init?.redirect, "error");
        assert.equal(init?.credentials, "omit");
        return response();
      },
      10,
    ),
    /response too large/,
  );
  assert.equal(cancelled, true);
  const value = await boundedEvidenceFetch(origin, {}, async () =>
    Response.json({ ok: true }),
  );
  assert.deepEqual(await value.json(), { ok: true });
});
