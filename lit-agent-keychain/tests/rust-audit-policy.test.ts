import { test } from "node:test";
import assert from "node:assert/strict";
import { validateAuditReport } from "../scripts/rust-audit-policy.mjs";
const empty = {
  vulnerabilities: { list: [], count: 0, found: false },
  warnings: {},
};
test("audit process and malformed JSON-shaped failures never become a clean audit", () => {
  for (const [report, status] of [
    [{ error: "advisory database unavailable" }, 1],
    [{}, 0],
    [empty, 1],
    [{ ...empty, error: "fetch failed" }, 0],
    [{ ...empty, vulnerabilities: { list: [], count: 1, found: true } }, 1],
    [{ ...empty, warnings: { unsound: null } }, 0],
    [empty, null],
  ])
    assert.throws(() => validateAuditReport(report, status));
  assert.deepEqual(validateAuditReport(empty, 0), []);
});
test("well-formed findings remain visible for dependency reachability checks", () => {
  const issue = {
    advisory: { id: "RUSTSEC-2023-0071", title: "timing" },
    package: { name: "rsa", version: "0.9.10" },
  };
  assert.deepEqual(
    validateAuditReport(
      {
        vulnerabilities: { list: [issue], count: 1, found: true },
        warnings: {},
      },
      1,
    ),
    [issue],
  );
});
