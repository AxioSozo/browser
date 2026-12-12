"""Contract and mini-fixture tests for root t3.json worktree isolation.

T3 Code discovers nested git repositories under the project root (ignoring
.gitignore) and creates nested git worktrees for them unless excluded via
`ignoreRepositories` in `t3.json`. These tests verify that `t3.json` excludes
gitignored `/upstream/*/` repositories without touching any tracked Native
browser inputs.
"""
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
T3_CONFIG = ROOT / 't3.json'
SCHEMA_URL = 'https://t3.codes/schema/t3.json'
ALLOWED_TOP_LEVEL_KEYS = {
    '$schema',
    'iconPath',
    'defaultThreadEnvMode',
    'worktreeSubmodules',
    'ignoreRepositories',
    'worktreeLayout',
    'worktreeSparsePatternsPath',
    'scripts',
}
# Present on both dev (root checkout branch) and native/main.
CORE_NATIVE_PROTECTED_INPUTS = (
    'native/webkit-host/upstream/build.sh',
    'native/webkit-host/upstream/discover.sh',
    'native/chromium-host/CMakeLists.txt',
    'crates/browser-core',
    'scripts/storage.py',
    'scripts/zen_toolchain.py',
    'upstreams.lock.json',
)
# Added on native/main (M1/M2 Native hosts); path protection is always verified,
# and on-disk existence is verified whenever the native host tree is checked out.
NATIVE_MAIN_PROTECTED_INPUTS = (
    'native/gecko-host/build.py',
    'native/gecko-host-remote/README.md',
    'crates/native-shell',
    'patches/gecko-host',
)
LEGACY_UPSTREAM_REPOS = (
    'upstream/t3code',
    'upstream/zen',
    'upstream/zen-1.22.3b-f0f21cd',
    'upstream/zen-1.23.4b-541ee55',
    'upstream/zen-1.24.2b-0057b29',
)


def is_within_root(candidate: Path, root: Path) -> bool:
    """Mirror T3 Code's path.relative-based isWithinRoot predicate."""
    try:
        candidate.resolve().relative_to(root.resolve())
        return True
    except ValueError:
        return False


def discover_nested_git_repos(project_root: Path) -> list[str]:
    """Mirror T3 Code's 2-level nested git repository discovery + ignoreRepositories."""
    root = project_root.resolve()
    config_path = root / 't3.json'
    ignored: list[Path] = []
    if config_path.is_file():
        data = json.loads(config_path.read_text(encoding='utf-8'))
        ignored = [(root / entry).resolve() for entry in data.get('ignoreRepositories', [])]
        if any(is_within_root(root, entry) for entry in ignored):
            return []

    found: list[str] = []
    for child in sorted(root.iterdir()):
        if child.name.startswith('.') or child.name == 'node_modules' or not child.is_dir():
            continue
        candidates = [child] if (child / '.git').exists() else sorted(
            grandchild for grandchild in child.iterdir()
            if grandchild.is_dir() and not grandchild.name.startswith('.') and (grandchild / '.git').exists()
        )
        for repo in candidates:
            resolved = repo.resolve()
            if any(resolved == entry or is_within_root(resolved, entry) for entry in ignored):
                continue
            found.append(resolved.relative_to(root).as_posix())
    return found


def git(cwd: Path, *args: str) -> str:
    return subprocess.run(
        [
            'git',
            '-c', 'core.hooksPath=/dev/null',
            '-c', 'user.name=Test',
            '-c', 'user.email=test@example.invalid',
            *args,
        ],
        cwd=cwd,
        check=True,
        text=True,
        capture_output=True,
    ).stdout


class T3WorktreeConfigTest(unittest.TestCase):
    def test_t3_json_schema_and_ignore_repositories(self):
        self.assertTrue(T3_CONFIG.is_file(), f'missing {T3_CONFIG}')
        data = json.loads(T3_CONFIG.read_text(encoding='utf-8'))
        self.assertIsInstance(data, dict)
        self.assertTrue(set(data).issubset(ALLOWED_TOP_LEVEL_KEYS))
        self.assertEqual(data.get('$schema'), SCHEMA_URL)

        ignored = data.get('ignoreRepositories')
        self.assertIsInstance(ignored, list)
        self.assertIn('upstream', ignored)

        for entry in ignored:
            self.assertIsInstance(entry, str)
            self.assertTrue(entry.strip())
            self.assertFalse(Path(entry).is_absolute(), f'must be relative: {entry}')
            resolved = (ROOT / entry).resolve()
            self.assertTrue(is_within_root(resolved, ROOT), f'escapes repo root: {entry}')
            self.assertFalse(
                is_within_root(ROOT, resolved),
                f'must not match repo root itself: {entry}',
            )

    def test_legacy_upstreams_ignored_and_native_inputs_protected(self):
        data = json.loads(T3_CONFIG.read_text(encoding='utf-8'))
        ignored_paths = [(ROOT / entry).resolve() for entry in data['ignoreRepositories']]

        for rel in (*LEGACY_UPSTREAM_REPOS, 'upstream/zen-future'):
            candidate = (ROOT / rel).resolve()
            self.assertTrue(
                any(is_within_root(candidate, ignored) for ignored in ignored_paths),
                f'{rel} must be excluded by ignoreRepositories',
            )

        for rel in CORE_NATIVE_PROTECTED_INPUTS:
            target = ROOT / rel
            self.assertTrue(target.exists(), f'expected core native input to exist: {rel}')
            self.assertFalse(
                any(is_within_root(target, ignored) for ignored in ignored_paths),
                f'native input must not be excluded: {rel}',
            )

        has_native_hosts = (ROOT / 'native/gecko-host').is_dir()
        for rel in NATIVE_MAIN_PROTECTED_INPUTS:
            target = ROOT / rel
            if has_native_hosts:
                self.assertTrue(target.exists(), f'expected native/main input to exist: {rel}')
            self.assertFalse(
                any(is_within_root(target, ignored) for ignored in ignored_paths),
                f'native/main input must not be excluded: {rel}',
            )

    def test_mini_fixture_excludes_upstreams_and_preserves_native_worktree(self):
        with tempfile.TemporaryDirectory(prefix='t3-worktree-fixture-') as tmp:
            base = Path(tmp)
            repo = base / 'browser'
            worktree = base / 'worktrees' / 'native-check'
            repo.mkdir()

            git(repo, 'init', '-b', 'native/main')
            (repo / '.gitignore').write_text('/upstream/*/\n', encoding='utf-8')
            (repo / 'native/webkit-host/upstream').mkdir(parents=True)
            (repo / 'native/webkit-host/upstream/build.sh').write_text('#!/bin/sh\n', encoding='utf-8')
            (repo / 'native/gecko-host').mkdir(parents=True)
            (repo / 'native/gecko-host/build.py').write_text('# gecko\n', encoding='utf-8')
            (repo / 'native/chromium-host').mkdir(parents=True)
            (repo / 'native/chromium-host/CMakeLists.txt').write_text('# cef\n', encoding='utf-8')
            (repo / 'upstreams.lock.json').write_text('{"firefox":{"version":"161.0.1"}}\n', encoding='utf-8')
            git(repo, 'add', '.')
            git(repo, 'commit', '-m', 'init native fixture')

            for rel in LEGACY_UPSTREAM_REPOS:
                nested = repo / rel
                nested.mkdir(parents=True)
                git(nested, 'init', '-b', 'main')
                (nested / 'README.md').write_text(f'{rel}\n', encoding='utf-8')
                git(nested, 'add', '.')
                git(nested, 'commit', '-m', f'init {rel}')

            # Before t3.json, all five gitignored nested upstream repos are discovered.
            self.assertEqual(discover_nested_git_repos(repo), sorted(LEGACY_UPSTREAM_REPOS))

            # After adding the repo's t3.json, none of the upstream repos are discovered.
            shutil.copyfile(T3_CONFIG, repo / 't3.json')
            git(repo, 'add', 't3.json')
            git(repo, 'commit', '-m', 'add t3.json')
            self.assertEqual(discover_nested_git_repos(repo), [])

            # Non-upstream nested repositories remain discoverable.
            other = repo / 'extra-tool'
            other.mkdir()
            git(other, 'init', '-b', 'main')
            (other / 'README.md').write_text('extra\n', encoding='utf-8')
            git(other, 'add', '.')
            git(other, 'commit', '-m', 'init extra')
            self.assertEqual(discover_nested_git_repos(repo), ['extra-tool'])

            # Single-repo worktree creation keeps native inputs and omits upstream/*.
            worktree.parent.mkdir(parents=True)
            git(repo, 'worktree', 'add', '-b', 'native/test-branch', str(worktree), 'native/main')
            self.assertFalse((worktree / 'upstream').exists())
            self.assertTrue((worktree / 't3.json').is_file())
            self.assertTrue((worktree / 'native/webkit-host/upstream/build.sh').is_file())
            self.assertTrue((worktree / 'native/gecko-host/build.py').is_file())
            self.assertTrue((worktree / 'native/chromium-host/CMakeLists.txt').is_file())
            self.assertTrue((worktree / 'upstreams.lock.json').is_file())

            # None of the nested upstream repos received extra worktrees or branches.
            for rel in LEGACY_UPSTREAM_REPOS:
                wt_lines = [line for line in git(repo / rel, 'worktree', 'list').splitlines() if line.strip()]
                self.assertEqual(len(wt_lines), 1, f'unexpected worktree in {rel}')


if __name__ == '__main__':
    unittest.main()
