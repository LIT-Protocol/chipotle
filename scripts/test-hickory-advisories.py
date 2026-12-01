#!/usr/bin/env python3
"""Exercise fail-closed behavior without network access."""
from pathlib import Path
import runpy
import hashlib
import re
import shutil
import tempfile
import unittest
from unittest.mock import patch
from types import SimpleNamespace

MODULE = runpy.run_path(str(Path(__file__).with_name('check-hickory-advisories.py')))
CHECK = MODULE['check']
ROOT = MODULE['ROOT']


class AdvisoryGuardTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        for directory, files in {
            'vendor/hickory-proto': ['Cargo.toml', 'ADVISORIES.toml'],
            'vendor/hickory-proto/src': ['lib.rs'],
            'lit-actions': ['Cargo.toml', 'Cargo.lock'],
            'lit-api-server': ['Cargo.toml', 'Cargo.lock'],
        }.items():
            (self.root / directory).mkdir(parents=True)
            for file in files:
                shutil.copyfile(ROOT / directory / file, self.root / directory / file)
        self.db = self.root / 'database'
        self.advisories = self.db / 'crates/hickory-proto'
        self.advisories.mkdir(parents=True)
        self.resolver_advisory = self.db / 'crates/hickory-resolver/RUSTSEC-2026-0514.md'
        self.resolver_advisory.parent.mkdir(parents=True)
        self.resolver_advisory.touch()
        ledger = self.root / 'vendor/hickory-proto/ADVISORIES.toml'
        # Synthetic advisory bodies keep these tests offline; the live checker
        # separately verifies the real reviewed RustSec file digests.
        ledger.write_text(re.sub(r'advisory_sha256 = "[0-9a-f]{64}"',
                                 f'advisory_sha256 = "{hashlib.sha256(b"").hexdigest()}"',
                                 ledger.read_text()))
        for entry in MODULE['read'](self.root / 'vendor/hickory-proto/ADVISORIES.toml')['advisories']:
            (self.advisories / (entry['id'] + '.md')).touch()

    def check(self):
        CHECK(self.root, self.db)

    def test_resolver_advisory_changed_or_missing(self):
        self.resolver_advisory.write_text('new applicability')
        with self.assertRaisesRegex(ValueError, 'resolver advisory changed or missing'):
            self.check()
        self.resolver_advisory.unlink()
        with self.assertRaisesRegex(ValueError, 'resolver advisory changed or missing'):
            self.check()

    def test_resolver_disabled_in_all_workspaces_including_new(self):
        extra = self.root / 'new-workspace'
        extra.mkdir()
        (extra / 'Cargo.toml').touch()
        shutil.copyfile(self.root / 'lit-api-server/Cargo.lock', extra / 'Cargo.lock')
        with patch.object(MODULE['subprocess'], 'run', return_value=SimpleNamespace(stdout='system-config,tokio\n')) as run:
            MODULE['check_resolver_dnssec_disabled'](self.root)
        self.assertEqual(run.call_count, 3)
        for call in run.call_args_list:
            self.assertIn('--all-features', call.args[0])
            self.assertIn('--locked', call.args[0])
            self.assertIn('all', call.args[0])
        for feature in ['__dnssec', 'dnssec-ring', 'dnssec-aws-lc-rs']:
            results = [SimpleNamespace(stdout='tokio\n')] * 2 + [SimpleNamespace(stdout=f'tokio,{feature}\n')]
            with patch.object(MODULE['subprocess'], 'run', side_effect=results):
                with self.assertRaisesRegex(ValueError, 'resolver DNSSEC enabled'):
                    MODULE['check_resolver_dnssec_disabled'](self.root)

    def test_resolver_version_change(self):
        path = self.root / 'lit-actions/Cargo.lock'
        path.write_text(path.read_text().replace('name = "hickory-resolver"\nversion = "0.25.2"', 'name = "hickory-resolver"\nversion = "0.26.0"'))
        with self.assertRaisesRegex(ValueError, 'resolver version changed'):
            MODULE['check_resolver_dnssec_disabled'](self.root)

    def test_resolver_missing_or_ambiguous_features(self):
        for output in ['', 'tokio\nsystem-config\n']:
            with patch.object(MODULE['subprocess'], 'run', return_value=SimpleNamespace(stdout=output)):
                with self.assertRaisesRegex(ValueError, 'expected one resolved resolver'):
                    MODULE['check_resolver_dnssec_disabled'](self.root)

    def test_resolver_resolution_failure(self):
        with patch.object(MODULE['subprocess'], 'run', side_effect=MODULE['subprocess'].CalledProcessError(1, 'cargo')):
            with self.assertRaises(MODULE['subprocess'].CalledProcessError):
                MODULE['check_resolver_dnssec_disabled'](self.root)

    def test_reviewed_advisory_body_changes(self):
        (self.advisories / 'RUSTSEC-2026-0511.md').write_text('applicability changed')
        with self.assertRaisesRegex(ValueError, 'Reviewed advisory changed'):
            self.check()

    def test_reviewed_advisory_missing(self):
        (self.advisories / 'RUSTSEC-2026-0504.md').unlink()
        with self.assertRaisesRegex(ValueError, 'Missing reviewed advisory'):
            self.check()

    def test_dnssec_module_gate_removed(self):
        source = self.root / 'vendor/hickory-proto/src/lib.rs'
        source.write_text(source.read_text().replace('#[cfg(any(feature = "dnssec-aws-lc-rs", feature = "dnssec-ring"))]', ''))
        with self.assertRaisesRegex(ValueError, 'source module gate changed'):
            MODULE['check_dnssec_disabled'](self.root)

    def test_dnssec_duplicate_ungated_module(self):
        source = self.root / 'vendor/hickory-proto/src/lib.rs'
        source.write_text(source.read_text() + '\npub mod dnssec;\n')
        with self.assertRaisesRegex(ValueError, 'source module gate changed'):
            MODULE['check_dnssec_disabled'](self.root)

    def test_dnssec_disabled(self):
        with patch.object(MODULE['subprocess'], 'run', return_value=SimpleNamespace(stdout='std,tokio\n')) as run:
            MODULE['check_dnssec_disabled'](self.root)
        self.assertEqual(run.call_count, 2)
        for call in run.call_args_list:
            self.assertIn('--all-features', call.args[0])
            self.assertIn('all', call.args[0])
            self.assertIn('--locked', call.args[0])

    def test_dnssec_enabled_in_either_workspace(self):
        for feature in ['__dnssec', 'dnssec-ring', 'dnssec-aws-lc-rs']:
            for workspace in range(2):
                results = [SimpleNamespace(stdout='std,tokio\n') for _ in range(2)]
                results[workspace] = SimpleNamespace(stdout=f'std,{feature}\n')
                with self.subTest(feature=feature, workspace=workspace):
                    with patch.object(MODULE['subprocess'], 'run', side_effect=results):
                        with self.assertRaisesRegex(ValueError, 'DNSSEC enabled'):
                            MODULE['check_dnssec_disabled'](self.root)

    def test_missing_or_ambiguous_feature_list(self):
        for output in ['', 'std\ntokio\n']:
            with patch.object(MODULE['subprocess'], 'run', return_value=SimpleNamespace(stdout=output)):
                with self.assertRaisesRegex(ValueError, 'expected one resolved'):
                    MODULE['check_dnssec_disabled'](self.root)

    def test_feature_resolution_failure(self):
        with patch.object(MODULE['subprocess'], 'run', side_effect=MODULE['subprocess'].CalledProcessError(1, 'cargo')):
            with self.assertRaises(MODULE['subprocess'].CalledProcessError):
                MODULE['check_dnssec_disabled'](self.root)

    def test_reviewed(self):
        self.check()

    def test_new_advisory(self):
        (self.advisories / 'RUSTSEC-2099-9999.md').touch()
        with self.assertRaisesRegex(ValueError, 'Unreviewed'):
            self.check()

    def test_empty_database(self):
        shutil.rmtree(self.advisories)
        with self.assertRaisesRegex(ValueError, 'No Hickory'):
            self.check()

    def test_registry_resolution(self):
        for crate in ['lit-actions', 'lit-api-server']:
            path = self.root / crate / 'Cargo.lock'
            original = path.read_text()
            path.write_text(original.replace('name = "hickory-proto"', 'name = "hickory-proto"\nsource = "registry+https://github.com/rust-lang/crates.io-index"'))
            with self.assertRaisesRegex(ValueError, 'expected exactly one local'):
                self.check()
            path.write_text(original)

    def test_version_change(self):
        path = self.root / 'vendor/hickory-proto/Cargo.toml'
        path.write_text(path.read_text().replace('version = "0.25.2"', 'version = "0.25.3"', 1))
        with self.assertRaisesRegex(ValueError, 'version changed'):
            self.check()

    def test_wrong_patch(self):
        path = self.root / 'lit-actions/Cargo.toml'
        path.write_text(path.read_text().replace('../vendor/hickory-proto', '../vendor/other'))
        with self.assertRaisesRegex(ValueError, 'points elsewhere'):
            self.check()

    def test_invalid_status(self):
        path = self.root / 'vendor/hickory-proto/ADVISORIES.toml'
        path.write_text(path.read_text().replace('status = "fixed"', 'status = "unknown"'))
        with self.assertRaisesRegex(ValueError, 'Invalid ledger'):
            self.check()

    def test_duplicate_id(self):
        path = self.root / 'vendor/hickory-proto/ADVISORIES.toml'
        path.write_text(path.read_text().replace('RUSTSEC-2026-0489', 'RUSTSEC-2026-0487'))
        with self.assertRaisesRegex(ValueError, 'Duplicate'):
            self.check()


if __name__ == '__main__':
    unittest.main()
