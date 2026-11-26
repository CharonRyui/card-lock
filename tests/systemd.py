#!/usr/bin/env python3
"""Run as a normal user against the deployed daemon with test cards 0 and 2 idle."""
import datetime
import os
import pathlib
import re
import selectors
import signal
import json
import socket
import struct
import subprocess
import sys
import tempfile
import time


BINARY = str(pathlib.Path(sys.argv[1]).resolve())
assert os.geteuid() != 0, 'Run the task suite as a regular client, not root'


def denied_purge():
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(5)
        sock.connect('/run/card-lock/control.sock')
        data = json.dumps({'Purge': [2]}).encode()
        sock.sendall(struct.pack('!I', len(data)) + data)
        buf = sock.makefile('rb')
        size, = struct.unpack('!I', buf.read(4))
        assert 'purge requires root' in json.loads(buf.read(size))['Error']


denied_purge()
print('PASS: daemon rejects unauthenticated purge by a normal user')
WORKER = """
import os, pathlib, signal, sys, time
root = pathlib.Path(sys.argv[1])
if os.fork() != 0:
    while not (root / 'worker').exists():
        time.sleep(0.01)
    (root / 'main').write_text(str(os.getpid()))
    while True:
        time.sleep(0.05)
os.setsid()
if os.fork() != 0:
    os._exit(0)
for fd in (0, 1, 2):
    os.close(fd)
if len(sys.argv) > 2:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
(root / 'worker').write_text(str(os.getpid()))
deadline = time.monotonic() + 45
while not (root / 'finish').exists() and time.monotonic() < deadline:
    time.sleep(0.02)
"""


def until(predicate, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(0.025)
    raise AssertionError("condition timed out")


with tempfile.TemporaryDirectory(prefix="card-lock-test-") as tmp:
    root = pathlib.Path(tmp)
    env = dict(os.environ, TEST_LITERAL="literal $HOME")
    env.pop("CARD_LOCK_VISIBLE_DEVICES_ENV", None)

    def argv(devices, name, estimate, *cmd):
        return [BINARY, "run", "--devices", devices, "--name", name,
                "--estimate", estimate, "--", *cmd]

    def run(devices, name, estimate, *cmd):
        return subprocess.run(argv(devices, name, estimate, *cmd), env=env,
                              cwd=tmp, text=True, capture_output=True, timeout=10)

    def available(cards):
        # Acquiring a card here would create a new registration and race the
        # next test case with the daemon's periodic reconciliation.
        result = subprocess.run([BINARY, 'status'], text=True, capture_output=True,
                                check=True, timeout=10)
        free = set(re.findall(r'(?m)^(\d+)\s+FREE\b', result.stdout))
        return set(cards.split(',')).issubset(free)

    def busy(devices):
        result = run(devices, "the contender", "2h30m", "/usr/bin/touch", "unexpected")
        assert result.returncode == 75, (result.returncode, result.stderr)
        timestamp = re.search(r'started=([^, ]+)', result.stderr).group(1)
        assert timestamp.endswith('Z')
        datetime.datetime.fromisoformat(timestamp.replace('Z', '+00:00'))
        assert '\x1b' not in result.stderr
        assert 'card 2' in result.stderr and 'name="detached"' in result.stderr, result.stderr
        assert 'estimate=1s' in result.stderr, result.stderr
        assert not (root / 'unexpected').exists()

    def read_pid(name):
        path = root / name
        return int(value) if path.exists() and (value := path.read_text()) else None

    def start_worker(*args):
        for marker in ('main', 'worker', 'finish'):
            (root / marker).unlink(missing_ok=True)
        return subprocess.Popen(argv('2', 'detached', '1s', sys.executable, '-c', WORKER, tmp, *args),
                                env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL)

    result = run('0,2', 'normal', '2h30m', '/bin/sh', '-c',
                 'printf "%s\\n" "$PWD" "$TEST_LITERAL" "$1"; exit 23', 'job', '${HOME}')
    assert result.returncode == 23, result.stderr
    assert result.stdout.splitlines() == [tmp, 'literal $HOME', '${HOME}'], result.stdout
    until(lambda: available('0,2'))
    status = subprocess.run([BINARY, 'status'], capture_output=True, text=True, check=True, timeout=10)
    assert 'STARTED (UTC)' in status.stdout and '\x1b' not in status.stdout
    print('PASS: multi-card run, caller environment/cwd/arguments, exit code, normal release')

    result = run('0,99', 'missing card', '1h', '/usr/bin/touch', 'unexpected')
    assert result.returncode == 125 and 'not managed' in result.stderr, result.stderr
    result = run('0,2', 'bad executable', '1h', '/not-a-command')
    assert result.returncode == 127, result.stderr
    assert not (root / 'unexpected').exists()
    until(lambda: available('0,2'))
    print('PASS: invalid card and executable failures release all claimed cards')

    child = start_worker()
    try:
        main = until(lambda: read_pid('main'))
        worker = until(lambda: read_pid('worker'))
        time.sleep(1.1)  # Exceed the recorded estimate; it must not unlock or kill.
        busy('0,2')
        rollback = run('0', 'probe', '1s', '/bin/true')
        assert rollback.returncode == 0, rollback.stderr
        os.kill(main, signal.SIGKILL)
        until(lambda: not pathlib.Path(f'/proc/{main}').exists())
        os.kill(worker, 0)
        assert child.poll() is None, 'run returned while a detached worker was alive'
        busy('2')
        (root / 'finish').touch()
        assert child.wait(timeout=10) == 137
        until(lambda: available('2'))
        print('PASS: metadata, multi-card rollback, detached worker waiting and preserved task status')
    finally:
        (root / 'finish').touch()
        if child.poll() is None:
            child.terminate()
            child.wait(timeout=20)

    child = start_worker()
    try:
        until(lambda: read_pid('main'))
        worker = until(lambda: read_pid('worker'))
        child.terminate()
        assert child.wait(timeout=20) == 143
        until(lambda: not pathlib.Path(f'/proc/{worker}').exists())
        until(lambda: available('2'))
        print('PASS: SIGTERM stops the managed task, including a detached worker')
    finally:
        (root / 'finish').touch()
        if child.poll() is None:
            child.terminate()
            child.wait(timeout=20)

    child = start_worker()
    try:
        main = until(lambda: read_pid('main'))
        worker = until(lambda: read_pid('worker'))
        child.kill()  # Kill the foreground CLI, not the systemd service.
        child.wait(timeout=5)
        busy('2')
        os.kill(main, signal.SIGKILL)
        (root / 'finish').touch()
        until(lambda: not pathlib.Path(f'/proc/{worker}').exists())
        until(lambda: available('2'))
        print('PASS: foreground SIGKILL does not release the task lock')
    finally:
        (root / 'finish').touch()
        if child.poll() is None:
            child.terminate()
            child.wait(timeout=20)

    child = start_worker('ignore-term')
    try:
        main = until(lambda: read_pid('main'))
        worker = until(lambda: read_pid('worker'))
        supervisor = int(pathlib.Path(f'/proc/{main}/stat').read_text().rsplit(')', 1)[1].split()[1])
        os.kill(supervisor, signal.SIGKILL)
        until(lambda: not pathlib.Path(f'/proc/{supervisor}').exists())
        os.kill(worker, 0)
        busy('2')
        assert child.wait(timeout=5) == 137
        assert not available('2'), 'scope released a card while its worker survived'
        os.kill(main, signal.SIGKILL)
        (root / 'finish').touch()
        until(lambda: available('2'))
        print('PASS: an orphan retains its task scope and lock until it exits')
    finally:
        (root / 'finish').touch()
        if child.poll() is None:
            child.terminate()
            child.wait(timeout=20)

    def count_argv(count, *cmd, wait=False):
        return [BINARY, 'run', '-c', str(count), '-n', 'count-test', '-t', '1m',
                *(['--wait'] if wait else []), '--', *cmd]

    visible = dict(env, ASCEND_RT_VISIBLE_DEVICES='2,99')
    result = subprocess.run(count_argv(1, '/usr/bin/printenv', 'ASCEND_RT_VISIBLE_DEVICES',
                                      'CARD_LOCK_ALLOCATED_DEVICES'),
                            env=visible, capture_output=True, text=True, timeout=10)
    assert result.returncode == 0 and result.stdout.splitlines() == ['2', '2'], result
    result = subprocess.run(count_argv(2, '/bin/true', wait=True), env=visible,
                            capture_output=True, text=True, timeout=10)
    assert result.returncode == 125 and 'exceeds' in result.stderr, result
    until(lambda: available('0,2'))
    print('PASS: count selects only visible managed cards and reports their host IDs')

    custom = dict(env, CARD_LOCK_VISIBLE_DEVICES_ENV='CUDA_VISIBLE_DEVICES',
                  ASCEND_RT_VISIBLE_DEVICES='99', CUDA_VISIBLE_DEVICES='2,99')
    result = subprocess.run(count_argv(1, '/usr/bin/printenv', 'CUDA_VISIBLE_DEVICES',
                                      'CARD_LOCK_ALLOCATED_DEVICES', 'ASCEND_RT_VISIBLE_DEVICES'),
                            env=custom, capture_output=True, text=True, timeout=10)
    assert result.returncode == 0 and result.stdout.splitlines() == ['2', '2', '99'], result
    until(lambda: available('0,2'))

    disabled = dict(env, CARD_LOCK_VISIBLE_DEVICES_ENV='', ASCEND_RT_VISIBLE_DEVICES='not-a-card')
    result = subprocess.run(count_argv(2, '/usr/bin/printenv', 'CARD_LOCK_ALLOCATED_DEVICES',
                                      'ASCEND_RT_VISIBLE_DEVICES'),
                            env=disabled, capture_output=True, text=True, timeout=10)
    assert result.returncode == 0 and result.stdout.splitlines() == ['0,2', 'not-a-card'], result
    until(lambda: available('0,2'))
    print('PASS: count can use another visibility variable or leave visibility unchanged')

    child = start_worker()
    waiter = canceled = None
    try:
        main = until(lambda: read_pid('main'))
        visible = dict(env, ASCEND_RT_VISIBLE_DEVICES='0,2')
        result = subprocess.run(count_argv(2, '/bin/true'), env=visible,
                                capture_output=True, text=True, timeout=10)
        assert result.returncode == 75 and 'only 1' in result.stderr, result
        assert available('0'), 'count did not roll back its partial claim'

        waiter = subprocess.Popen(count_argv(2, '/bin/sh', '-c',
            'echo "$ASCEND_RT_VISIBLE_DEVICES $CARD_LOCK_ALLOCATED_DEVICES" >> waited; exit 75',
            wait=True), env=visible, cwd=tmp, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        canceled_argv = argv('2', 'cancel-test', '1m', '/usr/bin/touch', 'canceled')
        canceled_argv.insert(2, '--wait')
        canceled = subprocess.Popen(canceled_argv, env=env, cwd=tmp, stdin=subprocess.DEVNULL,
                                    stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        notice = 'waiting for cards'
        for pending in (waiter, canceled):
            with selectors.DefaultSelector() as selector:
                selector.register(pending.stderr, selectors.EVENT_READ)
                assert selector.select(timeout=5), 'waiter did not report waiting'
                assert notice in pending.stderr.readline()
            assert pending.poll() is None
        assert available('0'), 'waiting reserved a free card'
        assert not (root / 'waited').exists()
        canceled.send_signal(signal.SIGINT)
        assert canceled.wait(timeout=5) == 130

        os.kill(main, signal.SIGKILL)
        (root / 'finish').touch()
        assert child.wait(timeout=10) == 137
        assert waiter.wait(timeout=12) == 75, 'command exit 75 was mistaken for contention'
        assert (root / 'waited').read_text().splitlines() == ['0,2 0,2']
        assert not (root / 'canceled').exists()
        until(lambda: available('0,2'))
        print('PASS: wait blocks without reserving cards, handles Ctrl+C, and runs once on release')
    finally:
        (root / 'finish').touch()
        for pending in (child, waiter, canceled):
            if pending is not None and pending.poll() is None:
                pending.terminate()
                pending.wait(timeout=20)
