import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { execFileSync } from "node:child_process";
import { createServer } from "node:https";
import { X509Certificate, createHash } from "node:crypto";
// @ts-expect-error Node-only shipped helper is JavaScript.
import { createPinnedTransport } from "../sdk/tls.mjs";

const dir = mkdtempSync(join(tmpdir(), "keychain-tls-"));
let key: Buffer, cert: Buffer;
try {
  execFileSync(
    "openssl",
    [
      "req",
      "-x509",
      "-newkey",
      "ec",
      "-pkeyopt",
      "ec_paramgen_curve:prime256v1",
      "-nodes",
      "-days",
      "2",
      "-subj",
      "/CN=localhost",
      "-addext",
      "subjectAltName=DNS:localhost",
      "-keyout",
      join(dir, "key"),
      "-out",
      join(dir, "cert"),
    ],
    { stdio: "pipe" },
  );
  key = readFileSync(join(dir, "key"));
  cert = readFileSync(join(dir, "cert"));
} finally {
  rmSync(dir, { recursive: true, force: true });
}
const pin = createHash("sha256")
  .update(
    new X509Certificate(cert).publicKey.export({ type: "spki", format: "der" }),
  )
  .digest("hex");

test("pinned transport checks the actual request TLS key and bounds responses before buffering", async () => {
  let requests = 0;
  const resumed: boolean[] = [];
  const server = createServer({ key, cert }, (req, res) => {
    requests++;
    res.setHeader("Connection", "close");
    if (req.url === "/large") {
      res.write("x".repeat(60));
      res.end("y".repeat(60));
    } else if (req.url === "/length") {
      res.writeHead(200, { "Content-Length": "1000" });
      res.end("x".repeat(1000));
    } else if (req.url === "/redirect") {
      res.writeHead(302, { Location: "/" });
      res.end();
    } else if (req.url === "/wait") {
      /* deadline aborts the connection */
    } else {
      res.end("verified");
    }
  });
  server.on("secureConnection", (socket) =>
    resumed.push(socket.isSessionReused()),
  );
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const url = `https://localhost:${(server.address() as any).port}`;
  try {
    const transport = await createPinnedTransport(pin, {
      origin: url,
      ca: cert,
      maxBytes: 100,
    });
    assert.equal(await (await transport(url)).text(), "verified");
    for (const path of ["/large", "/length"])
      await assert.rejects(transport(url + path), /Response too large/);
    await assert.rejects(
      transport(url + "/redirect"),
      /Redirects are not allowed/,
    );
    await assert.rejects(
      transport(url + "/wait", { signal: AbortSignal.timeout(50) }),
    );
    const before = requests;
    const mismatch = await createPinnedTransport("00".repeat(32), {
      origin: url,
      ca: cert,
    });
    await assert.rejects(
      mismatch(url, {
        method: "POST",
        headers: { "X-Api-Key": "must-not-arrive" },
        body: "private",
      }),
      { code: "ERR_LIT_TLS_PIN_MISMATCH" },
    );
    assert.equal(
      requests,
      before,
      "bad TLS pin must reject before the HTTP request",
    );
    const untrusted = await createPinnedTransport(pin, { origin: url });
    await assert.rejects(untrusted(url), /self-signed/);
    assert.equal(requests, before);
    await assert.rejects(
      transport(url.replace("localhost", "127.0.0.1")),
      /origin differs/,
    );
    const wrongHost = url.replace("localhost", "127.0.0.1");
    const hostnameChecked = await createPinnedTransport(pin, {
      origin: wrongHost,
      ca: cert,
    });
    await assert.rejects(hostnameChecked(wrongHost), /IP|Host/);
    assert.equal(requests, before);
    assert.ok(resumed.length >= 4);
    assert.ok(
      resumed.every((value) => !value),
      "new connections must not resume TLS without the pin check",
    );
  } finally {
    server.closeAllConnections();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
});
