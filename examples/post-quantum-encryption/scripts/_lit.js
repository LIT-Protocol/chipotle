// Execute the pqVault Lit Action against Chipotle /core/v1/lit_action
// and unwrap the { response, logs, has_error } envelope.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const ACTION_FILE = path.join(__dirname, "..", "action", "pqVault.js");

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function runActionOnce(jsParams, { codeOverride = null } = {}) {
  const {
    LIT_API_BASE = "https://api2.chipotle.litprotocol.com",
    LIT_USAGE_API_KEY,
  } = process.env;

  if (!LIT_USAGE_API_KEY) {
    throw new Error("LIT_USAGE_API_KEY is required (run `npm run setup` first)");
  }

  const code = codeOverride ?? fs.readFileSync(ACTION_FILE, "utf8");
  const res = await fetch(`${LIT_API_BASE}/core/v1/lit_action`, {
    method: "POST",
    headers: {
      "X-Api-Key": LIT_USAGE_API_KEY,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ code, js_params: jsParams }),
  });

  const envelope = await res.json();
  if (!res.ok) {
    throw new Error(`lit_action -> ${res.status}: ${JSON.stringify(envelope)}`);
  }
  if (envelope.has_error) {
    throw new Error(`action errored: ${envelope.logs || JSON.stringify(envelope)}`);
  }
  return envelope.response;
}

export async function runAction(jsParams, { retries = 0, delayMs = 2500, codeOverride = null } = {}) {
  let lastErr;
  for (let attempt = 0; attempt <= retries; attempt++) {
    try {
      return await runActionOnce(jsParams, { codeOverride });
    } catch (err) {
      lastErr = err;
      if (attempt < retries) {
        console.log(
          `  ...action not ready yet (attempt ${attempt + 1}/${retries + 1}), retrying in ${delayMs}ms`
        );
        await sleep(delayMs);
      }
    }
  }
  throw lastErr;
}
