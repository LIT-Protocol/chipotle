#!/usr/bin/env python3
"""Offline deployment contracts; requires PyYAML, Node.js and Docker Compose v2.

Run: python3 scripts/test-phala-deployment-env.py
No Phala calls, Docker daemon, credentials or running containers are needed.
"""

import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[1]
KEY = "NEW_ACCOUNT_RATE_LIMIT_ENABLED"


def workflow_runs(filename):
    workflow = yaml.safe_load((ROOT / ".github/workflows" / filename).read_text())
    return "\n".join(
        step["run"]
        for job in workflow["jobs"].values()
        for step in job.get("steps", [])
        if "run" in step
    )


def workflow_step(filename, job_name, step_name):
    workflow = yaml.safe_load((ROOT / ".github/workflows" / filename).read_text())
    for step in workflow["jobs"][job_name].get("steps", []):
        if step.get("name") == step_name:
            return step
    raise AssertionError(f"Missing step {step_name!r} in {filename}:{job_name}")


def extract(pattern, text):
    match = re.search(pattern, text, re.DOTALL)
    if not match:
        raise AssertionError(f"Missing deployment configuration matching {pattern}")
    return match.group(1)


class PhalaDeploymentEnvTests(unittest.TestCase):
    def test_compose_forwards_with_enabled_default(self):
        text = (ROOT / "docker-compose.phala.yml").read_text()
        env = yaml.safe_load(text)["services"]["lit-api-server"]["environment"]
        self.assertEqual(env.get(KEY), "${NEW_ACCOUNT_RATE_LIMIT_ENABLED:-true}")
        self.assertRegex(text, rf'{KEY}: "\$\{{{KEY}:-true\}}"')

    def test_compose_renders_unset_empty_and_explicit_values(self):
        text = (ROOT / "docker-compose.phala.yml").read_text()
        # Isolate from the caller's environment and any repository .env file.
        env = {"PATH": os.environ["PATH"], "HOME": "/nonexistent"}
        env.update({key: "unused" for key in re.findall(r"\$\{(\w+)", text)})
        for key in list(env):
            if key.startswith("DOCKER_IMAGE_"):
                env[key] = "example.invalid/offline-test:latest"
        with tempfile.TemporaryDirectory() as directory:
            compose = Path(directory) / "compose.yml"
            compose.write_text(text)
            for value, expected in [(None, "true"), ("", "true"), ("false", "false"), ("true", "true")]:
                with self.subTest(value=value):
                    env.pop(KEY, None)
                    if value is not None:
                        env[KEY] = value
                    result = subprocess.run(
                        ["docker", "compose", "--env-file", "/dev/null", "-f", str(compose),
                         "config", "--format", "json"],
                        cwd=directory, env=env, check=True, capture_output=True, text=True,
                    )
                    rendered = json.loads(result.stdout)["services"]["lit-api-server"]["environment"]
                    self.assertEqual(rendered.get(KEY), expected)

    def assert_cli_disabled(self, filename, command):
        runs = workflow_runs(filename)
        # Inspect the actual continued command, not a comment or step env block.
        command_text = extract(rf"(?m)^\s*({re.escape(command)}\b[^\n]*)", runs.replace("\\\n", " "))
        command_text = re.sub(r"\$\{\{.*?\}\}", "workflow-input", command_text)
        tokens = shlex.split(command_text)
        values = [tokens[i + 1] for i, token in enumerate(tokens[:-1]) if token == "-e"]
        self.assertEqual([value for value in values if value.startswith(KEY + "=")], [KEY + "=false"])

    def test_next_deploy_disables_limit(self):
        self.assert_cli_disabled("deploy-staging-lane.yml", "phala deploy")

    def test_manual_env_update_disables_limit(self):
        self.assert_cli_disabled("manual_phala-envs-update.yml", "phala envs update")

    def production_envs(self):
        runs = workflow_runs("deploy-prod-lane-propose.yml")
        expression = extract(r"const envs = (\[.*?\]);", runs)
        # Evaluate only the array in an isolated JS context with empty envs.
        # Never run the workflow or import the Phala SDK.
        result = subprocess.run(
            ["node", "-e", 'const vm = require("node:vm"); '
             'const fs = require("node:fs"); '
             'console.log(JSON.stringify(vm.runInNewContext(fs.readFileSync(0, "utf8"), '
             '{process: {env: {}}})));'],
            input=expression, check=True, capture_output=True, text=True,
        )
        return json.loads(result.stdout)

    def test_production_encrypts_literal_string_false(self):
        envs = self.production_envs()
        self.assertEqual([entry for entry in envs if entry["key"] == KEY], [{"key": KEY, "value": "false"}])

    def test_production_env_lists_match_without_duplicates(self):
        propose = workflow_runs("deploy-prod-lane-propose.yml")
        execute = workflow_runs("deploy-prod-2-execute-manual.yml")
        allowed = json.loads(extract(r"allowed_envs:\s*(\[.*?\])", propose))
        committed = json.loads(extract(r"ENV_KEYS='(\[.*?\])'", execute))
        encrypted = [entry["key"] for entry in self.production_envs()]
        for keys in (allowed, committed, encrypted):
            self.assertIn(KEY, keys)
            self.assertEqual(len(keys), len(set(keys)), "Duplicate environment key")
        self.assertEqual(set(allowed), set(encrypted))
        self.assertEqual(set(committed), set(encrypted))

    def test_production_provisions_and_commits_environment_changes(self):
        # Evaluate the actual jq payloads: matching key lists alone is not
        # sufficient if provisioning silently preserves the previous list.
        for filename, output in [
            ("deploy-prod-lane-propose.yml", "PROVISION_FILE"),
            ("deploy-prod-2-execute-manual.yml", "COMMIT_PAYLOAD"),
        ]:
            with self.subTest(workflow=filename):
                runs = workflow_runs(filename)
                payload = extract(r"'(\{[^']*\})' > \"\$" + output + r'"', runs)
                result = subprocess.run(
                    ["jq", "-n", "--arg", "dc", "test compose",
                     "--arg", "hash", "test hash", "--arg", "env", "test ciphertext",
                     "--argjson", "keys", "[]", payload],
                    check=True, capture_output=True, text=True,
                )
                self.assertIs(json.loads(result.stdout).get("update_env_vars"), True)


class PhalaFinalityWaitTests(unittest.TestCase):
    OLD_HASH = "a" * 64
    NEW_HASH = "b" * 64
    APP_ADDR = "0x" + "1" * 40

    def make_env_bin(self, root, phala_script):
        for command in ("cat", "jq", "tr", "tee", "mktemp", "rm"):
            target = shutil.which(command)
            self.assertIsNotNone(target, f"{command} is required")
            (root / command).symlink_to(target)
        (root / "python3").symlink_to(sys.executable)
        sleep_stub = root / "sleep"
        sleep_stub.write_text("#!/bin/bash\nexit 0\n")
        sleep_stub.chmod(0o755)
        phala = root / "phala"
        phala.write_text("#!/bin/bash\n" + phala_script)
        phala.chmod(0o755)

    def test_staging_uses_phala_1_3_1_and_waits_for_finality(self):
        workflow = yaml.safe_load((ROOT / ".github/workflows/deploy-staging-lane.yml").read_text())
        runs = workflow_runs("deploy-staging-lane.yml")
        self.assertNotIn("phala@1.2.8", runs)
        self.assertIn("phala@1.3.1", runs)
        for job_name, job in workflow["jobs"].items():
            for step in job.get("steps", []):
                if step.get("uses", "").startswith("actions/setup-node@"):
                    node_major = int(str(step.get("with", {}).get("node-version", "0")).split(".")[0])
                    self.assertGreaterEqual(node_major, 22, f"{job_name} installs phala@1.3.1 and requires Node >= 22")
        command_text = extract(r"(?m)^\s*(phala deploy\b[^\n]*)", runs.replace("\\\n", " "))
        tokens = shlex.split(re.sub(r"\$\{\{.*?\}\}", "workflow-input", command_text))
        self.assertIn("--wait", tokens)
        self.assertIn("--json", tokens)

        deploy_step = workflow_step("deploy-staging-lane.yml", "deploy", "Deploy to Phala Cloud")
        self.assertEqual(deploy_step.get("id"), "deploy")

        for filename, job, step_name, expected_expr in [
            (
                "deploy-staging-lane.yml",
                "deploy",
                "Wait for the compose hash approval to be finalized",
                "${{ steps.deploy.outputs.compose_hash }}",
            ),
            (
                "deploy-staging-lane.yml",
                "deploy",
                "Start updated CVM if stopped",
                "${{ steps.deploy.outputs.compose_hash }}",
            ),
            (
                "deploy-prod-2-execute-manual.yml",
                "commit-deploy",
                "Start updated CVM if stopped",
                "${{ needs.download-context.outputs.compose_hash }}",
            ),
        ]:
            with self.subTest(workflow=filename, step=step_name):
                step = workflow_step(filename, job, step_name)
                self.assertEqual(step.get("env", {}).get("EXPECTED_COMPOSE_HASH"), expected_expr)
                self.assertNotIn("${{", step["run"])

    def test_staging_deploy_step_parses_json_and_rejects_untracked_updates(self):
        step = workflow_step("deploy-staging-lane.yml", "deploy", "Deploy to Phala Cloud")
        cases = [
            (
                "completed_with_hash",
                json.dumps({"success": True, "status": "completed", "compose_hash": "0x" + self.NEW_HASH.upper()}),
                0,
                f"compose_hash={self.NEW_HASH}\n",
            ),
            (
                "completed_without_hash",
                json.dumps({"success": True, "vm_uuid": "uuid-1"}),
                0,
                "compose_hash=\n",
            ),
            (
                "untracked_in_progress",
                json.dumps({"success": True, "status": "in_progress", "tracking": "untracked", "compose_hash": self.NEW_HASH}),
                1,
                "",
            ),
            (
                "no_json",
                "plain text output only",
                1,
                "",
            ),
        ]
        for label, stdout_payload, expected_rc, expected_output in cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                self.make_env_bin(root, 'printf "%s\\n" "$STUB_STDOUT"\n')
                output = root / "github_output"
                env = {
                    "PATH": str(root),
                    "GITHUB_OUTPUT": str(output),
                    "STUB_STDOUT": stdout_payload,
                    "TARGET_CVM": "staging-cvm",
                    "PHALA_PRIVATE_KEY": "0xdeadbeef",
                    "STRIPE_SECRET_KEY": "sk",
                    "STRIPE_PUBLISHABLE_KEY": "pk",
                    "GCP_SERVICE_ACCOUNT_JSON": "{}",
                    "GCP_PROJECT_ID": "proj",
                    "BASE_CHAIN_RPC": "https://rpc.example",
                    "DOMAIN": "test2.example.com",
                    "CERTBOT_AWS_ACCESS_KEY_ID": "ak",
                    "CERTBOT_AWS_SECRET_ACCESS_KEY": "sk",
                    "CERTBOT_AWS_ROLE_ARN": "arn",
                    "CERTBOT_AWS_REGION": "us-east-1",
                    "LIT_INTERNAL_SHARED_SECRET": "sec",
                    "LIT_PAYER_SHARD": "",
                    "LIT_PEER_BASE_URLS": "",
                    "LIT_ORIGIN_SUNSET": "",
                    "LIT_ORIGIN_SUCCESSOR_URL": "",
                }
                result = subprocess.run(
                    ["/bin/bash", "-c", step["run"]],
                    cwd=root, env=env, capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(result.returncode, expected_rc, result.stdout + result.stderr)
                actual_output = output.read_text() if output.exists() else ""
                self.assertEqual(actual_output, expected_output)

    def test_staging_finality_step_waits_for_expected_hash_and_settled_state(self):
        step = workflow_step("deploy-staging-lane.yml", "deploy", "Wait for the compose hash approval to be finalized")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            # Stub scripts/compose-hash-final.py to record the arguments it receives.
            scripts_dir = root / "scripts"
            scripts_dir.mkdir()
            final_args = root / "final_args.json"
            (scripts_dir / "compose-hash-final.py").write_text(
                "import json, os, sys\n"
                "open(os.environ['FINAL_ARGS'], 'w').write(json.dumps(sys.argv[1:]))\n"
            )
            responses = [
                {"kms_info": {"dstack_app_address": self.APP_ADDR}, "compose_hash": self.OLD_HASH, "in_progress": True},
                {"kms_info": {"dstack_app_address": self.APP_ADDR}, "compose_hash": self.OLD_HASH, "in_progress": False},
                {"kms_info": {"dstack_app_address": self.APP_ADDR}, "compose_hash": self.NEW_HASH, "in_progress": False},
            ]
            (root / "responses.json").write_text(json.dumps(responses))
            self.make_env_bin(
                root,
                'count=0; [ -f "$COUNT_FILE" ] && count=$(cat "$COUNT_FILE")\n'
                'echo $((count + 1)) > "$COUNT_FILE"\n'
                'python3 -c "import json,sys; d=json.load(open(sys.argv[1])); i=min(int(sys.argv[2]), len(d)-1); print(json.dumps(d[i]))" "$RESPONSES" "$count"\n',
            )
            env = {
                "PATH": str(root),
                "PHALA_APP_NAME": "staging-cvm",
                "EXPECTED_COMPOSE_HASH": "0x" + self.NEW_HASH.upper(),
                "RESPONSES": str(root / "responses.json"),
                "COUNT_FILE": str(root / "count"),
                "FINAL_ARGS": str(final_args),
            }
            result = subprocess.run(
                ["/bin/bash", "-c", step["run"]],
                cwd=root, env=env, capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(json.loads(final_args.read_text()), [self.APP_ADDR, self.NEW_HASH])
            self.assertEqual((root / "count").read_text().strip(), "3")

        with self.subTest(case="never_settles"), tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            scripts_dir = root / "scripts"
            scripts_dir.mkdir()
            final_args = root / "final_args.json"
            (scripts_dir / "compose-hash-final.py").write_text(
                "import json, os, sys\n"
                "open(os.environ['FINAL_ARGS'], 'w').write(json.dumps(sys.argv[1:]))\n"
            )
            (root / "response.json").write_text(
                json.dumps({"kms_info": {"dstack_app_address": self.APP_ADDR}, "compose_hash": self.OLD_HASH, "in_progress": True})
            )
            self.make_env_bin(root, 'cat "$RESPONSE"\n')
            env = {
                "PATH": str(root),
                "PHALA_APP_NAME": "staging-cvm",
                "EXPECTED_COMPOSE_HASH": self.NEW_HASH,
                "RESPONSE": str(root / "response.json"),
                "FINAL_ARGS": str(final_args),
            }
            result = subprocess.run(
                ["/bin/bash", "-c", step["run"]],
                cwd=root, env=env, capture_output=True, text=True, timeout=10,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn("::error::Timed out waiting for 'staging-cvm' compose update to settle", result.stdout)
            self.assertFalse(final_args.exists(), "Must not check finality of stale compose_hash")

    def test_start_cvm_waits_for_in_progress_false_and_expected_hash(self):
        for filename, job in [
            ("deploy-staging-lane.yml", "deploy"),
            ("deploy-prod-2-execute-manual.yml", "commit-deploy"),
        ]:
            step = workflow_step(filename, job, "Start updated CVM if stopped")
            # Case 1: settles on poll 3 (after in_progress=true and stale compose_hash while status=stopped).
            with self.subTest(workflow=filename, case="settles_then_starts"), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                responses = [
                    {"status": "stopped", "in_progress": True, "compose_hash": self.OLD_HASH},
                    {"status": "stopped", "in_progress": False, "compose_hash": self.OLD_HASH},
                    {"status": "stopped", "in_progress": False, "compose_hash": self.NEW_HASH},
                ]
                (root / "responses.json").write_text(json.dumps(responses))
                started = root / "started"
                self.make_env_bin(
                    root,
                    'if [ "$1" = cvms ] && [ "$2" = start ]; then\n'
                    '  echo "$3" >> "$STARTED_LOG"\n'
                    '  exit 0\n'
                    'fi\n'
                    'count=0; [ -f "$COUNT_FILE" ] && count=$(cat "$COUNT_FILE")\n'
                    'echo $((count + 1)) > "$COUNT_FILE"\n'
                    'python3 -c "import json,sys; d=json.load(open(sys.argv[1])); i=min(int(sys.argv[2]), len(d)-1); print(json.dumps(d[i]))" "$RESPONSES" "$count"\n',
                )
                env = {
                    "PATH": str(root),
                    "PHALA_APP_NAME": "cold-cvm",
                    "EXPECTED_COMPOSE_HASH": "0x" + self.NEW_HASH.upper(),
                    "RESPONSES": str(root / "responses.json"),
                    "COUNT_FILE": str(root / "count"),
                    "STARTED_LOG": str(started),
                }
                result = subprocess.run(
                    ["/bin/bash", "-c", step["run"]],
                    cwd=root, env=env, capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual((root / "count").read_text().strip(), "3")
                self.assertEqual(started.read_text().strip(), "cold-cvm")

            # Case 2: stays stale/in_progress forever -> fails and never starts the CVM.
            with self.subTest(workflow=filename, case="never_settles"), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                responses = [
                    {"status": "stopped", "in_progress": True, "compose_hash": self.OLD_HASH},
                ]
                (root / "responses.json").write_text(json.dumps(responses))
                started = root / "started"
                self.make_env_bin(
                    root,
                    'if [ "$1" = cvms ] && [ "$2" = start ]; then\n'
                    '  echo "$3" >> "$STARTED_LOG"\n'
                    '  exit 0\n'
                    'fi\n'
                    'cat "$RESPONSES" | jq -c ".[0]"\n',
                )
                env = {
                    "PATH": str(root),
                    "PHALA_APP_NAME": "cold-cvm",
                    "EXPECTED_COMPOSE_HASH": self.NEW_HASH,
                    "RESPONSES": str(root / "responses.json"),
                    "STARTED_LOG": str(started),
                }
                result = subprocess.run(
                    ["/bin/bash", "-c", step["run"]],
                    cwd=root, env=env, capture_output=True, text=True, timeout=10,
                )
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("::error::Timed out waiting for 'cold-cvm'", result.stdout)
                self.assertFalse(started.exists(), "Must not start CVM while update is still in progress or stale")


if __name__ == "__main__":
    unittest.main(verbosity=2)
