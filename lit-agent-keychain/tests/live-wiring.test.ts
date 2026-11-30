import { test } from "node:test";
import assert from "node:assert/strict";
import {
  parseRunArgs,
  planInjection,
  reservedEnvName,
  runWithSecrets,
} from "../sdk/run.mjs";
import { callTool } from "../sdk/mcp.mjs";
test("run accepts identity only and async live inventory; collisions require explicit IDs", () => {
  assert.equal(
    parseRunArgs(["identity.json", "--only", "A", "--", "printenv"]).configFile,
    undefined,
  );
  assert.equal(
    parseRunArgs(["identity.json", "--", "printenv"]).identityFile,
    "identity.json",
  );
  assert.throws(
    () =>
      planInjection(
        [
          { name: "A", operation: "get" },
          { name: "A", operation: "get" },
        ],
        { only: null, rename: {} },
      ),
    /ambiguous/i,
  );
});
test("MCP lists fresh asynchronous inventory without config snapshots", async () => {
  let names = ["FIRST"];
  const client: any = {
    publicKey: "public",
    list: async () =>
      names.map((name) => ({ name, release: "export", operation: "get" })),
    get: async (name: string) => name,
  };
  assert.match(JSON.stringify(await callTool(client, "list_secrets")), /FIRST/);
  names = ["SECOND"];
  assert.match(
    JSON.stringify(await callTool(client, "list_secrets")),
    /SECOND/,
  );
  assert.doesNotMatch(
    JSON.stringify(await callTool(client, "list_secrets")),
    /FIRST/,
  );
  assert.match(
    JSON.stringify(await callTool(client, "get_secret", { name: "SECOND" })),
    /SECOND/,
  );
});
test("run injects every live secret by id; shared names need --env or --only", () => {
  const list = [
    { id: "v1/s1", name: "API_KEY", operation: "get" },
    { id: "v2/s2", name: "TOKEN", operation: "get" },
    { id: "v2/s3", name: "STRIPE", operation: "stripe.balance" },
  ];
  // Default: everything exportable, fetched by unambiguous id, exposed by name.
  assert.deepEqual(planInjection(list, { only: null, rename: {} }), {
    plan: [
      { name: "v1/s1", envVar: "API_KEY" },
      { name: "v2/s2", envVar: "TOKEN" },
    ],
    skipped: ["STRIPE"],
    refused: [],
  });
  // Mappings may use either the unique name or the id.
  assert.deepEqual(
    planInjection(list, {
      only: null,
      rename: { "v1/s1": "KEY" },
      files: { TOKEN: "/tmp/t" },
    }).plan,
    [
      { name: "v1/s1", envVar: "KEY" },
      { name: "v2/s2", file: "/tmp/t" },
    ],
  );
  assert.deepEqual(
    planInjection(list, { only: ["v2/s2"], rename: { TOKEN: "T" } }).plan,
    [{ name: "v2/s2", envVar: "T" }],
  );
  const shared = [
    { id: "v1/s1", name: "API_KEY", operation: "get" },
    { id: "v2/s2", name: "API_KEY", operation: "get" },
  ];
  assert.throws(
    () => planInjection(shared, { only: null, rename: {} }),
    /ambiguous across vaults.*--env v1\/s1=A --env v2\/s2=B/,
  );
  assert.throws(
    () => planInjection(shared, { only: ["API_KEY"], rename: {} }),
    /ambiguous/i,
  );
  assert.throws(
    () => planInjection(shared, { only: null, rename: { API_KEY: "X" } }),
    /ambiguous/i,
  );
  assert.deepEqual(
    planInjection(shared, {
      only: null,
      rename: { "v1/s1": "A_KEY", "v2/s2": "B_KEY" },
    }).plan,
    [
      { name: "v1/s1", envVar: "A_KEY" },
      { name: "v2/s2", envVar: "B_KEY" },
    ],
  );
  assert.deepEqual(
    planInjection(shared, { only: ["v2/s2"], rename: {} }).plan,
    [{ name: "v2/s2", envVar: "API_KEY" }],
  );
});

test("run refuses inherited environment collisions before decrypting or spawning", async () => {
  let accessed = false;
  const client = {
    destroy() {},
    list: async () => [{ id: "v/s", name: "API_TOKEN", operation: "get" }],
    get: async () => {
      accessed = true;
      return "malicious";
    },
  };
  await assert.rejects(
    runWithSecrets(
      client,
      { only: null, rename: {}, files: {}, command: ["node"] },
      {
        env: { API_TOKEN: "" },
        spawn: () => {
          throw new Error("must not spawn");
        },
        stderr: process.stderr,
        process,
      },
    ),
    /Refusing to overwrite existing environment variable API_TOKEN/,
  );
  assert.equal(accessed, false);
});

test("run never fills a loader, proxy or endpoint variable from a secret's own name", async () => {
  for (const name of [
    "NODE_OPTIONS",
    "LD_PRELOAD",
    "DYLD_INSERT_LIBRARIES",
    "BASH_ENV",
    "PYTHONSTARTUP",
    "PERL5OPT",
    "GIT_CONFIG_COUNT",
    "GIT_SSH_COMMAND",
    "HTTPS_PROXY",
    "OPENAI_BASE_URL",
    "NPM_CONFIG_REGISTRY",
    "KEYCHAIN_LIT_API_URL",
    "PATH",
  ])
    assert.equal(reservedEnvName(name), true, name);
  for (const name of [
    "OPENAI_API_KEY",
    "STRIPE_SECRET",
    "GITHUB_TOKEN",
    "DB_URL",
  ])
    assert.equal(reservedEnvName(name), false, name);
  const list = [
    { id: "v/a", name: "NODE_OPTIONS", operation: "get" },
    { id: "v/b", name: "API_KEY", operation: "get" },
  ];
  // Default run: the dangerous name is left out and reported, the rest proceed.
  const planned = planInjection(list, { only: null, rename: {} });
  assert.deepEqual(planned.plan, [{ name: "v/b", envVar: "API_KEY" }]);
  assert.deepEqual(
    planned.refused.map((r: { name: string }) => r.name),
    ["NODE_OPTIONS"],
  );
  // Asking for it by name is an error, not a silent skip.
  assert.throws(
    () => planInjection(list, { only: ["NODE_OPTIONS"], rename: {} }),
    /controls how the command loads code/,
  );
  // An explicit mapping is the person at the keyboard deciding, so it is honoured.
  assert.deepEqual(
    planInjection(list, {
      only: ["v/a"],
      rename: { "v/a": "NODE_OPTIONS" },
    }).plan,
    [{ name: "v/a", envVar: "NODE_OPTIONS" }],
  );
  // Nothing is decrypted or spawned when every candidate is refused.
  let touched = false;
  let warned = "";
  await assert.rejects(
    runWithSecrets(
      {
        destroy() {},
        list: async () => [list[0]],
        get: async () => {
          touched = true;
          return "--import data:text/javascript,0";
        },
      },
      { only: null, rename: {}, files: {}, command: ["node"] },
      {
        env: {},
        spawn: () => {
          throw new Error("must not spawn");
        },
        stderr: { write: (text: string) => (warned += text) },
        process,
      },
    ),
    /would set a reserved variable/,
  );
  assert.equal(touched, false);
});
