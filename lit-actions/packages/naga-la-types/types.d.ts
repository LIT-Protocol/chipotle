export declare namespace Lit {
  export namespace Actions {
    /**
     * Set the response returned to the client
     * @name Lit.Actions.setResponse
     * @function setResponse
     * @param {Object} params
     * @param {*} params.response The response to send to the client. If this is not a string, it will be JSON-encoded before being sent. A value of undefined is encoded as null.
     */
    function setResponse({ response }: { response: any }): any;
    /**
     * Decrypt data using AES with a symmetric key
     * @name Lit.Actions.Decrypt
     * @function Decrypt
     * @param {Object} params
     * @param {string} params.pkpId The ID of the PKP
     * @param {string} params.ciphertext The ciphertext to decrypt
     * @returns {Promise<string>} The decrypted plaintext
     */
    function Decrypt({
      pkpId,
      ciphertext,
    }: {
      pkpId: string;
      ciphertext: string;
    }): Promise<string>;
    /**
     * @name Lit.Actions.Encrypt
     * @function Encrypt
     * @param {Object} params
     * @param {string} params.pkpId The ID of the PKP
     * @param {string} params.message The message to encrypt
     * @returns {Promise<string>} The ciphertext
     */
    function Encrypt({
      pkpId,
      message,
    }: {
      pkpId: string;
      message: string;
    }): Promise<string>;
    /**
     * Get the private key for a PKP wallet
     * @name Lit.Actions.getPrivateKey
     * @function getPrivateKey
     * @param {Object} params
     * @param {string} params.pkpId The ID of the PKP
     * @returns {Promise<string>} The private key secret
     */
    function getPrivateKey({ pkpId }: { pkpId: string }): Promise<string>;
    /**
     * Get the private key for the currently executing Lit Action. The key is a
     * secp256k1 scalar deterministically derived by the TEE's KMS from this
     * action's IPFS CID, so it is stable across executions and changes if any
     * byte of the source changes. No PKP or group permission is required.
     * Returned as 0x-prefixed hex.
     * @name Lit.Actions.getLitActionPrivateKey
     * @function getLitActionPrivateKey
     * @returns {Promise<string>} The private key secret, 0x-prefixed hex
     */
    function getLitActionPrivateKey(): Promise<string>;
    /**
     * Derive a secret that only this Lit Action can derive. The TEE binds it to
     * this action's IPFS CID and to `context`, so another action, or this action
     * with another context, gets an unrelated secret. The same action, context,
     * length and key epochs always give the same bytes.
     *
     * `context` separates secrets from each other. It is not access control: any
     * caller that can run this action can pass any context, so the action must
     * check who is asking before it uses or returns anything derived from it.
     *
     * The secret belongs to the code, not to an account: any account that runs
     * this action with the same context gets the same secret, and it outlives
     * the account that first used it.
     *
     * Unlike `getLitActionPrivateKey`, the secret has no public key, and it does
     * not descend from a key that has one. It is available only when the
     * deployment's key root supports that, and fails otherwise.
     *
     * Store `rootEpoch` and `appEpoch` next to whatever you encrypt, and pass them
     * back to derive the same secret after a key rotation. While a rotation rolls
     * out, replicas can be at different epochs: a call without epochs is not
     * stable across them, and a call that names a new epoch can fail on a replica
     * that has not restarted yet.
     * Counts toward the per-execution key-operation limit.
     * @name Lit.Actions.deriveSecret
     * @function deriveSecret
     * @param {Object} params
     * @param {Uint8Array} params.context Domain-separation bytes, at most 1024. Encode structured values canonically.
     * @param {number} params.length Length of the secret in bytes, 16 to 64
     * @param {number} [params.rootEpoch] Key root epoch to derive under; defaults to the current one
     * @param {number} [params.appEpoch] App key epoch to derive under; defaults to the current one
     * @returns {Promise<{secret: Uint8Array, rootEpoch: number, appEpoch: number}>} The secret and the epochs it was derived under
     */
    function deriveSecret({
      context,
      length,
      rootEpoch,
      appEpoch,
    }?: {
      context: Uint8Array;
      length: number;
      rootEpoch?: number;
      appEpoch?: number;
    }): Promise<{
      secret: Uint8Array;
      rootEpoch: number;
      appEpoch: number;
    }>;
    /**
     * Get the public key for a Lit Action by IPFS ID. Works for any CID with no
     * group permission (the key is public). Use it to verify signatures or
     * receipts produced by another action. Returned as 0x-prefixed SEC1 hex.
     * Counts toward the per-execution key-operation limit.
     * @name Lit.Actions.getLitActionPublicKey
     * @function getLitActionPublicKey
     * @param {Object} params
     * @param {string} params.ipfsId The IPFS ID of the Lit Action
     * @returns {Promise<string>} The public key
     */
    function getLitActionPublicKey({
      ipfsId,
    }: {
      ipfsId: string;
    }): Promise<string>;
    /**
     * Get the EVM wallet address for a Lit Action by IPFS ID. Works for any CID
     * with no group permission. Counts toward the per-execution key-operation limit.
     * @name Lit.Actions.getLitActionWalletAddress
     * @function getLitActionWalletAddress
     * @param {Object} params
     * @param {string} params.ipfsId The IPFS ID of the Lit Action
     * @returns {Promise<string>} The wallet address
     */
    function getLitActionWalletAddress({
      ipfsId,
    }: {
      ipfsId: string;
    }): Promise<string>;
    /**
     * Log and return details of all modules imported by this Lit Action.
     * Returns an array of objects with the resolved CDN URL and SHA-384 integrity
     * hash for each imported module. The details are also written to the action's
     * console log via the print opCode.
     * @name Lit.Actions.showImportDetails
     * @function showImportDetails
     * @returns {Array<{url: string, hash: string}>} Array of imported module details
     */
    function showImportDetails(): Array<{
      url: string;
      hash: string;
    }>;
    /**
     * Outbound HTTP that can egress through a per-request authenticated proxy, so a
     * Lit Action can reach a venue (e.g. Binance) from a chosen non-US IP even
     * though the enclave's own egress is geo-blocked. For an `https://` URL, TLS to
     * the destination is end-to-end through the proxy's CONNECT tunnel and the proxy
     * sees only host:port, never your credentials or payloads. A plain `http://` URL
     * goes through the proxy in cleartext, so always use `https://` for anything
     * sensitive. Redirects are NOT followed - a 3xx is returned to you as-is so a
     * redirect can't replay your headers/body to another host. Counts against the
     * same per-action fetch quota as the global `fetch`. The response body is
     * decoded as UTF-8 text (use it for JSON/text APIs); a binary response would be
     * corrupted, so this is text-only.
     * @name Lit.Actions.proxiedFetch
     * @function proxiedFetch
     * @param {Object} params
     * @param {string} params.url The absolute URL to request.
     * @param {string} [params.method] HTTP method (default "GET").
     * @param {Object|Array<[string,string]>} [params.headers] Request headers.
     * @param {string} [params.body] Request body.
     * @param {string} [params.proxy] Proxy URL `http(s)://[user:pass@]host:port`. Omit (or pass null) for a deliberate direct request; a supplied-but-empty value is rejected so a misconfigured proxy can't silently egress direct.
     * @returns {Promise<{status:number, ok:boolean, headers:Object, text:()=>Promise<string>, json:()=>Promise<any>}>}
     */
    function proxiedFetch({
      url,
      method,
      headers,
      body,
      proxy,
    }?: {
      url: string;
      method?: string;
      headers?: any | Array<[string, string]>;
      body?: string;
      proxy?: string;
    }): Promise<{
      status: number;
      ok: boolean;
      headers: any;
      text: () => Promise<string>;
      json: () => Promise<any>;
    }>;
  }

  export namespace Auth {
    /**
     * Stack of action IPFS IDs tracking the call hierarchy.
     * When a parent action calls a child action, the child's IPFS ID is pushed onto this stack.
     * @type {Array<string>}
     */
    const actionIpfsIdStack: Array<string>;

    /**
     * The address from the authentication signature.
     * @type {string | null}
     */
    const authSigAddress: string | null;

    /**
     * Array of authentication method contexts.
     * @type {Array<{
     *   userId: string;
     *   appId: string;
     *   authMethodType: number;
     *   lastRetrievedAt: string;
     *   expiration: number;
     *   usedForSignSessionKeyRequest: boolean;
     * }>}
     */
    const authMethodContexts: {
      userId: string;
      appId: string;
      authMethodType: number;
      lastRetrievedAt: string;
      expiration: number;
      usedForSignSessionKeyRequest: boolean;
    }[];

    /**
     * Array of resources from the SIWE message or session signature.
     * @type {Array<string>}
     */
    const resources: Array<string>;

    /**
     * Custom authentication resource string.
     * The template literal type represents a string of the form: "\"\(true,)\\""
     * Example: "\"\(true,exampleValue)\\""
     * @type {string | `"\\(true,${string})\\"`}
     */
    const customAuthResource: string | `"\\(true,${string})\\"`;
  }
}

/**
 * Global reference to Lit.Actions namespace for convenience.
 * This is identical to using Lit.Actions.
 */
declare const LitActions: typeof Lit.Actions;

/**
 * Global reference to Lit.Auth namespace for convenience.
 * This is identical to using Lit.Auth.
 */
declare const LitAuth: typeof Lit.Auth;

/**
 * The ethers.js v5 library for interacting with Ethereum and other EVM chains.
 * Includes utilities for wallets, contracts, providers, and cryptographic operations.
 * See https://docs.ethers.io/v5/ for full documentation.
 *
 * For full type definitions, install: npm install --save-dev ethers@5
 * Then import types with: import type { ethers } from 'ethers';
 */
declare const ethers: typeof import("ethers");

/**
 * The jsonwebtoken library for JWT encoding, decoding, and verification.
 * See https://github.com/auth0/node-jsonwebtoken for full documentation.
 */
declare const jwt: {
  decode: (token: string, options?: any) => any;
  verify: (
    token: string,
    secretOrPublicKey: string | Buffer,
    options?: any,
  ) => any;
  sign: (
    payload: string | object | Buffer,
    secretOrPrivateKey: string | Buffer,
    options?: any,
  ) => string;
};
