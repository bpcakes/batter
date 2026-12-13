#!/usr/bin/env python3
"""Enforce local native Runlimit identities, ownership and immutable import assets."""
from contextlib import contextmanager, suppress
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parent.parent
NATIVE = ('core', 'memory', 'postgres', 'http', 'axum')
EXPECTED_PUBLISH = ['crates-io']
EXPECTED_VERSION = '0.4.0'
# Imported statements that no code path executes. They stay byte-identical
# outside every package; `package_archives` and `validate_published` check the
# archives Cargo builds and verifies.
PROVENANCE = 'provenance'
# Operating-system metadata that may appear in provenance/ without a digest.
PROVENANCE_METADATA = frozenset({'.DS_Store'})
# Digests of the superseded imported statements, which must stay inventoried
# under provenance/, whatever path the inventory gives them.
UNEXECUTED_RECORDS = {
    '740a2ec53f208cddce451f69508e4c9264b14b74523b5fc11cf522bf7adbf243': 'attempt_cleanup.sql',
    '29c13de727bea2b67dec3a6cdaf7bfb317cd13f849ee4396fec293b55597d667': 'attempt_complete.sql',
    'e9b9bc4cacae015fd06f14d8e6eeb6b0e10e77f17344d52598a5828598a4a49c': 'cleanup_expired.sql',
}


def validate_graph(metadata, root):
    root = Path(root).resolve()
    packages = metadata['packages']
    selected = {}
    for suffix in NATIVE:
        name = 'runlimit-' + suffix
        matches = [p for p in packages if p['name'] == name]
        if len(matches) != 1:
            raise ValueError('expected exactly one native identity: ' + name)
        package = matches[0]
        if (package.get('source') is not None or Path(package['manifest_path']).resolve()
                != root / 'runlimit' / name / 'Cargo.toml'):
            raise ValueError('native package must resolve locally: ' + name)
        if package['id'] not in metadata['workspace_members']:
            raise ValueError('native package must be a workspace member: ' + name)
        if package.get('publish') != EXPECTED_PUBLISH:
            raise ValueError('native package must target crates.io publication: ' + name)
        if package['version'] != EXPECTED_VERSION:
            raise ValueError('native package has an unexpected release version: ' + name)
        selected[name] = package['id']
    nodes = {n['id']: n for n in metadata['resolve']['nodes']}
    names = {p['id']: p['name'] for p in packages}

    def closure(start):
        seen, pending = set(), [start]
        while pending:
            current = pending.pop()
            if current in seen:
                continue
            seen.add(current)
            pending.extend(d['pkg'] for d in nodes[current]['deps']
                           if any(k['kind'] is None for k in d['dep_kinds']))
        return {names[p] for p in seen}

    for name, ident in selected.items():
        if any(n == 'batter' or (n.startswith('batter-') and n != 'batter-core')
               for n in closure(ident)):
            raise ValueError('native Runlimit may depend only on batter-core among Batter packages: '
                             + name)
    core = closure(selected['runlimit-core'])
    if core & {'axum', 'tower', 'http', 'sqlx'}:
        raise ValueError('native core must be transport and database independent')
    for package in packages:
        if package['name'] == 'batter-core' and any(n.startswith('runlimit-') for n in closure(package['id'])):
            raise ValueError('foundation cannot depend on native Runlimit')


def validate_assets(root, required=None):
    native = Path(root) / 'runlimit'
    expected = json.loads((native / 'upstream-assets.json').read_text())
    if not expected or not {'LICENSE-MIT', 'LICENSE-APACHE'} <= set(expected):
        raise ValueError('import inventory must retain both licenses and SQL assets')
    for name, digest in expected.items():
        path = native / name
        if not path.is_file() or hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise ValueError('immutable imported asset changed or missing: ' + name)
    validate_provenance(Path(root), expected, required)


def validate_provenance(root, expected, required=None):
    """Keep every unexecuted import record an inventoried file under provenance/.

    Each required record, found by digest, must be inventoried only under a
    canonical `provenance/` path that resolves inside the directory. Every
    file there except the README and known operating-system metadata must be
    inventoried, whatever its extension, and no symlink may appear in it or
    replace it.
    """
    native = Path(root) / 'runlimit'
    provenance = native / PROVENANCE
    for digest, record in (UNEXECUTED_RECORDS if required is None else required).items():
        names = [name for name, value in expected.items() if value == digest]
        if not names or not all(is_provenance_path(native, name) for name in names):
            raise ValueError(f'superseded record {record} must be inventoried only under '
                             f'{PROVENANCE}/, not {names}')
    if provenance.is_symlink():
        raise ValueError('provenance is a symlink: ' + PROVENANCE)
    if not provenance.is_dir():
        return
    for path in sorted(provenance.rglob('*')):
        name = path.relative_to(native).as_posix()
        if path.is_symlink():
            raise ValueError('provenance holds a symlink: ' + name)
        if path.is_dir() or path == provenance / 'README.md' or path.name in PROVENANCE_METADATA:
            continue
        if name not in expected:
            raise ValueError('provenance holds an uninventoried file: ' + name)


def is_provenance_path(native, name):
    """Whether inventory `name` is a canonical path that resolves in provenance/."""
    parts = name.split('/')
    if len(parts) < 2 or parts[0] != PROVENANCE or any(part in ('', '.', '..') for part in parts):
        return False
    provenance = (native / PROVENANCE).resolve()
    return provenance in (native / name).resolve().parents


def record_contents(root, expected):
    """Return `{inventory name: bytes}` for every record under provenance/."""
    native = Path(root) / 'runlimit'
    prefix = PROVENANCE + '/'
    return {name: (native / name).read_bytes() for name in sorted(expected)
            if name.startswith(prefix)}


def validate_published(archives, records):
    """Reject a native package archive that would publish a record's bytes.

    The archive is what crates.io receives, so any member, under any name and
    however Cargo sourced it, that contains a record's complete bytes, alone
    or inside a larger file, is rejected.
    """
    for archive in archives:
        with tarfile.open(archive, 'r:gz') as bundle:
            for member in bundle.getmembers():
                if not member.isfile():
                    continue
                data = bundle.extractfile(member).read()
                for name, content in records.items():
                    if content in data:
                        raise ValueError(f'{Path(archive).name} would publish provenance '
                                         f'record {name} in {member.name}')


@contextmanager
def package_scratch(target):
    # Cargo extracts local packages under the build directory. Only move the
    # compiled artifacts between runs so every archive still builds in isolation.
    cache = Path(target) / 'runlimit-package-debug'
    with tempfile.TemporaryDirectory(prefix='runlimit-package-') as directory:
        scratch = Path(directory)
        artifacts = scratch / 'debug'
        # Concurrent gates and cross-device temporary directories can run cold.
        if cache.is_dir() and not cache.is_symlink():
            with suppress(OSError):
                cache.rename(artifacts)
        try:
            yield scratch
        finally:
            with suppress(OSError):
                cache.parent.mkdir(parents=True, exist_ok=True)
                artifacts.rename(cache)


def package_archives(root, directory):
    """Package and verify every native crate, returning the archives Cargo built.

    Packaging runs in the checkout, so the archives are exactly what crates.io
    would receive. `directory`, outside the checkout, is Cargo's target
    directory: verification extracts each archive there and builds its
    library, once with default features and once with all features, with
    `PWD` pointing there too. A library that embeds a record by a path
    relative to its crate, to the checkout's ancestors or to `PWD` therefore
    fails here. An absolute path into one machine's checkout is not detected.
    Cargo does not build a package's test, example or bench targets from the
    archive; that pre-existing gap is `batter-88bd` and is not specific to
    records.
    """
    root = Path(root).resolve()
    directory = Path(directory).resolve()
    if directory == root or root in directory.parents:
        raise ValueError(f'package verification directory {directory} is inside the checkout')
    # runlimit-core depends on the unpublished foundation, whose dev-dependency is
    # batter-test-support. Packaging both in the same invocation lets Cargo verify
    # against their local archives, as publishing them first would.
    packages = ['-p', 'batter-test-support', '-p', 'batter-core',
                *(argument for suffix in NATIVE for argument in ('-p', 'runlimit-' + suffix))]
    environment = {**os.environ, 'PWD': str(directory), 'CARGO_BUILD_BUILD_DIR': str(directory)}
    environment.setdefault('CARGO_PROFILE_DEV_DEBUG', '0')
    # The all-feature metadata pass fetched the lockfile graph. Otherwise Cargo
    # refreshes the index separately for each archive and each verification.
    for features in ([], ['--all-features']):
        command = ['cargo', 'package', '--allow-dirty', '--locked', '--offline', '--target-dir',
                   str(directory), *features, *packages]
        result = subprocess.run(command, cwd=root, env=environment, capture_output=True,
                                text=True)
        if result.returncode != 0:
            selection = ' '.join(features) or 'default features'
            raise ValueError(f'native packaging or verification failed ({selection}):\n'
                             + result.stderr[-4000:])
    return [directory / 'package' / f'runlimit-{suffix}-{EXPECTED_VERSION}.crate'
            for suffix in NATIVE]

if __name__ == '__main__':
    metadata = json.loads(subprocess.check_output(
        ['cargo', 'metadata', '--format-version', '1', '--all-features', '--locked'], cwd=ROOT))
    validate_graph(metadata, ROOT)
    validate_assets(ROOT)
    expected = json.loads((ROOT / 'runlimit' / 'upstream-assets.json').read_text())
    with package_scratch(metadata['target_directory']) as scratch:
        validate_published(package_archives(ROOT, scratch), record_contents(ROOT, expected))
    print('Runlimit: five publishable local identities, native ownership and imported SQL/licenses verified')
