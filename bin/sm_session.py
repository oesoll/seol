"""sm session layer — what tmux did for agents, without tmux.

sm owns where a session lives and whether it is alive: spawn, attach, resume, stop, list.
peer owns who it is and talking to it. A session is its name: the name maps to one engine
session (Claude/Codex session id) on one host, held by one peer-hold process. Every start goes
through claude/codex, or the user's ccv/ccx wrappers when installed (via peer-session), and a session that died is brought back by resuming that
engine session, so its history continues.

Runs on every machine (Mac, Arch, NUC). The Mac app's `sm` CLI forwards session verbs here.
"""
import contextlib
import fcntl
import functools
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import time
import unicodedata

BIN = Path(__file__).resolve().parent
sys.path.insert(0, str(BIN))
import peer_core  # noqa: E402  (names and engine session rows live in peer's registry)

SPAWN_KINDS = peer_core.SPAWN_KINDS + ('shell',)


def state_dir():
    return Path(os.environ.get('SM_STATE', str(Path.home() / '.smux/state/sm')))


def entry_path(name):
    return state_dir() / 'sessions' / (name + '.json')


def read(p):
    try:
        return json.loads(Path(p).read_text())
    except (FileNotFoundError, json.JSONDecodeError):
        return {}


def write(p, value):
    p = Path(p)
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_suffix('.tmp' + secrets.token_hex(3))
    tmp.write_text(json.dumps(value, ensure_ascii=False, indent=1))
    os.replace(tmp, p)


@contextlib.contextmanager
def name_lock(name):
    """One spawn/resume per name at a time: the guard against starting the same agent twice."""
    p = state_dir() / 'locks' / (name + '.lock')
    p.parent.mkdir(parents=True, exist_ok=True)
    with open(p, 'w') as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        yield


SHELL_DROPS = ('PEER_NAME', 'PEER_HOLD_SOCK', 'PEER_PARENT', 'PEER_VISIBLE')


# A Codex that sm starts has nobody at its screen for Codex's "Update available" picker, and the picker held a new agent
# before it registered with peer, so messages to it failed with "peer not found" (12/07 sm feedback). Updating Codex is
# the user's call, not something an agent should answer for them.
CODEX_QUIET = ['-c', 'check_for_update_on_startup=false']


def launcher(kind, args):
    test = os.environ.get('SM_TEST_LAUNCHER')  # tests: a stand-in agent, also for viewers in child processes
    if test:
        return [test, kind] + list(args)
    if kind in ('shell', 'pane-shell'):
        # A shell pane (dev server, logs): held like an agent so it survives the app, no engine session.
        # Without the shell's own sm identity: the holder hands it PEER_NAME and PEER_HOLD_SOCK, and an agent started
        # in it (ccv, agy) took the shell's name for its own, that holder being its ancestor (peer_core.
        # drop_inherited_identity; 12/06). SM_PANE_ID and SM_WORKSPACE stay: they place such an agent in its pane, as
        # the app's own shell panes do.
        drop = ['/usr/bin/env'] + [a for k in SHELL_DROPS for a in ('-u', k)]
        shell = os.environ.get('SHELL') or '/bin/sh'
        if kind == 'pane-shell':
            return drop + pane_shell_command(shell) + list(args)
        return drop + [shell, '-l'] + list(args)
    return [peer_core.python(), str(BIN / 'peer-session'), kind] + (CODEX_QUIET if kind == 'codex' else []) + list(args)


def holder_alive(entry):
    sock = entry.get('hold')
    if not sock:
        return False
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(1)
        try:
            s.connect(sock)
            return True
        except OSError:
            pass
    # A busy holder can miss a connect (11/22: fishing-codex-2's did, sm took it for dead and started a second
    # holder on the same socket; both Codex TUIs then fought over one conversation, "open in another app"). The
    # holder's own process settles it: a peer-hold still running for this socket is alive.
    pid = read(Path(sock).with_suffix('.json')).get('holder')
    return bool(pid) and holds_socket(pid, sock)


def holds_socket(pid, sock):
    try:
        os.kill(int(pid), 0)
    except (OSError, ValueError):
        return False
    try:
        args = subprocess.run(['ps', '-o', 'command=', '-p', str(int(pid))], capture_output=True, text=True,
                              timeout=2).stdout
    except (OSError, subprocess.SubprocessError):
        return True  # it exists and ps would not say what it is: do not start a second one over it
    # agy-tui serve holds a native agy session (driver 'agy') with the same socket contract.
    return ('peer-hold' in args or 'agy-tui serve' in args) and sock in args


def in_tmux(entry):
    """Adopted from tmux but not migrated yet: the agent still runs in that tmux pane."""
    pane = entry.get('tmux_pane')
    if not pane or not entry.get('adopted') or entry.get('migrated'):
        return False
    out = subprocess.run(['tmux', 'display', '-p', '-t', pane, '#{pane_id}'], capture_output=True, text=True)
    return out.returncode == 0 and out.stdout.strip() == pane


def status(entry):
    """running · tmux (adopted, still running in its tmux pane) · ended (stopped or exited by itself) ·
    dead (holder gone without an exit: reboot, kill). Only dead is resumed by restore."""
    if holder_alive(entry):
        return 'running'
    if in_tmux(entry):
        return 'tmux'  # never resume these: the same engine session is alive in tmux
    if Path(entry['hold']).with_suffix('.exit').exists():
        return 'ended'
    return 'dead'


def learn_session(entry, every=None):
    """Fill in the engine session id once the agent's hook has registered it with peer. every: see raw_peer_row."""
    codex_follow(entry)
    if entry.get('session') or entry.get('kind') == 'shell':
        return entry
    # The conversation this start registered: alive and seen since the start. Taking the first row under the holder took
    # an older conversation of an earlier start (rows sort by id), and sm then showed a working agent as gone (12/04).
    rows = [r for r in (every or peer_core.sessions)() if r.get('hold') == entry['hold'] and r.get('session')
            and (r.get('observed') or 0) >= (entry.get('started') or 0) and peer_core.alive(r)]
    if rows:
        entry['session'] = max(rows, key=lambda r: r.get('observed') or 0)['session']
        write(entry_path(entry['name']), entry)
    return entry


def peer_row(entry, every=None):
    """This session's peer row. A resume reuses the holder socket, so an older conversation's row can share it: prefer
    the row of this conversation, then the most recently observed. Taking the first match read a days-old row, and the
    live harness-claude showed as gone and its pane stayed "waking" (11/08 sm feedback). every: see raw_peer_row."""
    row = raw_peer_row(entry, every)
    return peer_core.public(row) if row else None


def raw_peer_row(entry, every=None):
    """peer_row as stored: the state it last reported, even when its process has since died (a reboot).

    every: a function giving all peer rows, for a caller looking up many sessions (sm ls) to read them once. Each
    session without a row at its known path read all of them again: 40 such of 494 made one `sm ls` take 0.8 s of
    CPU, and Fine ran it every 1.4 s (12/01 sm feedback)."""
    sid = entry.get('session')
    if sid and entry.get('kind') in peer_core.SPAWN_KINDS:
        # The row of this conversation sits at a known path: read that one file. Scanning every row (691 on the Mac,
        # 11/16) on each look of every pane's state watcher was most of what those watchers cost.
        try:
            row = peer_core.read(peer_core.path('sessions', peer_core.session_key(entry['kind'], sid)))
        except ValueError:
            row = None
        # Ended, or its process is gone though the row still says idle (a reboot gives no SessionEnd).
        if row and (row.get('state') == 'gone' or not peer_core.alive(row)):
            row = followed_conversation(entry, row, every) or row
        if row:
            return row
    rows = [row for row in (every or peer_core.sessions)()
            if (sid and row.get('session') == sid) or row.get('hold') == entry['hold']]
    if not rows:
        return None
    return max(rows, key=lambda row: (bool(sid) and row.get('session') == sid, row.get('observed') or 0))


def followed_conversation(entry, ended, every=None):
    """The conversation the same running agent moved on to, when the one sm knows has ended (/clear, /resume, a new
    Codex thread): its row says gone while the agent works on under the same holder. sm then judged a live session
    gone, `sm sleep` kept its whole workspace awake, and a wake would have resumed the cleared conversation (12/03:
    six running Claude on the Mac). sm's record follows it, so a sleep and a resume use the conversation in use."""
    process = ended.get('process')
    if not entry.get('hold') or not process:
        return None
    if not peer_core.alive(ended):
        # The holder started its agent again (a reboot, a wake, an upgrade) and that one is in another conversation.
        live = [r for r in (every or peer_core.sessions)() if r.get('hold') == entry['hold'] and r.get('kind') == entry['kind']
                and r.get('session') and r.get('session') != entry.get('session') and r.get('state') != 'gone'
                and (r.get('observed') or 0) >= (entry.get('started') or 0) and peer_core.alive(r)]
        if not live:
            return None
        return adopt_conversation(entry, max(live, key=lambda r: r.get('observed') or 0))
    # Claude names the conversation selected by this PID. A late SessionEnd for its old ID can even
    # have a newer timestamp than the new session. Other engines and older Claudes use peer's rows.
    current_sid = None
    if entry['kind'] == 'claude':
        config = Path(os.environ.get('CLAUDE_CONFIG_DIR') or Path.home() / '.claude')
        current_sid = read(config / 'sessions' / ('%s.json' % process['pid'])).get('sessionId')
    if current_sid:
        if current_sid == entry.get('session'):
            return None
        try:
            candidates = [peer_core.session(peer_core.session_key('claude', current_sid))]
        except (ValueError, TypeError):
            return None
    else:
        candidates = (every or peer_core.sessions)()
    newer = [r for r in candidates
             if r.get('hold') == entry['hold'] and r.get('kind') == entry['kind'] and r.get('session')
             and r.get('process') == process and r.get('session') != entry.get('session') and r.get('state') != 'gone'
             and (current_sid or (r.get('observed') or 0) > (ended.get('observed') or 0))]
    if not newer:
        return None
    return adopt_conversation(entry, max(newer, key=lambda r: r.get('observed') or 0))


def adopt_conversation(entry, row):
    """Make row's conversation the one sm's record names for entry, and return row."""
    # A resume may already own this lock. In that case use the live ID for this read and let the
    # next reader persist it. A concurrent reparent or fresh launch keeps its own fields.
    file = entry_path(entry['name'])
    try:
        with peer_core.lock(state_dir() / 'locks' / (entry['name'] + '.lock'), timeout=0):
            current = read(file)
            if (current.get('session'), current.get('hold')) != (entry.get('session'), entry['hold']):
                return None
            current['session'] = row['session']
            write(file, current)
    except TimeoutError:
        pass
    entry['session'] = row['session']
    return row


def scope_prefix(sock):
    # Arch: own systemd scope per session so the per-tab memory cap (peer-hold-.scope.d) applies.
    # A new unit name per start: when a holder dies, programs its agent started (a dev server, a fake API)
    # can keep the old scope alive, and reusing its name then fails ("already loaded"), so the session could
    # never come back (11/01: flat-main, flat-qa, flat-rev). Those programs are left alone; they may be in use.
    if sys.platform.startswith('linux') and shutil.which('systemd-run') and os.environ.get('XDG_RUNTIME_DIR'):
        unit = 'peer-hold-%s-%d' % (Path(sock).stem, time.time_ns() // 1000)
        return ['systemd-run', '--user', '--scope', '--quiet', '--collect', '--unit', unit]
    return []


# What a session must not inherit from whoever ran `sm spawn`: when an agent spawns an agent, Claude's
# child markers (CLAUDE_CODE_CHILD_SESSION turns transcript saving off), its messaging socket/token and
# session id, Codex's sandbox markers, and peer/sm identity (given back explicitly via --env).
# Only the markers an engine puts on its own children; settings people export (CLAUDE_CODE_EXECUTABLE,
# CLAUDE_CODE_TMPDIR, CODEX_HOME) pass through.
INHERITED = re.compile(r'^(CLAUDECODE|CLAUDE_CODE_(CHILD_SESSION|ENTRYPOINT|EXECPATH|MESSAGING_SOCKET|MESSAGING_TOKEN|'
                       r'SESSION_ATTENDED|SESSION_ID|SSE_PORT)|CLAUDE_PID|CLAUDE_EFFORT|'
                       r'CODEX_(THREAD_ID|SANDBOX|SANDBOX_NETWORK_DISABLED|MANAGED_BY_NPM|CI)|'
                       r'PEER_.*|SM_PANE_ID|SM_WORKSPACE|TMUX|TMUX_PANE|'
                       # a front end's own launch settings: Fine's first prompt/model for the tab that started this,
                       # the terminal's identity (Ghostty) and the app bundle macOS would attribute permissions to
                       r'FINE_(?!HOME$).*|GHOSTTY_.*|__CFBundleIdentifier|TERM_PROGRAM.*)$')


def clean_env():
    env = {k: v for k, v in os.environ.items() if not INHERITED.match(k)}
    # Every screen that shows a session is a Ghostty surface (sm and Fine both embed libghostty), whatever
    # terminal ran `sm spawn`; TERM stays xterm-256color, which every machine has terminfo for.
    env['TERM_PROGRAM'] = 'ghostty'
    env['TERM'] = 'xterm-256color'  # not the caller's (xterm-ghostty has no terminfo on Arch)
    if not env.get('LANG'):
        env['LANG'] = system_lang()  # an ssh command (spawn --host arch) arrives without one: Korean breaks
    return env


def system_lang():
    try:
        for line in open('/etc/locale.conf'):
            if line.startswith('LANG='):
                return line.split('=', 1)[1].strip().strip('"')
    except OSError:
        pass
    return 'en_US.UTF-8'


def trust_folder(cwd, config=None):
    """Record Claude Code's folder trust for cwd (and its git root) before an unattended start. Nobody sits at a
    spawned agent's screen, so the "Is this a project you trust?" screen stopped it for good, with "No, exit" under
    the cursor (11/02 inche-opus: the folder had just got `git init`, and Claude looks for a trusted parent only up to
    the git root). -y already skips every permission prompt; trusting the folder is the same decision.
    Takes Claude's own lock (~/.claude.json.lock, a directory) so it never loses a write of a running Claude; if the
    lock stays taken, it gives up and the agent may show the screen as before."""
    config = Path(config or Path(os.environ.get('CLAUDE_CONFIG_DIR') or Path.home()) / '.claude.json')
    roots = {os.path.realpath(cwd)}
    try:
        top = subprocess.run(['git', '-C', cwd, 'rev-parse', '--show-toplevel'], capture_output=True, text=True, timeout=5)
        if top.returncode == 0 and top.stdout.strip():
            roots.add(os.path.realpath(top.stdout.strip()))
    except (OSError, subprocess.TimeoutExpired):
        pass
    try:
        data = json.loads(config.read_text())
    except (OSError, ValueError):
        return False
    projects = data.get('projects') or {}
    if all((projects.get(r) or {}).get('hasTrustDialogAccepted') for r in roots):
        return True
    lock = Path(str(config) + '.lock')
    deadline = time.time() + 3
    while True:
        try:
            lock.mkdir()
            break
        except FileExistsError:
            if time.time() > deadline:
                return False
            time.sleep(.05)
        except OSError:
            return False
    try:
        data = json.loads(config.read_text())  # again, under the lock
        projects = data.setdefault('projects', {})
        for root in roots:
            projects[root] = dict(projects.get(root) or {}, hasTrustDialogAccepted=True)
        temp = config.with_name(config.name + '.sm-' + secrets.token_hex(4))
        temp.write_text(json.dumps(data, indent=2, ensure_ascii=False))
        os.chmod(temp, config.stat().st_mode & 0o777)
        os.replace(temp, config)
        return True
    except (OSError, ValueError):
        return False
    finally:
        try:
            lock.rmdir()
        except OSError:
            pass


def start_holder(entry, command):
    find_launchers()
    env_vars = clean_env()
    env_vars['PATH'] = merged_path(env_vars.get('PATH', ''))
    sock = Path(entry['hold'])
    sock.parent.mkdir(parents=True, exist_ok=True)
    if entry.get('kind') == 'claude' and not os.environ.get('SM_TEST_LAUNCHER') \
            and any(a in ('-y', '-ry', '-yr', '--dangerously-skip-permissions') for a in command):
        trust_folder(entry['cwd'])
    for stale in (sock.with_suffix('.exit'),):
        stale.unlink(missing_ok=True)
    # A caller's own PATH (Fine passes --env PATH=…) went in last and replaced the merged one, so a Fine tab had no
    # ~/bin and no `fine` CLI (11/18 sm feedback). It joins the user's PATH like every other.
    env = [('PATH=' + merged_path(e[5:])) if e.startswith('PATH=') else e for e in entry.get('env', [])]
    started = time.time()  # An engine can register before peer-hold's start command returns.
    serve = agy_serve() if entry.get('kind') == 'agy' and 'agy' in command else None
    # The host's check runs the codex the host would: the holder's PATH, not this process's (an app's is bare).
    host = codex_host(command, dict(env_vars, **dict(e.split('=', 1) for e in env if '=' in e))) \
        if entry.get('kind') == 'codex' and not serve else None
    if host:
        # Native Codex: the host keeps the app-server and thread with no PTY; screens run the stock TUI.
        (sock.with_suffix('.d') / 'ready').unlink(missing_ok=True)  # a crashed host's marker would pass for this one's
        holder = [str(BIN / 'peer-hold'), 'start', '--no-pty', '--sock', str(sock), '--cwd', entry['cwd']] \
            + [a for e in env for a in ('--env', e)] + ['--'] + host
        entry['driver'] = 'codex'
    elif serve:
        # Native agy: agy-tui serve holds the conversation itself, no PTY, and speaks peer-hold's protocol
        # (hold/PROTOCOL.md). It takes the arguments peer-session's agy client would have had.
        holder = [serve, 'serve', '--sock', str(sock), '--cwd', entry['cwd']] + [a for e in env for a in ('--env', e)] \
            + ['--'] + command[command.index('agy') + 1:]
        entry['driver'] = 'agy'
    else:
        holder = [str(BIN / 'peer-hold'), 'start', '--sock', str(sock), '--cwd', entry['cwd']] \
            + [a for e in env for a in ('--env', e)] + ['--'] + command
        entry.pop('driver', None)
    result = subprocess.run(scope_prefix(sock) + holder, capture_output=True, text=True, timeout=15, env=env_vars)
    if result.returncode:
        raise ValueError(result.stderr.strip() or Path(holder[0]).name + ' did not start')
    entry['started'] = started
    write(entry_path(entry['name']), entry)
    return json.loads(result.stdout)


def screen_lines(name):
    """The last screen as plain lines, for saying why a session ended once its holder (and its screen) is gone."""
    text = re.sub(r'\x1b(\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(\x07|\x1b\\\\)|[()][A-Z0-9]|.)', '',
                  last_screen(name).decode(errors='replace'))
    text = re.sub(r'[\x00-\x08\x0e-\x1f\x7f]', '', text)  # control bytes the escapes above leave (a stray CAN)
    return [line.rstrip() for line in text.splitlines() if line.strip() and line.strip() != '>']


def startup_failure(name):
    """Say why a session died starting. `sm tail` cannot: it reads the holder, which is gone by then."""
    entry = read(entry_path(name))
    if entry and codex_native(entry) and read_error(entry):
        return name + ' exited during startup: ' + read_error(entry).splitlines()[-1][:300]
    lines = [line.strip() for line in screen_lines(name)]
    return name + ' exited during startup' + (': ' + lines[-1][:300] if lines else '') + '; last screen: sm screen ' + name


def wait_registered(entry, timeout):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        learn_session(entry)
        row = peer_row(entry)
        # Registration can land between learn_session and peer_row. Wait one observation
        # rather than advertise ready with a null, unresumable engine session ID.
        if entry.get('session') and row and row['state'] in ('idle', 'working', 'blocked', 'error'):
            return row
        if status(entry) == 'ended':
            raise ValueError(startup_failure(entry['name']))
        if unopened(entry):
            return None
        time.sleep(.2)
    return None


def unopened(entry):
    """A native Codex that is up with no conversation: it opens one with its first message (someone typing in its pane),
    so there is nothing to wait for and nothing peer can reach before that."""
    return codex_native(entry) and bool((codex_ready(entry) or {}).get('blank'))


def result(entry, action, row=None):
    value = dict(action=action, name=entry['name'], host=entry['host'], kind=entry['kind'], cwd=entry['cwd'],
                 session=entry.get('session'), hold=entry['hold'], status=status(entry),
                 visible=entry.get('visible', False), pane=entry.get('pane'), parent=entry.get('parent'),
                 peer=row)
    if not row and unopened(entry):
        value['no_conversation'] = True
    return value


def release_peer_name(name):
    """For --fresh: let a new engine session take a name whose old session has ended."""
    names_file = peer_core.root() / 'names.json'
    with peer_core.lock(names_file, .02):
        names = peer_core.read(names_file)
        owner = names.get(name)
        if owner:
            row = peer_core.session(owner)
            if row and peer_core.public(row)['state'] != 'gone':
                raise ValueError(name + ' belongs to a live session; stop it first')
            if row:
                # The ended conversation steps aside to NAME-N, as when a name moves in peer (hand_over_sm_name). It used
                # to keep the name, so every --fresh start added one more of that name to peer's list, and until the new
                # one registered `peer say NAME` could only offer their ids (12/10 sm feedback).
                row['name'] = peer_core.free_name(names, name, None)
                names[row['name']] = owner
                peer_core.write(peer_core.path('sessions', owner), row)
            del names[name]
            peer_core.write(names_file, names)


def unattended(kind, args, ask=False):
    """An agent started by sm runs with nobody at its screen, so a permission or approval prompt would stop it for
    good. -y skips them (a wrapper's shorthand; peer-session spells it --dangerously-skip-permissions for the stock
    Claude and --dangerously-bypass-approvals-and-sandbox for Codex), the same mode a resume (-ry) already uses.
    --ask keeps the prompts."""
    args = list(args)
    if kind == 'omo':
        # OmO asks through its permission preset; full-access is its -y. A caller's own preset or rule stays.
        if ask or any(a.startswith('--permission') for a in args):
            return args
        return ['--permission-preset', 'full-access'] + args
    if kind == 'agy':
        # agy's managed client cancels every permission request unless told to approve (peer_agy.py).
        if ask or '--dangerously-skip-permissions' in args:
            return args
        return ['--dangerously-skip-permissions'] + args
    # -ry already skips the prompts, and Codex refuses -y with it on a remote resume ("Permission overrides are not
    # supported"): `sm split --spawn be -- -ry ID` ended at once (11/07 sm feedback).
    if ask or kind not in ('claude', 'codex') or any(a in ('-y', '-ry', '-yr', '--dangerously-skip-permissions') for a in args):
        return args
    return ['-y'] + args


# --worker: a lead orchestrating a team spawns its workers with the lead-only features of their harness turned off
# (Claude: the advisor from advisorModel); judgment stays with the lead, and a worker's result is checked by the lead
# and by a reviewer from another engine. Opt-in: without it a spawned agent runs as the user's settings say. A harness
# with a lead-only feature of its own adds its line here.
ADVISOR_OFF = 'CLAUDE_CODE_DISABLE_ADVISOR_TOOL=1'
WORKER_ENV = {'claude': (ADVISOR_OFF,)}


def spawn(name, kind, cwd, pane=None, visible=False, env=(), args=(), parent=None, fresh=False, timeout=30, ask=False,
          worker=False, *, create_only=False, marks=None):
    peer_core.valid_name(name)
    args = unattended(kind, args, ask)
    if kind not in SPAWN_KINDS:
        raise ValueError('kind must be one of: ' + ', '.join(SPAWN_KINDS))
    with name_lock(name):
        if create_only and (fresh or entry_path(name).exists() or
                            name in peer_core.read(peer_core.root() / 'names.json')):
            raise ValueError(name + ': create-only requires an unused session name (no reuse or resume)')
        entry = read(entry_path(name))
        if entry and not fresh:
            if entry['host'] != peer_core.host():
                raise ValueError(name + ' lives on ' + entry['host'])
            if status(entry) in ('running', 'tmux'):
                return result(entry, 'already-running', peer_row(entry))
            return _resume(entry, timeout, args)
        if entry and fresh:
            if status(entry) == 'running':
                raise ValueError(name + ' is running; stop it before --fresh')
            release_peer_name(name)
        owner = peer_core.read(peer_core.root() / 'names.json').get(name)
        if owner and not fresh:
            row = peer_core.session(owner)
            if row and peer_core.public(row)['state'] != 'gone':
                raise ValueError(name + ' is already the name of a live session (' + str(row.get('target')) + ')')
        cwd = str(Path(cwd).expanduser().resolve())
        if not Path(cwd).is_dir():
            raise ValueError('working directory does not exist: ' + cwd)
        for item in env:
            if '=' not in item or item.split('=', 1)[0] in ('PEER_HOLD_SOCK', 'PEER_NAME'):
                raise ValueError('--env takes K=V and cannot set ' + item.split('=', 1)[0])
        hold = str(state_dir() / 'hold' / (secrets.token_hex(4) + '.sock'))  # short: macOS socket paths ≤ 104 bytes
        full_env = ['PEER_NAME=' + name, 'PEER_STATE=' + str(peer_core.root()), 'PEER_CONFIG=' + str(peer_core.config())]
        if parent:
            full_env.append('PEER_PARENT=' + parent)
        if worker:
            full_env += WORKER_ENV.get(kind, ())
        if pane:
            full_env.append('SM_PANE_ID=' + pane)
        if pane or visible:
            full_env.append('PEER_VISIBLE=1')
        full_env += list(env)
        entry = dict(name=name, kind=kind, host=peer_core.host(), cwd=cwd, hold=hold, session=None, args=list(args),
                     env=full_env, pane=pane, visible=bool(pane or visible), parent=parent, created=time.time())
        entry.update(marks or {})  # pane_shell / shell_pane: see "shell panes" below
        if not pane and os.environ.get('SM_WORKSPACE'):
            # Spawned from an agent in an sm pane: it belongs to the spawner's workspace (sm show puts it there), even
            # when another workspace's folder also holds its cwd (11/16: a successor from lopin landed in harness).
            entry['from_ws'] = os.environ['SM_WORKSPACE']
        write(entry_path(name), entry)
        start_holder(entry, launcher('pane-shell' if entry.get('pane_shell') else kind, args))
        if kind == 'shell':
            # A command that cannot start (exit 126, a missing file) ends at once, and `spawned` sent the agent to
            # look for output that never came (11/07 sm feedback). A short look catches that; a real shell runs on,
            # and a one-shot that finished well (exit 0) is a success, not a failure.
            for _ in range(5):
                time.sleep(.1)
                if status(entry) == 'ended':
                    code = Path(entry['hold']).with_suffix('.exit').read_text().strip()
                    if code not in ('', '0'):
                        raise ValueError(startup_failure(name) + ' (exit %s)' % code)
                    break
            return result(entry, 'spawned')
        return result(entry, 'spawned', wait_registered(entry, timeout))


RESUME_FLAGS = ('-r', '-ry', '-yr', '--resume')


def resume_args(args):
    """What a resume passes after `-ry ID`: the caller's engine options (a model, an effort). -y is dropped: -ry
    already skips the prompts. Silently dropping these sent an agent to --fresh to change a model, and the
    conversation it meant to keep was cut off (11/01)."""
    return [a for a in args if a not in ('-y', '--dangerously-skip-permissions')]


AGY_KEPT = ('--sandbox', '--dangerously-skip-permissions')


def agy_resume_args(entry, args):
    """What a resumed agy keeps of its first start. A load starts the ACP child over: permissions are cancelled again
    and the model falls back to the agent's default (not the one asked for), so both are passed again (12/06). The
    first message stays behind; it was already sent. A --model the caller gives now replaces the old one."""
    old = list(entry.get('args', ()))
    kept = [a for a in old if a in AGY_KEPT and a not in args]
    for i, a in enumerate(old[:-1]):
        if a in ('--model', '-m') and not any(b in ('--model', '-m') for b in args):
            kept += [a, old[i + 1]]
    return kept + list(args)


def _resume(entry, timeout=30, args=()):
    entry.pop('slept', None)  # awake again (start_holder writes the entry)
    learn_session(entry)
    if status(entry) == 'running':
        return result(entry, 'already-running', peer_row(entry))
    if status(entry) == 'tmux':
        return result(entry, 'in-tmux', peer_row(entry))
    if entry['kind'] == 'shell':
        # a shell has no history to resume: start it again
        start_holder(entry, launcher('pane-shell' if entry.get('pane_shell') else 'shell', entry.get('args', [])))
        return result(entry, 'resumed')
    explicit_resume = any(a in RESUME_FLAGS for a in args) or (entry['kind'] == 'agy' and
                      any(a == '--conversation' or a.startswith('--conversation=') for a in args))
    if not explicit_resume and not resumable(entry):
        # The id sm learned first can be an empty conversation: a Codex opens one at start and the real one later
        # (after a login), so a resume found "no conversation" and started over while the work sat in the other
        # (11/25 fishing-codex-4). The conversations this holder ran are all in peer under its socket.
        found = conversation_under_hold(entry)
        if found:
            entry['session'] = found
    if explicit_resume:  # the caller named the conversation: `sm spawn NAME -- -ry ID` on an ended name
        command, action = launcher(entry['kind'], resume_args(args)), 'resumed'
    elif entry['kind'] == 'agy' and resumable(entry):
        command, action = launcher('agy', ['--conversation', entry['session']] + agy_resume_args(entry, [a for a in args if a != '-y'])), 'resumed'
    elif resumable(entry) and entry['kind'] == 'omo':
        # --session-id continues that session (and would create it, never fail, if its file were gone).
        command, action = launcher('omo', unattended('omo', ['--session-id', entry['session']] + resume_args(args))), 'resumed'
    elif resumable(entry):
        command, action = launcher(entry['kind'], ['-ry', entry['session']] + resume_args(args)), 'resumed'
    else:
        # Nothing to resume (never registered, or never spoken to): start as before. Resuming an id with no
        # conversation only ends in "No conversation found", and the session could not come back at all.
        original = entry.get('args', [])
        command = launcher(entry['kind'], original + resume_args(args))
        # A Fine tab reopened on an old conversation was spawned with `-ry ID`: that start does resume (11/07 sm feedback).
        action = 'resumed' if any(a in RESUME_FLAGS for a in original) else 'started fresh, no conversation to resume'
        entry.pop('session', None)  # that id led nowhere; learn the new one, or the next resume starts over again
    start_holder(entry, command)
    return result(entry, action, wait_registered(entry, timeout))


def conversation_under_hold(entry):
    """The most recently seen conversation of this holder that has something to resume, other than the one sm has."""
    rows = [r for r in peer_core.sessions() if r.get('hold') == entry.get('hold') and r.get('kind') == entry.get('kind')
            and r.get('session') and r.get('session') != entry.get('session')]
    for row in sorted(rows, key=lambda r: r.get('observed') or 0, reverse=True):
        if resumable(dict(entry, session=row['session'])):
            return row['session']
    return None


def load(name):
    entry = read(entry_path(name))
    if not entry:
        raise ValueError('no session named ' + name + ' on ' + peer_core.host() + '; sm ls')
    return entry


def resume(name, timeout=30, args=()):
    with name_lock(name):
        return _resume(load(name), timeout, args)


def reparent(name, parent):
    """Put NAME under another lead (parent: HOST/ID as sm spawn records it, or None for no lead), running or not.
    sm's record is what peer reads for a running session, so nothing restarts; the record's PEER_PARENT is what the
    next start gets. The peer row changes now too: an idle Claude reports nothing until its next turn."""
    with name_lock(name):
        entry = load(name)
        before = entry.get('parent')
        entry['parent'] = parent
        entry['env'] = [e for e in entry.get('env', []) if not e.startswith('PEER_PARENT=')] \
            + (['PEER_PARENT=' + parent] if parent else [])
        write(entry_path(name), entry)
    row = raw_peer_row(entry)
    if row:
        file = peer_core.path('sessions', row['id'])
        with peer_core.lock(file, .02):
            current = peer_core.read(file)
            if current:
                current['parent'] = parent
                peer_core.write(file, current)
    return dict(result(entry, 'reparented', peer_row(entry)), before=before)


def stop(name, timeout=10):
    entry = load(name)
    if status(entry) != 'running':
        return result(entry, 'not-running')
    _end(name, timeout)
    entry = load(name)
    entry.pop('slept', None)  # stopped on purpose: stays ended, a message does not wake it
    write(entry_path(name), entry)
    return result(entry, 'stopped')


CLAUDE_HEALTH = 12  # seconds


def _end(name, timeout=10):
    entry = load(name)
    meta = read(Path(entry['hold']).with_suffix('.json'))
    if status(entry) != 'running' or not meta:
        return
    # Claude Code counts a fullscreen session that dies within ~10 s of starting as a strike, and two strikes turn
    # fullscreen off for the whole machine (~/.claude.json fullscreenAutoDisabled; 11/01 a spawn→stop test did it).
    young = CLAUDE_HEALTH - (time.time() - (entry.get('started') or 0))
    if entry.get('kind') == 'claude' and young > 0:
        time.sleep(young)
    def send(pid, sig):
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            pass  # already gone: the child often exits before its holder finishes winding down (11/05)

    def wait(seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end and status(entry) == 'running':
            time.sleep(.1)

    send(meta['child'], signal.SIGTERM)
    wait(timeout)
    if status(entry) == 'running':
        send(meta['child'], signal.SIGKILL)
        wait(5)
    if status(entry) == 'running' and meta.get('holder'):
        send(meta['holder'], signal.SIGTERM)  # the child is gone but its holder lingers
        wait(5)


# Sleep: past the prompt cache's life (Claude Code keeps it 1 hour) an idle session costs the same to
# resume as to keep, so it gives its memory back. +5 min lets Claude's idle compaction run first.
# Waking is attach (opening the pane), a peer message, or the notch (sm reveal → attach).
SLEEP_AFTER = 65 * 60
# An agent nobody has used this long sleeps on its own, even in a workspace whose other members keep it awake. A busy
# workspace (fishing, 30 agents) never slept as a whole, so agents last used a week or three ago ran on and filled the
# Mac's memory (12/03: agents unused for three days should sleep until something calls them). A message still wakes one.
UNUSED_AFTER = 3 * 86400
SHELLS = {'bash', 'zsh', 'sh', 'fish', 'dash'}


# What a Codex runs beside itself for its own sake: the ChatGPT computer-use REPL, the code-mode host (and codex-*).
CODEX_HELPERS = {'node_repl', 'codex-code-mode-host'}
HELPER_GRACE = 30  # seconds: a helper starts with its Codex; a job the agent started comes later


def elapsed_seconds(etime):
    """ps etime ([[dd-]hh:]mm:ss) in seconds."""
    days, _, clock = etime.strip().rpartition('-')
    seconds = 0
    for part in clock.split(':'):
        seconds = seconds * 60 + int(part)
    return seconds + int(days or 0) * 86400


def background_work(entry):
    """True when something still runs under the agent besides its helpers: a background shell job, a dev
    server, a long command a Codex started. Ending the agent would end that too."""
    meta = read(Path(entry['hold']).with_suffix('.json'))
    if not meta:
        return False
    out = subprocess.run(['ps', '-eo', 'pid=,ppid=,etime=,comm='], capture_output=True, text=True).stdout
    kids = {}
    for line in out.splitlines():
        parts = line.split(None, 3)
        if len(parts) == 4:
            try:
                age = elapsed_seconds(parts[2])
            except ValueError:
                continue
            kids.setdefault(int(parts[1]), []).append((int(parts[0]), age, os.path.basename(parts[3].strip())))
    agent_seen = False
    stack = [(meta['child'], None)]  # (pid, how long that pid has run if it is a codex)
    while stack:
        pid, codex_age = stack.pop()
        for kid, age, name in kids.get(pid, []):
            if name in ('claude', 'codex') or re.fullmatch(r'\d+\.\d+\.\d+', name):
                agent_seen = True
                stack.append((kid, age if name == 'codex' else None))
                continue
            if agent_seen and name in SHELLS:
                return True
            # A Codex runs a command as `zsh -lc CMD` and zsh hands a single command its own process, so a long job
            # sits right under the codex with no shell above it. An upgrade restarted one through a 28-hour lecture
            # player it had started (12/04 sm feedback: the command ended with -1 and nobody was told).
            if codex_age is not None and name not in CODEX_HELPERS and not name.startswith('codex') \
                    and codex_age - age > HELPER_GRACE:
                return True
            stack.append((kid, None))
    return False


def workspace_of(entry):
    """The workspace a session belongs to: named at spawn (SM_WORKSPACE), shown in its layout, or holding its
    folder (deepest). None for a background helper outside every workspace."""
    import sm_layout
    named = next((e.split('=', 1)[1] for e in entry.get('env', []) if e.startswith('SM_WORKSPACE=')), None) \
        or entry.get('from_ws')
    spaces = sm_layout.ws_list()
    if named and any(w['workspace'] == named for w in spaces):
        return named
    wanted = entry['name'].lower()
    for ws in spaces:
        if any((p.get('session') or '').lower() == wanted for p in ws.get('panes', {}).values()):
            return ws['workspace']
    if any(e.startswith('FINE_TAB_ID=') for e in entry.get('env', [])):
        return None  # a Fine tab is its own place; sharing a folder with a workspace doesn't make it part of it
    return folder_workspace(entry.get('cwd', ''), spaces)


def folder_workspace(cwd, spaces):
    """The workspace whose folder holds cwd, the innermost one when folders nest (~/cld/lopin is in ~/cld too)."""
    best = None
    for ws in spaces:
        root = ws.get('cwd', '')
        if root and (cwd == root or cwd.startswith(root.rstrip('/') + '/')) and (not best or len(root) > len(best['cwd'])):
            best = ws
    return best and best['workspace']


def resumable(entry):
    """Sleeping must not cost the conversation: there has to be a session id, and a conversation behind it. Claude keeps
    no transcript until its first message ("No conversation found", 11/07); Codex refuses to resume a thread without
    turns (10/31)."""
    sid = entry.get('session')
    if not sid:
        return False
    if entry.get('kind') == 'claude':
        if os.environ.get('SM_TEST_LAUNCHER'):
            return True  # a stand-in agent writes no transcript
        home = Path(os.environ.get('CLAUDE_CONFIG_DIR', str(Path.home() / '.claude')))
        return any((home / 'projects').glob('*/' + sid + '.jsonl'))
    if entry.get('kind') != 'codex':
        return True
    # The session's own Codex home: a Fine tab can keep its conversations in another account's (~/.fine/codex).
    home = Path(entry_env(entry).get('CODEX_HOME') or os.environ.get('CODEX_HOME') or str(Path.home() / '.codex'))
    # Codex compresses an old rollout in place (.jsonl.zst) and opens it again on resume. Looking for .jsonl only, sm
    # took every compressed conversation for none: those agents never slept, and a reboot started them over from their
    # first prompt (12/04, fifteen on the Mac).
    for f in (home / 'sessions').glob('*/*/*/rollout-*' + sid + '.jsonl*'):
        if f.suffix not in ('.jsonl', '.zst'):
            continue
        try:
            if has_turn(f):
                return True
        except OSError:
            pass
    return False


def has_turn(path):
    """Whether a Codex rollout (plain or zstd) records a turn. Reads from the start and stops at the first one."""
    if path.suffix != '.zst':
        with open(path, errors='replace') as stream:
            return any('"response_item"' in line for line in stream)
    try:
        from compression import zstd  # Python 3.14
        stream, proc = zstd.open(path, 'rb'), None
    except ImportError:
        tool = shutil.which('zstd')
        if not tool:
            return path.stat().st_size > 0  # cannot look inside; Codex only compresses what it wrote
        proc = subprocess.Popen([tool, '-dcq', str(path)], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        stream = proc.stdout
    found, tail = False, b''
    with stream:
        while not found:
            chunk = stream.read(1 << 16)
            if not chunk:
                break
            found = b'"response_item"' in tail + chunk
            tail = chunk[-32:]
    if proc:
        proc.kill()
        proc.wait()
    return found


def holder_status(entry):
    sock_path = entry.get('hold')
    if not sock_path or not Path(sock_path).exists():
        return {}
    try:
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(2)
            sock.connect(sock_path)
            sock.sendall(b'\x04\x00\x00\x00\x00')  # T_STATUS (hold/PROTOCOL.md)
            hdr = b''
            while len(hdr) < 5:
                chunk = sock.recv(5 - len(hdr))
                if not chunk:
                    return {}
                hdr += chunk
            if hdr[0] != 12:  # T_STATUS_R
                return {}
            need = int.from_bytes(hdr[1:5], 'big')
            if need <= 0 or need > 1048576:
                return {}
            buf = b''
            while len(buf) < need:
                chunk = sock.recv(need - len(buf))
                if not chunk:
                    return {}
                buf += chunk
            return json.loads(buf)
    except (OSError, ValueError):
        return {}


# ---------- native agy (agy-tui serve) ----------
# An agy session can run without a PTY: `agy-tui serve` holds the conversation and keeps peer-hold's socket and file
# contract (SOCK.json, .exit, .screen, STATUS), so status, sleep, restore and stop read it as they read peer-hold.
# entry['driver'] == 'agy' marks such a session; tail, screen and attach ask serve instead.
T_TAIL, T_TAIL_R, T_SCREEN, T_SCREEN_R = 5, 13, 6, 14


def agy_tui():
    return os.environ.get('SM_TEST_AGY_TUI') or str(BIN / 'agy-tui')


def sm_config():
    """What ~/.smux/sm.json says (SM_CONFIG: another file, so a test does not follow this machine's switches)."""
    try:
        value = json.loads(Path(os.environ.get('SM_CONFIG') or Path.home() / '.smux' / 'sm.json').read_text())
    except (OSError, ValueError):
        return {}
    return value if isinstance(value, dict) else {}


def sm_setting(key, default=True):
    """A switch in ~/.smux/sm.json, where an app-started sm-session (Fine, the sm app) reads it too, unlike an env var."""
    value = sm_config().get(key, default)
    return value if isinstance(value, bool) else default


def agy_serve():
    """agy-tui when it can hold a session itself, else None (agy then runs under peer-hold as before).
    `serve --check`: an older agy-tui rejects the flag. Off: sm.json {"agy_native": false} or SM_AGY_NATIVE=0."""
    if os.environ.get('SM_AGY_NATIVE') == '0' or not sm_setting('agy_native') \
            or (os.environ.get('SM_TEST_LAUNCHER') and not os.environ.get('SM_TEST_AGY_TUI')):
        return None
    exe = agy_tui()
    try:
        return exe if subprocess.run([exe, 'serve', '--check'], capture_output=True, timeout=5).returncode == 0 else None
    except (OSError, subprocess.SubprocessError):
        return None


def native(entry):
    return entry.get('driver') == 'agy'


def hold_rejoins():
    """Whether this peer-hold's attach can exec back into `sm-session attach --rejoin N` when it ends (12/09). An older one
    stays a child of attach's loop: exec'd, it would end the view at its first disconnect. Off: sm.json
    {"attach_exec": false} keeps the loop."""
    if not sm_setting('attach_exec'):
        return False
    try:
        out = subprocess.run([str(BIN / 'peer-hold')], capture_output=True, text=True, timeout=5)
    except (OSError, subprocess.SubprocessError):
        return False
    return '--rejoin N' in out.stdout + out.stderr


# ---------- native Codex (peer-hold --no-pty + peer-session codex --host) ----------
# A Codex session can run with no PTY (SEOL 12/09: "codex쪽도 agy랑 똑같이"): peer-hold
# --no-pty holds `peer-session codex --host`, which owns the session's app-server and thread; each screen runs the stock
# TUI (`codex --remote`) on its own terminal through `peer-hold view`, and no TUI runs while nobody looks.
# entry['driver'] == 'codex' marks it. sm tail is the conversation as for any Codex; sm screen draws that tail.
CODEX_UNATTENDED = ('-y', '-ry', '-yr', '--dangerously-bypass-approvals-and-sandbox')
VIEWER_ENV = ('LANG', 'LC_ALL', 'LC_CTYPE', 'COLORTERM')


def codex_native(entry):
    return entry.get('driver') == 'codex'


def codex_ready(entry):
    """The host's ready marker, written once its app-server is up and the session's thread is published (and again when
    that thread changes): {thread, blank, socket, viewer}, viewer being the TUI's arguments after --remote URL. None
    while the host starts."""
    return read(Path(entry['hold']).with_suffix('.d') / 'ready') or None


@functools.lru_cache(maxsize=1)
def hold_usage():
    try:
        out = subprocess.run([str(BIN / 'peer-hold')], capture_output=True, text=True, timeout=5)
    except (OSError, subprocess.SubprocessError):
        return ''
    return out.stdout + out.stderr


def codex_host(command, env=None):
    """The holder's child for a native Codex start, in place of peer-session's TUI launcher, or None (peer-hold's PTY, as
    before). Only an unattended start (sm's default -y: --ask keeps its approvals on a screen that can answer them), only
    with a peer-hold that has --no-pty and view, and only for a launch the host says it takes (`--host --check`: a
    picker, fork, images, a profile or a Codex older than the host was tried on stay on the PTY). env: the holder's.
    Off: sm.json {"codex_native": false} or SM_CODEX_NATIVE=0; SM_CODEX_NATIVE=1 overrides the file."""
    choice = os.environ.get('SM_CODEX_NATIVE')  # 1: on whatever sm.json says (trying it where it is off), 0: off
    if choice == '0' or (choice != '1' and not sm_setting('codex_native')) or 'codex' not in command:
        return None
    at = command.index('codex')
    head, rest = command[:at + 1], command[at + 1:]
    if os.environ.get('SM_TEST_LAUNCHER'):
        if not os.environ.get('SM_TEST_CODEX_HOST'):
            return None
        head = [os.environ['SM_TEST_CODEX_HOST'], 'codex']
    flags = rest[:rest.index('--')] if '--' in rest else rest
    if not any(a in CODEX_UNATTENDED for a in flags):
        return None
    usage = hold_usage()
    if '--no-pty' not in usage or '--sm-session' not in usage:
        return None
    try:
        ok = subprocess.run(head + ['--host', '--check'] + rest, env=env, capture_output=True, timeout=10).returncode == 0
    except (OSError, subprocess.SubprocessError):
        return None
    return head + ['--host'] + rest if ok else None


def codex_viewer(ready):
    """The stock TUI a screen runs for a native Codex session: the launcher peer-session uses (ccx or codex), pointed at
    the session's app-server, resuming its thread (or, for a session with none yet, starting it)."""
    test = os.environ.get('SM_TEST_LAUNCHER')
    base = [test, 'codex-view'] if test else peer_core.launcher('codex')
    viewer = list(ready.get('viewer') or [])
    quiet = [] if CODEX_QUIET[1] in viewer else CODEX_QUIET
    return base + quiet + ['--remote', 'unix://' + ready['socket']] + viewer


def entry_env(entry):
    return dict(e.split('=', 1) for e in entry.get('env', []) if '=' in e)


def viewer_env(entry):
    """What the TUI takes from the session's environment: its Codex home (a Fine tab can use another account's,
    ~/.fine/codex) and locale, not the session's peer identity."""
    return [k + '=' + v for k, v in entry_env(entry).items() if k.startswith('CODEX_') or k in VIEWER_ENV]


def codex_follow(entry):
    """The thread the host names as the session's (a /new moves it once its first turn lands) becomes sm's record."""
    thread = (codex_ready(entry) or {}).get('thread') if codex_native(entry) else None
    if thread and thread != entry.get('session') and status(entry) == 'running':
        adopt_conversation(entry, dict(session=thread))
    return entry


def holder_busy(entry):
    """Another thread of a native Codex host still works (the one a /new left): it keeps the session awake."""
    if not codex_native(entry):
        return False
    row = raw_peer_row(entry)
    return bool(row and row.get('holder_busy'))


def fit_cells(line, cols):
    """One line cut into rows of at most cols terminal cells (a wide character takes two)."""
    rows, row, width = [], '', 0
    for ch in line:
        w = 2 if unicodedata.east_asian_width(ch) in ('W', 'F') else (0 if unicodedata.combining(ch) else 1)
        if width + w > cols and row:
            rows.append(row)
            row, width = '', 0
        row += ch
        width += w
    rows.append(row)
    return rows


def codex_frame(entry, cols=0, rows=0):
    """sm screen for a native Codex: the conversation's tail drawn as a screen (SEOL 12/09), its only real screens being
    the viewers' own. Shaped as peer-hold's snapshot: its own clear inside synchronized output, rows joined by CR LF.
    Size: the last viewer's (holder STATUS), else 120x40."""
    if cols < 40 or rows < 10:
        st = holder_status(entry) if status(entry) == 'running' else {}
        cols, rows = (st['cols'], st['rows']) if (st.get('cols') or 0) >= 40 and (st.get('rows') or 0) >= 10 else (120, 40)
    text = conversation_tail(entry, rows)
    if text is None:
        why = read_error(entry)
        text = '[' + (why or entry['name'] + ': no conversation yet') + ']'
    lines = []
    for line in text.splitlines():
        lines += fit_cells(line, cols)
    return ('\x1b[?2026h\x1b[H\x1b[2J' + '\r\n'.join(lines[-rows:]) + '\x1b[0m\x1b[?2026l').encode()


def read_error(entry):
    """The last error a native Codex host gave up with (SOCK.error, kept beside .exit)."""
    try:
        return Path(entry['hold']).with_suffix('.error').read_text(errors='replace').strip()
    except OSError:
        return ''


def ask_holder(entry, kind, payload, reply, timeout=5):
    """One request on the holder socket ([type u8][len u32 BE][payload], hold/PROTOCOL.md); the reply's payload."""
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(timeout)
        sock.connect(entry['hold'])
        sock.sendall(bytes([kind]) + len(payload).to_bytes(4, 'big') + payload)
        buf = b''
        while True:
            while len(buf) >= 5 and len(buf) >= 5 + int.from_bytes(buf[1:5], 'big'):
                size = int.from_bytes(buf[1:5], 'big')
                if buf[0] == reply:
                    return buf[5:5 + size]
                buf = buf[5 + size:]
            chunk = sock.recv(65536)
            if not chunk:
                raise ValueError(entry['name'] + ' closed the connection without a reply')
            buf += chunk


def looked_at(entry):
    """Someone's screen shows it: an sm or Fine pane (passive leftovers such as tmux viewers don't count)."""
    st = holder_status(entry)
    return st.get('active', st.get('viewers', 0)) > 0  # holders older than 11/01 only count all viewers


def idle_since(entry, row):
    """When it last did or showed anything: the end of its last turn (the engine's own idle state), but no earlier
    than its last start (a resumed session keeps its old idle time) or the last moment a screen showed it."""
    return max(row.get('since') or 0, entry.get('started') or 0, holder_status(entry).get('seen') or 0)


def awake_prefixes():
    """Names never put to sleep, from ~/.smux/sm.json {"awake_prefixes": ["lane-"]}. For sessions reached outside
    peer (a supervisor that types into them by terminal), which a sleep would cut off; `sm awake NAME` does one."""
    return [p for p in sm_config().get('awake_prefixes') or [] if p]


def last_used(entry, row):
    """When it last finished a turn. peer keeps that across restarts of the same conversation (turn_ok_at, on its own
    row: the public row leaves it out); idle_since does not, and a harness upgrade restarted every idle agent, so a
    week-old one looked used today. A row from before peer kept it is read once from the conversation and kept."""
    raw = raw_peer_row(entry) or {}
    when = raw.get('turn_ok_at') or row.get('turn_ok_at')
    if not when and raw.get('id'):
        when = transcript_last_turn(raw.get('transcript'), entry.get('kind'))
        if when:
            file = peer_core.path('sessions', raw['id'])
            try:
                with peer_core.lock(file, .02):
                    current = peer_core.read(file)
                    if current and not current.get('turn_ok_at'):
                        current['turn_ok_at'] = when
                        peer_core.write(file, current)
            except TimeoutError:
                pass
    return when or idle_since(entry, row)


def transcript_last_turn(path, kind, window=4 << 20):
    """The time of the last user or agent message in a Claude transcript or a Codex rollout (the end only)."""
    from datetime import datetime
    try:
        size = os.path.getsize(path)
        with open(path, 'rb') as f:
            f.seek(max(0, size - window))
            lines = f.read().decode(errors='replace').splitlines()
    except (OSError, TypeError):
        return None
    for line in reversed(lines):
        try:
            item = json.loads(line)
        except ValueError:
            continue
        body = item.get('payload') or {}
        said = (item.get('type') in ('user', 'assistant') and not item.get('isMeta') and not item.get('isSidechain')) \
            if kind == 'claude' else \
            (item.get('type') == 'response_item' and body.get('type') == 'message' and body.get('role') in ('user', 'assistant')) \
            or (item.get('type') == 'event_msg' and body.get('type') in ('user_message', 'agent_message'))
        if said:
            try:
                return datetime.fromisoformat(item.get('timestamp', '').replace('Z', '+00:00')).timestamp()
            except ValueError:
                return None
    return None


def unused_alone(entry, row, now, unused, after=SLEEP_AFTER):
    """An agent idle and unused for days sleeps even when its workspace stays up. Only what a sleep would break keeps
    it up: work in progress, the screen, background programs, nothing to resume, and a start within `after`: a lead
    that wakes a worker to brief it, or a message waking one, must reach it before the next look puts it back."""
    name = entry['name']
    return bool(row and row['state'] == 'idle' and not entry.get('awake') and not any(name.startswith(p) for p in awake_prefixes())
                and now - idle_since(entry, row) >= after and resumable(entry) and now - last_used(entry, row) >= unused
                and not looked_at(entry) and not background_work(entry))


def why_awake(entry, row, now, after):
    """Why this member keeps its workspace awake, or None."""
    name = entry['name']
    if entry.get('awake'):
        return name + ' is kept awake'
    if any(name.startswith(p) for p in awake_prefixes()):
        return name + ' matches awake_prefixes'  # e.g. lanes another program addresses by terminal, not by peer
    if not row or row['state'] != 'idle':
        return name + ' is ' + str((row or {}).get('state'))
    if holder_busy(entry):
        return name + ' has another thread working'
    if now - idle_since(entry, row) < after:
        return name + ' was active %d min ago' % ((now - idle_since(entry, row)) / 60)
    if not resumable(entry):
        return name + ' has no conversation to resume'
    if looked_at(entry):
        return name + ' is on screen'
    if background_work(entry):
        return name + ' has background work'
    return None


def sleep(after=SLEEP_AFTER, dry_run=False, unused=UNUSED_AFTER):
    """Put whole workspaces to sleep once every agent in them has been idle past the prompt cache and nobody
    is looking at any of them; a busy or watched member keeps its workspace awake: the unit
    that sleeps is the workspace. Background helpers outside any workspace are judged alone. A member unused past
    `unused` sleeps alone even when its workspace stays awake."""
    done = []
    now = time.time()
    groups = {}
    for entry in entries():
        if entry.get('host') != peer_core.host() or entry.get('kind') == 'shell' or status(entry) != 'running':
            continue
        groups.setdefault(workspace_of(entry) or 'solo:' + entry['name'], []).append(entry)
    for group, members in sorted(groups.items()):
        reason = None
        rows = {}
        for entry in members:
            rows[entry['name']] = row = peer_row(entry)
            reason = why_awake(entry, row, now, after)
            if reason:
                break
        if reason:
            if not group.startswith('solo:') or not reason.endswith('min ago'):
                done.append(dict(workspace=group, action='awake', reason=reason))
            for entry in members:
                row = rows.get(entry['name']) or peer_row(entry)
                if unused_alone(entry, row, now, unused, after):
                    days = int((now - last_used(entry, row)) / 86400)
                    if dry_run:
                        done.append(dict(workspace=group, name=entry['name'], action='would-sleep', unused_days=days))
                        continue
                    entry['slept'] = time.time()
                    write(entry_path(entry['name']), entry)
                    _end(entry['name'])
                    done.append(dict(workspace=group, name=entry['name'], action='slept', unused_days=days))
            continue
        for entry in members:
            name = entry['name']
            idle = int((now - idle_since(entry, peer_row(entry) or {})) / 60)
            if dry_run:
                done.append(dict(workspace=group, name=name, action='would-sleep', idle_minutes=idle))
                continue
            entry['slept'] = time.time()  # mark first: a viewer that sees the holder end must already know why
            write(entry_path(name), entry)
            _end(name)
            done.append(dict(workspace=group, name=name, action='slept', idle_minutes=idle))
    return dict(sleep=done)


def sleep_one(name, dry_run=False):
    """Put one agent to sleep now; it wakes on use like any sleeper (a message, its pane, the notch). For a single
    session (a wake test, an agent done for the day) without waiting for its whole workspace to go idle or touching
    the others: `sm sleep` alone had no way to do that (12/07 sm feedback). Being asked is enough for an agent on
    screen or idle a minute; one that is working, kept awake, has background work or nothing to resume is not put to
    sleep, since ending it would be a stop."""
    entry = load(name)
    if status(entry) != 'running':
        return dict(sleep=[dict(name=name, action='asleep' if entry.get('slept') else 'stopped')])
    if entry.get('kind') == 'shell':
        raise ValueError(name + ' is a shell; only agents sleep')
    reason = why_awake(entry, peer_row(entry), time.time(), 0)
    if reason and reason.endswith(' is on screen'):
        reason = name + ' has background work' if background_work(entry) else None
    if reason:
        raise ValueError('not put to sleep: ' + reason)
    if dry_run:
        return dict(sleep=[dict(name=name, action='would-sleep')])
    entry['slept'] = time.time()  # mark first: a viewer that sees the holder end must already know why
    write(entry_path(name), entry)
    _end(name)
    return dict(sleep=[dict(name=name, action='slept')])


# ---------- new versions: engines and harness ----------
#
# A new engine or harness version should reach every session without anyone restarting it, once it is idle. A session
# keeps running the claude/codex binary and the harness code (peer-hold, peer-session, …) it started with; an update
# reaches it only when it restarts. So the 10-minute job (`sm sleep`) also (1) keeps Codex at the latest release (Claude
# updates itself) and (2) restarts each session whose engine or harness files changed after it started, once it is
# idle — same name, same conversation (-ry), the way a sleep and a wake do it.

UPGRADE_IDLE = 5 * 60              # idle this long and nobody looking: restart now
UPGRADE_IDLE_ON_SCREEN = 30 * 60   # on the user's screen they may be typing a reply; wait longer (a restart loses the draft)
ENGINE_CHECK_EVERY = 3600
HARNESS = ('peer-hold', 'peer-session', 'peer_codex.py', 'peer_core.py', 'peer_transport.py')
_tools = None


_path_checked = False


def find_launchers():
    """launchd's `zsh -lc` (sm sleep, restore) skips .zshrc, which is where claude and codex (or wrappers named ccv
    and ccx) often get onto PATH. A session restarted from there died at once ("No such file or directory"): 28
    automatic upgrades had ended idle agents that way by 11/07. So borrow the interactive shell's PATH when this
    process cannot see the engines."""
    global _path_checked
    if _path_checked or os.environ.get('SM_TEST_LAUNCHER') or (shutil.which('ccv') and shutil.which('ccx')) or \
            (shutil.which('claude') and shutil.which('codex')):
        return
    _path_checked = True
    try:
        out = subprocess.run([os.environ.get('SHELL') or '/bin/sh', '-ic', 'printf "\\nSM_PATH=%s\\n" "$PATH"'],
                             stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=20).stdout
    except (OSError, subprocess.SubprocessError):
        return
    found = re.search(r'^SM_PATH=(.+)$', out, re.M)
    if found:
        os.environ['PATH'] = found.group(1)


_user_path = None


def user_path():
    """The PATH the user's own terminal has (an interactive shell reads .zshrc, where ~/bin and the like are added).
    Read once per process; empty if the shell does not answer."""
    global _user_path
    if _user_path is None:
        _user_path = ''
        if not os.environ.get('SM_TEST_LAUNCHER'):
            try:
                out = subprocess.run([os.environ.get('SHELL') or '/bin/sh', '-ic', 'printf "\\nSM_PATH=%s\\n" "$PATH"'],
                                     stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=20).stdout
                found = re.search(r'^SM_PATH=(.+)$', out, re.M)
                _user_path = found.group(1) if found else ''
            except (OSError, subprocess.SubprocessError):
                pass
    return _user_path


def merged_path(current):
    """An agent sees the commands the user's terminal sees, wherever `sm spawn` ran: the user's interactive PATH
    first, then whatever of the caller's PATH it lacks. The caller's PATH alone was the spawner's — an agent started
    from an app or another agent's shell lacked ~/bin, so home and seol-notch were not found (11/16 sm feedback)."""
    seen, parts = set(), []
    for part in (user_path() + ':' + current).split(':'):
        if part and part not in seen:
            seen.add(part)
            parts.append(part)
    return ':'.join(parts)


def tools():
    """Where claude, codex, ccv, ccx resolve for this user (a login shell's PATH, as the launcher sees it)."""
    global _tools
    if _tools is None:
        _tools = {}
        find_launchers()
        script = 'for t in claude codex ccv ccx; do printf "%s=%s\\n" "$t" "$(command -v $t)"; done'
        try:
            out = subprocess.run([os.environ.get('SHELL') or '/bin/sh', '-lc', script], capture_output=True, text=True, timeout=20).stdout
        except (OSError, subprocess.SubprocessError):
            out = ''
        for line in out.splitlines():
            name, _, path = line.partition('=')
            if path:
                if '/mise/shims/' in path:  # a shim never changes; ask mise where it points now
                    try:
                        real = subprocess.run(['mise', 'which', name], capture_output=True, text=True, timeout=20).stdout.strip()
                        path = real or path
                    except (OSError, subprocess.SubprocessError):
                        pass
                _tools[name] = os.path.realpath(path)
    return _tools


def mtime(path):
    try:
        return os.stat(path).st_mtime
    except (OSError, TypeError):
        return 0


def outdated(entry):
    """Why NAME runs an older engine or harness than is installed now, or None."""
    started = entry.get('started') or entry.get('created') or 0
    kind = entry.get('kind')
    engine = tools().get(kind)
    if engine and mtime(engine) > started:
        return kind + ' updated (' + os.path.basename(os.path.dirname(engine)) + '/' + os.path.basename(engine) + ')'
    wrapper = tools().get('ccv' if kind == 'claude' else 'ccx')
    if wrapper and mtime(wrapper) > started:
        return os.path.basename(wrapper) + ' changed'
    changed = [f for f in HARNESS if mtime(BIN / f) > started]
    return 'harness changed (' + ', '.join(changed) + ')' if changed else None


def quiet_since(entry, row):
    """When the agent last did anything: the end of its last turn, or its last start. Unlike idle_since it ignores
    being looked at — a pane on the user's screen is "seen" every moment, so it never looked idle and never moved to a
    new version (11/05); being on screen only makes the wait longer."""
    return max(row.get('since') or 0, entry.get('started') or 0)


def engine_version(kind='codex'):
    """The version a login shell's `codex --version` prints, or '' when it does not run. An install can leave codex
    unable to start (11/18: 0.169.1 came without its platform package, "Missing optional dependency")."""
    try:
        out = subprocess.run([os.environ.get('SHELL') or '/bin/sh', '-lc', kind + ' --version'], capture_output=True,
                             text=True, timeout=30)
    except (OSError, subprocess.SubprocessError):
        return ''
    words = out.stdout.strip().split()
    return words[-1] if out.returncode == 0 and words and re.fullmatch(r'[0-9][0-9.]*\S*', words[-1]) else ''


def install_codex(version):
    path = tools().get('codex') or ''
    cmd = ['mise', 'use', '-g', 'codex@' + version] if '/mise/' in path else ['npm', 'install', '-g', '@openai/codex@' + version]
    done = subprocess.run(cmd, capture_output=True, text=True, timeout=600)
    global _tools
    _tools = None
    return done.returncode == 0, (done.stderr or done.stdout)[-300:]


def update_engines(force=False):
    """Codex at the latest release (Claude installs its own updates). At most once an hour; never fails the job.
    After an install it checks that codex starts, and goes back to the version that worked when it does not; a codex
    broken by anything else (its own updater) is reinstalled at the latest release."""
    mark = state_dir() / 'engines.json'
    seen = read(mark)
    if not force and time.time() - seen.get('checked', 0) < ENGINE_CHECK_EVERY:
        return seen.get('result')
    result = {}
    try:
        latest = subprocess.run(['npm', 'view', '@openai/codex', 'version'], capture_output=True, text=True, timeout=60).stdout.strip()
        have = engine_version()
        good = have or seen.get('working')  # the last version seen starting, to go back to
        result = dict(codex=have, latest=latest, working=good)
        if latest and latest != have and re.fullmatch(r'[0-9.]+', latest):
            ok, error = install_codex(latest)
            now = engine_version()
            if ok and now:
                result.update(installed=now, codex=now, working=now)
            else:
                result.update(installed=None, error=('installed but codex does not start: ' if ok else '') + error)
                if good and good != latest:
                    back, _ = install_codex(good)
                    after = engine_version() if back else ''
                    result.update(rolled_back=good if after else None, codex=after)
    except (OSError, subprocess.SubprocessError) as error:
        result = dict(error=str(error)[-300:], working=seen.get('working'))
    write(mark, dict(checked=time.time(), result=result, working=result.get('working')))
    return result


UPGRADE_SETTLE = 2  # seconds


def upgrade(dry_run=False, engines=True):
    """Restart idle sessions that run an older engine or harness than is installed (same conversation)."""
    done = []
    engine = update_engines() if engines and not dry_run else None
    now = time.time()
    codex_starts = None  # asked once, and only when a Codex session is due
    for entry in entries():
        if entry.get('host') != peer_core.host() or entry.get('kind') not in ('claude', 'codex') or status(entry) != 'running':
            continue
        why = outdated(entry)
        if not why:
            continue
        name = entry['name']
        row = peer_row(entry)
        wait = UPGRADE_IDLE_ON_SCREEN if looked_at(entry) else UPGRADE_IDLE
        hold = None
        if entry['kind'] == 'codex' and not dry_run and codex_starts is None:
            codex_starts = bool(engine_version())
        if entry['kind'] == 'codex' and not dry_run and not codex_starts:
            # Restarting into a codex that cannot start ended five sessions at once (11/18). Running ones keep
            # the codex they loaded; wait for a working install.
            hold = 'the installed codex does not start'
        elif not row:
            hold = 'peer does not list it (its state is unknown)'
        elif row['state'] != 'idle':
            hold = 'it is ' + str(row['state'])
        elif holder_busy(entry):
            hold = 'another of its threads is working'
        elif now - quiet_since(entry, row) < wait:
            hold = 'idle only %d min' % ((now - quiet_since(entry, row)) / 60)
        elif background_work(entry):
            hold = 'it has background work'
        elif not resumable(entry):
            hold = 'no conversation to resume yet'
        if hold or dry_run:
            done.append(dict(name=name, action='pending' if hold else 'would-upgrade', why=why, **({'hold': hold} if hold else {})))
            continue
        entry['slept'] = time.time()  # viewers see a sleep (they reattach on their own), not a deliberate stop
        write(entry_path(name), entry)
        try:
            _end(name)
            resume(name, timeout=30)
            time.sleep(UPGRADE_SETTLE)  # the old peer row can pass for registered while the new start is already dying
            if status(load(name)) != 'running':
                raise ValueError(startup_failure(name))
            done.append(dict(name=name, action='upgraded', why=why))
        except (ValueError, OSError, subprocess.SubprocessError) as error:
            # Asleep, not stopped: resume cleared the mark, and without it nothing but a look would bring this one back.
            failed = load(name)
            failed['slept'] = time.time()
            write(entry_path(name), failed)
            done.append(dict(name=name, action='failed', why=why, error=str(error)))
    return dict(upgrade=done, engines=engine)


def wake(name):
    """Resume a sleeping session; a no-op for running ones. Used by peer when a message arrives."""
    entry = load(name)
    if not entry.get('slept') or status(entry) == 'running':
        return result(entry, 'awake')
    return resume(name, timeout=30)


def entries():
    folder = state_dir() / 'sessions'
    return [read(p) for p in sorted(folder.glob('*.json'))] if folder.exists() else []


def ls(name=None):
    rows = []
    snapshot = []
    def every():
        if not snapshot:
            snapshot.append(peer_core.sessions())
        return snapshot[0]
    if name is None:
        selected = [e for e in entries() if not e.get('pane_shell')]  # a pane's own shell is the pane, not a session to list
    else:
        entry = read(entry_path(peer_core.valid_name(name)))
        selected = [entry] if entry else []
    for entry in selected:
        learn_session(entry, every)
        row = peer_row(entry, every)
        args = entry.get('args', [])
        model = next((args[i + 1] for i, arg in enumerate(args[:-1]) if arg in ('--model', '-m')), None)
        rows.append(dict(result(entry, 'list', row), state=(row or {}).get('state'), model=model,
                         last_active=(row or {}).get('observed') or entry.get('started')))
    return dict(sessions=rows, host=peer_core.host())


REBOOT_NOTE = '[%s 재부팅, 하던 일을 이어가주세요.]'
BUSY_STATES = ('working', 'waiting-on', 'blocked')


def boot_time():
    """When this machine started (epoch seconds), or None."""
    try:
        for line in Path('/proc/stat').read_text().splitlines():
            if line.startswith('btime '):
                return float(line.split()[1])
    except OSError:
        pass
    try:
        out = subprocess.run(['sysctl', '-n', 'kern.boottime'], capture_output=True, text=True, timeout=5).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    found = re.search(r'sec = (\d+)', out)
    return float(found.group(1)) if found else None


def restore(again=False):
    """At login/boot, bring back every session whose holder died without exiting (a reboot, a crash): it was alive
    when the machine went down. One that was working is also told to carry on — a resumed agent waits at its prompt,
    so after a reboot SEOL had to type "마저 진행해봐" into it (11/16). Ended ones (stopped, or put to sleep by
    `sm sleep`) stay ended.

    Once per boot, and only where a holder was killed: loading the login job again (install.sh) ran this mid-day and
    woke every entry ever left without an exit record, down to Fine tabs from 11/01 — 185 sessions, 168 Claude at once,
    the Mac deep in swap, and an agent picked up a payment check from weeks before (12/08). A holder that ends in order
    leaves .exit and removes its .json; one killed with the machine leaves the .json. An entry with neither died some
    older way long ago and stays down until asked for (sm resume NAME)."""
    boot = boot_time()
    stamp = state_dir() / 'restored-boot'
    try:
        ran = float(stamp.read_text())
    except (OSError, ValueError):
        ran = None
    if boot and ran and abs(ran - boot) < 60 and not again:
        return dict(restored=[], note='already ran after this boot; sm restore --again runs it once more')
    if boot:
        stamp.parent.mkdir(parents=True, exist_ok=True)
        stamp.write_text(str(boot))
    done, left = [], 0
    for entry in entries():
        # A pane's own shell starts again when its pane is next shown (attach): no shell per pane at every boot.
        if entry.get('host') != peer_core.host() or entry.get('pane_shell') or status(entry) != 'dead':
            continue
        if entry.get('slept') or not (entry.get('hold') and Path(entry['hold']).with_suffix('.json').exists()):
            left += 1
            continue
        name = entry['name']
        try:
            row = raw_peer_row(entry) if entry.get('kind') != 'shell' else None
            result = resume(name, timeout=5)
            last = row and (row.get('before_end') if row.get('state') == 'gone' else row.get('state'))
            if last in BUSY_STATES:
                result['told'] = tell_to_carry_on(entry, row)
            done.append(result)
        except (ValueError, OSError, subprocess.SubprocessError) as error:
            done.append(dict(action='failed', name=name, error=str(error)))
    return dict(restored=done, left=left)


def tell_to_carry_on(entry, row):
    """One line to a session that was working when the machine went down, the way peer tells a sender that a turn
    failed. Queued if the agent has not registered again yet; peer delivers it once it has."""
    from peer_delivery import receive
    request = dict(op='receive', id=secrets.token_hex(12), recipient=row['id'],
                   body=REBOOT_NOTE % peer_core.host(),
                   sender=dict(id='service:sm', name='sm', host=peer_core.host(), mode='default'))
    try:
        return receive(request, peer_core.host()).get('stage')
    except (ValueError, OSError) as error:
        return 'not sent: ' + str(error)


KEYS = {'Enter': b'\r', 'Tab': b'\t', 'Esc': b'\x1b', 'Space': b' ', 'BSpace': b'\x7f', 'Up': b'\x1b[A', 'Down': b'\x1b[B',
        'Right': b'\x1b[C', 'Left': b'\x1b[D', 'Home': b'\x1b[H', 'End': b'\x1b[F', 'PageUp': b'\x1b[5~', 'PageDown': b'\x1b[6~',
        'S-Tab': b'\x1b[Z'}


def encode_keys(keys):
    """tmux send-keys names: Enter, Down, Esc, C-c …; anything else is typed as text."""
    data = b''
    for key in keys:
        if key in KEYS:
            data += KEYS[key]
        elif re.fullmatch(r'C-[a-zA-Z]', key):
            data += bytes([ord(key[2].lower()) - 96])
        else:
            data += key.encode()
    return data


KEY_GAP = .15  # seconds between the keys of one `sm keys`


def input_bytes(name, data):
    """Send raw bytes into NAME's terminal in a single T_INPUT frame (no KEY_GAP delay)."""
    if not data:
        return
    entry = load(name)
    refuse_keys(entry)
    if status(entry) != 'running':
        raise ValueError(name + ' is not running (' + status(entry) + '); sm resume ' + name)
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(3)
        sock.connect(entry['hold'])
        sock.sendall(bytes([2]) + len(data).to_bytes(4, 'big') + data)


def refuse_keys(entry):
    """A native agy session has no terminal to type into, and no screen peer cannot reach."""
    if native(entry):
        raise ValueError(entry['name'] + ' is an agy session with no terminal: send it a message with peer say ' + entry['name'])
    if codex_native(entry):
        if not learn_session(entry).get('session'):
            # No thread yet (spawned with no opening prompt): peer does not know it until its first message.
            raise ValueError(entry['name'] + ' is a Codex session with no terminal and no conversation yet: open it (sm attach '
                             + entry['name'] + ' or its pane), or start it again with an opening prompt')
        raise ValueError(entry['name'] + ' is a Codex session with no terminal: send it a message with peer say ' + entry['name'])


def keys(name, keys, wait=.8, lines=20):
    """Type into NAME's terminal, then return its screen. For an agent you started that is stuck on a screen peer
    cannot reach (a first-run question, before its first prompt). Read it first (sm tail): a choice that is
    the user's to make is not yours to answer."""
    entry = load(name)
    refuse_keys(entry)
    if status(entry) != 'running':
        raise ValueError(name + ' is not running (' + status(entry) + '); sm resume ' + name)
    # One key or text at a time. A TUI takes a burst of input as a paste, and an Enter inside a paste is a newline:
    # `sm keys NAME "text" Enter` left the text unsent in Codex (11/27 orch-astra). Apart by 20 ms it submits; .15 s
    # leaves room.
    for i, key in enumerate(keys):
        if i:
            time.sleep(KEY_GAP)
        data = encode_keys([key])
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(3)
            sock.connect(entry['hold'])
            sock.sendall(bytes([2]) + len(data).to_bytes(4, 'big') + data)  # INPUT (hold/PROTOCOL.md); no HELLO: size stays
    time.sleep(wait)
    return tail(name, lines, screen=True)


def conversation_tail(entry, lines):
    """The conversation's last messages as text, from the engine's own history (SEOL 12/09: "tail은 말 그대로 해당
    대화의 tail만"): what was asked, what it answered, one line per tool call, and [working] while a turn runs. None
    before there is one (an agent at a first-run screen has no history yet): the caller shows the screen then."""
    try:
        row = raw_peer_row(learn_session(entry))
    except (ValueError, OSError):
        return None
    if not row or not row.get('transcript'):
        return None
    import peer_history  # beside this file once installed, as peer_core is
    try:
        records = list(peer_history.newest_records(peer_history.history_file(row), 1 << 20))[::-1]
    except (ValueError, OSError):
        return None
    items = claude_items(records) if entry.get('kind') == 'claude' else codex_items(records)
    if not items:
        return None
    busy = ['[%s]' % row['state']] if row.get('state') in BUSY_STATES else []
    text = '\n'.join(items).strip('\n').splitlines()[-max(1, int(lines) - len(busy)):]
    return '\n'.join(text + busy) + '\n'


def one_line(value, width=100):
    text = ' '.join(str(value or '').split())
    return text if len(text) <= width else text[:width - 1] + '…'


def tool_arg(value):
    """The argument that says what a tool call does: its command, file, pattern…"""
    if isinstance(value, dict):
        for key in ('command', 'cmd', 'file_path', 'path', 'pattern', 'url', 'query', 'description', 'prompt', 'skill', 'code'):
            if isinstance(value.get(key), str):
                return one_line(value[key])
        return one_line(next((v for v in value.values() if isinstance(v, str)), ''))
    return one_line(value)


# What Claude Code files as a user message but nobody typed: slash-command plumbing, reminders, hook output.
NOT_TYPED = ('<command-', '<local-command', '<system-reminder', '<bash-', '<task-notification', '<user-prompt-submit-hook')


def claude_items(records):
    out = []
    for record in records:
        kind = record.get('type')
        if kind not in ('user', 'assistant') or record.get('isSidechain') or record.get('isMeta'):
            continue
        content = (record.get('message') or {}).get('content')
        blocks = [{'type': 'text', 'text': content}] if isinstance(content, str) else (content or [])
        for block in blocks:
            if not isinstance(block, dict):
                continue
            if block.get('type') == 'text' and (block.get('text') or '').strip():
                text = block['text'].strip()
                if kind == 'assistant':
                    out.append(text)
                elif not text.startswith(NOT_TYPED):
                    out += ['', '› ' + text]
            elif block.get('type') == 'tool_use':
                out.append('⏺ %s(%s)' % (block.get('name'), tool_arg(block.get('input'))))
            elif block.get('type') == 'tool_result' and block.get('is_error'):
                result = block.get('content')
                if isinstance(result, list):
                    result = ' '.join(b.get('text', '') for b in result if isinstance(b, dict))
                out.append('  ⎿ error: ' + one_line(result))
    return out


def codex_items(records):
    """Codex's turn items (item_started/item_completed, by id) when the rollout has them, else its response items."""
    items = {}
    for record in records:
        payload = record.get('payload') or {}
        if record.get('type') == 'event_msg' and payload.get('type') in ('item_started', 'item_completed') \
                and isinstance(payload.get('item'), dict):
            item = payload['item']
            items[item.get('id') or len(items)] = dict(item, done=payload['type'] == 'item_completed')
    out = []
    for item in items.values():
        kind = item.get('type')
        text = ' '.join(c.get('text', '') for c in item.get('content') or [] if isinstance(c, dict)).strip()
        if kind == 'UserMessage' and text:
            out += ['', '› ' + text]
        elif kind == 'AgentMessage' and text:
            out.append(text)
        elif kind == 'CommandExecution':
            command = item.get('command')
            command = command[-1] if isinstance(command, list) and command else command
            status = '' if item['done'] and item.get('status') in (None, 'completed') else ' (%s)' % (item.get('status') if item['done'] else 'running')
            out.append('⏺ $ %s%s' % (one_line(command), status))
        elif kind and kind not in ('Reasoning', 'UserMessage', 'AgentMessage'):
            out.append('⏺ %s%s' % (kind, '' if item['done'] else ' (running)'))
    if items:
        return out
    for record in records:
        payload = record.get('payload') or {}
        if record.get('type') != 'response_item':
            continue
        if payload.get('type') == 'message' and payload.get('role') in ('user', 'assistant'):
            text = ' '.join(c.get('text', '') for c in payload.get('content') or [] if isinstance(c, dict)).strip()
            if not text or (payload['role'] == 'user' and text.startswith(('<', '# AGENTS.md'))):
                continue  # what Codex injects as the user: instructions, environment context
            out += ['', '› ' + text] if payload['role'] == 'user' else [text]
        elif payload.get('type') in ('function_call', 'custom_tool_call'):
            out.append('⏺ %s(%s)' % (payload.get('name'), one_line(payload.get('arguments') or payload.get('input'))))
    return out


def tail(name, lines=40, raw=False, screen=False):
    """The conversation's tail; `screen` (and `raw`) give the terminal's instead: what is on it now as text, for an
    agent at a first-run screen or a menu (sm keys returns this)."""
    entry = load(name)
    if native(entry) and status(entry) == 'running':
        # The conversation itself, as text: serve keeps it (SEOL 12/09: "tail은 말 그대로 해당 대화의 tail만"); --screen is
        # the screen serve draws now. Once it has ended, the screen it left says why, as for any session below.
        if screen or raw:
            return ('\n'.join(screen_lines(name)[-lines:]) + '\n').encode()
        try:
            return ask_holder(entry, T_TAIL, max(1, int(lines)).to_bytes(4, 'big'), T_TAIL_R)
        except OSError as error:
            raise ValueError(name + ': ' + str(error))
    if native(entry):
        try:
            code = Path(entry['hold']).with_suffix('.exit').read_text().strip()
        except OSError:
            code = ''
        why = name + (' has ended (exit ' + code + ')' if code else ' is not running (' + status(entry) + ')')
        kept = screen_lines(name)
        if not kept:
            raise ValueError(why + '; sm resume ' + name)
        return ('\n'.join(kept[-lines:]) + '\n[' + why + ']\n').encode()
    if codex_native(entry) and not (raw and status(entry) == 'running'):
        # No terminal of its own: the conversation, or what stands in its place (raw: the host's own output, below).
        text = conversation_tail(entry, lines)
        if text is not None:
            return text.encode()
        state = status(entry)
        why = read_error(entry) if state != 'running' else ''
        note = name + (': no conversation yet' if state == 'running' else ' is not running (' + state + ')')
        return ((why + '\n' if why else '') + '[' + note + ']\n').encode()
    if not raw and not screen and entry.get('kind') in ('claude', 'codex'):
        text = conversation_tail(entry, lines)
        if text is not None:
            return text.encode()
    out = subprocess.run([str(BIN / 'peer-hold'), 'tail', '--sock', entry['hold'], '--lines', str(lines)] + (['--raw'] if raw else []),
                         capture_output=True, timeout=5)
    if out.returncode:
        why = out.stderr.decode(errors='replace').strip()
        kept = screen_lines(name) if not raw and status(entry) in ('ended', 'dead') else []
        if kept:
            # The holder is gone and took its screen with it, so an ended session showed only "has ended (exit 126)"
            # and not why (11/07 sm feedback). The screen kept at exit still says it.
            return ('\n'.join(kept[-lines:]) + '\n[' + why.replace(entry['hold'], name) + ']\n').encode()
        raise ValueError(why)
    return out.stdout


def attach(name, passive=False, screen=True, rejoin=None):
    """Become a viewer of NAME, and stay one: the pane is the session's place, not one process's.

    Being looked at turns it on: opening a pane
    resumes a session that is asleep, stopped or dead, showing its last screen until it repaints. If it ends
    while shown, a sleep or a crash brings it straight back, but a deliberate `sm stop` (to save quota) is
    respected: it waits for a key here, or for something else to start it.

    rejoin: a viewer that ended (`agy-tui attach`) came back through exec, so no Python stays resident while it shows
    the session. It enters as a later pass, not the first (a first pass resumes anything, which would undo a stop or a
    quit), carrying the count of viewers that failed at once."""
    first = rejoin is None
    misses = rejoin or 0
    if misses:
        time.sleep(min(5, .5 * misses))
    while True:
        with name_lock(name):
            entry = load(name)
            state = status(entry)
            if state == 'tmux':
                # Still in tmux (sm migrate moves it): show that pane rather than starting a second copy.
                os.execvp('tmux', ['tmux', 'attach-session', '-t', entry['tmux_pane']])
            stopped = state == 'ended' and not entry.get('slept')
            # Opening always wakes it. Afterwards only a real screen does: a sleep while a passive leftover (a tmux
            # viewer) is attached must hold, and a deliberate stop is respected by everyone.
            if state != 'running' and (first or not (stopped or passive)):
                if first and screen:
                    show_last_screen(entry)
                _resume(entry, timeout=0)
                woke = True
                state = 'running'
            else:
                woke = False
        if woke:
            # Keys the user types while it wakes stay in this terminal until the agent's screen is up, then reach it
            # in order; typed into a half-started TUI they would be lost or echoed raw.
            wait_ready(load(name))
        if state != 'running':
            if entry.get('kind') == 'shell' and screen:
                # The shell was ended (exit) or stopped: it stays this pane's shell, and a key starts a new one.
                sys.stdout.write('\r\n[셸이 끝났습니다 · 아무 키나 누르면 새 셸]\r\n')
                sys.stdout.flush()
            if not wait_for_use(name):
                sys.exit(0)
            with name_lock(name):
                if status(load(name)) != 'running':
                    _resume(load(name), timeout=0)
            wait_ready(load(name))
        if not first and screen:
            sys.stdout.buffer.write(b'\x1b[H\x1b[2J')  # the agent repaints its own screen
            sys.stdout.flush()
        first = False
        entry = load(name)
        if codex_native(entry):
            ready = codex_ready(entry)
            if not ready or not ready.get('socket'):
                # Up but not ready past wait_ready's 15 s, or gone again: look again, without repeating at once.
                misses += 1
                time.sleep(min(5, .5 * misses))
                continue
            # The stock TUI draws on this terminal itself; peer-hold view keeps this screen counted as a viewer, ends the
            # session on a quit, and comes back here (--rejoin) when the session or the TUI ends.
            hold = str(BIN / 'peer-hold')
            os.execv(hold, [hold, 'view', '--sock', entry['hold'], '--cwd', entry['cwd']]
                     + [a for e in viewer_env(entry) for a in ('--env', e)]
                     + ['--sm-session', str(BIN / 'sm-session'), '--name', name, '--rejoin', str(misses)]
                     + (['--passive'] if passive else []) + ([] if screen else ['--no-screen']) + ['--'] + codex_viewer(ready))
        if native(entry):
            # The client draws the session itself and comes back here (--rejoin) when its connection ends.
            exe = agy_tui()
            os.execv(exe, [exe, 'attach', '--sock', entry['hold'], '--name', name, '--sm-session', str(BIN / 'sm-session'),
                           '--rejoin', str(misses)] + (['--passive'] if passive else []) + ([] if screen else ['--no-screen']))
        if hold_rejoins():
            # The same for peer-hold: no Python (~9 MB) stays behind each open view.
            hold = str(BIN / 'peer-hold')
            os.execv(hold, [hold, 'attach', '--sock', entry['hold']] + (['--passive'] if passive else [])
                     + ['--rejoin', str(misses), '--', str(BIN / 'sm-session'), 'attach', name]
                     + (['--passive'] if passive else []) + ([] if screen else ['--no-screen']))
        began = time.monotonic()
        code = subprocess.run([str(BIN / 'peer-hold'), 'attach', '--sock', entry['hold']] + (['--passive'] if passive else []),
                              stderr=subprocess.DEVNULL if misses else None).returncode
        # A holder that is running but cannot be reached refused every attach at once, and this loop printed the same
        # line hundreds of times into the pane (11/22 fishing-codex-2). Say it once and back off.
        if code and time.monotonic() - began < 1:
            misses += 1
            time.sleep(min(5, .5 * misses))
        else:
            misses = 0


# ---------- shell panes ----------
#
# Every unbound shell pane of a layout ({session: None, shell: True}) has a shell session of its own, sh-<pane id>, made
# the first time a screen attaches to the pane (`attach --pane-shell`): a dropped connection or a restarted app finds
# the same shell with what runs in it, as with tmux (12/06 SEOL: before, every reconnect gave a new shell and an agy
# started in it was gone). The layout keeps the pane unbound, so what reads "an empty shell pane" (ws new's first
# pane, tab fill, the team presets) is unchanged. The shell ends with its pane: a layout command that closes the pane
# or gives it to a session reaps it (sm-session layout_command).
#
# An agent typed into such a shell (agy, omo, claude, codex, ccv, ccx) runs as an sm session instead, shown in the same
# pane, and the pane goes back to the shell when it ends (12/06 SEOL: "셸에서 띄워도 하니스가 감지되면 에이전트 취급").
# The shell knows these names as small functions (shell_integration) that ask `sm-session pane-agent` first.

def pane_shell_name(pane):
    return 'sh-' + pane.split('-', 1)[-1]


def is_shell_pane(info):
    return bool(info and info.get('shell') and not info.get('session'))


def shell_panes(ws_name):
    """The unbound shell panes of a workspace on this machine (none when it does not exist)."""
    import sm_layout as lay
    try:
        panes = lay.load(ws_name)['panes']
    except (ValueError, OSError):
        return set()
    return {p for p, info in panes.items() if is_shell_pane(info)}


def ensure_pane_shell(ws_name, pane):
    """The shell session behind an unbound shell pane, started when it has none yet. A pane that is not (or no longer)
    one is refused: a late reconnect must not bring back the shell its pane's close just ended."""
    if pane not in shell_panes(ws_name):
        raise ValueError(pane + ' is not a shell pane of ' + ws_name)
    name = pane_shell_name(pane)
    entry = read(entry_path(name))
    if entry:
        if not entry.get('pane_shell'):
            raise ValueError(name + ' is a session that is not the shell of pane ' + pane)
        return name
    import sm_layout as lay
    cwd = Path(lay.load(ws_name)['cwd']).expanduser()
    # A folder removed since: the shell opens at home rather than failing every reconnect.
    spawn(name, 'shell', str(cwd if cwd.is_dir() else Path.home()), pane=pane, env=['SM_WORKSPACE=' + ws_name],
          marks=dict(pane_shell=ws_name))
    if pane not in shell_panes(ws_name):
        reap_pane_shell(pane)  # closed while its shell started
        raise ValueError(pane + ' was closed')
    return name


def reap_pane_shell(pane):
    """End the shell of a pane that is gone or now shows a session, and forget it. Returns its name, None if none."""
    name = pane_shell_name(pane)
    entry = read(entry_path(name))
    if not entry or not entry.get('pane_shell'):
        return None
    # A hangup, as a closed terminal gives it: an interactive shell ignores SIGTERM (which _end sends first, then waits
    # 10 s per shell inside the layout command), and on a hangup it passes it on to its jobs.
    meta = read(Path(entry['hold']).with_suffix('.json'))
    if meta.get('child') and status(entry) == 'running':
        try:
            os.kill(meta['child'], signal.SIGHUP)
        except ProcessLookupError:
            pass
        until = time.monotonic() + 2
        while time.monotonic() < until and status(entry) == 'running':
            time.sleep(.05)
    _end(name, timeout=2)
    with name_lock(name):
        entry_path(name).unlink(missing_ok=True)
    hold = Path(entry['hold'])
    for path in (hold, hold.with_suffix('.json'), hold.with_suffix('.exit'), hold.with_suffix('.screen'),
                 hold.with_suffix('.lock')):
        path.unlink(missing_ok=True)
    return name


def kept_shells(ws_name):
    """Panes whose own shell must live on: unbound shell panes, and panes showing an agent started from their shell
    (pane_agent), which go back to that shell when the agent ends."""
    import sm_layout as lay
    try:
        panes = lay.load(ws_name)['panes']
    except (ValueError, OSError):
        return set()
    return {p for p, info in panes.items() if is_shell_pane(info) or
            (info.get('session') and read(entry_path(info['session'])).get('shell_pane') == p)}


def all_panes(ws_name):
    import sm_layout as lay
    try:
        return set(lay.load(ws_name)['panes'])
    except (ValueError, OSError):
        return set()


def reap_pane_shells(panes):
    """reap_pane_shell for each; one that fails does not keep the layout command that called it from finishing."""
    done = []
    for pane in sorted(panes):
        try:
            name = reap_pane_shell(pane)
        except (ValueError, OSError, subprocess.SubprocessError):
            continue
        if name:
            done.append(name)
    return done


PASS_THROUGH = 120  # pane-agent: not taken here; the shell runs the command itself
# pane-agent took the command: it ran as a session (0), could not start (121), or was interrupted (130). Any other exit,
# a traceback or a missing sm-session included, runs the command as typed: a broken session layer must not take agy,
# claude and codex away from every shell pane.
TAKEN = (0, 121, 130)
AGENT_COMMANDS = {'claude': 'claude', 'ccv': 'claude', 'codex': 'codex', 'ccx': 'codex', 'agy': 'agy', 'omo': 'omo'}
ANSWERS_AND_EXITS = {'-p', '--print', '-h', '--help', '-v', '-V', '--version'}
AGY_FLAGS, AGY_VALUES = {'--sandbox', '--dangerously-skip-permissions'}, {'-m', '--model', '-r', '--resume', '--conversation'}


def takes_over(kind, args):
    """Whether `KIND ARGS` starts a conversation sm can run. What it cannot tell from a one-shot (a subcommand such as
    `codex exec` or `agy models`, a prompt word, -p, --help) runs in the shell as typed."""
    if kind in ('claude', 'codex'):
        return not args or (args[0].startswith('-') and not ANSWERS_AND_EXITS.intersection(args))
    if kind == 'agy':  # sm runs agy through peer's client (peer_agy.py), which takes these and nothing else
        i = 0
        while i < len(args):
            if args[i] in AGY_FLAGS:
                i += 1
            elif args[i] in AGY_VALUES and i + 1 < len(args):
                i += 2
            else:
                return False
        return True
    return not args


def agent_name(kind, cwd):
    """(name, fresh): the folder's name and the engine, as peer names an agent started by hand (kmong-auto-agy), made
    unique. A name whose agent was also started from a shell and has ended is used again, fresh: typing agy again is a
    new conversation, as in a plain shell, and the sidebar does not fill with agy-2, agy-3, … (the old conversation
    stays in the engine's own history)."""
    base = (peer_core.clean_name(Path(cwd).name) or 'agent')[:50] + '-' + kind
    taken = peer_core.read(peer_core.root() / 'names.json')
    name, n = base, 2
    while True:
        entry = read(entry_path(name))
        if entry.get('shell_pane') and status(entry) == 'ended' and not entry.get('slept'):
            return name, True
        if not entry and name not in taken:
            return name, False
        name, n = base + '-' + str(n), n + 1


def pane_agent(command, args):
    """`agy` (or claude, codex, omo, ccv, ccx) typed in a pane's own shell: run it as an sm session shown in that pane,
    wait for it to end, then give the pane back to the shell. PASS_THROUGH when this is not such a shell or not such a
    start: the shell runs the command as typed."""
    import sm_layout as lay
    kind = AGENT_COMMANDS.get(command)
    pane, ws = os.environ.get('SM_PANE_ID', ''), os.environ.get('SM_WORKSPACE', '')
    try:
        if not kind or not takes_over(kind, args) or not (sys.stdin.isatty() and sys.stdout.isatty()) \
                or not pane.startswith('p-'):
            return PASS_THROUGH
        if read(entry_path(pane_shell_name(pane))).get('pane_shell') != ws or pane not in shell_panes(ws):
            return PASS_THROUGH
        cwd = os.getcwd()
        name, fresh = agent_name(kind, cwd)
    except Exception:  # noqa: BLE001 - until something starts, a broken check must not keep the command from running
        return PASS_THROUGH
    print('[sm] ' + command + ' → ' + name + ' (sm 세션으로 이 패널에 뜹니다 · 끝나면 이 셸로 돌아옵니다)', flush=True)
    try:
        # Typed by someone at the screen: claude, codex and omo keep the permission prompts they would have had in the
        # shell (no -y added; a resume's -ry skips them as usual). agy runs through peer's client, which cancels every
        # request unless told to approve, and SEOL set agy to approve on its own (12/06).
        spawn(name, kind, cwd, pane=pane, env=['SM_WORKSPACE=' + ws], args=args, ask=kind != 'agy', fresh=fresh,
              marks=dict(shell_pane=pane))
        with lay.editing(ws) as layout:
            if not is_shell_pane(layout['panes'].get(pane)):
                raise ValueError('this pane changed while ' + name + ' started; it runs on in the background (sm show ' + name + ')')
            layout['panes'][pane] = dict(session=name, shell=False)
    except ValueError as error:
        print('[sm] ' + str(error), file=sys.stderr, flush=True)
        return 121
    try:
        while True:
            time.sleep(1)
            try:
                info = lay.load(ws)['panes'].get(pane)
            except ValueError:
                return 0  # the workspace is gone
            if not info or info.get('session') != name:
                return 0  # the pane was closed or shows something else now: nothing to give back
            entry = read(entry_path(name))
            # Ended on purpose (it quit, or sm stop). A sleep or a crash is not an end: opening the pane brings it back.
            if not entry or (status(entry) == 'ended' and not entry.get('slept')):
                break
    except KeyboardInterrupt:
        return 130
    with lay.editing(ws) as layout:
        if (layout['panes'].get(pane) or {}).get('session') == name:
            layout['panes'][pane] = dict(session=None, shell=True)
    print('[sm] ' + name + ' 끝 · 이어 하려면 sm resume ' + name, flush=True)
    return 0


def shell_integration():
    """Files that give a pane's own shell the agent commands, written when they change. zsh: our ZDOTDIR's .zshenv puts
    the user's ZDOTDIR back (zsh reads its later startup files from there) and defines them, the way terminals add
    their shell integration. bash reads no extra file in a login shell, so it runs interactive with our rc file, which
    reads the login files itself first."""
    folder = state_dir() / 'shell'
    agents = folder / 'agents.sh'
    files = {
        agents: '''# sm pane shell (sm_session.shell_integration): an agent started here runs as an sm session shown in this
# pane, and this shell comes back when it ends. sm-session decides; what it does not take (a subcommand, --help, -p,
# a pipe) runs as typed, and so does everything when sm-session is missing or fails.
__sm_agent() {
    local __sm_k=$1 __sm_s
    shift
    %s pane-agent "$__sm_k" -- "$@"
    __sm_s=$?
    case $__sm_s in
        %s) return $__sm_s ;;
        *) command "$__sm_k" "$@" ;;
    esac
}
''' % (shlex.quote(str(BIN / 'sm-session')), '|'.join(str(c) for c in TAKEN)) + ''.join(
            'function %s { __sm_agent %s "$@"; }\n' % (c, c) for c in AGENT_COMMANDS),
        folder / 'zsh' / '.zshenv': '''# sm pane shell: zsh reads its later startup files from the user's own folder again.
if [[ -n ${SM_USER_ZDOTDIR-} ]]; then ZDOTDIR=$SM_USER_ZDOTDIR; else unset ZDOTDIR; fi
unset SM_USER_ZDOTDIR
[[ -r ${ZDOTDIR:-$HOME}/.zshenv ]] && source ${ZDOTDIR:-$HOME}/.zshenv
source %s
''' % shlex.quote(str(agents)),
        folder / 'bashrc': '''# sm pane shell: what a login bash reads, then the agent commands.
[ -r /etc/profile ] && . /etc/profile
if [ -r ~/.bash_profile ]; then . ~/.bash_profile
elif [ -r ~/.bash_login ]; then . ~/.bash_login
elif [ -r ~/.profile ]; then . ~/.profile
fi
. %s
''' % shlex.quote(str(agents)),
    }
    for path, text in files.items():
        if not path.exists() or path.read_text() != text:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
    return dict(zsh=str(folder / 'zsh'), bash=str(folder / 'bashrc'))


def pane_shell_command(shell):
    """A pane's own shell with the agent commands (shell_integration); another shell starts as a plain login shell."""
    files = shell_integration()
    kind = Path(shell).name
    if kind == 'zsh':
        keep = ['SM_USER_ZDOTDIR=' + os.environ['ZDOTDIR']] if os.environ.get('ZDOTDIR') else []
        return keep + ['ZDOTDIR=' + files['zsh'], shell, '-l']
    if kind == 'bash':
        return [shell, '--rcfile', files['bash'], '-i']
    return [shell, '-l']


def view_state(name, every=None):
    """What a screen should show for NAME: asleep (dim it, opening wakes it), stopped (dim it, a key wakes it),
    waking (process up, its screen not yet stood up — keep the old frame), ready (usable), tmux, gone.
    every: see raw_peer_row."""
    try:
        entry = load(name)
    except ValueError:
        return 'gone'
    state = status(entry)
    if state == 'tmux':
        return 'tmux'
    if state == 'dead':
        return 'asleep'  # a crash or reboot: opening it brings it back, same as a sleep
    if state == 'ended':
        return 'asleep' if entry.get('slept') else 'stopped'
    if entry.get('kind') == 'shell':
        return 'ready'
    if codex_native(entry) and codex_ready(entry):
        return 'ready'  # a screen can open now; a blank session has no thread, hence no peer row, until its first message
    row = peer_row(learn_session(entry, every), every)
    if row and (row.get('observed') or 0) >= (entry.get('started') or 0):
        return 'ready'
    # A Codex that has not had its first message has no thread yet, so peer never registers it and it stayed "waking"
    # for good: the pane sat under the wake veil although Codex was at its prompt (11/25 fishing-codex-4). Waking only
    # hides an agent's first repaint; past that it is ready whether or not peer knows it yet.
    return 'ready' if time.time() - (entry.get('started') or 0) > WAKE_GRACE else 'waking'


WAKE_GRACE = 15  # seconds


def watch_state(name, interval=.3, heartbeat=20, steady=2.0, settle=5.0):
    """Fast (`interval`) while it wakes and for `settle` s after any change — the app reveals the frame on
    ready, so that edge must be quick. Otherwise every `steady` s: each look reads the entry, the holder and
    the peer registry, and the apps keep one watcher per visible pane; at .3 s eleven of them used 27% CPU
    on the Mac (11/03: battery). A stop seen 2 s late only dims the frame 2 s late."""
    seen, beat, changed = None, time.monotonic(), time.monotonic()
    while True:
        state = view_state(name)
        now = time.monotonic()
        if state != seen:
            changed = now
        if state != seen or now - beat >= heartbeat:
            seen, beat = state, now
            yield dict(name=name, state=state, at=time.time())
        time.sleep(interval if state == 'waking' or now - changed < settle else steady)


def watch_states(fd, interval=.3, heartbeat=20, steady=2.0, settle=5.0):
    """watch_state for many names in one process: an app showing a dozen panes ran a dozen watchers, each its own
    Python (12 MB) polling on its own (11/16: 14 of them, 175 MB, the largest share of the Mac's Python time after a
    reboot). The caller writes `+NAME` / `-NAME` lines to `fd` to change the set; a name it adds is answered at once.
    Ends when `fd` closes (the app went away). Same lines and pacing per name as watch_state."""
    import select
    watched, pending = {}, b''
    snapshot = None

    def every():
        nonlocal snapshot
        if snapshot is None:
            snapshot = peer_core.sessions()
        return snapshot

    while True:
        now = time.monotonic()
        busy = any(w['seen'] == 'waking' or now - w['changed'] < settle for w in watched.values())
        ready, _, _ = select.select([fd], [], [], interval if busy else steady)
        if ready:
            chunk = os.read(fd, 4096)
            if not chunk:
                return
            pending += chunk
            *lines, pending = pending.split(b'\n')
            for line in lines:
                text = line.decode(errors='replace').strip()
                if text[:1] == '+' and text[1:]:
                    watched.setdefault(text[1:], dict(seen=None, beat=0.0, changed=now))
                elif text[:1] == '-':
                    watched.pop(text[1:], None)
        # Only fallback lookups need the registry; share their scan for this poll, never across polls.
        snapshot = None
        for name, w in list(watched.items()):
            state = view_state(name, every)
            now = time.monotonic()
            if state != w['seen']:
                w['changed'] = now
            if state != w['seen'] or now - w['beat'] >= heartbeat:
                w['seen'], w['beat'] = state, now
                yield dict(name=name, state=state, at=time.time())


def last_screen(name):
    """A frozen snapshot, including conversion of pre-snapshot holders' raw logs. A running native agy session draws
    its current screen instead (SEOL 12/09: "sm screen은 지금 화면을 반환")."""
    try:
        entry = load(name)
        if codex_native(entry):
            return codex_frame(entry)
        if native(entry) and status(entry) == 'running':
            try:
                return ask_holder(entry, T_SCREEN, b'', T_SCREEN_R)
            except (OSError, ValueError):
                pass  # the frame it left, if any
        path = Path(entry['hold']).with_suffix('.screen')
        if not path.exists():
            return b''
        result = subprocess.run([str(BIN / 'peer-hold'), 'screen', '--file', str(path)],
                                capture_output=True, timeout=5)
        # Never fall back to replaying a raw log: terminal queries can wake or
        # type into the next agent. Keep the file for diagnosis if decoding fails.
        return result.stdout if result.returncode == 0 else b''
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return b''


def wait_ready(entry, timeout=None):
    """Until the resumed agent registers again (its start hook runs once the TUI is up), or output settles."""
    timeout = float(os.environ.get('SM_READY_TIMEOUT', 15)) if timeout is None else timeout
    end = time.monotonic() + timeout
    started = entry.get('started') or 0
    while time.monotonic() < end:
        if codex_native(entry) and codex_ready(entry):
            return True
        row = peer_row(learn_session(load(entry['name'])))
        if row and (row.get('observed') or 0) >= started:
            return True
        if status(load(entry['name'])) == 'ended':
            return False  # it could not start; attach shows why
        time.sleep(.2)
    return False


def show_last_screen(entry):
    data = last_screen(entry['name'])
    # The snapshot includes its clear inside synchronized output; clearing before
    # it would briefly expose a blank frame on an ordinary attach terminal.
    sys.stdout.buffer.write(data)
    sys.stdout.flush()


def wait_for_use(name):
    """Block until a key arrives on this terminal (then wake) or the session runs again; False if stdin closed."""
    import select
    import termios
    import tty
    fd = sys.stdin.fileno()
    saved = termios.tcgetattr(fd) if os.isatty(fd) else None
    try:
        if saved:
            tty.setraw(fd)
        while True:
            ready, _, _ = select.select([fd], [], [], 2)
            if ready:
                if not os.read(fd, 64):
                    return False
                return True  # attach resumes it; the key itself is dropped, the agent never saw it typed
            if status(load(name)) == 'running':
                return True
    finally:
        if saved:
            termios.tcsetattr(fd, termios.TCSANOW, saved)


# ---------- other machines ----------

def ssh_of(host):
    """The ssh destination peer's hosts.json gives HOST ({"ssh": "me@server"}), or None for a relay-only machine."""
    from peer_transport import hosts
    entry = hosts().get(host)
    value = entry.get('ssh') if isinstance(entry, dict) else None
    return value.strip() if isinstance(value, str) and value.strip() else None


def alias(host):
    value = ssh_of(host)
    if not value:
        raise ValueError(host + ' needs {"ssh": "..."} in peer\'s hosts.json (relay-only hosts cannot run sm)')
    return value


REMOTE = '"$HOME/.smux/bin/sm-session"'


def direct(host):
    return ssh_of(host)


def remote(host, argv, tty=False):
    if not direct(host):
        # No ssh into that machine (the Mac): run the same sm command there through the relay tunnel.
        if tty:
            raise ValueError(host + ' is reached through the relay, which cannot carry an interactive screen; '
                                    'attach from ' + host + ' itself (its sm app or a terminal there)')
        import io, peer_remote
        out, err = io.BytesIO(), io.BytesIO()
        code = peer_remote.run(host, ['~/.smux/bin/sm-session'] + list(argv), out=out, err=err)
        if code:
            raise ValueError(host + ': ' + err.getvalue().decode(errors='replace').strip()[:500])
        return out.getvalue()
    command = REMOTE + ' ' + ' '.join(shlex.quote(a) for a in argv)
    if tty:
        # The app's panes (--no-screen) keep ssh's own lines off the screen: past the shared master's 10 sessions ssh
        # falls back to a new connection and says so in the pane ("Session open refused by peer"), and the stage took
        # that text for the agent's screen. The app learns of a real failure from the exit, a person at `sm attach`
        # still reads why. Past 10 panes a fresh connection is what costs (3-40 s on 11/07 through `home path`).
        # A person at `sm attach` keeps real errors but not the INFO line ssh prints on every exit ("Shared connection
        # to arch closed.").
        quiet = ['-o', 'LogLevel=QUIET' if '--no-screen' in argv else 'LogLevel=ERROR']
        os.execvp('ssh', ['ssh', '-t', '-o', 'ConnectTimeout=5'] + quiet + lane(host, argv) + [alias(host), command])
    # Short commands get their own ssh master. The shared one carries every attached pane and hits the server's
    # MaxSessions (10 by default), and the fresh connection ssh falls back to then failed on a shaky network:
    # 5 of 144 agent commands died on "Session open refused by peer" (11/07 sm usage). 255 means ssh itself failed
    # and the command never ran, so one retry cannot run it twice.
    argv_ssh = ['ssh', '-n', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=5'] + SHORT + [alias(host), command]
    out = subprocess.run(argv_ssh, capture_output=True, timeout=60)
    if out.returncode == 255:
        time.sleep(1)
        out = subprocess.run(argv_ssh, capture_output=True, timeout=60)
    if out.returncode:
        raise ValueError(host + ': ' + out.stderr.decode(errors='replace').strip()[:500])
    return out.stdout


# Short commands (sm run, cp, layout verbs) get a master of their own, so they never queue behind panes.
SHORT = ['-o', 'ControlMaster=auto', '-o', 'ControlPath=~/.ssh/cm-sm-%C', '-o', 'ControlPersist=600']
LANES = 32


def lane(host, argv):
    """Long-lived streams (a pane's attach and its state watch) spread over a few masters of their own. One master
    carries at most the server's MaxSessions (10) and every shown remote pane holds two: with 29 panes ssh fell back
    to a fresh connection each time, and sm run sharing that master was refused (11/09 sm feedback). Both streams of
    one session land on the same lane, so a lane holds about 2 x panes / 32."""
    name = next((a for a in argv if not a.startswith('-') and a not in ('attach', 'state')), '')
    n = int(hashlib.sha1((host + '/' + name).encode()).hexdigest(), 16) % LANES
    return ['-o', 'ControlMaster=auto', '-o', 'ControlPath=~/.ssh/cm-sm-l%d-%%C' % n, '-o', 'ControlPersist=60']


def stream(host, argv, stdin=False):
    """Replace this process with ssh running argv on host, output unbuffered (sm watch). stdin: pass ours through
    (sm state --watch - takes its names there)."""
    command = REMOTE + ' ' + ' '.join(shlex.quote(a) for a in argv)
    os.execvp('ssh', ['ssh'] + ([] if stdin else ['-n']) + ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=5', '-o', 'ServerAliveInterval=15',
                      '-o', 'LogLevel=QUIET'] + lane(host, argv) + [alias(host), command])
