#!/usr/bin/env python3
"""Lending the PTY (LEND/TEE/RETURN): run with `python3 -I hold/tests/test_lend.py [path/to/peer-hold]`.

A borrower takes the master fd and reads it itself; the holder keeps its own copy open and reads again once the
borrower gives it back or dies. These check that no output is lost or doubled across a lend, a return and a SIGKILL
of the borrower, that other viewers and the screen model follow the borrower's copy, and time a keystroke echo
through the lent fd.
"""
import json, os, re, select, shutil, signal, socket, subprocess, sys, tempfile, time

BIN = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else
                      os.path.join(os.path.dirname(__file__), '..', 'target', 'release', 'peer-hold'))
TMP = tempfile.mkdtemp(prefix='pl', dir='/tmp')
holders = []
T_HELLO, T_INPUT, T_STATUS, T_TAIL, T_LEND, T_TEE, T_RETURN = 1, 2, 4, 5, 7, 8, 9
T_OUTPUT, T_EXIT, T_STATUS_R, T_TAIL_R, T_LENT = 10, 11, 12, 13, 15
COUNTER = "import sys,time\nn=0\nwhile True:\n    sys.stdout.write('seq:%d\\n' % n); sys.stdout.flush(); n+=1; time.sleep(0.001)"


def frame(t, p=b''):
    return bytes([t]) + len(p).to_bytes(4, 'big') + p


def size(cols, rows):
    return cols.to_bytes(2, 'big') + rows.to_bytes(2, 'big')


def start(name, *cmd):
    sock = os.path.join(TMP, name + '.sock')
    out = subprocess.run([BIN, 'start', '--sock', sock, '--', *cmd], capture_output=True, text=True, timeout=5)
    assert out.returncode == 0, out.stderr
    info = json.loads(out.stdout)
    holders.append(info)
    return sock, info


def read_exact(s, n, timeout=3.0):
    s.settimeout(timeout)
    data = b''
    while len(data) < n:
        chunk = s.recv(n - len(data))
        if not chunk:
            raise EOFError('closed after %d of %d bytes' % (len(data), n))
        data += chunk
    return data


def read_frame(s, timeout=3.0):
    head = read_exact(s, 5, timeout)
    return head[0], read_exact(s, int.from_bytes(head[1:], 'big'), timeout)


def request(sock, t):
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(sock)
        s.sendall(frame(t))
        return read_frame(s)[1]


def seqs(data):
    return [int(x) for x in re.findall(rb'seq:(\d+)\r?\n', data)]


def contiguous(ns):
    return bool(ns) and ns == list(range(ns[0], ns[0] + len(ns)))


class Borrower:
    """What Fine does: LEND, the fd, the screen, then read the master and copy it back on TEE."""

    def __init__(self, sock, cols=80, rows=24):
        self.lease = socket.socket(socket.AF_UNIX)
        self.lease.connect(sock)
        self.lease.sendall(frame(T_LEND, size(cols, rows)))
        head, fds, _, _ = socket.recv_fds(self.lease, 5, 1)  # the fd rides with the frame's first bytes
        head += read_exact(self.lease, 5 - len(head)) if len(head) < 5 else b''
        assert head[0] == T_LENT, head
        self.reply = read_exact(self.lease, int.from_bytes(head[1:], 'big'))
        self.master = fds[0] if fds else None
        if self.reply != b'ok':
            return
        t, self.snapshot = read_frame(self.lease)
        assert t == T_OUTPUT, t
        self.tee = socket.socket(socket.AF_UNIX)
        self.tee.connect(sock)
        self.tee.sendall(frame(T_TEE))
        os.set_blocking(self.master, False)
        self.read = b''

    def pump(self, seconds):
        end = time.time() + seconds
        while time.time() < end:
            r, _, _ = select.select([self.master], [], [], 0.02)
            if not r:
                continue
            try:
                data = os.read(self.master, 65536)
            except BlockingIOError:
                continue
            except OSError:
                return False  # EIO: the agent is gone
            if not data:
                return False
            self.read += data
            self.tee.sendall(data)
        return True

    def give_back(self):
        self.lease.sendall(frame(T_RETURN))
        self.tee.close()
        self.lease.close()
        os.close(self.master)


def test_lend_and_return_lose_and_double_nothing():
    sock, info = start('ret', sys.executable, '-u', '-c', COUNTER)
    time.sleep(0.3)
    viewer = socket.socket(socket.AF_UNIX)
    viewer.connect(sock)
    viewer.sendall(frame(T_HELLO, size(0, 0)))  # passive side view
    read_frame(viewer)  # its snapshot
    b = Borrower(sock)
    assert b.reply == b'ok', b.reply
    assert json.loads(request(sock, T_STATUS))['lent'] is True
    assert b.pump(0.6)
    lent = seqs(b.read)
    assert len(lent) > 100 and contiguous(lent), lent[:5]
    # the side view saw the borrower's copy as live output
    seen = b''
    viewer.settimeout(0.5)
    try:
        while True:
            t, p = read_frame(viewer, 0.5)
            if t == T_OUTPUT:
                seen += p
    except (socket.timeout, TimeoutError, EOFError):
        pass
    assert lent[-1] in seqs(seen), 'side view did not get the copy'
    b.give_back()
    time.sleep(0.5)
    assert json.loads(request(sock, T_STATUS))['lent'] is False
    ring = seqs(request(sock, T_TAIL))
    assert contiguous(ring), 'gap or double in the holder ring'
    assert ring[-1] > lent[-1] + 50, 'the holder did not read again after the return'
    assert lent[0] in ring and lent[-1] in ring


def test_a_borrower_killed_mid_read_does_not_hang_up_the_agent():
    sock, info = start('kill', sys.executable, '-u', '-c', COUNTER)
    time.sleep(0.2)
    code = ('import sys; sys.path.insert(0, %r); sys.argv = ["x", %r]\n' % (os.path.dirname(os.path.abspath(__file__)), BIN) +
            'import test_lend as t\nb = t.Borrower(%r)\nb.pump(30)\n' % sock)
    proc = subprocess.Popen([sys.executable, '-I', '-c', code])
    time.sleep(0.6)
    assert json.loads(request(sock, T_STATUS))['lent'] is True
    before = seqs(request(sock, T_TAIL))[-1]
    proc.kill()
    proc.wait()
    time.sleep(0.6)
    os.kill(info['child'], 0)  # the agent is alive
    status = json.loads(request(sock, T_STATUS))
    assert status['lent'] is False
    ring = seqs(request(sock, T_TAIL))
    assert len(ring) == len(set(ring)), 'doubled output'
    assert ring[-1] > before + 100, 'the holder did not take reading back'


def test_a_second_lend_is_refused_while_lent():
    sock, _ = start('busy', sys.executable, '-u', '-c', COUNTER)
    b = Borrower(sock)
    assert b.reply == b'ok'
    other = Borrower(sock)
    assert other.reply == b'busy' and other.master is None
    b.give_back()


def test_the_agent_ending_while_lent_keeps_its_last_screen_and_code():
    sock, _ = start('end', '/bin/sh', '-c', 'sleep 0.4; echo bye-marker; exit 3')
    b = Borrower(sock)
    assert b.reply == b'ok'
    assert not b.pump(3), 'the borrower should see EIO when the agent ends'
    assert b'bye-marker' in b.read
    t, p = read_frame(b.lease)
    assert t == T_EXIT and int.from_bytes(p, 'big', signed=True) == 3, (t, p)
    time.sleep(0.2)
    shot = subprocess.run([BIN, 'screen', '--file', sock[:-5] + '.screen'], capture_output=True, timeout=5).stdout
    assert b'bye-marker' in shot, shot[-200:]


def test_echo_through_the_lent_fd():
    sock, _ = start('echo', '/bin/cat')
    b = Borrower(sock)
    times = []
    for _ in range(300):
        t0 = time.perf_counter()
        os.write(b.master, b'x')
        got = b''
        while b'x' not in got:
            select.select([b.master], [], [], 1)
            try:
                got += os.read(b.master, 64)
            except BlockingIOError:
                pass
        times.append((time.perf_counter() - t0) * 1000)
        b.tee.sendall(got)
    times.sort()
    p50, p90 = times[len(times) // 2], times[int(len(times) * 0.9)]
    os.write(b.master, b'\n')
    b.give_back()
    time.sleep(0.3)
    # the same keystroke through the holder (INPUT frame in, OUTPUT frame back), for comparison
    v = socket.socket(socket.AF_UNIX)
    v.connect(sock)
    v.sendall(frame(T_HELLO, size(80, 24)))
    read_frame(v)
    relay = []
    for _ in range(300):
        t0 = time.perf_counter()
        v.sendall(frame(T_INPUT, b'y'))
        got = b''
        while b'y' not in got:
            t, p = read_frame(v)
            got += p if t == T_OUTPUT else b''
        relay.append((time.perf_counter() - t0) * 1000)
    relay.sort()
    print('    echo through the lent fd: p50 %.3f ms, p90 %.3f ms; through the holder socket: p50 %.3f ms, p90 %.3f ms'
          % (p50, p90, relay[150], relay[270]))
    assert p50 < 1.0



def test_holder_input_reaches_the_agent_while_lent():
    # peer say / sm send write through the holder (INPUT) into a session a Fine tab has borrowed.
    sock, _ = start('input', sys.executable, '-u', '-c',
                    "import sys\nfor line in sys.stdin:\n    print('GOT-' + line.strip(), flush=True)")
    time.sleep(0.2)
    b = Borrower(sock)
    assert b.reply == b'ok'
    sender = socket.socket(socket.AF_UNIX)
    sender.connect(sock)
    sender.sendall(frame(T_HELLO, size(0, 0)) + frame(T_INPUT, b'ping\r'))
    end = time.time() + 3
    while b'GOT-ping' not in b.read and time.time() < end:
        b.pump(0.05)
    assert b'GOT-ping' in b.read, b.read
    assert json.loads(request(sock, T_STATUS))['lent'] is True, 'a passive sender must not end the lease'
    sender.close()
    b.give_back()

if __name__ == '__main__':
    failed = 0
    try:
        for name, fn in list(globals().items()):
            if name.startswith('test_') and callable(fn):
                try:
                    fn()
                    print('ok  ', name)
                except Exception as e:
                    failed += 1
                    print('FAIL', name, repr(e))
    finally:
        for h in holders:
            for pid in (h['child'], h['holder']):
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        shutil.rmtree(TMP, ignore_errors=True)
    sys.exit(1 if failed else 0)
