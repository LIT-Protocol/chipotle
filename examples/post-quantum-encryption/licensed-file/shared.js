// Shared by the local client and the pinned Action. Keep this module free of
// imports so build.js can include the same functions in the Action source.
export function validateFileEnvelope(c, version, algorithm) {
  const fields = ["v", "alg", "keyId", "context", "kemCt", "iv", "ct"];
  const keys = c && typeof c === "object" ? Object.keys(c) : [];
  if (keys.length !== fields.length || !fields.every((k) => keys.includes(k))) {
    throw new Error("Expected exactly seven file envelope fields");
  }
  const isAddress = (s) => typeof s === "string" && /^0x[0-9a-f]{40}$/.test(s);
  if (
    c.v !== version || c.alg !== algorithm ||
    typeof c.keyId !== "string" || !/^[0-9a-f]{32}$/.test(c.keyId) ||
    c.context?.domain !== "lit-pq/licensed-file/v1" ||
    !Number.isSafeInteger(c.context.chainId) || c.context.chainId <= 0 ||
    !isAddress(c.context.contract) || !isAddress(c.context.pkpId) ||
    typeof c.context.fileHash !== "string" || !/^[0-9a-f]{64}$/.test(c.context.fileHash) ||
    typeof c.kemCt !== "string" || typeof c.iv !== "string" || typeof c.ct !== "string" ||
    atob(c.kemCt).length !== 1120 || // X-Wing encapsulation
    atob(c.iv).length !== 12 || atob(c.ct).length !== 32 + 16 // DEK + GCM tag
  ) throw new Error("Invalid file envelope");
}
