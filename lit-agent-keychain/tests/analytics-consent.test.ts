import { test } from "node:test";
import assert from "node:assert/strict";
import {
  analytics,
  analyticsAllowed,
  setAnalyticsAllowed,
} from "../web/src/product-analytics.ts";
test("Keychain analytics stays off until consent and stops after withdrawal", () => {
  const names = ["localStorage", "location", "document", "fetch"] as const;
  const saved = new Map(
    names.map((name) => [
      name,
      Object.getOwnPropertyDescriptor(globalThis, name),
    ]),
  );
  const values = new Map<string, string>();
  const sent: unknown[] = [];
  const doc = { cookie: "", referrer: "" };
  Object.defineProperties(globalThis, {
    localStorage: {
      configurable: true,
      value: {
        getItem: (k: string) => values.get(k) ?? null,
        setItem: (k: string, v: string) => values.set(k, v),
      },
    },
    location: {
      configurable: true,
      value: new URL("https://keychain.litprotocol.com/"),
    },
    document: { configurable: true, value: doc },
    fetch: {
      configurable: true,
      value: async (_url: unknown, init: any) => {
        sent.push(JSON.parse(init.body));
        return new Response();
      },
    },
  });
  try {
    assert.equal(analyticsAllowed(), false);
    analytics.page("secrets");
    analytics.identify(`wallet:0x${"a".repeat(40)}`);
    analytics.group(`keychain:${"b".repeat(64)}`);
    assert.equal(sent.length, 0);
    assert.equal(doc.cookie, "");
    setAnalyticsAllowed(true);
    analytics.page("secrets");
    assert.ok(sent.length > 0);
    assert.match(doc.cookie, /Max-Age=31536000/);
    setAnalyticsAllowed(false);
    const before = sent.length;
    analytics.capture("login_completed");
    analytics.page("activity");
    assert.equal(sent.length, before);
    assert.match(doc.cookie, /Max-Age=0/);
  } finally {
    for (const name of names) {
      const descriptor = saved.get(name);
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else Reflect.deleteProperty(globalThis, name);
    }
  }
});
