// Browsers cannot inspect peer certificates. The Node build replaces this
// module with sdk/tls.mjs; no Node imports or runtime detection enter browsers.
export async function peerCertificateSha256(
  _origin: string,
  _timeoutMs?: number,
): Promise<string | undefined> {
  return undefined;
}

/** Node builds replace this with the bounded TLS-key-pinned HTTPS transport. */
export async function createPinnedTransport(
  _pin: string,
  _options: { origin: string },
): Promise<typeof fetch> {
  throw new Error("Pinned HTTPS transport requires the Node SDK entry");
}
