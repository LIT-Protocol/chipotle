// Node-only helper: observe the TLS certificate an origin presents so the SDK
// can bind it to the attested enclave (see protocol/attestation.ts step 5).
import { connect } from "node:tls";
import { createHash } from "node:crypto";

/** SHA-256 (hex) of the DER leaf certificate served by `origin`, or undefined for http. */
export function peerCertificateSha256(origin, timeoutMs = 10000) {
  const url = new URL(origin);
  if (url.protocol !== "https:") return Promise.resolve(undefined);
  return new Promise((resolve, reject) => {
    const socket = connect({
      host: url.hostname,
      port: Number(url.port || 443),
      servername: url.hostname,
      ALPNProtocols: ["http/1.1"],
    });
    const timer = setTimeout(() => {
      socket.destroy();
      reject(new Error("Attestation: TLS handshake timed out"));
    }, timeoutMs);
    socket.once("secureConnect", () => {
      clearTimeout(timer);
      const cert = socket.getPeerCertificate();
      const authorized = socket.authorized;
      socket.end();
      if (!authorized || !cert?.raw)
        return reject(new Error("Attestation: TLS certificate not trusted"));
      resolve(createHash("sha256").update(cert.raw).digest("hex"));
    });
    socket.once("error", (error) => {
      clearTimeout(timer);
      reject(error);
    });
  });
}

/** Bounded HTTPS transport pinned to the attested leaf SPKI, not a prior connection. */
export async function createPinnedTransport(
  pin,
  { origin, ca, maxBytes = 1024 * 1024 },
) {
  if (!/^[0-9a-f]{64}$/.test(pin)) throw new Error("Invalid attested TLS key");
  const [{ Agent, request }, { checkServerIdentity }, { X509Certificate }] =
    await Promise.all([
      import("node:https"),
      import("node:tls"),
      import("node:crypto"),
    ]);
  const expectedOrigin = new URL(origin).origin;
  const agent = new Agent({
    keepAlive: true,
    // TLS resumption can skip checkServerIdentity; every new connection must
    // authenticate the attested SPKI, while existing verified sockets may reuse.
    maxCachedSessions: 0,
    ...(ca ? { ca } : {}),
    rejectUnauthorized: true,
    checkServerIdentity(host, cert) {
      const error = checkServerIdentity(host, cert);
      if (error) return error;
      const actual = createHash("sha256")
        .update(
          new X509Certificate(cert.raw).publicKey.export({
            type: "spki",
            format: "der",
          }),
        )
        .digest("hex");
      if (actual !== pin) {
        const mismatch = new Error(
          "The TLS key on this connection is not the attested one",
        );
        mismatch.code = "ERR_LIT_TLS_PIN_MISMATCH";
        return mismatch;
      }
    },
  });
  return (input, init = {}) =>
    new Promise((resolve, reject) => {
      const url = new URL(String(input));
      if (url.protocol !== "https:")
        return reject(new Error("Pinned requests require HTTPS"));
      if (url.origin !== expectedOrigin || url.username || url.password)
        return reject(
          new Error("Pinned request origin differs from the attested origin"),
        );
      if (
        init.body !== undefined &&
        init.body !== null &&
        typeof init.body !== "string"
      )
        return reject(new Error("Pinned requests require a string body"));
      if (init.signal?.aborted) return reject(init.signal.reason);
      const headers = Object.fromEntries(new Headers(init.headers).entries());
      const req = request(
        url,
        { method: init.method ?? "GET", headers, agent },
        (res) => {
          const fail = (error) => {
            reject(error);
            res.destroy();
            req.destroy();
          };
          if (res.statusCode >= 300 && res.statusCode < 400)
            return fail(new Error("Redirects are not allowed"));
          if (Number(res.headers["content-length"]) > maxBytes)
            return fail(new Error("Response too large"));
          let size = 0;
          const chunks = [];
          res.on("data", (chunk) => {
            size += chunk.length;
            if (size > maxBytes) return fail(new Error("Response too large"));
            chunks.push(chunk);
          });
          res.on("error", reject);
          res.on("aborted", () => reject(new Error("Response interrupted")));
          res.on("end", () => {
            const responseHeaders = new Headers();
            for (const [key, value] of Object.entries(res.headers)) {
              for (const part of Array.isArray(value)
                ? value
                : value === undefined
                  ? []
                  : [value])
                responseHeaders.append(key, part);
            }
            try {
              const noBody =
                [204, 205, 304].includes(res.statusCode) ||
                init.method === "HEAD";
              resolve(
                new Response(noBody ? null : Buffer.concat(chunks), {
                  status: res.statusCode,
                  headers: responseHeaders,
                }),
              );
            } catch (error) {
              reject(error);
            }
          });
        },
      );
      const abort = () =>
        req.destroy(init.signal.reason ?? new Error("Request aborted"));
      init.signal?.addEventListener("abort", abort, { once: true });
      req.on("close", () => init.signal?.removeEventListener("abort", abort));
      req.on("error", reject);
      req.end(init.body ?? undefined);
    });
}
