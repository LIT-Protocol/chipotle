// Verify that the client's TLS stack negotiates a hybrid post-quantum key
// exchange group (e.g. X25519MLKEM768) before transmitting non-EC secrets
// (`externalSecret` or `fetchSecret`) in request bodies over HTTPS.
//
// Both `api2.chipotle.litprotocol.com` and `payments.litprotocol.com` support
// `X25519MLKEM768` opportunistically, but also accept classical X25519-only
// clients (such as Node 20/22 linked against OpenSSL 3.0). Without this check,
// a passive recorder who captures a classical TLS session could recover
// `externalSecret` / `fetchSecret` on Q-Day.

import tls from "node:tls";

const LOOPBACK_HOSTS = new Set(["127.0.0.1", "localhost", "::1"]);

/**
 * Probe the target HTTPS endpoint with Node's TLS stack and fail closed unless
 * the negotiated ephemeral group contains `MLKEM` (e.g. `X25519MLKEM768`).
 */
export async function assertHybridPqTls(rawUrl, { allowClassical = false } = {}) {
  if (!rawUrl || allowClassical) return { skipped: true };

  const parsed = new URL(rawUrl);
  if (LOOPBACK_HOSTS.has(parsed.hostname)) {
    return { skipped: true, loopback: true };
  }
  if (parsed.protocol !== "https:") {
    throw new Error(`Refusing to send non-EC secrets over non-HTTPS endpoint ${rawUrl}`);
  }

  const port = parsed.port ? Number(parsed.port) : 443;
  const info = await new Promise((resolve, reject) => {
    const socket = tls.connect(
      {
        host: parsed.hostname,
        port,
        servername: parsed.hostname,
        minVersion: "TLSv1.3",
      },
      () => {
        const ephemeral = socket.getEphemeralKeyInfo();
        const cipher = socket.getCipher();
        const protocol = socket.getProtocol();
        socket.end();
        resolve({ ephemeral, cipher, protocol });
      }
    );
    socket.setTimeout(8000, () => {
      socket.destroy(new Error(`TLS probe to ${parsed.host} timed out`));
    });
    socket.on("error", reject);
  });

  const groupName = info.ephemeral?.name || "unknown";
  if (!/MLKEM/i.test(groupName)) {
    throw new Error(
      `TLS handshake to ${parsed.origin} negotiated classical group '${groupName}' (${info.protocol}, ${info.cipher?.name || "unknown"}), NOT hybrid PQ (X25519MLKEM768). ` +
        `Upgrade to Node 24+ / OpenSSL 3.5+ before transmitting externalSecret or fetchSecret, ` +
        `or pass --allow-classical-tls only for non-production testing.`
    );
  }
  return {
    origin: parsed.origin,
    group: groupName,
    cipher: info.cipher?.name || "unknown",
    protocol: info.protocol,
  };
}
