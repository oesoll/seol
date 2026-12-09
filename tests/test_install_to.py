#!/usr/bin/env python3
"""scripts/install-to against a stand-in host: a fake sm whose cp and run act on a scratch home folder.

Ships this checkout's HEAD, so it checks the real file list. peer-hold is not built: the scratch home's stamp
already names this commit's hold/. Run: python3 -I tests/test_install_to.py
"""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
TOOL = ROOT / 'scripts' / 'install-to'
FAKE_SM = '''#!/bin/sh
# sm cp SRC HOST:DST, sm run HOST -- CMD...: the host is this machine with HOME as its home folder
case "$1" in
    cp) cp -R "$2" "$HOME/DOLLAR{3#*:}" ;;
    run) shift 3; cd && exec "$@" ;;
esac
'''.replace('DOLLAR', '$')


def git(*args, repo=ROOT):
    return subprocess.run(['git', '-C', str(repo), *args], check=True, capture_output=True, text=True).stdout.strip()


def blob(path):
    data = path.read_bytes()
    return hashlib.sha1(b'blob %d\0' % len(data) + data).hexdigest()


class InstallTo(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix='install-to-test.'))
        self.home = self.tmp / 'home'
        (self.tmp / 'bin').mkdir()
        sm = self.tmp / 'bin' / 'sm'
        sm.write_text(FAKE_SM)
        sm.chmod(0o755)
        self.bin = self.home / '.smux' / 'bin'
        self.bin.mkdir(parents=True)
        (self.bin / '.peer-hold.tree').write_text(git('rev-parse', 'HEAD:hold') + '\n')
        (self.bin / '.agy-tui.tree').write_text(git('rev-parse', 'HEAD:agy-tui') + '\n')
        self.env = dict(os.environ, HOME=str(self.home), PATH=str(self.tmp / 'bin') + ':' + os.environ['PATH'])
        pin = git('rev-parse', 'HEAD:peer')
        self.want = {}
        for repo, commit in ((ROOT, 'HEAD'), (ROOT / 'peer', pin)):
            for line in git('ls-tree', commit, 'bin/', repo=repo).splitlines():
                meta, path = line.split('\t')
                mode, _, sha = meta.split()
                self.want[Path(path).name] = (sha, mode == '100755')

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def run_tool(self, *args):
        out = subprocess.run([sys.executable, str(TOOL), 'fakehost', *args], env=self.env, capture_output=True, text=True)
        return out.returncode, out.stdout + out.stderr

    def assert_matches(self, but=()):
        for name, (sha, executable) in self.want.items():
            if name in but:
                continue
            f = self.bin / name
            self.assertTrue(f.is_file(), name)
            self.assertEqual(blob(f), sha, name)
            self.assertEqual(os.access(f, os.X_OK), executable, name)

    def test_fresh_then_up_to_date(self):
        code, out = self.run_tool()
        self.assertEqual(code, 0, out)
        self.assertIn('wrote', out)
        self.assert_matches()
        self.assertFalse((self.home / '.local/share/seol/hooks').exists(), 'no install clone there, so no hooks')
        self.assertEqual(list(self.home.glob('.seol-install-*')), [], 'the stage is removed')
        mtimes = {f.name: f.stat().st_mtime_ns for f in self.bin.iterdir()}
        code, out = self.run_tool()
        self.assertEqual(code, 0, out)
        self.assertIn('up to date', out)
        self.assertEqual(mtimes, {f.name: f.stat().st_mtime_ns for f in self.bin.iterdir()}, 'nothing rewritten')

    def test_hooks_go_to_an_existing_install_clone(self):
        hooks = self.home / '.local/share/seol/hooks'
        hooks.mkdir(parents=True)
        code, out = self.run_tool()
        self.assertEqual(code, 0, out)
        for line in git('ls-tree', 'HEAD', 'hooks/').splitlines():
            meta, path = line.split('\t')
            self.assertEqual(blob(hooks / Path(path).name), meta.split()[2], path)

    def test_update_mode_kept_force(self):
        self.assertEqual(self.run_tool()[0], 0)
        # an older committed version, a lost executable bit, and content no commit has
        older = next(n for n in self.want if not self.want[n][1] and (ROOT / 'bin' / n).exists()
                     and len(git('log', '--format=%H', '--', 'bin/' + n).splitlines()) > 1)
        old_sha = git('log', '--format=%H', '-n', '2', '--', 'bin/' + older).splitlines()[1]
        (self.bin / older).write_bytes(subprocess.run(['git', '-C', str(ROOT), 'show', old_sha + ':bin/' + older],
                                                      check=True, capture_output=True).stdout)
        executable = next(n for n, (_, x) in self.want.items() if x)
        (self.bin / executable).chmod(0o644)
        unknown = next(n for n in self.want if n not in (older, executable))
        (self.bin / unknown).write_text('# work in progress nobody committed\n')

        code, out = self.run_tool('--dry-run')
        self.assertEqual(code, 1, out)
        self.assertIn('update .smux/bin/' + older, out)
        self.assertIn('mode   .smux/bin/' + executable, out)
        self.assertIn('kept   .smux/bin/' + unknown, out)
        self.assertNotEqual(blob(self.bin / older), self.want[older][0], 'a dry run changes nothing')

        code, out = self.run_tool()
        self.assertEqual(code, 1, out)
        self.assert_matches(but=(unknown,))
        self.assertEqual((self.bin / unknown).read_text(), '# work in progress nobody committed\n')

        code, out = self.run_tool('--force')
        self.assertEqual(code, 0, out)
        self.assert_matches()

    def test_a_staged_copy_is_not_history(self):
        """Work in progress that was only staged (or stashed) is in the object store; it is still kept."""
        self.assertEqual(self.run_tool()[0], 0)
        name = next(iter(self.want))
        content = b'# staged, never committed ' + os.urandom(8).hex().encode() + b'\n'
        (self.bin / name).write_bytes(content)
        staged = subprocess.run(['git', '-C', str(ROOT), 'hash-object', '-w', '--stdin'], input=content,
                                check=True, capture_output=True).stdout.decode().strip()
        self.assertEqual(staged, blob(self.bin / name))
        code, out = self.run_tool('--dry-run')
        self.assertIn('kept   .smux/bin/' + name, out)

    def test_changed_while_it_ran(self):
        """The script on the host writes a file only while it still has the content the plan was made from."""
        ns = {'__file__': str(TOOL)}
        exec(compile(TOOL.read_text().split("if __name__ == '__main__':")[0], str(TOOL), 'exec'), ns)
        stage = self.home / '.cache' / 'stage'
        stage.mkdir(parents=True)
        target = self.bin / 'x.py'
        target.write_text('now\n')
        (stage / '0').write_text('new\n')
        (stage / 'remote.py').write_text(ns['REMOTE'])
        (stage / 'plan.json').write_text(json.dumps(dict(
            mode='apply', paths=['.smux/bin/x.py'], dirs=['.smux/bin'], stamp='.smux/bin/.peer-hold.tree', bin='.smux/bin',
            write=[dict(dest='.smux/bin/x.py', exec=False, expect='0' * 40, src='0')], hold=None)))
        out = subprocess.run([sys.executable, str(stage / 'remote.py')], env=self.env, capture_output=True, text=True)
        result = json.loads(out.stdout)
        self.assertEqual(result['skipped'], [['.smux/bin/x.py', 'changed while this ran']])
        self.assertEqual(target.read_text(), 'now\n')
        self.assertFalse(stage.exists())


if __name__ == '__main__':
    unittest.main()
