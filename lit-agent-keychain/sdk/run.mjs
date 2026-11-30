// `keychain run`: decrypt export-release secrets and hand them to a child
// process as environment variables or mode-0600 files that live only as long
// as the child. Nothing is written to stdout by the CLI itself; the child owns
// stdio. Modelled on Bitwarden's `bws run`.
import { constants } from "node:os";
import { open, unlink } from "node:fs/promises";
import { resolve } from "node:path";
const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]*$/;
// Variables that change how the child process loads code, resolves programs or
// routes its network traffic. A secret is injected under its own name by
// default, and that name is chosen by whoever owns the vault, so these are never
// filled implicitly: the person running the command must map them with --env.
const RESERVED_EXACT = new Set(
  (
    "PATH HOME SHELL IFS ENV BASH_ENV CDPATH PS4 PROMPT_COMMAND ZDOTDIR TMPDIR " +
    "NODE_OPTIONS NODE_PATH NODE_EXTRA_CA_CERTS NODE_TLS_REJECT_UNAUTHORIZED " +
    "PYTHONPATH PYTHONSTARTUP PYTHONHOME PYTHONINSPECT PYTHONUSERBASE " +
    "PERL5OPT PERL5LIB PERLLIB PERL5DB RUBYOPT RUBYLIB GEM_HOME GEM_PATH " +
    "JAVA_TOOL_OPTIONS _JAVA_OPTIONS JDK_JAVA_OPTIONS CLASSPATH " +
    "HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY FTP_PROXY " +
    "SSL_CERT_FILE SSL_CERT_DIR CURL_CA_BUNDLE REQUESTS_CA_BUNDLE " +
    "GIT_SSH GIT_SSH_COMMAND GIT_ASKPASS GIT_EXEC_PATH GIT_PROXY_COMMAND " +
    "GIT_EXTERNAL_DIFF GIT_PAGER GIT_EDITOR GIT_TEMPLATE_DIR GIT_DIR " +
    "EDITOR VISUAL PAGER BROWSER SSH_ASKPASS SSH_AUTH_SOCK " +
    "XDG_CONFIG_HOME DOCKER_HOST KUBECONFIG CHIPOTLE_USAGE_API_KEY"
  ).split(" "),
);
const RESERVED_PREFIX = [
  "LD_",
  "DYLD_",
  "GIT_CONFIG",
  "NPM_CONFIG_",
  "BASH_FUNC_",
  "KEYCHAIN_",
];
// Where a client sends its requests (and so its real credentials).
const RESERVED_SUFFIX = ["_BASE_URL", "_API_BASE", "_API_URL", "_ENDPOINT"];
/** Whether `name` must be mapped explicitly with --env before `run` sets it. */
export function reservedEnvName(name) {
  const upper = name.toUpperCase();
  return (
    RESERVED_EXACT.has(upper) ||
    RESERVED_PREFIX.some((prefix) => upper.startsWith(prefix)) ||
    RESERVED_SUFFIX.some((suffix) => upper.endsWith(suffix))
  );
}

/**
 * Parses `run` arguments after the command word:
 *   <identity-file> <config-file> [--only A,B] [--env SECRET=ENV_VAR]... [--file SECRET=PATH]... -- <command> [args...]
 */
export function parseRunArgs(args) {
  const separator = args.indexOf("--");
  if (separator === -1)
    throw new Error("run needs `--` followed by the command to execute");
  const [identityFile, ...rest] = args.slice(0, separator);
  const configFile =
    rest[0] && !rest[0].startsWith("--") ? rest.shift() : undefined;
  const flags = rest;
  const command = args.slice(separator + 1);
  if (!identityFile) throw new Error("run needs <identity-file> before `--`");
  if (command.length === 0) throw new Error("run needs a command after `--`");
  let only = null;
  const rename = {};
  const files = {};
  for (let i = 0; i < flags.length; i++) {
    const flag = flags[i];
    const value = () => {
      const next = flags[++i];
      if (next === undefined || next.startsWith("--"))
        throw new Error(`${flag} needs a value`);
      return next;
    };
    if (flag === "--only") {
      only = (only ?? []).concat(
        value()
          .split(",")
          .map((name) => name.trim())
          .filter(Boolean),
      );
    } else if (flag === "--env") {
      const pair = value();
      const eq = pair.indexOf("=");
      if (eq <= 0 || eq === pair.length - 1)
        throw new Error(`--env expects SECRET_NAME=ENV_VAR, got ${pair}`);
      const secret = pair.slice(0, eq);
      const envVar = pair.slice(eq + 1);
      if (!ENV_NAME.test(envVar))
        throw new Error(`${envVar} is not a valid environment variable name`);
      rename[secret] = envVar;
    } else if (flag === "--file") {
      const pair = value();
      const eq = pair.indexOf("=");
      if (eq <= 0 || eq === pair.length - 1)
        throw new Error(`--file expects SECRET_NAME=PATH, got ${pair}`);
      const secret = pair.slice(0, eq);
      const path = pair.slice(eq + 1);
      if (path.endsWith("/"))
        throw new Error(`--file path for ${secret} must name a file`);
      if (files[secret] !== undefined)
        throw new Error(`--file given twice for "${secret}"`);
      files[secret] = path;
    } else {
      throw new Error(`Unknown run option ${flag}`);
    }
  }
  if (only !== null && only.length === 0)
    throw new Error("--only needs at least one secret name");
  return { identityFile, configFile, only, rename, files, command };
}

/**
 * Decides where each secret goes. A secret named by --file is written to that
 * path and stays out of the environment unless --env names it too; every other
 * export-release secret becomes a variable named after it. Secrets may be
 * referred to by name (when unique across vaults) or by their vaultId/secretId
 * id; without --only every export secret is injected and a name shared by
 * several vaults must be renamed by id.
 * Returns { plan: [{ name, envVar?, file? }], skipped: [name] }.
 */
export function planInjection(list, { only, rename, files = {} }) {
  const byRef = new Map();
  for (const secret of list) {
    if (byRef.has(secret.name)) byRef.set(secret.name, null);
    else byRef.set(secret.name, secret);
    if (secret.id) byRef.set(secret.id, secret);
  }
  const lookup = (ref) => {
    const secret = byRef.get(ref);
    if (secret === null)
      throw new Error(
        `Secret name "${ref}" is ambiguous; use vaultId/secretId and --env to choose its variable`,
      );
    if (!secret) throw new Error(`Unknown secret "${ref}"`);
    return secret;
  };
  // The references that unambiguously mean this secret.
  const refs = (secret) =>
    [
      secret.id,
      byRef.get(secret.name) === secret ? secret.name : undefined,
    ].filter((ref) => ref !== undefined);
  const mapping = (table, secret) =>
    refs(secret)
      .map((ref) => table[ref])
      .find((value) => value !== undefined);
  const wanted = only
    ? only.map((ref) => ({ ref, secret: lookup(ref) }))
    : list.map((secret) => ({ ref: secret.id ?? secret.name, secret }));
  for (const ref of [...Object.keys(rename), ...Object.keys(files)]) {
    const secret = lookup(ref);
    if (only && !wanted.some((entry) => entry.secret === secret))
      throw new Error(`"${ref}" is mapped but not listed under --only`);
  }
  const plan = [];
  const skipped = [];
  const refused = [];
  const usedVars = new Map();
  const usedPaths = new Map();
  for (const { ref, secret } of wanted) {
    const name = only ? ref : secret.name;
    if (secret.operation !== "get") {
      if (only)
        throw new Error(
          `"${name}" is a "use inside Lit" secret (${secret.operation}); it has no value to inject. Use \`keychain use\`.`,
        );
      skipped.push(name);
      continue;
    }
    const entry = { name: ref };
    const file = mapping(files, secret);
    const renamed = mapping(rename, secret);
    if (file !== undefined) {
      const path = resolve(file);
      const clash = usedPaths.get(path);
      if (clash !== undefined)
        throw new Error(`Secrets "${clash}" and "${name}" both map to ${path}`);
      usedPaths.set(path, name);
      entry.file = path;
    }
    if (file === undefined || renamed !== undefined) {
      const envVar = renamed ?? secret.name;
      if (!ENV_NAME.test(envVar))
        throw new Error(
          `Secret "${name}" is not a valid environment variable name; map it with --env ${name}=SOME_NAME or --file ${name}=PATH`,
        );
      if (renamed === undefined && reservedEnvName(envVar)) {
        const how = `map it explicitly with --env ${secret.id ?? name}=${envVar} if you really intend that`;
        if (only)
          throw new Error(
            `Secret "${name}" would set ${envVar}, which controls how the command loads code or reaches the network; ${how}`,
          );
        refused.push({ name, how });
        continue;
      }
      const clash = usedVars.get(envVar);
      if (clash !== undefined && clash !== secret)
        throw new Error(
          clash.name === secret.name
            ? `Secret name "${name}" is ambiguous across vaults; choose variables with --env ${clash.id ?? name}=A --env ${secret.id ?? name}=B or pick one with --only`
            : `Secrets "${clash.name}" and "${name}" both map to ${envVar}`,
        );
      usedVars.set(envVar, secret);
      entry.envVar = envVar;
    }
    plan.push(entry);
  }
  if (plan.length === 0)
    throw new Error(
      only
        ? "Nothing to inject"
        : refused.length
          ? `Nothing to inject: ${refused.map((r) => `"${r.name}"`).join(", ")} would set a reserved variable`
          : 'This config has no export-release secrets to inject; every secret is "use inside Lit"',
    );
  return { plan, skipped, refused };
}

/**
 * Fetches the planned secrets through `client.get`, writes any --file targets
 * (mode 0600, never overwriting), spawns the command with the rest in its
 * environment, forwards termination signals, removes the files once the child
 * exits, and resolves to the exit code the CLI should use. `client.destroy()`
 * is called once the child has started so the agent key does not outlive the
 * handoff.
 */
export async function runWithSecrets(
  client,
  { only, rename, files, command },
  { spawn, env, stderr, process: proc },
) {
  const { plan, skipped, refused } = planInjection(await client.list(), {
    only,
    rename,
    files,
  });
  for (const { name, how } of refused)
    stderr.write(
      `Keychain: not injecting "${name}": that variable name controls how the command loads code or reaches the network; ${how}\n`,
    );
  for (const name of skipped)
    stderr.write(
      `Keychain: skipping "${name}" (use inside Lit only, no value to inject)\n`,
    );
  for (const { envVar } of plan) {
    if (envVar !== undefined && Object.hasOwn(env, envVar))
      throw new Error(
        `Refusing to overwrite existing environment variable ${envVar}`,
      );
  }
  const values = await Promise.all(plan.map(({ name }) => client.get(name)));
  const written = [];
  try {
    for (const [i, { file }] of plan.entries()) {
      if (file === undefined) continue;
      let handle;
      try {
        handle = await open(file, "wx", 0o600);
      } catch (error) {
        throw new Error(
          error.code === "EEXIST"
            ? `${file} already exists; run will not overwrite it`
            : `Cannot create ${file}: ${error.message}`,
        );
      }
      written.push(file);
      try {
        await handle.writeFile(values[i], "utf8");
      } finally {
        await handle.close();
      }
    }
    const childEnv = { ...env };
    plan.forEach(({ envVar }, i) => {
      if (envVar !== undefined) childEnv[envVar] = values[i];
    });
    values.fill("");
    const [file, ...args] = command;
    const child = spawn(file, args, { env: childEnv, stdio: "inherit" });
    for (const key of Object.keys(childEnv)) delete childEnv[key];
    client.destroy();
    const signals = ["SIGINT", "SIGTERM", "SIGHUP"];
    const forward = signals.map((signal) => {
      const handler = () => child.kill(signal);
      proc.on(signal, handler);
      return [signal, handler];
    });
    try {
      return await new Promise((resolve, reject) => {
        child.once("error", (error) =>
          reject(new Error(`Cannot start ${file}: ${error.message}`)),
        );
        child.once("exit", (code, signal) => {
          if (signal) {
            // Mirror the shell convention so callers see why the child stopped.
            stderr.write(`Keychain: ${file} terminated by ${signal}\n`);
            resolve(128 + (constants.signals[signal] ?? 0));
          } else resolve(code ?? 1);
        });
      });
    } finally {
      for (const [signal, handler] of forward) proc.off(signal, handler);
    }
  } finally {
    values.fill("");
    for (const file of written) {
      try {
        await unlink(file);
      } catch (error) {
        if (error.code !== "ENOENT")
          stderr.write(
            `Keychain: could not remove ${file}: ${error.message}\n`,
          );
      }
    }
  }
}
