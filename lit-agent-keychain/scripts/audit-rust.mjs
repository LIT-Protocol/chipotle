// Audit the lockfile and prove that narrow optional-driver exclusions are not
// present in any target's enabled dependency tree. Never ignore compiled code.
import { spawnSync } from "node:child_process";
import { validateAuditReport } from "./rust-audit-policy.mjs";
const run = (args) => spawnSync("cargo", args, { encoding: "utf8" });
const tree = run([
  "tree",
  "--locked",
  "--target",
  "all",
  "--prefix",
  "none",
  "--format",
  "{p}",
]);
if (tree.status !== 0) throw new Error(tree.stderr);
const compiled = new Set(
  tree.stdout.split("\n").map((line) => line.replace(/ \(\*\)$/, "").trim()),
);
const result = run(["audit", "--json"]);
if (![0, 1].includes(result.status))
  throw new Error(result.stderr || "cargo audit failed");
const audit = JSON.parse(result.stdout);
const optionalDrivers = new Map([
  ["RUSTSEC-2023-0071", "rsa"],
  ["RUSTSEC-2026-0459", "libsqlite3-sys"],
]);
let failures = 0;
for (const issue of validateAuditReport(audit, result.status)) {
  const { advisory, package: pkg } = issue;
  const excluded =
    optionalDrivers.get(advisory.id) === pkg.name &&
    !compiled.has(`${pkg.name} v${pkg.version}`);
  console.log(
    `${excluded ? "UNCOMPILED OPTIONAL DRIVER" : "FAIL"}: ${advisory.id} ${pkg.name} ${pkg.version}: ${advisory.title}`,
  );
  if (!excluded) failures++;
}
if (failures) process.exitCode = 1;
else
  console.log(
    "Rust audit passed for the enabled dependency graph on all targets.",
  );
