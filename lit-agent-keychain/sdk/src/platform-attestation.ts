// SDK-only adapter; never imported by immutable action templates.
import {
  ATTESTED_ORIGINS,
  verifyAttestation,
  TLS_PIN_MISMATCH,
  type AttestationResult,
} from "@lit-protocol/core-sdk/attestation";
import { createPinnedTransport } from "./tls-runtime.ts";
import type { AttestationPolicy } from "../../protocol/attestation.ts";

export { TLS_PIN_MISMATCH };
export type { AttestationResult };
export const PLATFORM_POLICIES: Record<string, AttestationPolicy> =
  Object.fromEntries(
    Object.entries(ATTESTED_ORIGINS).map(([origin, policy]) => [
      origin,
      {
        appId: policy.appId,
        kmsContract: policy.kmsContract,
        rpcUrl: policy.rpcUrls![0],
        fallbackRpcUrls: [...policy.rpcUrls!.slice(1)],
      },
    ]),
  );

// Browser evidence, collateral and RPC responses are public but still bounded.
// Supplying this seam in Node would disable the verifier's TLS observation, so
// Node retains the verifier's own evidence transport and mandatory TLS binding.
export async function boundedEvidenceFetch(
  input: RequestInfo | URL,
  init: RequestInit = {},
  transport: typeof fetch = globalThis.fetch,
  maxBytes = 1024 * 1024,
): Promise<Response> {
  const response = await transport(input, {
    ...init,
    redirect: "error",
    credentials: "omit",
  });
  const reader = response.body?.getReader();
  if (!reader) return response;
  try {
    if (Number(response.headers.get("content-length")) > maxBytes)
      throw new Error("Attestation response too large");
    const chunks: Uint8Array[] = [];
    let size = 0;
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      size += value.byteLength;
      if (size > maxBytes) throw new Error("Attestation response too large");
      chunks.push(value);
    }
    const bytes = new Uint8Array(size);
    let offset = 0;
    for (const chunk of chunks) {
      bytes.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return new Response(bytes, {
      status: response.status,
      statusText: response.statusText,
      headers: response.headers,
    });
  } finally {
    await reader.cancel().catch(() => {});
    reader.releaseLock();
  }
}

// Dependency arguments are an internal test seam, not a client configuration.
export async function attestPlatform(
  origin: string,
  policy: AttestationPolicy,
  timeoutMs: number,
  implementation = { verifyAttestation, createPinnedTransport },
): Promise<{ report: AttestationResult; transport?: typeof fetch }> {
  const node =
    typeof process !== "undefined" && Boolean(process.versions?.node);
  const report = await implementation.verifyAttestation(origin, {
    appId: policy.appId,
    kmsContract: policy.kmsContract,
    rpcUrls: [policy.rpcUrl, ...(policy.fallbackRpcUrls ?? [])],
    tlsBinding: "require",
    timeoutMs,
    ...(node ? {} : { fetch: boundedEvidenceFetch }),
  });
  // Node must attest the TLS key and pin the connections carrying secrets.
  // Browsers cannot inspect peer keys and explicitly report that limitation.
  if (node) {
    if (report.tlsBinding !== "verified" || !report.tlsKeySha256)
      throw new Error(
        "Attestation: verified TLS binding is required in Node.js",
      );
    return {
      report,
      transport: await implementation.createPinnedTransport(
        report.tlsKeySha256,
        { origin },
      ),
    };
  }
  if (report.tlsBinding !== "unsupported")
    throw new Error("Attestation: unexpected browser TLS binding result");
  return { report };
}
