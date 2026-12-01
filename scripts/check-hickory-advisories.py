#!/usr/bin/env python3
"""Fail closed on unreviewed advisories or an unused Hickory source patch."""
import argparse
import hashlib
import os
import re
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def read(path):
    with path.open('rb') as file:
        return tomllib.load(file)


def check(root, database):
    vendor = root / 'vendor/hickory-proto'
    ledger = read(vendor / 'ADVISORIES.toml')
    version = ledger['version']
    if version != '0.25.2' or read(vendor / 'Cargo.toml')['package']['version'] != version:
        raise ValueError('Hickory version changed: review the backport ledger and checker')
    resolver = ledger['resolver']
    if resolver['version'] != '0.25.2' or resolver['id'] != 'RUSTSEC-2026-0514':
        raise ValueError('Resolver exclusion changed: review checker and advisory policy')
    advisory = database / 'crates/hickory-resolver' / (resolver['id'] + '.md')
    if not advisory.is_file() or hashlib.sha256(advisory.read_bytes()).hexdigest() != resolver['advisory_sha256']:
        raise ValueError('Reviewed resolver advisory changed or missing; reassess applicability')
    entries = ledger['advisories']
    ids = [entry['id'] for entry in entries]
    if len(ids) != len(set(ids)):
        raise ValueError('Duplicate advisory IDs in ledger')
    for entry in entries:
        if entry['status'] not in {'fixed', 'not-affected', 'accepted'} or not entry['note'].strip():
            raise ValueError(f'Invalid ledger entry: {entry}')
    advisories = list((database / 'crates/hickory-proto').glob('RUSTSEC-*.md'))
    if not advisories:
        raise ValueError('No Hickory advisories found; refusing an empty/missing database')
    unknown = {path.stem for path in advisories} - set(ids)
    if unknown:
        raise ValueError(f'Unreviewed Hickory advisories: {sorted(unknown)}')
    by_id = {path.stem: path for path in advisories}
    for entry in entries:
        expected = entry.get('advisory_sha256')
        if expected is not None:
            source = by_id.get(entry['id'])
            if not re.fullmatch(r'[0-9a-f]{64}', expected) or source is None:
                raise ValueError(f"Missing reviewed advisory or invalid digest: {entry['id']}")
            if hashlib.sha256(source.read_bytes()).hexdigest() != expected:
                raise ValueError(f"Reviewed advisory changed; reassess applicability: {entry['id']}")
    for crate in ['lit-actions', 'lit-api-server']:
        manifest = read(root / crate / 'Cargo.toml')
        patch = manifest['patch']['crates-io']['hickory-proto']['path']
        if (root / crate / patch).resolve() != vendor.resolve():
            raise ValueError(f'{crate}: Hickory patch points elsewhere')
        packages = [p for p in read(root / crate / 'Cargo.lock')['package'] if p['name'] == 'hickory-proto']
        if len(packages) != 1 or packages[0]['version'] != version or 'source' in packages[0]:
            raise ValueError(f'{crate}: expected exactly one local Hickory {version}')
    print(f'Reviewed {len(advisories)} Hickory advisories; both workspaces use the backport')



def check_dnssec_disabled(root):
    """The DNSSEC ledger exclusions require the vulnerable module to stay uncompiled."""
    source = (root / 'vendor/hickory-proto/src/lib.rs').read_text()
    gate = r'#\[cfg\(any\(feature\s*=\s*"dnssec-aws-lc-rs",\s*feature\s*=\s*"dnssec-ring"\)\)\]\s*pub mod dnssec;'
    if not re.search(gate, source) or len(re.findall(r'\bpub\s+mod\s+dnssec\s*;', source)) != 1:
        raise ValueError('DNSSEC source module gate changed; reassess advisory exclusions')
    for crate in ['lit-actions', 'lit-api-server']:
        result = subprocess.run([
            'cargo', 'tree', '--manifest-path', str(root / crate / 'Cargo.toml'),
            '--locked', '--all-features', '--target', 'all',
            '--invert', 'hickory-proto', '--depth', '0', '--prefix', 'none',
            '--format', '{f}',
        ], check=True, capture_output=True, text=True)
        lines = result.stdout.strip().splitlines()
        if len(lines) != 1 or not lines[0].strip():
            raise ValueError(f'{crate}: expected one resolved Hickory feature list')
        features = set(lines[0].split(','))
        if features & {'__dnssec', 'dnssec-ring', 'dnssec-aws-lc-rs'}:
            raise ValueError(f'{crate}: DNSSEC enabled; review the DNSSEC advisory exclusions')
    print('DNSSEC disabled in both workspaces across all targets and application features')


def check_resolver_dnssec_disabled(root):
    """The shared cargo-deny exception must never cover a new DNSSEC consumer."""
    checked = 0
    for directory, children, files in os.walk(root):
        children[:] = sorted(name for name in children
                             if not name.startswith('.') and name not in {'node_modules', 'target', 'vendor'})
        if 'Cargo.lock' not in files or 'Cargo.toml' not in files:
            continue
        directory = Path(directory)
        packages = [p for p in read(directory / 'Cargo.lock')['package'] if p['name'] == 'hickory-resolver']
        if not packages:
            continue
        if len(packages) != 1 or packages[0]['version'] != '0.25.2':
            raise ValueError(f'{directory}: resolver version changed; reassess advisory exclusion')
        result = subprocess.run([
            'cargo', 'tree', '--manifest-path', str(directory / 'Cargo.toml'),
            '--locked', '--all-features', '--target', 'all',
            '--invert', 'hickory-resolver', '--depth', '0', '--prefix', 'none',
            '--format', '{f}',
        ], check=True, capture_output=True, text=True)
        lines = result.stdout.strip().splitlines()
        if len(lines) != 1 or not lines[0].strip():
            raise ValueError(f'{directory}: expected one resolved resolver feature list')
        if set(lines[0].split(',')) & {'__dnssec', 'dnssec-ring', 'dnssec-aws-lc-rs'}:
            raise ValueError(f'{directory}: resolver DNSSEC enabled; conditional advisory exclusion invalid')
        checked += 1
    if checked < 2:
        raise ValueError('Expected both existing resolver application graphs; review source coverage')
    print(f'Resolver DNSSEC disabled across all targets/features in {checked} application graphs')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--database', type=Path, help='Existing RustSec checkout (offline tests)')
    parser.add_argument('--features-only', action='store_true', help='Check conditional build exclusions before cargo-deny')
    args = parser.parse_args()
    check_dnssec_disabled(ROOT)
    check_resolver_dnssec_disabled(ROOT)
    if args.features_only:
        return
    if args.database:
        check(ROOT, args.database)
    else:
        with tempfile.TemporaryDirectory(prefix='hickory-advisories-') as directory:
            database = Path(directory) / 'db'
            subprocess.run(['git', 'clone', '--depth=1', 'https://github.com/rustsec/advisory-db.git', str(database)], check=True)
            subprocess.run(['git', '-C', str(database), 'rev-parse', 'HEAD'], check=True)
            check(ROOT, database)


if __name__ == '__main__':
    try:
        main()
    except subprocess.CalledProcessError as error:
        if error.stderr:
            print(error.stderr, file=sys.stderr)
        raise
