import { createAnalytics } from "./analytics.js";
import { digest } from "../../protocol/crypto.ts";
import type { Owner } from "../../protocol/schema.ts";

const transport = createAnalytics("keychain");
const CONSENT = "keychain-analytics-consent";
export function analyticsAllowed(): boolean {
  try {
    return localStorage.getItem(CONSENT) === "yes";
  } catch {
    return false;
  }
}
export function setAnalyticsAllowed(allowed: boolean) {
  try {
    localStorage.setItem(CONSENT, allowed ? "yes" : "no");
  } catch {
    /* Optional storage. */
  }
  if (!allowed) {
    transport.reset();
    document.cookie =
      "lit_analytics_v1=; Domain=litprotocol.com; Path=/; Max-Age=0; SameSite=Lax; Secure";
  }
}
export const analytics: ReturnType<typeof createAnalytics> = {
  capture: (...args) => {
    if (analyticsAllowed()) transport.capture(...args);
  },
  page: (...args) => {
    if (analyticsAllowed()) transport.page(...args);
  },
  identify: (...args) => {
    if (analyticsAllowed()) transport.identify(...args);
  },
  group: (...args) => {
    if (analyticsAllowed()) transport.group(...args);
  },
  reset: () => {
    if (analyticsAllowed()) transport.reset();
  },
};

export function trackKeychainSession(
  owner: Owner,
  vaultId: string,
  resumed = false,
) {
  // Use the credential that actually signed in, not the vault's root owner:
  // recovery credentials can belong to different people.
  const id =
    owner.kind === "wallet"
      ? `wallet:${owner.address.toLowerCase()}`
      : `keychain-owner:${digest(owner)}`;
  analytics.identify(id);
  analytics.group(`keychain:${vaultId}`);
  analytics.capture(resumed ? "session_resumed" : "login_completed", {
    method: owner.kind,
  });
}

export const OPERATIONS: Record<string, string> = {
  "Verifying owner authorization…": "login",
  "Creating a passkey…": "passkey_create",
  "Finding your passkey…": "passkey_login",
  "Encrypting and approving secret…": "secret_create",
  "Deleting secret…": "secret_delete",
  "Encrypting a new version…": "secret_rotate",
  "Approving agent…": "agent_approve",
  "Approving agents…": "agent_approve",
  "Revoking agent…": "agent_revoke",
  "Updating policy…": "policy_update",
  "Renewing permissions…": "policy_renew",
  "Opening secure checkout…": "checkout",
  "Opening billing management…": "billing_portal",
};
