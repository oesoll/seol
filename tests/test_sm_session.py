#!/usr/bin/env python3
"""sm session layer: one agent per name, resume by name, restore after a dead holder.

Uses the real peer-hold; the agent is a shell that prints its arguments, so `-ry <session>`
on resume is visible in `sm tail`. Run: python3 -I tests/sm/test_sm_session.py
"""
import json
import os
from pathlib import Path
import runpy
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace
from unittest.mock import patch

# The installed layout (session layer, peer and peer-hold in one folder): tests/run.sh assembles it in SEOL_BIN.
BIN = Path(os.environ.get('SEOL_BIN') or Path(__file__).resolve().parents[1] / 'bin')
sys.path.insert(0, str(BIN))
if not (BIN / 'peer-hold').exists():
    sys.exit('build peer-hold first: hold/install.sh')
import peer_core  # noqa: E402
import sm_session as sm  # noqa: E402

REAL_LAUNCHER = sm.launcher  # setUp swaps in fake_launcher; the native agy tests need the real argument layout
FAKE_AGY_TUI = Path(__file__).resolve().parent / 'fake-agy-tui'


def secrets_hex():
    import secrets
    return secrets.token_hex(3)


def fake_launcher(kind, args):
    return ['/bin/sh', '-c', 'echo "agent ' + kind + ' $*"; sleep 60', 'x'] + list(args)


class SmSessionTests(unittest.TestCase):
    def setUp(self):
        self.temp = Path(tempfile.mkdtemp(prefix='sm', dir='/tmp'))  # short: socket path limit
        (self.temp / 'cfg').mkdir()
        (self.temp / 'cfg/hostname').write_text('test')
        fake = self.temp / 'agent'
        fake.write_text('#!/bin/sh\nk=$1; shift; echo "agent $k $*"; exec sleep 60\n'); fake.chmod(0o755)
        # SM_TEST_LAUNCHER reaches viewers started as child processes too: no test may start a real agent.
        self.env = patch.dict(os.environ, SM_STATE=str(self.temp / 'sm'), PEER_STATE=str(self.temp / 'peer'),
                              PEER_CONFIG=str(self.temp / 'cfg'), SM_TEST_LAUNCHER=str(fake),
                              SM_READY_TIMEOUT='1', SM_CONFIG=str(self.temp / 'sm.json'))
        self.env.start()
        os.environ.pop('XDG_RUNTIME_DIR', None)  # no systemd scope in tests
        self.launch = patch.object(sm, 'launcher', fake_launcher); self.launch.start()
        self.health = patch.object(sm, 'CLAUDE_HEALTH', 0); self.health.start()  # fake agents: no fullscreen ledger
        self.work = self.temp / 'w'; self.work.mkdir()

    def tearDown(self):
        for entry in sm.entries():
            meta = sm.read(Path(entry['hold']).with_suffix('.json'))
            for pid in (meta.get('child'), meta.get('holder')):
                if pid:
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
        self.launch.stop(); self.health.stop(); self.env.stop()
        shutil.rmtree(self.temp, ignore_errors=True)

    def spawn(self, name='lane', **kw):
        return sm.spawn(name, 'claude', str(self.work), timeout=.3, **kw)

    def age(self, name, seconds=5 * 3600):
        """Pretend NAME started long ago (sleep counts idle from its last start too)."""
        e = sm.load(name); e['started'] = time.time() - seconds; sm.write(sm.entry_path(name), e)

    def tail(self, name='lane'):
        time.sleep(.3)
        return sm.tail(name).decode()

    def test_tail_is_the_conversation_and_tail_screen_the_terminal(self):
        # SEOL 12/09: "tail은 말 그대로 해당 대화의 tail만". Before the agent has any history its screen stands in.
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'conv-1'; sm.write(sm.entry_path('lane'), entry)
        self.assertIn('agent claude', self.tail(), 'no history yet: the screen')
        history = self.temp / 'conv-1.jsonl'
        records = [
            dict(type='user', message=dict(role='user', content='fix the login bug')),
            dict(type='user', isMeta=True, message=dict(role='user', content='<system-reminder>x</system-reminder>')),
            dict(type='assistant', message=dict(role='assistant', content=[dict(type='text', text='Looking at auth.py.')])),
            dict(type='assistant', message=dict(role='assistant', content=[
                dict(type='tool_use', id='t1', name='Bash', input=dict(command='pytest -q tests/test_auth.py'))])),
            dict(type='user', message=dict(role='user', content=[
                dict(type='tool_result', tool_use_id='t1', is_error=True, content='1 failed')])),
            dict(type='assistant', isSidechain=True, message=dict(role='assistant', content=[dict(type='text', text='subagent')])),
        ]
        history.write_text(''.join(json.dumps(r) + '\n' for r in records))
        sm.peer_core.write(sm.peer_core.path('sessions', 'claude:conv-1'),
                           dict(id='claude:conv-1', session='conv-1', kind='claude', name='lane', hold=entry['hold'],
                                observed=time.time(), transcript=str(history), state='working'))
        self.assertEqual(self.tail().splitlines(), ['› fix the login bug', 'Looking at auth.py.',
                                                    '⏺ Bash(pytest -q tests/test_auth.py)', '  ⎿ error: 1 failed', '[working]'])
        self.assertIn('agent claude', sm.tail('lane', screen=True).decode())
        self.assertEqual(sm.tail('lane', lines=2).decode().splitlines(), ['  ⎿ error: 1 failed', '[working]'])

    def test_codex_tail_reads_turn_items(self):
        def item(kind, done=True, **fields):
            return dict(type='event_msg', payload=dict(type='item_completed' if done else 'item_started', item=dict(type=kind, **fields)))
        records = [item('UserMessage', id='u', content=[dict(type='text', text='run the tests')]),
                   item('Reasoning', id='r'),
                   item('CommandExecution', done=False, id='c', command=['/bin/zsh', '-lc', 'pytest'], status='inProgress'),
                   item('AgentMessage', id='a', content=[dict(type='Text', text='All green.')])]
        self.assertEqual(sm.codex_items(records), ['', '› run the tests', '⏺ $ pytest (running)', 'All green.'])

    def kill_holder(self, name='lane'):
        meta = sm.read(Path(sm.load(name)['hold']).with_suffix('.json'))
        os.kill(meta['holder'], signal.SIGKILL)  # like a reboot: no exit record
        os.kill(meta['child'], signal.SIGKILL)
        time.sleep(.3)

    def native_agy(self, name='ag'):
        """A native agy session (agy-tui serve) held by the stand-in serve in tests/fake-agy-tui."""
        os.environ['SM_TEST_AGY_TUI'] = str(FAKE_AGY_TUI)
        with patch.object(sm, 'launcher', REAL_LAUNCHER):
            sm.spawn(name, 'agy', str(self.work), timeout=.3)
        return sm.load(name)

    def test_agy_runs_without_a_pty_when_agy_tui_can_serve(self):
        entry = self.native_agy()
        self.assertEqual(entry.get('driver'), 'agy')
        self.assertEqual(sm.status(entry), 'running')
        meta = sm.read(Path(entry['hold']).with_suffix('.json'))
        self.assertTrue(sm.holds_socket(meta['holder'], entry['hold']))  # restore must not start a second holder
        # sm tail is the conversation, sm screen the screen as it is now
        out = sm.tail('ag', 1).decode()
        self.assertIn('--dangerously-skip-permissions', out)
        self.assertNotIn('you: hello', out)
        self.assertIn(b'agy live screen', sm.last_screen('ag'))
        with self.assertRaisesRegex(ValueError, 'peer say ag'):
            sm.keys('ag', ['Enter'])
        with self.assertRaisesRegex(ValueError, 'peer say ag'):
            sm.input_bytes('ag', b'x')
        self.assertTrue(sm.looked_at(entry) is False)
        sm.stop('ag')
        self.assertEqual(sm.status(sm.load('ag')), 'ended')
        self.assertIn(b'agy last screen', sm.last_screen('ag'))  # the frame serve left, read as peer-hold's
        self.assertEqual(sm.tail('ag').decode().splitlines()[-2:], ['bye', '[ag has ended (exit 0)]'])

    def test_agy_stays_on_peer_hold_when_told_or_when_agy_tui_cannot_serve(self):
        os.environ['SM_AGY_NATIVE'] = '0'
        try:
            self.assertIsNone(self.native_agy('ag').get('driver'))
        finally:
            del os.environ['SM_AGY_NATIVE']
        old = self.temp / 'old-agy-tui'
        old.write_text('#!/bin/sh\nexit 2\n'); old.chmod(0o755)  # an agy-tui from before serve
        os.environ['SM_TEST_AGY_TUI'] = str(old)
        with patch.object(sm, 'launcher', REAL_LAUNCHER):
            sm.spawn('ag2', 'agy', str(self.work), timeout=.3)
        self.assertIsNone(sm.load('ag2').get('driver'))

    def test_a_native_viewer_comes_back_through_rejoin_and_a_stop_sticks(self):
        self.native_agy()
        log = self.temp / 'attach.json'
        env = dict(os.environ, SM_TEST_ATTACH_LOG=str(log))
        cmd = [sys.executable, str(BIN / 'sm-session'), 'attach', 'ag']
        subprocess.run(cmd + ['--no-screen'], env=env, stdin=subprocess.DEVNULL, timeout=20, check=True)
        argv = json.loads(log.read_text())
        hold = sm.load('ag')['hold']
        self.assertEqual(argv[:9], ['attach', '--sock', hold, '--name', 'ag', '--sm-session', str(sm.BIN / 'sm-session'),
                                    '--rejoin', '0'])
        self.assertIn('--no-screen', argv)
        # The viewer ended because the session was stopped: coming back as a later pass waits for a key (stdin closed
        # here, so it leaves) instead of starting it again.
        sm.stop('ag')
        log.unlink()
        subprocess.run(cmd + ['--rejoin', '0'], env=env, stdin=subprocess.DEVNULL, timeout=20, check=True)
        self.assertEqual(sm.status(sm.load('ag')), 'ended')
        self.assertFalse(log.exists())
        # A first open wakes it, then hands the screen to the client.
        subprocess.run(cmd + ['--no-screen'], env=env, stdin=subprocess.DEVNULL, timeout=20, check=True)
        self.assertEqual(sm.status(sm.load('ag')), 'running')
        self.assertTrue(log.exists())

    # ---------- native Codex ----------

    def native_codex_entry(self, name='cx', thread='T1'):
        """A native Codex entry as start_holder writes it, with the host's ready marker but no holder (status patched)."""
        hold = self.temp / 'sm' / 'hold' / 'abcd.sock'
        folder = hold.with_suffix('.d')
        folder.mkdir(parents=True)
        sm.write(folder / 'ready', dict(thread=thread, blank=not thread, socket=str(folder / 'codex.sock'),
                                        viewer=['resume', thread] if thread else ['--dangerously-bypass-approvals-and-sandbox']))
        entry = dict(name=name, kind='codex', host='test', cwd=str(self.work), hold=str(hold), session=thread, args=['-y'],
                     env=['PEER_NAME=' + name, 'CODEX_HOME=' + str(self.temp / 'cxhome'), 'LANG=ko_KR.UTF-8'],
                     driver='codex', started=time.time())
        sm.write(sm.entry_path(name), entry)
        return entry

    def test_a_codex_started_without_a_prompt_says_it_has_no_conversation(self):
        # 12/10: the spawn waited out its 30 s and said only "not registered yet".
        entry = self.native_codex_entry(thread=None)
        with patch.object(sm, 'status', return_value='running'):
            start = time.monotonic()
            self.assertIsNone(sm.wait_registered(entry, 10))
            self.assertLess(time.monotonic() - start, 5)
            self.assertTrue(sm.result(entry, 'spawned')['no_conversation'])
            self.assertNotIn('no_conversation', sm.result(entry, 'spawned', dict(state='idle')))

    def test_codex_goes_native_only_for_an_unattended_launch_the_host_takes(self):
        host = self.temp / 'host'
        host.write_text('#!/bin/sh\nfor a; do [ "$a" = fork ] && exit 1; done\nexit 0\n'); host.chmod(0o755)
        usage = 'peer-hold start --no-pty --sock S -- CMD\npeer-hold view --sock S --sm-session PATH --name N -- TUI'
        cmd = ['fake', 'codex', '-c', 'check_for_update_on_startup=false', '-y', '-m', 'gpt']
        self.assertIsNone(sm.codex_host(cmd), 'tests without a stand-in host never go native')
        with patch.dict(os.environ, SM_TEST_CODEX_HOST=str(host)):
            with patch.object(sm, 'hold_usage', return_value=usage):
                self.assertEqual(sm.codex_host(cmd), [str(host), 'codex', '--host'] + cmd[2:])
                self.assertIsNone(sm.codex_host(cmd[:4] + ['-m', 'gpt']), '--ask: approvals need a screen')
                self.assertIsNone(sm.codex_host(cmd + ['fork']), 'a launch the host does not take')
                with patch.dict(os.environ, SM_CODEX_NATIVE='0'):
                    self.assertIsNone(sm.codex_host(cmd))
            with patch.object(sm, 'hold_usage', return_value='peer-hold start --sock S -- CMD'):
                self.assertIsNone(sm.codex_host(cmd), 'a peer-hold without --no-pty and view')

    def test_a_native_codex_session_shows_its_conversation_and_takes_no_keys(self):
        entry = self.native_codex_entry()
        convo = '› 로그인 버그 고쳐 줘\n' + '가' * 70 + '\n[working]\n'
        with patch.object(sm, 'status', return_value='running'), patch.object(sm, 'holder_status', return_value={}), \
                patch.object(sm, 'conversation_tail', return_value=convo):
            self.assertEqual(sm.view_state('cx'), 'ready', 'ready on the host marker, before any peer row')
            self.assertEqual(sm.tail('cx').decode(), convo)
            frame = sm.last_screen('cx').decode()
            start, end = '\x1b[?2026h\x1b[H\x1b[2J', '\x1b[0m\x1b[?2026l'
            self.assertTrue(frame.startswith(start) and frame.endswith(end))
            # 120 cells wide: a wide character takes two
            self.assertEqual(frame[len(start):-len(end)].split('\r\n'), ['› 로그인 버그 고쳐 줘', '가' * 60, '가' * 10, '[working]'])
            for call in (lambda: sm.keys('cx', ['Enter']), lambda: sm.input_bytes('cx', b'x')):
                with self.assertRaisesRegex(ValueError, 'Codex session with no terminal: send it a message with peer say cx'):
                    call()
            # A screen runs the stock TUI through peer-hold view, with the session's Codex home, not its peer identity.
            argv = []

            class Exec(Exception):
                pass

            def execv(path, args):
                argv.extend(args)
                raise Exec

            with patch.object(sm.os, 'execv', execv), patch.object(sm, 'wait_ready'):
                with self.assertRaises(Exec):
                    sm.attach('cx', screen=False)
            folder = Path(entry['hold']).with_suffix('.d')
            self.assertEqual(argv, [str(sm.BIN / 'peer-hold'), 'view', '--sock', entry['hold'], '--cwd', str(self.work),
                                    '--env', 'CODEX_HOME=' + str(self.temp / 'cxhome'), '--env', 'LANG=ko_KR.UTF-8',
                                    '--sm-session', str(sm.BIN / 'sm-session'), '--name', 'cx', '--rejoin', '0', '--no-screen',
                                    '--', os.environ['SM_TEST_LAUNCHER'], 'codex-view', '-c', 'check_for_update_on_startup=false',
                                    '--remote', 'unix://' + str(folder / 'codex.sock'), 'resume', 'T1'])
            # The host moved the session to the thread a /new opened: sm's record follows.
            ready = sm.read(folder / 'ready'); ready.update(thread='T2', viewer=['resume', 'T2']); sm.write(folder / 'ready', ready)
            self.assertEqual(sm.learn_session(sm.load('cx'))['session'], 'T2')
            self.assertEqual(sm.load('cx')['session'], 'T2')
            # Another thread of the host still working keeps it awake.
            with patch.object(sm, 'raw_peer_row', return_value={'holder_busy': True}):
                self.assertEqual(sm.why_awake(sm.load('cx'), {'state': 'idle'}, time.time(), 60), 'cx has another thread working')

    def test_an_ended_native_codex_says_why(self):
        entry = self.native_codex_entry(thread=None)
        Path(entry['hold']).with_suffix('.error').write_text('codex app-server exited: boom\n')
        with patch.object(sm, 'status', return_value='ended'), patch.object(sm, 'conversation_tail', return_value=None):
            self.assertEqual(sm.tail('cx').decode(), 'codex app-server exited: boom\n[cx is not running (ended)]\n')
            self.assertEqual(sm.startup_failure('cx'), 'cx exited during startup: codex app-server exited: boom')
            self.assertIn('codex app-server exited: boom', sm.last_screen('cx').decode())

    def test_a_codex_conversation_is_looked_for_in_the_sessions_own_codex_home(self):
        entry = self.native_codex_entry()
        day = self.temp / 'cxhome' / 'sessions' / '2026' / '12' / '09'
        day.mkdir(parents=True)
        (day / 'rollout-2026-12-09T00-00-00-T1.jsonl').write_text('{"type":"response_item"}\n')
        self.assertTrue(sm.resumable(entry))
        self.assertFalse(sm.resumable(dict(entry, env=[])), 'not in the default home')

    @unittest.skipUnless('--no-pty' in sm.hold_usage(), 'this peer-hold has no --no-pty yet')
    def test_a_native_codex_holder_runs_the_host_with_no_pty(self):
        os.environ['SM_TEST_CODEX_HOST'] = str(Path(__file__).resolve().parent / 'fake-codex-host')
        with patch.object(sm, 'launcher', REAL_LAUNCHER):
            sm.spawn('cx', 'codex', str(self.work), timeout=.3)
        entry = sm.load('cx')
        self.assertEqual(entry.get('driver'), 'codex')
        self.assertEqual(sm.status(entry), 'running')
        meta = sm.read(Path(entry['hold']).with_suffix('.json'))
        self.assertTrue(sm.holds_socket(meta['holder'], entry['hold']))
        for _ in range(50):
            if sm.codex_ready(entry):
                break
            time.sleep(.1)
        self.assertEqual(sm.view_state('cx'), 'ready')
        self.assertEqual(sm.holder_status(entry).get('viewers'), 0)
        with self.assertRaisesRegex(ValueError, 'no conversation yet: open it'):  # blank: peer does not know it yet
            sm.keys('cx', ['Enter'])
        sm.stop('cx')
        self.assertEqual(sm.status(sm.load('cx')), 'ended')
        self.assertFalse(Path(entry['hold']).with_suffix('.d').exists())
        self.assertEqual(sm.view_state('cx'), 'stopped')

    def test_one_agent_per_name(self):
        first = self.spawn(args=['--model', 'm'])
        self.assertEqual(first['action'], 'spawned')
        self.assertEqual(first['status'], 'running')
        again = self.spawn()
        self.assertEqual(again['action'], 'already-running')
        self.assertEqual(again['hold'], first['hold'])
        self.assertIn('agent claude -y --model m', self.tail())

    def test_create_only_name_race_and_retained_names(self):
        gate = threading.Barrier(2)

        def attempt(_):
            gate.wait(timeout=5)
            try:
                return self.spawn(create_only=True)['action']
            except ValueError as exc:
                return str(exc)

        with patch.object(sm, 'start_holder'), patch.object(sm, 'wait_registered', return_value=None):
            with ThreadPoolExecutor(2) as pool:
                outcomes = list(pool.map(attempt, range(2)))
            self.assertEqual(outcomes.count('spawned'), 1)
            self.assertIn('create-only', next(s for s in outcomes if s != 'spawned'))
            original = sm.entry_path('lane').read_bytes()
            with self.assertRaisesRegex(ValueError, 'create-only'):
                self.spawn(create_only=True)  # an ended/dead name is not resumable by this caller
            self.assertEqual(sm.entry_path('lane').read_bytes(), original)
            peer_core.write(peer_core.root() / 'names.json', {'other': 'claude:old'})
            with self.assertRaisesRegex(ValueError, 'create-only'):
                self.spawn('other', create_only=True)
            self.assertFalse(sm.entry_path('other').exists())

    def test_spawned_agents_skip_permission_prompts_unless_asked(self):
        # Nobody sits at a spawned agent's screen: Claude and Codex start with -y unless --ask.
        self.assertEqual(sm.unattended('claude', ['--model', 'm']), ['-y', '--model', 'm'])
        self.assertEqual(sm.unattended('codex', []), ['-y'])
        self.assertEqual(sm.unattended('codex', ['-y', '-m', 'x']), ['-y', '-m', 'x'])
        self.assertEqual(sm.unattended('omo', ['--model', 'm']), ['--permission-preset', 'full-access', '--model', 'm'])
        self.assertEqual(sm.unattended('omo', ['--permission-preset', 'workspace']), ['--permission-preset', 'workspace'])
        self.assertEqual(sm.unattended('omo', [], ask=True), [])
        self.assertEqual(sm.unattended('claude', ['--dangerously-skip-permissions']), ['--dangerously-skip-permissions'])
        self.assertEqual(sm.unattended('claude', ['--model', 'm'], ask=True), ['--model', 'm'])
        self.assertEqual(sm.unattended('shell', ['-c', 'x']), ['-c', 'x'])
        self.spawn('asked', ask=True)
        self.assertNotIn('agent claude -y', self.tail('asked'))

    def test_only_a_worker_asked_for_runs_without_the_advisor(self):
        # Orchestration is opt-in: a spawned agent keeps the user's settings unless its lead says --worker.
        self.assertNotIn(sm.ADVISOR_OFF, sm.load(self.spawn('plain', parent='test/abc')['name'])['env'])
        self.assertIn(sm.ADVISOR_OFF, sm.load(self.spawn('worker', parent='test/abc', worker=True)['name'])['env'])
        e = sm.load(sm.spawn('cx', 'codex', str(self.work), timeout=.3, parent='test/abc', worker=True)['name'])
        self.assertNotIn(sm.ADVISOR_OFF, e['env'])

    def test_concurrent_spawns_start_once(self):
        results = []
        threads = [threading.Thread(target=lambda: results.append(self.spawn()['action'])) for _ in range(4)]
        [t.start() for t in threads]; [t.join() for t in threads]
        self.assertEqual(sorted(results), ['already-running'] * 3 + ['spawned'])
        holders = list((self.temp / 'sm/hold').glob('*.json'))
        self.assertEqual(len(holders), 1)

    def test_a_holder_that_misses_a_connect_is_still_alive(self):
        # 11/22: a busy holder missed the connect, sm started a second holder on the same socket.
        self.spawn()
        entry = sm.load('lane')
        real = socket.socket
        class Refusing(real):
            def connect(self, address):
                raise ConnectionRefusedError('busy')
        with patch.object(sm.socket, 'socket', Refusing):
            self.assertEqual(sm.status(entry), 'running')
            self.assertEqual(self.spawn()['action'], 'already-running')
        self.kill_holder()
        with patch.object(sm.socket, 'socket', Refusing):
            self.assertEqual(sm.status(sm.load('lane')), 'dead', 'a holder that is gone is still dead')

    def test_resume_finds_the_conversation_with_content_under_the_same_holder(self):
        # 11/25 fishing-codex-4: sm had learned an empty first conversation; the real one ran later under the holder.
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'empty-1'; sm.write(sm.entry_path('lane'), entry)
        for sid, seen in (('empty-1', 1.0), ('real-2', 2.0)):
            sm.peer_core.write(sm.peer_core.path('sessions', 'claude:' + sid),
                               dict(id='claude:' + sid, session=sid, kind='claude', name='lane', hold=entry['hold'], observed=seen))
        self.kill_holder()
        with patch.object(sm, 'resumable', lambda e: e.get('session') == 'real-2'):
            out = sm.resume('lane', timeout=.3)
        self.assertEqual(out['action'], 'resumed')
        self.assertIn('-ry real-2', self.tail())
        self.assertEqual(sm.load('lane')['session'], 'real-2')

    def test_dead_session_resumes_by_name(self):
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-1'; sm.write(sm.entry_path('lane'), entry)
        self.kill_holder()
        self.assertEqual(sm.status(sm.load('lane')), 'dead')
        out = sm.restore()['restored']
        self.assertEqual([r['action'] for r in out], ['resumed'])
        self.assertIn('agent claude -ry sid-1', self.tail())
        self.assertEqual(sm.load('lane')['hold'], entry['hold'])  # same socket: panels keep pointing at it

    def test_a_codex_sm_starts_does_not_stop_at_the_update_picker(self):
        self.launch.stop()  # the real launcher
        with patch.dict(os.environ, SM_TEST_LAUNCHER=''):
            self.assertEqual(sm.launcher('codex', ['-y'])[-3:], ['-c', 'check_for_update_on_startup=false', '-y'])
            self.assertNotIn('check_for_update_on_startup=false', sm.launcher('claude', ['-y']))

    def test_restore_runs_once_per_boot_and_only_where_a_holder_was_killed(self):
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-1'; sm.write(sm.entry_path('lane'), entry)
        self.kill_holder()
        # no exit record and no holder files at all: an entry that died long ago, not with this boot
        sm.write(sm.entry_path('old'), dict(entry, name='old', hold=str(Path(entry['hold']).with_name('gone.sock'))))
        with patch.object(sm, 'boot_time', lambda: 1000.0):
            out = sm.restore()
            self.assertEqual(([r['name'] for r in out['restored']], out['left']), (['lane'], 1))
            self.kill_holder()
            self.assertEqual(sm.restore()['restored'], [])  # the login job loaded again by a reinstall
            self.assertEqual([r['name'] for r in sm.restore(again=True)['restored']], ['lane'])

    def test_a_reboot_brings_back_every_live_session_and_tells_the_busy_ones_to_carry_on(self):
        rows = {}
        for name, state in (('busy', 'working'), ('ended-busy', 'gone'), ('calm', 'idle')):
            self.spawn(name)
            entry = sm.load(name); entry['session'] = 'sid-' + name; sm.write(sm.entry_path(name), entry)
            row = dict(id='claude:sid-' + name, session='sid-' + name, kind='claude', name=name, state=state,
                       hold=entry['hold'], observed=time.time())
            if state == 'gone':
                row['before_end'] = 'working'   # Claude ran its SessionEnd hook as the machine went down
            sm.peer_core.write(sm.peer_core.path('sessions', row['id']), row)
            rows[name] = row
            self.kill_holder(name)
        sent = []
        import peer_delivery
        with patch.object(peer_delivery, 'receive', lambda request, source: sent.append(request) or {'stage': 'queued'}):
            out = sm.restore()['restored']
        self.assertEqual(sorted(r['name'] for r in out if r['action'] == 'resumed'), ['busy', 'calm', 'ended-busy'])
        self.assertEqual(sorted(r['recipient'] for r in sent), ['claude:sid-busy', 'claude:sid-ended-busy'])
        self.assertEqual(sent[0]['body'], sm.REBOOT_NOTE % sm.peer_core.host())
        self.assertEqual(sent[0]['sender']['id'], 'service:sm')

    def test_a_path_the_caller_passes_keeps_the_users_folders(self):
        # Fine passes --env PATH=<its own>; that replaced the merged PATH and a Fine tab had no ~/bin (11/18).
        with patch.object(sm, 'user_path', lambda: '/home/u/bin:/usr/bin:/bin'), \
                patch.object(sm, 'launcher', lambda kind, args: ['/bin/sh', '-c', 'echo "PATH=$PATH"; sleep 60']):
            sm.spawn('pathy', 'claude', str(self.work), env=['PATH=/app/bin:/usr/bin'], timeout=.3)
        self.assertIn('PATH=/home/u/bin:/usr/bin:/bin:/app/bin', self.tail('pathy'))

    def test_tab_new_and_split_pass_env_to_the_agent_they_spawn(self):
        # 11/27: an agent that needed a variable took sm spawn --env and then tab new --attach, two steps.
        import sm_layout as lay
        lay.ws_new('envws', self.work)
        fake = self.temp / 'envagent'
        fake.write_text('#!/bin/sh\necho "FOO=$FOO"; exec sleep 60\n'); fake.chmod(0o755)
        env = dict(os.environ, SM_TEST_LAUNCHER=str(fake))
        env.pop('SM_WORKSPACE', None)
        for argv in (['tab', 'new', '--ws', 'envws', '--name', 'a', '--spawn', 'env-a', '--kind', 'shell', '--env', 'FOO=tab'],
                     ['split', '--ws', 'envws', '--spawn', 'env-b', '--kind', 'shell', '--env', 'FOO=split']):
            out = subprocess.run([sys.executable, str(BIN / 'sm-session')] + argv, env=env, capture_output=True, text=True)
            self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn('FOO=tab', self.tail('env-a'))
        self.assertIn('FOO=split', self.tail('env-b'))

    def test_tab_new_and_split_spawn_workers(self):
        import sm_layout as lay
        lay.ws_new('workers', self.work)
        cli = runpy.run_path(str(BIN / 'sm-session'))['main']
        with patch.object(sm, 'wait_registered', return_value=None), patch('builtins.print'):
            cli(['tab', 'new', '--ws', 'workers', '--spawn', 'tab-worker', '--kind', 'claude', '--worker'])
            cli(['split', '--ws', 'workers', '--spawn', 'split-worker', '--kind', 'claude', '--worker'])
            cli(['split', '--ws', 'workers', '--spawn', 'codex-worker', '--kind', 'codex', '--worker', '--', '-m', 'm'])

        panes = lay.load('workers')['panes']
        for name in ('tab-worker', 'split-worker', 'codex-worker'):
            with self.subTest(name=name):
                entry = sm.load(name)
                self.assertEqual(sm.status(entry), 'running')
                self.assertEqual(panes[entry['pane']]['session'], name)
                self.assertEqual(sm.ADVISOR_OFF in entry['env'], entry['kind'] == 'claude')
        self.assertEqual(sm.load('codex-worker')['args'], ['-y', '-m', 'm'])

    def test_a_file_sent_through_the_relay_into_a_folder_lands_inside_it(self):
        (self.temp / 'cfg/hosts.json').write_text(json.dumps({'far': {'relay': 'hub'}}))
        copy = runpy.run_path(str(BIN / 'sm-session'))['copy']
        src = self.work / 'note.txt'; src.write_text('x')
        sent = []
        fakes = dict(deliver=lambda host, local, dst: sent.append((host, Path(local).name, dst)),
                     remote_test=lambda host, path: path == '~/inbox')
        with patch.dict(copy.__globals__, fakes), patch.object(copy.__globals__['sm'], 'direct', return_value=None):
            for dst in ('far:~/inbox', 'far:~/renamed.txt', 'far:~/fresh/'):
                copy(str(src), dst)
        self.assertEqual(sent, [('far', 'note.txt', '~/inbox/note.txt'), ('far', 'note.txt', '~/renamed.txt'),
                                ('far', 'note.txt', '~/fresh/note.txt')])

    def test_a_folder_named_with_a_slash_copies_its_contents_everywhere(self):
        # 12/08: sm cp DIR/ arch:DST/ made DST/DIR over scp, while the Mac's cp gave DST DIR's files.
        (self.temp / 'cfg/hosts.json').write_text(json.dumps({'far': {'relay': 'hub'}}))
        copy = runpy.run_path(str(BIN / 'sm-session'))['copy']
        src = self.work / 'site'; (src / 'css').mkdir(parents=True)
        (src / 'index.html').write_text('i'); (src / 'css/a.css').write_text('a')
        def remote_ok(host, argv):   # "far" is this machine's own disk, reached as if it were another
            if subprocess.run(argv, capture_output=True).returncode:
                raise ValueError(host + ': failed')
        fakes = dict(remote_ok=remote_ok, remote_test=lambda host, path: os.path.isdir(path),
                     fetch=lambda host, a, b: shutil.copy(a, b), deliver=lambda host, a, b: shutil.copy(a, b))
        with patch.dict(copy.__globals__, fakes), patch.object(copy.__globals__['sm'], 'direct', return_value=None):
            copy(str(src) + '/', 'far:' + str(self.work / 'sent') + '/')
            copy('far:' + str(src) + '/', str(self.work / 'fetched'))
            with self.assertRaises(SystemExit) as done:
                copy(str(src) + '/', str(self.work / 'here'))
            self.assertEqual(done.exception.code, 0)
            (self.work / 'nested').mkdir()
            copy(str(src), 'far:' + str(self.work / 'nested'))
        for dst in ('sent', 'fetched', 'here'):
            with self.subTest(dst=dst):
                self.assertEqual((self.work / dst / 'index.html').read_text(), 'i')
                self.assertEqual((self.work / dst / 'css/a.css').read_text(), 'a')
                self.assertFalse((self.work / dst / 'site').exists())
        self.assertEqual((self.work / 'nested/site/css/a.css').read_text(), 'a')

    def test_a_shell_that_cannot_start_fails_the_spawn_and_tail_still_says_why(self):
        with patch.object(sm, 'launcher', lambda kind, args: ['/bin/sh', '-c', 'echo "python: cannot open run.py"; exit 126']):
            with self.assertRaisesRegex(ValueError, 'exited during startup: python: cannot open run.py'):
                sm.spawn('dead-shell', 'shell', str(self.work), timeout=.3)
        said = sm.tail('dead-shell').decode()
        self.assertIn('python: cannot open run.py', said)
        self.assertIn('dead-shell has ended (exit 126)', said)
        # A one-shot that finished well is a success, however fast.
        with patch.object(sm, 'launcher', lambda kind, args: ['/bin/sh', '-c', 'echo built']):
            self.assertEqual(sm.spawn('quick', 'shell', str(self.work), timeout=.3)['action'], 'spawned')

    def test_a_long_command_a_codex_started_counts_as_background_work(self):
        self.spawn('cx')
        entry = sm.load('cx')
        child = sm.read(Path(entry['hold']).with_suffix('.json'))['child']
        def ps(rows):
            text = '\n'.join('%d %d %s %s' % row for row in rows)
            return patch.object(sm.subprocess, 'run', return_value=SimpleNamespace(stdout=text))
        server = [(500, child, '01:00:00', '/opt/bin/codex'), (501, child, '59:59', '/opt/bin/codex')]
        helpers = [(510, 500, '59:58', '/apps/node_repl'), (511, 500, '59:58', '/opt/bin/codex-code-mode-host')]
        with ps(server + helpers):
            self.assertFalse(sm.background_work(entry))  # only what the Codex runs for itself
        with ps(server + helpers + [(520, 500, '39:00', '/usr/bin/caffeinate'), (521, 520, '39:00', '/usr/bin/timeout')]):
            self.assertTrue(sm.background_work(entry))   # zsh -lc 'caffeinate … node runner' exec'd away its shell
        with ps(server + [(530, 500, '59:55', '/opt/bin/some-mcp-server')]):
            self.assertFalse(sm.background_work(entry))  # started with the Codex: a helper, not a job
        with ps(server + [(540, 501, '05:00', '/bin/zsh')]):
            self.assertTrue(sm.background_work(entry))   # a shell job, as before
        self.assertEqual(sm.elapsed_seconds('1-02:03:04'), 93784)

    def test_a_compressed_codex_rollout_is_a_conversation_to_resume(self):
        import shutil as sh
        home = self.temp / 'codex'
        day = home / 'sessions' / '2026' / '11' / '21'; day.mkdir(parents=True)
        plain = self.temp / 'r.jsonl'; plain.write_text('{"type":"session_meta"}\n{"type":"response_item"}\n')
        entry = dict(kind='codex', session='01a1-old')
        with patch.dict(os.environ, CODEX_HOME=str(home)):
            self.assertFalse(sm.resumable(entry))
            if sh.which('zstd'):
                subprocess.run(['zstd', '-q', str(plain), '-o', str(day / 'rollout-2026-11-21T00-30-20-01a1-old.jsonl.zst')], check=True)
                self.assertTrue(sm.resumable(entry))
            empty = self.temp / 'e.jsonl'; empty.write_text('{"type":"session_meta"}\n')
            (day / 'rollout-x-01a1-empty.jsonl').write_text(empty.read_text())
            self.assertFalse(sm.resumable(dict(entry, session='01a1-empty')))  # no turn: Codex refuses it

    def test_a_restarted_agent_in_a_new_conversation_is_followed(self):
        self.spawn('cx')
        entry = sm.load('cx'); entry['session'] = 'old'; sm.write(sm.entry_path('cx'), entry)
        me = peer_core.process(os.getpid())
        dead = dict(me, start=[0, 0])
        base = dict(kind='claude', name='cx', hold=entry['hold'])
        peer_core.write(peer_core.path('sessions', 'claude:old'), dict(base, id='claude:old', session='old', state='idle',
                        observed=entry['started'] - 999, process=dead))           # before a reboot
        peer_core.write(peer_core.path('sessions', 'claude:new'), dict(base, id='claude:new', session='new', state='idle',
                        observed=entry['started'] + 5, process=me))               # what this start runs
        self.assertEqual(sm.peer_row(sm.load('cx'))['session'], 'new')
        self.assertEqual(sm.load('cx')['session'], 'new')
        # learn_session takes this start's live conversation, not the first row under the holder
        entry = sm.load('cx'); entry.pop('session'); sm.write(sm.entry_path('cx'), entry)
        self.assertEqual(sm.learn_session(sm.load('cx'))['session'], 'new')

    def test_only_sessions_still_running_are_said_to_run_in_the_background(self):
        still_running = runpy.run_path(str(BIN / 'sm-session'))['still_running']
        self.spawn('on'); self.spawn('off')
        sm.stop('off')
        self.assertEqual(still_running(['on', 'off', 'not-here']), ['on'])

    def test_list_one_session_keeps_the_full_row_without_scanning_other_entries(self):
        self.spawn('one'); self.spawn('two')
        expected = next(row for row in sm.ls()['sessions'] if row['name'] == 'one')
        with patch.object(sm, 'entries', side_effect=AssertionError('read every session')):
            self.assertEqual(sm.ls('one')['sessions'], [expected])
            self.assertEqual(sm.ls('missing')['sessions'], [])
            with self.assertRaises(ValueError):
                sm.ls('../one')

    def test_reparent_moves_a_session_under_another_lead_without_restarting_it(self):
        self.spawn('worker', parent='test/claude:old-lead')
        entry = sm.load('worker')
        entry['session'] = 'w1'; sm.write(sm.entry_path('worker'), entry)
        peer_core.write(peer_core.path('sessions', 'claude:w1'), dict(id='claude:w1', session='w1', name='worker',
                        kind='claude', state='idle', hold=entry['hold'], parent='test/claude:old-lead'))
        holder = sm.read(Path(entry['hold']).with_suffix('.json')).get('holder')
        value = sm.reparent('worker', 'test/claude:new-lead')
        self.assertEqual((value['action'], value['before']), ('reparented', 'test/claude:old-lead'))
        entry = sm.load('worker')
        self.assertEqual(entry['parent'], 'test/claude:new-lead')
        self.assertEqual([e for e in entry['env'] if e.startswith('PEER_PARENT=')], ['PEER_PARENT=test/claude:new-lead'])
        self.assertEqual(peer_core.read(peer_core.path('sessions', 'claude:w1'))['parent'], 'test/claude:new-lead')
        self.assertEqual(sm.status(entry), 'running')  # the same holder goes on
        self.assertEqual(sm.read(Path(entry['hold']).with_suffix('.json')).get('holder'), holder)
        # What the running agent's own hooks report from now on: sm's record, not the PEER_PARENT it started with.
        env = dict(PEER_HOLD_SOCK=entry['hold'], PEER_NAME='worker', PEER_PARENT='test/claude:old-lead')
        self.assertEqual(peer_core.sm_parent(env), 'test/claude:new-lead')
        self.assertEqual(peer_core.sm_parent(dict(env, PEER_HOLD_SOCK='/elsewhere.sock')), 'test/claude:old-lead')
        sm.reparent('worker', None)
        self.assertEqual(peer_core.sm_parent(env), None)
        self.assertFalse([e for e in sm.load('worker')['env'] if e.startswith('PEER_PARENT=')])

    def test_ls_reads_the_peer_rows_once(self):
        for i in range(4):
            self.spawn('lane-%d' % i)  # none registered: each falls back to looking through every row
        calls = []
        real = peer_core.sessions
        with patch.object(peer_core, 'sessions', lambda: calls.append(1) or real()):
            listed = sm.ls()['sessions']
        self.assertEqual(len(listed), 4)
        self.assertLessEqual(len(calls), 1)

    def test_sm_follows_the_conversation_the_running_agent_moved_on_to(self):
        self.spawn('lead')
        entry = sm.load('lead'); entry['session'] = 'before'; sm.write(sm.entry_path('lead'), entry)
        me = peer_core.process(os.getpid())
        base = dict(kind='claude', name='lead', hold=entry['hold'], process=me)
        peer_core.write(peer_core.path('sessions', 'claude:before'),
                        dict(base, id='claude:before', session='before', state='gone', observed=100))
        self.assertEqual(sm.peer_row(sm.load('lead'))['state'], 'gone')  # nothing newer yet: it really ended
        peer_core.write(peer_core.path('sessions', 'claude:after'),
                        dict(base, id='claude:after', session='after', state='idle', observed=200))
        row = sm.peer_row(sm.load('lead'))
        self.assertEqual((row['session'], row['state']), ('after', 'idle'))
        self.assertEqual(sm.load('lead')['session'], 'after')  # a sleep and a wake now use this one
        # Another holder's conversation, or a dead one, is not followed.
        other = dict(base, hold='/elsewhere.sock', id='claude:other', session='other', state='idle', observed=300)
        peer_core.write(peer_core.path('sessions', 'claude:other'), other)
        entry = sm.load('lead'); entry['session'] = 'before'; sm.write(sm.entry_path('lead'), entry)
        peer_core.write(peer_core.path('sessions', 'claude:after'),
                        dict(base, id='claude:after', session='after', state='idle', observed=200, process=dict(me, start=[0, 0])))
        self.assertEqual(sm.peer_row(sm.load('lead'))['session'], 'before')
        # A resume holding the name lock is not stalled by it.
        with sm.name_lock('lead'):
            peer_core.write(peer_core.path('sessions', 'claude:after'),
                            dict(base, id='claude:after', session='after', state='idle', observed=200))
            self.assertEqual(sm.peer_row(sm.load('lead'))['session'], 'after')

        # The old SessionEnd can arrive after the new session has registered. Claude's own PID file
        # identifies the selected conversation without opening the rest of peer's historical rows.
        cfg = self.temp / 'claude'
        (cfg / 'sessions').mkdir(parents=True)
        sm.write(cfg / 'sessions' / ('%s.json' % me['pid']), {'sessionId': 'after'})
        peer_core.write(peer_core.path('sessions', 'claude:before'),
                        dict(base, id='claude:before', session='before', state='gone', observed=900))
        entry = sm.load('lead'); entry['session'] = 'before'; sm.write(sm.entry_path('lead'), entry)
        with patch.dict(os.environ, CLAUDE_CONFIG_DIR=str(cfg)), \
                patch.object(peer_core, 'sessions', side_effect=AssertionError('scanned history')):
            self.assertEqual(sm.peer_row(entry)['session'], 'after')
            self.assertEqual(sm.load('lead')['session'], 'after')

    def test_stopped_stays_stopped_until_asked(self):
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-2'; sm.write(sm.entry_path('lane'), entry)
        self.assertEqual(sm.stop('lane')['action'], 'stopped')
        self.assertEqual(sm.status(sm.load('lane')), 'ended')
        self.assertEqual(sm.restore()['restored'], [])
        back = self.spawn()  # the name is the session: spawning an ended name resumes it
        self.assertEqual(back['action'], 'resumed')
        self.assertIn('-ry sid-2', self.tail())

    def test_resume_keeps_the_conversation_and_takes_engine_options(self):
        # Changing a model on resume must not need --fresh, which starts a new conversation.
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-m'; sm.write(sm.entry_path('lane'), entry)
        sm.stop('lane')
        sm.resume('lane', args=['-y', '--model', 'n'])
        self.assertIn('agent claude -ry sid-m --model n', self.tail())
        sm.stop('lane')
        again = self.spawn(args=['--model', 'o'])  # spawning the ended name resumes it with these options
        self.assertEqual(again['action'], 'resumed')
        self.assertIn('-ry sid-m --model o', self.tail())

    def test_agy_resumes_its_registered_conversation_without_exposing_pull_only_harnesses(self):
        for kind in ('pi', 'omp', 'opencode'):
            with self.subTest(kind=kind), self.assertRaisesRegex(ValueError, 'kind'):
                sm.spawn('not-a-launch-choice', kind, str(self.work), timeout=.01)
        started = sm.spawn('gravity', 'agy', str(self.work), args=['--sandbox'], timeout=.1)
        entry = sm.load('gravity')
        entry['session'] = 'conversation-id'
        sm.write(sm.entry_path('gravity'), entry)
        sm.stop('gravity')
        resumed = sm.resume('gravity', timeout=.1)
        self.assertEqual((resumed['hold'], resumed['action']), (started['hold'], 'resumed'))
        self.assertIn('agent agy --conversation conversation-id --dangerously-skip-permissions --sandbox', self.tail('gravity'))

    def test_agy_gets_permission_skip_unless_asked_and_keeps_it_and_its_model_over_a_resume(self):
        self.assertEqual(sm.unattended('agy', ['--model', 'm']), ['--dangerously-skip-permissions', '--model', 'm'])
        self.assertEqual(sm.unattended('agy', ['--model', 'm'], ask=True), ['--model', 'm'])
        self.assertEqual(sm.unattended('agy', ['--dangerously-skip-permissions']), ['--dangerously-skip-permissions'])
        sm.spawn('front', 'agy', str(self.work), args=['--model', 'gemini-4-carbon-high', 'first message'], timeout=.1)
        entry = sm.load('front')
        entry['session'] = 'conversation-id'
        sm.write(sm.entry_path('front'), entry)
        sm.stop('front')
        sm.resume('front', timeout=.1)
        # permissions and model come back; the first message is not sent again
        self.assertIn('agent agy --conversation conversation-id --dangerously-skip-permissions --model gemini-4-carbon-high',
                      self.tail('front'))
        self.assertNotIn('first message', self.tail('front').splitlines()[-1])
        sm.stop('front')
        sm.resume('front', timeout=.1, args=['--model', 'gemini-4-neon-low'])  # a new model replaces the old
        last = self.tail('front').splitlines()[-1]
        self.assertIn('--model gemini-4-neon-low', last)
        self.assertNotIn('carbon', last)
        # --ask keeps the prompts, across the resume too
        sm.spawn('careful', 'agy', str(self.work), args=['--model', 'm'], ask=True, timeout=.1)
        entry = sm.load('careful')
        entry['session'] = 'conversation-id'
        sm.write(sm.entry_path('careful'), entry)
        sm.stop('careful')
        sm.resume('careful', timeout=.1)
        self.assertNotIn('--dangerously-skip-permissions', self.tail('careful').splitlines()[-1])

    def test_ready_spawn_persists_the_id_even_if_registration_lands_between_reads(self):
        entry = dict(name='race', kind='agy', hold=str(self.temp / 'holder.sock'), started=time.time(), session=None)
        raw = dict(id='agy:late', kind='agy', name='race', session='late', state='idle', hold=entry['hold'],
                   process=peer_core.process(os.getpid()), observed=time.time())
        peer_core.write(peer_core.path('sessions', raw['id']), raw)
        with patch.object(peer_core, 'sessions', side_effect=[[], [raw], [raw]]), patch.object(sm, 'status', return_value='running'):
            self.assertEqual(sm.wait_registered(entry, 2)['session'], 'late')
        self.assertEqual(sm.load('race')['session'], 'late')

    def test_fresh_starts_a_new_engine_session(self):
        self.spawn(args=['--model', 'm'])
        entry = sm.load('lane'); entry['session'] = 'sid-3'; sm.write(sm.entry_path('lane'), entry)
        sm.stop('lane')
        new = self.spawn(fresh=True, args=['--model', 'n'])
        self.assertEqual(new['action'], 'spawned')
        self.assertIsNone(sm.load('lane')['session'])
        text = self.tail()
        self.assertIn('--model n', text)
        self.assertNotIn('-ry', text)
        with self.assertRaisesRegex(ValueError, 'running'):
            self.spawn(fresh=True)

    def test_fresh_moves_the_ended_conversation_off_the_name(self):
        # 12/10: after a few --fresh starts peer listed several ended agents of one name and could not say which to use.
        self.spawn()
        for n in ('one', 'two'):
            sm.stop('lane')
            ident = 'claude:' + n
            peer_core.write(peer_core.path('sessions', ident), dict(id=ident, session=n, name='lane', kind='claude', state='gone'))
            names = peer_core.read(peer_core.root() / 'names.json')
            peer_core.write(peer_core.root() / 'names.json', dict(names, lane=ident))
            self.spawn(fresh=True)
        self.assertEqual([peer_core.session('claude:' + n)['name'] for n in ('one', 'two')], ['lane-2', 'lane-3'])
        self.assertEqual(peer_core.read(peer_core.root() / 'names.json'), {'lane-2': 'claude:one', 'lane-3': 'claude:two'})

    def test_attach_brings_it_back(self):
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-4'; sm.write(sm.entry_path('lane'), entry)
        self.kill_holder()
        calls, real = [], sm.subprocess.run
        def run(cmd, *a, **k):
            if 'attach' in cmd:
                calls.append(cmd)
                raise SystemExit(0)  # the viewer would stay attached; stop the loop here
            return real(cmd, *a, **k)
        def execv(path, argv):
            calls.append(argv)
            raise SystemExit(0)  # a peer-hold that rejoins replaces this process instead
        with patch.object(sm.subprocess, 'run', run), patch.object(sm.os, 'execv', execv), self.assertRaises(SystemExit):
            sm.attach('lane')
        self.assertTrue(calls[0][0].endswith('peer-hold') and calls[0][1:3] == ['attach', '--sock'])
        if sm.hold_rejoins():
            self.assertEqual(calls[0][calls[0].index('--rejoin'):], ['--rejoin', '0', '--', str(sm.BIN / 'sm-session'), 'attach', 'lane'])
        self.assertIn('-ry sid-4', self.tail())

    def test_name_of_a_live_session_elsewhere_is_refused(self):
        root = Path(os.environ['PEER_STATE'])
        (root / 'sessions').mkdir(parents=True)
        proc = peer_core.process(os.getpid())
        peer_core.write(peer_core.path('sessions', 'claude:x'), dict(id='claude:x', session='x', name='fine-one', kind='claude',
                                                                     host='test', target='fine:abc', process=proc, state='idle'))
        (root / 'names.json').write_text(json.dumps({'fine-one': 'claude:x'}))
        with self.assertRaisesRegex(ValueError, 'live session'):
            self.spawn('fine-one')

    def test_env_carries_name_pane_and_parent(self):
        self.spawn(pane='P-1', parent='mac/claude:lead', env=['X=1'])
        entry = sm.load('lane')
        self.assertTrue(entry['visible'])
        for item in ('PEER_NAME=lane', 'SM_PANE_ID=P-1', 'PEER_VISIBLE=1', 'PEER_PARENT=mac/claude:lead', 'X=1'):
            self.assertIn(item, entry['env'])
        with self.assertRaisesRegex(ValueError, 'cannot set'):
            self.spawn('other', env=['PEER_NAME=evil'])

    def test_shell_pane_is_held_and_restarts(self):
        self.launch.stop()  # real launcher: kind=shell runs $SHELL -l under the holder
        try:
            with patch.dict(os.environ, SHELL='/bin/sh'):
                out = sm.spawn('dev', 'shell', str(self.work), timeout=.3)
                self.assertEqual((out['action'], out['status']), ('spawned', 'running'))
                self.kill_holder('dev')
                self.assertEqual(sm.restore()['restored'][0]['action'], 'resumed')
                self.assertEqual(sm.status(sm.load('dev')), 'running')
        finally:
            self.launch.start()

    def test_a_shell_pane_keeps_one_shell_without_its_name_and_it_ends_with_the_pane(self):
        """12/06: a reconnect gave a new shell. Each unbound shell pane now has its own held shell (sh-<pane>)."""
        import sm_layout as lay
        cli = runpy.run_path(str(BIN / 'sm-session'))['main']
        self.launch.stop()  # real launcher: kind=shell runs $SHELL -l under the holder
        try:
            with patch.dict(os.environ, SHELL='/bin/sh'):
                os.environ.pop('SM_TEST_LAUNCHER')  # a real /bin/sh (patch.dict puts it back)
                lay.ws_new('shws', self.work)
                first = lay.load('shws')['tabs'][0]['focus']
                name = sm.ensure_pane_shell('shws', first)
                entry = sm.load(name)
                self.assertEqual((name, entry['pane_shell'], entry['cwd'], sm.status(entry)),
                                 (sm.pane_shell_name(first), 'shws', str(self.work.resolve()), 'running'))
                self.assertEqual(sm.ensure_pane_shell('shws', first), name)
                self.assertEqual(sm.load(name)['hold'], entry['hold'])  # the same shell, not a second one
                time.sleep(.5)
                # An agent started in it must not take the shell's name; it still knows its pane and workspace.
                screen = sm.keys(name, ['echo', 'Space', 'N=$' + '{PEER_NAME:-none}', 'Space', 'W=$SM_WORKSPACE', 'Enter'],
                                 wait=1).decode()
                self.assertIn('N=none W=shws', screen)
                self.assertNotIn(name, [r['name'] for r in sm.ls()['sessions']])

                second = lay.split('shws', first, 'right', .5, None, True)
                other = sm.ensure_pane_shell('shws', second)
                with patch('builtins.print'):
                    cli(['close', second, '--ws', 'shws'])
                self.assertFalse(sm.read(sm.entry_path(other)))
                self.assertEqual(sm.status(entry), 'running')  # the pane left open keeps its shell
                with self.assertRaisesRegex(ValueError, 'not a shell pane'):
                    sm.ensure_pane_shell('shws', second)  # a late reconnect does not bring it back

                self.kill_holder(name)
                self.assertEqual(sm.restore()['restored'], [])  # it starts again when its pane is shown, not at boot
                gone = subprocess.run([sys.executable, str(BIN / 'sm-session'), 'attach', '--pane-shell', second,
                                       '--ws', 'shws'], capture_output=True, text=True, stdin=subprocess.DEVNULL)
                self.assertEqual(gone.returncode, 3, gone.stderr)
        finally:
            self.launch.start()

    def test_a_pane_shell_knows_the_agent_commands(self):
        import sm_layout as lay
        self.launch.stop()
        try:
            for shell in ('/bin/zsh', '/bin/bash'):
                if not Path(shell).exists():
                    continue
                home = self.temp / ('home-' + Path(shell).name); home.mkdir()
                (home / '.zshrc').write_text('')  # no zsh-newuser-install screen
                with self.subTest(shell=shell), patch.dict(os.environ, SHELL=shell, HOME=str(home)):
                    os.environ.pop('SM_TEST_LAUNCHER')
                    ws = 'fn' + Path(shell).name
                    lay.ws_new(ws, self.work)
                    name = sm.ensure_pane_shell(ws, lay.load(ws)['tabs'][0]['focus'])
                    time.sleep(1)
                    screen = sm.keys(name, ['type', 'Space', 'agy', 'Enter'], wait=1.5).decode()
                    self.assertRegex(screen, r'agy is a (shell )?function')
                    # Not taken (a prompt word): it runs as typed, each argument whole. A stand-in omo shows them.
                    bindir = home / 'bin'; bindir.mkdir()
                    (bindir / 'omo').write_text('#!/bin/sh\nfor a in "$@"; do echo "arg[$a]"; done\n')
                    (bindir / 'omo').chmod(0o755)
                    screen = sm.keys(name, ['PATH=' + str(bindir) + ':$PATH', 'Space', 'omo', 'Space', "'two words'",
                                            'Space', 'x', 'Enter'], wait=1.5).decode()
                    self.assertIn('arg[two words]', screen)
                    self.assertIn('arg[x]', screen)
                    began = time.monotonic()
                    sm.reap_pane_shell(lay.load(ws)['tabs'][0]['focus'])
                    self.assertLess(time.monotonic() - began, 3)  # a hangup ends it; SIGTERM waited 10 s
        finally:
            self.launch.start()

    def test_an_agent_typed_into_a_pane_shell_runs_as_a_session_and_gives_the_pane_back(self):
        """12/06 SEOL: agy started in a shell pane should be an sm agent; quitting it brings the shell back."""
        import sm_layout as lay
        for kind, args in (('agy', []), ('agy', ['-m', 'x', '--sandbox']), ('claude', []), ('codex', ['-m', 'y'])):
            self.assertTrue(sm.takes_over(kind, args), (kind, args))
        for kind, args in (('agy', ['models']), ('claude', ['-p', 'hi']), ('claude', ['mcp', 'list']),
                           ('codex', ['exec', 'x']), ('claude', ['--version']), ('omo', ['x'])):
            self.assertFalse(sm.takes_over(kind, args), (kind, args))
        lay.ws_new('agws', self.work)
        pane = lay.load('agws')['tabs'][0]['focus']
        shell = sm.ensure_pane_shell('agws', pane)  # the stand-in launcher: a held process is enough here
        tty = SimpleNamespace(isatty=lambda: True)
        with patch.dict(os.environ, SM_PANE_ID=pane, SM_WORKSPACE='agws'), patch('sys.stdin', tty), \
                patch('sys.stdout', tty), patch.object(sm, 'wait_registered', return_value=None), patch('builtins.print'), \
                patch('os.getcwd', return_value=str(self.work)):  # the shell's folder
            self.assertEqual(sm.pane_agent('agy', ['models']), sm.PASS_THROUGH)
            with ThreadPoolExecutor(1) as pool:
                done = pool.submit(sm.pane_agent, 'agy', [])
                for _ in range(100):
                    name = lay.load('agws')['panes'][pane].get('session')
                    if name:
                        break
                    time.sleep(.1)
                self.assertEqual(name, 'w-agy')
                self.assertEqual(sm.load(name)['shell_pane'], pane)
                self.assertEqual(sm.kept_shells('agws'), {pane})  # its shell waits underneath
                sm.stop(name)
                self.assertEqual(done.result(timeout=10), 0)
                self.assertTrue(sm.is_shell_pane(lay.load('agws')['panes'][pane]))
                # Typed again: a new conversation under the same name, not w-agy-2.
                again = pool.submit(sm.pane_agent, 'agy', [])
                for _ in range(100):
                    if lay.load('agws')['panes'][pane].get('session'):
                        break
                    time.sleep(.1)
                self.assertEqual(lay.load('agws')['panes'][pane].get('session'), 'w-agy')
                self.assertEqual(sm.status(sm.load('w-agy')), 'running')
                sm.stop('w-agy')
                self.assertEqual(again.result(timeout=10), 0)
        self.assertTrue(sm.is_shell_pane(lay.load('agws')['panes'][pane]))
        self.assertEqual(sm.status(sm.load(shell)), 'running')  # the same shell to come back to

    def test_keys_type_into_the_session_and_return_its_screen(self):
        """sm keys: answer a screen that stops an agent you started (tmux send-keys), and see what happened."""
        self.assertEqual(sm.encode_keys(['Down', 'Enter', 'C-c', 'hi']), b'\x1b[B\r\x03hi')
        self.launch.stop()
        try:
            with patch.dict(os.environ, SHELL='/bin/sh'):
                sm.spawn('dev', 'shell', str(self.work), timeout=.3)
                time.sleep(.5)
                # the stand-in agent only sleeps; the terminal echoing the line shows the keys reached it
                screen = sm.keys('dev', ['echo', 'Space', 'typed-$((40+2))', 'Enter'], wait=1).decode()
                self.assertIn('echo typed-$((40+2))\n', screen)
                sm.stop('dev')
                with self.assertRaisesRegex(ValueError, 'not running'):
                    sm.keys('dev', ['Enter'])
        finally:
            self.launch.start()

    def test_upgrade_restarts_an_idle_session_running_an_older_engine(self):
        """A session restarts into the installed version once idle — same name, same conversation."""
        self.spawn('old')
        e = sm.load('old'); e['started'] = time.time() - 3600; e['session'] = 'conv-1'; sm.write(sm.entry_path('old'), e)
        engine = self.temp / 'claude-new'; engine.write_text('new'); os.utime(engine, (time.time(), time.time()))
        idle = dict(state='idle')
        with patch.object(sm, 'tools', lambda: {'claude': str(engine)}), \
                patch.object(sm, 'peer_row', lambda entry: idle), \
                patch.object(sm, 'quiet_since', lambda entry, row: time.time() - 600), \
                patch.object(sm, 'looked_at', lambda entry: False), \
                patch.object(sm, 'background_work', lambda entry: False), \
                patch.object(sm, 'resumable', lambda entry: True):
            planned = sm.upgrade(dry_run=True, engines=False)['upgrade']
            self.assertEqual([(d['name'], d['action']) for d in planned], [('old', 'would-upgrade')])
            self.assertIn('claude updated', planned[0]['why'])
            with patch.object(sm, 'looked_at', lambda entry: True):  # on screen: the user may be typing, wait longer
                self.assertEqual(sm.upgrade(engines=False)['upgrade'][0]['action'], 'pending')
            # being shown right now does not reset the quiet time (a visible pane is "seen" every moment)
            with patch.object(sm, 'looked_at', lambda entry: True), \
                    patch.object(sm, 'quiet_since', lambda entry, row: time.time() - 31 * 60):
                self.assertEqual(sm.upgrade(dry_run=True, engines=False)['upgrade'][0]['action'], 'would-upgrade')
            done = sm.upgrade(engines=False)['upgrade']
            self.assertEqual([(d['name'], d['action']) for d in done], [('old', 'upgraded')])
            after = sm.load('old')
            self.assertEqual(sm.status(after), 'running')
            self.assertGreater(after['started'], time.time() - 60)
            self.assertNotIn('slept', after)
            self.assertEqual(sm.upgrade(engines=False)['upgrade'], [], 'now current: nothing more to do')
            with patch.object(sm, 'peer_row', lambda entry: dict(state='working')):
                os.utime(engine, (time.time() + 5, time.time() + 5))
                self.assertEqual(sm.upgrade(engines=False)['upgrade'][0]['hold'], 'it is working')

    def test_a_codex_that_does_not_start_is_rolled_back_and_never_restarted_into(self):
        # 11/18: an update left codex unable to start and every Codex session sm restarted into it ended.
        installed = []
        versions = iter(['0.168.0', '', '0.168.0'])   # before, after the bad install, after going back
        view = SimpleNamespace(stdout='0.169.1\n', returncode=0)
        with patch.object(sm, 'engine_version', lambda kind='codex': next(versions)), \
                patch.object(sm, 'install_codex', lambda v: installed.append(v) or (True, '')), \
                patch.object(sm.subprocess, 'run', lambda *a, **k: view):
            result = sm.update_engines(force=True)
        self.assertEqual(installed, ['0.169.1', '0.168.0'])
        self.assertEqual((result['installed'], result['rolled_back']), (None, '0.168.0'))
        self.assertIn('does not start', result['error'])

        self.spawn('cx')
        e = sm.load('cx'); e['kind'] = 'codex'; e['started'] = time.time() - 3600; e['session'] = 'c-1'
        sm.write(sm.entry_path('cx'), e)
        engine = self.temp / 'codex-new'; engine.write_text('new'); os.utime(engine, (time.time(), time.time()))
        with patch.object(sm, 'tools', lambda: {'codex': str(engine)}), \
                patch.object(sm, 'engine_version', lambda kind='codex': ''), \
                patch.object(sm, 'peer_row', lambda entry: dict(state='idle')), \
                patch.object(sm, 'quiet_since', lambda entry, row: time.time() - 600), \
                patch.object(sm, 'looked_at', lambda entry: False), \
                patch.object(sm, 'background_work', lambda entry: False), \
                patch.object(sm, 'resumable', lambda entry: True):
            done = sm.upgrade(engines=False)['upgrade']
        self.assertEqual((done[0]['action'], done[0]['hold']), ('pending', 'the installed codex does not start'))
        self.assertEqual(sm.status(sm.load('cx')), 'running')

    def test_an_upgrade_that_cannot_restart_leaves_the_session_asleep(self):
        """Ended by the upgrade, not by anyone: a message or a look must still bring it back. A start that dies after
        the old peer row made it look registered counts as failed too."""
        self.spawn('old')
        e = sm.load('old'); e['started'] = time.time() - 3600; e['session'] = 'conv-1'; sm.write(sm.entry_path('old'), e)
        engine = self.temp / 'claude-new'; engine.write_text('new'); os.utime(engine, (time.time(), time.time()))

        def dies_after_registering(name, timeout=30, args=()):
            entry = sm.load(name); entry.pop('slept', None); sm.write(sm.entry_path(name), entry)
            return dict(name=name, action='resumed')  # the holder is gone: _end stopped it and nothing started

        with patch.object(sm, 'tools', lambda: {'claude': str(engine)}), \
                patch.object(sm, 'peer_row', lambda entry: dict(state='idle')), \
                patch.object(sm, 'quiet_since', lambda entry, row: time.time() - 600), \
                patch.object(sm, 'looked_at', lambda entry: False), \
                patch.object(sm, 'background_work', lambda entry: False), \
                patch.object(sm, 'resumable', lambda entry: True), \
                patch.object(sm, 'UPGRADE_SETTLE', 0), \
                patch.object(sm, 'resume', dies_after_registering):
            done = sm.upgrade(engines=False)['upgrade']
        self.assertEqual([(d['name'], d['action']) for d in done], [('old', 'failed')])
        self.assertTrue(sm.load('old').get('slept'), 'asleep, so a message wakes it')

    def test_a_claude_never_spoken_to_starts_fresh_instead_of_failing_to_resume(self):
        """Claude keeps no transcript before its first message: resuming that id ends in "No conversation found"."""
        self.spawn('new')
        entry = sm.load('new'); entry['session'] = 'no-transcript'; sm.write(sm.entry_path('new'), entry)
        sm.stop('new')
        with patch.object(sm, 'resumable', lambda entry: False):
            done = sm.resume('new', args=['-m', 'x'])
        self.assertIn('fresh', done['action'])
        self.assertEqual(sm.status(sm.load('new')), 'running')
        self.assertNotEqual(sm.load('new').get('session'), 'no-transcript', 'the new start gets its own id')
        sm.stop('new')
        entry = sm.load('new'); entry['args'] = ['-ry', 'old-thread']; sm.write(sm.entry_path('new'), entry)
        with patch.object(sm, 'resumable', lambda entry: False):
            self.assertEqual(sm.resume('new')['action'], 'resumed', 'a Fine tab reopened on an old conversation')
        home = self.temp / 'claude-home'; (home / 'projects/p').mkdir(parents=True)
        env = {k: v for k, v in os.environ.items() if k != 'SM_TEST_LAUNCHER'}
        env['CLAUDE_CONFIG_DIR'] = str(home)
        with patch.dict(os.environ, env, clear=True):
            self.assertFalse(sm.resumable(dict(kind='claude', session='s1')))
            (home / 'projects/p/s1.jsonl').write_text('{}')
            self.assertTrue(sm.resumable(dict(kind='claude', session='s1')))

    def test_spawn_with_a_conversation_named_resumes_exactly_that(self):
        self.assertEqual(sm.unattended('codex', ['-ry', 'thread-1'], False), ['-ry', 'thread-1'], 'no -y beside -ry')
        self.assertEqual(sm.unattended('codex', [], False), ['-y'])
        self.spawn('moved')
        entry = sm.load('moved'); entry['session'] = 'older'; sm.write(sm.entry_path('moved'), entry)
        sm.stop('moved')
        sm.spawn('moved', 'claude', str(self.work), args=['-ry', 'thread-1'])  # an ended name, retried
        out = sm.tail('moved').decode()
        self.assertIn('-ry thread-1', out)
        self.assertNotIn('older', out)

    def test_an_older_row_on_the_same_holder_does_not_hide_the_live_one(self):
        entry = dict(session='new', hold='/h.sock', started=100)
        rows = [dict(id='claude:old', name='x-2', session='old', hold='/h.sock', state='gone', observed=50),
                dict(id='claude:new', name='x', session='new', hold='/h.sock', state='idle', observed=200)]
        with patch.object(sm.peer_core, 'sessions', lambda: rows), patch.object(sm.peer_core, 'public', lambda r: r):
            self.assertEqual(sm.peer_row(entry)['id'], 'claude:new')
            self.assertEqual(sm.peer_row(dict(entry, session=None))['id'], 'claude:new', 'no id yet: the newest')

    def test_a_startup_failure_says_why(self):
        self.spawn('bad')
        sm.stop('bad')
        with patch.object(sm, 'last_screen', lambda name: b'\x1b[?2026h\x1b[H\x1b[2JNo conversation found with session ID: s1\r\n>\r\n\x1b[<u'):
            message = sm.startup_failure('bad')
        self.assertIn('exited during startup: No conversation found with session ID: s1', message)
        self.assertIn('sm screen bad', message)

    def test_launchers_are_found_through_the_interactive_shell(self):
        """launchd's login shell does not read .zshrc: ccv is only on PATH in an interactive shell (Mac, 11/07)."""
        shell = self.temp / 'fake-shell'
        shell.write_text('#!/bin/sh\necho noise from a shell rc\nprintf "\\nSM_PATH=%s\\n" "/from/interactive:/usr/bin"\n')
        shell.chmod(0o755)
        env = {k: v for k, v in os.environ.items() if k != 'SM_TEST_LAUNCHER'}
        env.update(SHELL=str(shell), PATH='/usr/bin:/bin')
        code = 'import sys; sys.path.insert(0, %r); import os, sm_session as sm; sm.find_launchers(); print(os.environ["PATH"])' % str(BIN)
        out = subprocess.run([sys.executable, '-c', code], env=env, capture_output=True, text=True)
        self.assertEqual(out.stdout.strip(), '/from/interactive:/usr/bin', out.stderr)

    def test_adopted_but_still_in_tmux_is_never_resumed(self):
        name = 'smt' + secrets_hex()
        subprocess.run(['tmux', 'new-session', '-d', '-s', name, 'sleep 30'], check=True)
        try:
            pane = subprocess.run(['tmux', 'display', '-p', '-t', '=' + name + ':', '#{pane_id}'], capture_output=True, text=True).stdout.strip()
            sm.write(sm.entry_path('lane'), dict(name='lane', kind='claude', host='test', cwd=str(self.work), session='sid-9',
                                                 hold=str(self.temp / 'sm/hold/x.sock'), env=[], args=[], tmux_pane=pane, adopted=True))
            self.assertEqual(sm.status(sm.load('lane')), 'tmux')
            self.assertEqual(sm.restore()['restored'], [])
            self.assertEqual(self.spawn()['action'], 'already-running')
            entry = sm.load('lane'); entry['migrated'] = 1; sm.write(sm.entry_path('lane'), entry)
            self.assertEqual(sm.status(sm.load('lane')), 'dead')  # migrated: its holder is what counts
        finally:
            subprocess.run(['tmux', 'kill-session', '-t', '=' + name])

    def test_spawn_from_inside_an_agent_gets_a_clean_environment(self):
        dirty = {'CLAUDECODE': '1', 'CLAUDE_CODE_CHILD_SESSION': '1', 'CLAUDE_CODE_MESSAGING_TOKEN': 'secret',
                 'CLAUDE_PID': '1', 'PEER_HOLD_SOCK': '/x.sock', 'PEER_LAUNCHED': '1', 'SM_PANE_ID': 'p-other',
                 'CLAUDE_CODE_EXECUTABLE': '/keep/me'}
        names = ['CLAUDECODE', 'CLAUDE_CODE_CHILD_SESSION', 'CLAUDE_CODE_MESSAGING_TOKEN', 'PEER_LAUNCHED', 'SM_PANE_ID',
                 'PEER_HOLD_SOCK', 'CLAUDE_CODE_EXECUTABLE', 'PEER_NAME', 'FINE_INITIAL_PROMPT', 'GHOSTTY_BIN_DIR']
        # print only these names' values, never the whole environment (it holds keys)
        dump = lambda kind, args: ['/bin/sh', '-c', ' '.join('echo %s=${%s};' % (n, n) for n in names) + ' sleep 60']
        dirty.update(FINE_INITIAL_PROMPT='first question', GHOSTTY_BIN_DIR='/g')
        with patch.dict(os.environ, dirty), patch.object(sm, 'launcher', dump):
            self.spawn(args=[])
        env = self.tail()
        for gone in ('FINE_INITIAL_PROMPT=first', 'GHOSTTY_BIN_DIR=/g'):
            self.assertNotIn(gone, env)
        self.assertEqual(sm.clean_env()['TERM_PROGRAM'], 'ghostty')
        with patch.dict(os.environ, {}, clear=False):
            os.environ.pop('LANG', None)
            self.assertTrue(sm.clean_env()['LANG'].endswith('UTF-8'))
        for gone in ('CLAUDECODE=1', 'CLAUDE_CODE_CHILD_SESSION=1', 'secret', 'PEER_LAUNCHED=1', 'p-other', 'PEER_HOLD_SOCK=/x.sock'):
            self.assertNotIn(gone, env)
        self.assertIn('CLAUDE_CODE_EXECUTABLE=/keep/me', env)
        self.assertIn('PEER_NAME=lane', env)

    def test_idle_past_the_cache_sleeps_and_wakes_on_use(self):
        old = time.time() - 70 * 60
        rows = {'lane': dict(state='idle', since=old), 'busy': dict(state='working', since=old),
                'fresh': dict(state='idle', since=time.time() - 10 * 60), 'keep-x': dict(state='idle', since=old)}
        for name in rows:
            self.spawn(name)
        entry = sm.load('lane'); entry['session'] = 'sid-s'; sm.write(sm.entry_path('lane'), entry)
        for name in rows:
            e = sm.load(name); e['session'] = e.get('session') or 'sid-' + name; sm.write(sm.entry_path(name), e)
            self.age(name)
        with patch.object(sm, 'peer_row', lambda e: rows.get(e['name'])), \
                patch.object(sm, 'awake_prefixes', lambda: ['keep-']):
            plan = sm.sleep(dry_run=True)['sleep']
            self.assertIn('keep-x matches awake_prefixes', [r.get('reason') for r in plan])
            self.assertEqual([r['name'] for r in plan if r['action'] == 'would-sleep'], ['lane'])
            done = sm.sleep()['sleep']
        self.assertEqual([(r['name'], r['action']) for r in done if r['action'] == 'slept'], [('lane', 'slept')])
        self.assertEqual(sm.status(sm.load('lane')), 'ended')
        self.assertTrue(sm.load('lane')['slept'])
        self.assertEqual(sm.restore()['restored'], [])  # boot leaves sleepers asleep; use wakes them
        woke = sm.wake('lane')
        self.assertEqual(woke['action'], 'resumed')
        self.assertNotIn('slept', sm.load('lane'))
        self.assertIn('-ry sid-s', self.tail())
        sm.stop('lane')
        self.assertEqual(sm.wake('lane')['action'], 'awake')  # stopped on purpose: a message does not wake it

    def test_a_viewer_survives_sleep_and_comes_back_on_wake(self):
        import pty, select as sel
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-v'; sm.write(sm.entry_path('lane'), entry)
        self.age('lane')
        pid, fd = pty.fork()
        if pid == 0:
            os.execv(sys.executable, [sys.executable, str(BIN / 'sm-session'), 'attach', 'lane', '--passive'])
        def read_until(text, timeout=6):
            buf, end = b'', time.time() + timeout
            while text.encode() not in buf and time.time() < end:
                if sel.select([fd], [], [], .1)[0]:
                    try:
                        buf += os.read(fd, 65536)
                    except OSError:
                        break
            return text.encode() in buf
        try:
            self.assertTrue(read_until('agent claude'))
            with patch.object(sm, 'peer_row', lambda e: dict(state='idle', since=time.time() - 4000)):
                done = sm.sleep()['sleep']
            self.assertEqual([d.get('action') for d in done], ['slept'], done)  # a passive viewer is not a screen
            time.sleep(1.5)
            self.assertEqual(sm.status(sm.load('lane')), 'ended', 'the leftover viewer must not wake it')
            self.assertEqual(os.waitpid(pid, os.WNOHANG), (0, 0), 'the viewer must stay while its session sleeps')
            sm.wake('lane')  # e.g. a message arrived
            self.assertTrue(read_until('-ry sid-v'), 'the viewer re-attaches by itself after a wake')
        finally:
            os.kill(pid, signal.SIGKILL); os.waitpid(pid, 0); os.close(fd)

    def test_opening_a_pane_wakes_it_and_a_stop_while_shown_waits_for_a_key(self):
        import pty, select as sel
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-k'; sm.write(sm.entry_path('lane'), entry)
        time.sleep(.3)
        sm.stop('lane')  # e.g. stopped to save quota
        pid, fd = pty.fork()
        if pid == 0:
            os.execv(sys.executable, [sys.executable, str(BIN / 'sm-session'), 'attach', 'lane'])
        def read_until(text, timeout=6):
            buf, end = b'', time.time() + timeout
            while text.encode() not in buf and time.time() < end:
                if sel.select([fd], [], [], .1)[0]:
                    try:
                        buf += os.read(fd, 65536)
                    except OSError:
                        break
            return text.encode() in buf
        try:
            self.assertTrue(read_until('-ry sid-k'), 'opening the pane brings it back')
            self.assertEqual(sm.status(sm.load('lane')), 'running')
            sm.stop('lane')  # stopped while shown (to save quota): respected, the pane waits
            time.sleep(1.5)
            self.assertEqual(sm.status(sm.load('lane')), 'ended')
            os.write(fd, b'x')
            for _ in range(40):
                if sm.status(sm.load('lane')) == 'running':
                    break
                time.sleep(.1)
            self.assertEqual(sm.status(sm.load('lane')), 'running', 'a key in the pane starts it again')
        finally:
            os.kill(pid, signal.SIGKILL); os.waitpid(pid, 0); os.close(fd)

    def test_each_start_gets_its_own_scope(self):
        # A dead holder's leftover programs can keep its scope alive; the next start must not reuse that name.
        with patch.object(sm.sys, 'platform', 'linux'), patch.object(sm.shutil, 'which', lambda _: '/usr/bin/systemd-run'), \
                patch.dict(os.environ, {'XDG_RUNTIME_DIR': '/run/user/1000'}):
            first = sm.scope_prefix('/x/hold/a25ec181.sock')
            second = sm.scope_prefix('/x/hold/a25ec181.sock')
        unit = lambda cmd: cmd[cmd.index('--unit') + 1]
        self.assertTrue(unit(first).startswith('peer-hold-a25ec181-'), first)  # the memory cap drop-in matches peer-hold-*
        self.assertNotEqual(unit(first), unit(second))

    def test_a_workspace_sleeps_as_a_whole(self):
        import sm_layout as lay
        lay.ws_new('proj', self.work)
        old, recent = time.time() - 70 * 60, time.time() - 5 * 60
        rows = {'a': dict(state='idle', since=old), 'b': dict(state='idle', since=recent)}
        for name in rows:
            self.spawn(name, env=['SM_WORKSPACE=proj'])
            e = sm.load(name); e['session'] = 'sid-' + name; sm.write(sm.entry_path(name), e)
            self.age(name)
        with patch.object(sm, 'peer_row', lambda e: rows.get(e['name'])):
            done = sm.sleep()['sleep']
            self.assertEqual([d['action'] for d in done], ['awake'], done)  # b was active 5 min ago: proj stays awake
            rows['b']['since'] = old
            done = sm.sleep()['sleep']
        self.assertEqual(sorted(d['name'] for d in done if d['action'] == 'slept'), ['a', 'b'])

    def test_an_agent_unused_for_days_sleeps_alone_in_an_awake_workspace(self):
        import sm_layout as lay
        lay.ws_new('busy', self.work)
        now = time.time()
        long_ago, yesterday, old = now - 4 * 86400, now - 86400, now - 70 * 60
        rows = {'lead': dict(state='working', since=now),
                'stale': dict(state='idle', since=old),        # last turn 4 days ago (on its own row, below)
                'fresh': dict(state='idle', since=old, turn_ok_at=yesterday),      # used yesterday
                'restarted': dict(state='idle', since=old, turn_ok_at=None)}       # unknown: judged by idle_since
        for name in rows:
            self.spawn(name, env=['SM_WORKSPACE=busy'])
            e = sm.load(name); e['session'] = 'sid-' + name; sm.write(sm.entry_path(name), e)
            self.age(name)
        # turn_ok_at lives on peer's own row, not the public one
        hold = sm.load('stale')['hold']
        peer_core.write(peer_core.path('sessions', 'claude:sid-stale'),
                        dict(id='claude:sid-stale', session='sid-stale', kind='claude', hold=hold, turn_ok_at=long_ago))
        # a row from before turn_ok_at: read from the conversation, then kept on the row
        convo = self.work / 'old.jsonl'
        convo.write_text(json.dumps({'type': 'assistant', 'timestamp': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime(now - 5 * 86400))})
                         + '\n' + json.dumps({'type': 'summary', 'isMeta': True}) + '\n')
        self.spawn('legacy', env=['SM_WORKSPACE=busy']); self.age('legacy')
        e = sm.load('legacy'); e['session'] = 'sid-legacy'; sm.write(sm.entry_path('legacy'), e)
        peer_core.write(peer_core.path('sessions', 'claude:sid-legacy'),
                        dict(id='claude:sid-legacy', session='sid-legacy', kind='claude', hold=e['hold'], transcript=str(convo)))
        rows['legacy'] = dict(state='idle', since=old)
        # woken a minute ago to be briefed: not put back to sleep before that reaches it
        self.spawn('woken', env=['SM_WORKSPACE=busy'])
        e = sm.load('woken'); e['session'] = 'sid-woken'; sm.write(sm.entry_path('woken'), e)
        peer_core.write(peer_core.path('sessions', 'claude:sid-woken'),
                        dict(id='claude:sid-woken', session='sid-woken', kind='claude', hold=e['hold'], turn_ok_at=long_ago))
        rows['woken'] = dict(state='idle', since=now - 60)
        with patch.object(sm, 'peer_row', lambda e: rows.get(e['name'])):
            plan = sm.sleep(dry_run=True)['sleep']
            self.assertEqual(sorted((d['name'], d['unused_days']) for d in plan if d['action'] == 'would-sleep'),
                             [('legacy', 5), ('stale', 4)])
            self.assertAlmostEqual(peer_core.read(peer_core.path('sessions', 'claude:sid-legacy'))['turn_ok_at'],
                                   now - 5 * 86400, delta=2)
            self.assertIn('awake', [d['action'] for d in plan])  # the workspace itself stays up: its lead works
            with patch.object(sm, 'looked_at', lambda e: e['name'] in ('stale', 'legacy')):
                self.assertFalse([d for d in sm.sleep(dry_run=True)['sleep'] if d['action'] == 'would-sleep'])  # on screen
            done = sm.sleep()['sleep']
        self.assertEqual(sorted(d['name'] for d in done if d['action'] == 'slept'), ['legacy', 'stale'])
        self.assertEqual(sm.status(sm.load('stale')), 'ended')
        self.assertTrue(sm.load('stale').get('slept'))  # asleep, not stopped: a message wakes it
        self.assertEqual(sm.status(sm.load('fresh')), 'running')

    def test_a_fine_tab_in_the_same_folder_is_not_part_of_the_workspace(self):
        import sm_layout as lay
        lay.ws_new('proj', self.work)
        self.spawn('fine-1234', env=['FINE_TAB_ID=aaaa'])
        self.spawn('lead')
        self.assertIsNone(sm.workspace_of(sm.load('fine-1234')))
        self.assertEqual(sm.workspace_of(sm.load('lead')), 'proj')

    def test_one_agent_sleeps_on_request_and_the_rest_stay_up(self):
        now = time.time()
        rows = {'trial': dict(state='idle', since=now - 60), 'other': dict(state='idle', since=now - 60),
                'busy': dict(state='working', since=now)}
        for name in rows:
            self.spawn(name)
            e = sm.load(name); e['session'] = 'sid-' + name; sm.write(sm.entry_path(name), e)
        with patch.object(sm, 'peer_row', lambda e: rows.get(e['name'])), patch.object(sm, 'looked_at', lambda e: True):
            self.assertEqual(sm.sleep_one('trial', dry_run=True)['sleep'], [dict(name='trial', action='would-sleep')])
            self.assertEqual(sm.status(sm.load('trial')), 'running')
            # idle a minute and on screen: sleeps all the same when asked
            self.assertEqual(sm.sleep_one('trial')['sleep'], [dict(name='trial', action='slept')])
            with self.assertRaisesRegex(ValueError, 'not put to sleep: busy is working'):
                sm.sleep_one('busy')
        self.assertEqual(sm.status(sm.load('trial')), 'ended')
        self.assertTrue(sm.load('trial')['slept'])
        self.assertEqual([sm.status(sm.load(n)) for n in ('other', 'busy')], ['running', 'running'])
        self.assertEqual(sm.sleep_one('trial')['sleep'], [dict(name='trial', action='asleep')])
        self.assertEqual(sm.wake('trial')['action'], 'resumed')

    def test_nothing_to_resume_means_no_sleep(self):
        self.spawn('empty')  # never registered: no engine session id
        self.age('empty')
        with patch.object(sm, 'peer_row', lambda e: dict(state='idle', since=time.time() - 4000)):
            done = sm.sleep()['sleep']
        self.assertEqual(done[0]['action'], 'awake')
        self.assertIn('no conversation', done[0]['reason'])

    def test_view_state_follows_the_session_and_keeps_its_last_screen(self):
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-st'; sm.write(sm.entry_path('lane'), entry)
        self.assertEqual(sm.view_state('lane'), 'waking')  # up, but its screen has not stood up (not registered)
        with patch.object(sm, 'peer_row', lambda e, every=None: dict(state='idle', observed=time.time() + 1, since=time.time())):
            self.assertEqual(sm.view_state('lane'), 'ready')
        time.sleep(.3)
        sm.stop('lane')
        self.assertEqual(sm.view_state('lane'), 'stopped')
        self.assertIn(b'agent claude', sm.last_screen('lane'))
        entry = sm.load('lane'); entry['slept'] = 1; sm.write(sm.entry_path('lane'), entry)
        self.assertEqual(sm.view_state('lane'), 'asleep')
        self.assertEqual(sm.view_state('nope'), 'gone')
        out = subprocess.run([sys.executable, str(BIN / 'sm-session'), 'state', 'lane', '--json'], capture_output=True, text=True)
        self.assertEqual(json.loads(out.stdout)['state'], 'asleep')
        raw = subprocess.run([sys.executable, str(BIN / 'sm-session'), 'screen', 'lane'], capture_output=True).stdout
        self.assertIn(b'agent claude', raw)

    def test_an_agent_peer_never_registered_is_ready_once_its_screen_had_time(self):
        # A Codex before its first message has no thread, so peer never lists it (11/25 fishing-codex-4).
        self.spawn()
        self.assertEqual(sm.view_state('lane'), 'waking')
        entry = sm.load('lane'); entry['started'] = time.time() - sm.WAKE_GRACE - 1; sm.write(sm.entry_path('lane'), entry)
        with patch.object(sm, 'peer_row', return_value=None):
            self.assertEqual(sm.view_state('lane'), 'ready')

    def test_state_watch_looks_fast_only_while_waking_or_just_changed(self):
        # A steady pane is looked at every 2 s; waking and the few seconds after a change stay at .3 s.
        states = iter(['waking', 'waking', 'ready', 'ready', 'ready', 'stopped'])
        clock = [0.0]
        sleeps = []
        def sleep(seconds):
            sleeps.append(seconds); clock[0] += seconds
        with patch.object(sm, 'view_state', lambda name: next(states)), \
             patch.object(sm.time, 'monotonic', lambda: clock[0]), patch.object(sm.time, 'sleep', sleep):
            stream = sm.watch_state('lane', interval=.3, heartbeat=99, steady=2.0, settle=.5)
            lines = [next(stream)['state'] for _ in range(3)]
        self.assertEqual(lines, ['waking', 'ready', 'stopped'])
        self.assertEqual(sleeps[:2], [.3, .3])          # waking
        self.assertEqual(sleeps[2:4], [.3, .3])         # ready, just changed
        self.assertEqual(sleeps[4], 2.0)                # ready and steady

    def test_a_known_conversation_reads_its_own_peer_row_without_scanning(self):
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-direct'; sm.write(sm.entry_path('lane'), entry)
        sm.peer_core.write(sm.peer_core.path('sessions', 'claude:sid-direct'),
                           dict(id='claude:sid-direct', session='sid-direct', kind='claude', name='lane', state='idle',
                                observed=time.time() + 1, hold=entry['hold']))
        with patch.object(sm.peer_core, 'sessions', side_effect=AssertionError('scanned every row')):
            self.assertEqual(sm.view_state('lane'), 'ready')

    def test_one_state_watcher_for_many_names(self):
        # The app writes +NAME / -NAME; each name added is answered at once; closing the pipe ends the watcher.
        read, write = os.pipe()
        os.write(write, b'+a\n+b\n')
        looks = {'a': iter(['ready', 'ready', 'ready']), 'b': iter(['waking', 'ready', 'ready'])}
        with patch.object(sm, 'view_state', lambda name, every=None: next(looks[name])):
            stream = sm.watch_states(read, interval=.01, heartbeat=99, steady=.01, settle=0)
            first = [next(stream) for _ in range(2)]
            self.assertEqual(sorted((r['name'], r['state']) for r in first), [('a', 'ready'), ('b', 'waking')])
            self.assertEqual((lambda r: (r['name'], r['state']))(next(stream)), ('b', 'ready'))
            os.write(write, b'-a\n-b\n'); os.close(write)
            self.assertEqual(list(stream), [])
        os.close(read)

    def test_state_watch_shares_even_an_empty_registry_and_refreshes_it_next_poll(self):
        started = time.time()
        for name in ('a', 'b'):
            sm.write(sm.entry_path(name), dict(name=name, kind='codex', hold=str(self.temp / name), started=started))
        read, write = os.pipe()
        with os.fdopen(read, 'rb') as requests, os.fdopen(write, 'wb', buffering=0) as commands, \
             patch.object(sm, 'holder_alive', return_value=True), \
             patch.object(peer_core, 'sessions', wraps=peer_core.sessions) as scans:
            # A heartbeat on each poll lets us observe stale state too, without waiting for a transition.
            stream = sm.watch_states(requests.fileno(), heartbeat=0)
            commands.write(b'+a\n+b\n')
            self.assertEqual([(r['name'], r['state']) for r in (next(stream), next(stream))],
                             [('a', 'waking'), ('b', 'waking')])
            self.assertEqual(scans.call_count, 1)

            peer_core.write(peer_core.path('sessions', 'codex:new'),
                            dict(id='codex:new', kind='codex', session='new', hold=str(self.temp / 'a'),
                                 state='idle', process=peer_core.process(os.getpid()), observed=time.time()))
            commands.write(b'+a\n')  # wake the select without changing the subscription set
            self.assertEqual([(r['name'], r['state']) for r in (next(stream), next(stream))],
                             [('a', 'ready'), ('b', 'waking')])
            self.assertEqual(sm.load('a')['session'], 'new')
            self.assertEqual(scans.call_count, 2)

    def test_old_saved_screen_is_safe_for_both_screen_and_attach(self):
        entry = dict(name='old', hold=str(self.temp / 'old.sock'))
        sm.write(sm.entry_path('old'), entry)
        legacy = self.temp / 'old.screen'
        legacy.write_bytes(b'old frame\r\n' * 80000 + b'\x1b[H\x1b[2JLAST VIEW\x1b[c\x1b]11;?\x07')
        rendered = sm.last_screen('old')
        self.assertLess(len(rendered), 1024)
        self.assertEqual(rendered.count(b'LAST VIEW'), 1)
        self.assertNotIn(b'old frame', rendered)
        self.assertNotIn(b'\x1b[c', rendered)
        self.assertNotIn(b'\x1b]', rendered)
        import io
        stdout = type('Output', (), {'buffer': io.BytesIO(), 'flush': lambda _: None})()
        with patch.object(sm.sys, 'stdout', stdout):
            sm.show_last_screen(entry)
        self.assertEqual(stdout.buffer.getvalue(), rendered)  # no clear outside the snapshot
        self.assertTrue(legacy.read_bytes().startswith(b'old frame'))  # keep the original log

    def test_idle_counts_from_the_last_start_or_look_not_an_old_turn(self):
        self.spawn()
        entry = sm.load('lane'); entry['session'] = 'sid-i'; sm.write(sm.entry_path('lane'), entry)
        old = time.time() - 5 * 3600  # its last turn ended hours ago, then it was woken just now
        with patch.object(sm, 'peer_row', lambda e: dict(state='idle', since=old)):
            done = sm.sleep()['sleep']
        self.assertEqual([d['action'] for d in done], [], done)  # judged alone, active < 65 min: nothing to report
        self.assertEqual(sm.status(sm.load('lane')), 'running')


class TrustFolderTests(unittest.TestCase):
    """An unattended Claude must not stop on the folder-trust screen (11/02 inche-opus after `git init`)."""
    def test_trusts_the_folder_and_its_git_root_under_claudes_lock(self):
        temp = Path(tempfile.mkdtemp(prefix='smtrust', dir='/tmp'))
        try:
            repo = temp / 'proj'; (repo / 'sub').mkdir(parents=True)
            subprocess.run(['git', 'init', '-q', str(repo)], check=True)
            config = temp / '.claude.json'
            config.write_text(json.dumps({'numStartups': 3, 'projects': {os.path.realpath(repo): {'hasTrustDialogAccepted': False, 'x': 1}}}, indent=2))
            self.assertTrue(sm.trust_folder(str(repo / 'sub'), config=config))
            projects = json.loads(config.read_text())['projects']
            self.assertTrue(projects[os.path.realpath(repo)]['hasTrustDialogAccepted'])
            self.assertEqual(projects[os.path.realpath(repo)]['x'], 1, 'other fields of the record must stay')
            self.assertTrue(projects[os.path.realpath(repo / 'sub')]['hasTrustDialogAccepted'])
            self.assertEqual(json.loads(config.read_text())['numStartups'], 3)
            self.assertFalse(Path(str(config) + '.lock').exists(), 'the lock must be released')
            # Claude holds its lock: give up instead of writing under it.
            other = temp / 'other'; other.mkdir()
            Path(str(config) + '.lock').mkdir()
            started = time.time()
            self.assertFalse(sm.trust_folder(str(other), config=config))
            self.assertLess(time.time() - started, 5)
            self.assertNotIn(os.path.realpath(other), json.loads(config.read_text())['projects'])
        finally:
            shutil.rmtree(temp, ignore_errors=True)


class FolderWorkspaceTest(unittest.TestCase):
    def test_innermost_folder_wins_when_workspaces_nest(self):
        spaces = [dict(workspace='harness', cwd='/u/cld'), dict(workspace='lopin', cwd='/u/cld/lopin')]
        self.assertEqual(sm.folder_workspace('/u/cld/lopin', spaces), 'lopin')
        self.assertEqual(sm.folder_workspace('/u/cld/lopin/web', spaces), 'lopin')
        self.assertEqual(sm.folder_workspace('/u/cld/other', spaces), 'harness')
        self.assertIsNone(sm.folder_workspace('/u/elsewhere', spaces))
        self.assertEqual(sm.folder_workspace('/u/cld/lopin', list(reversed(spaces))), 'lopin')


if __name__ == '__main__':
    unittest.main(verbosity=1)
