// Minimal .env reader / upserter shared across the post-quantum-encryption scripts.
// Kept inline so this example folder is completely self-contained.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
export const ENV_PATH = path.join(__dirname, "..", ".env");
export const DATA_DIR = path.join(__dirname, "..", "data");

export function load() {
  if (!fs.existsSync(ENV_PATH)) return;
  for (const line of fs.readFileSync(ENV_PATH, "utf8").split("\n")) {
    const m = line.match(/^\s*([A-Z_][A-Z0-9_]*)\s*=\s*(.*?)\s*$/);
    if (!m) continue;
    if (!process.env[m[1]]) {
      process.env[m[1]] = m[2].replace(/^["']|["']$/g, "");
    }
  }
}

export function upsert(key, value) {
  const text = fs.existsSync(ENV_PATH) ? fs.readFileSync(ENV_PATH, "utf8") : "";
  const line = `${key}=${value}`;
  const re = new RegExp(`^${key}\\s*=.*$`, "m");
  let next;
  if (re.test(text)) {
    next = text.replace(re, line);
  } else {
    next =
      text.endsWith("\n") || text.length === 0
        ? text + line + "\n"
        : text + "\n" + line + "\n";
  }
  fs.writeFileSync(ENV_PATH, next);
  process.env[key] = value;
}

export function ensureDataDir() {
  fs.mkdirSync(DATA_DIR, { recursive: true });
}
