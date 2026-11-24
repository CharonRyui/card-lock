#!/usr/bin/env python3
"""Run against an active systemd user manager; no NPU or root required."""
import datetime
import os
import pathlib
import re
import signal
import subprocess
import sys
import tempfile
import time


BINARY = str(pathlib.Path(sys.argv[1]).resolve())
WORKER = """
import os, pathlib, sys, time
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
(root / 'worker').write_text(str(os.getpid()))
deadline = time.monotonic() + 20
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


with tempfile.TemporaryDirectory(prefix="npu-lock-test-") as tmp:
    root = pathlib.Path(tmp)
    for name in ["metadata.lock", "npu-0.lock", "npu-2.lock"]:
        (root / name).touch()
    env = dict(os.environ, NPU_LOCK_DIR=tmp, TEST_LITERAL="literal $HOME")

    def argv(devices, name, estimate, *cmd):
        return [BINARY, "run", "--devices", devices, "--name", name,
                "--estimate", estimate, "--", *cmd]

    def run(devices, name, estimate, *cmd):
        return subprocess.run(argv(devices, name, estimate, *cmd), env=env,
                              cwd=tmp, text=True, capture_output=True, timeout=10)

    def available(card):
        result = run(card, "probe", "1s", "/bin/true")
        assert result.returncode in (0, 75), result.stderr
        return result.returncode == 0

    def busy(devices):
        result = run(devices, "the contender", "2h30m", "/usr/bin/touch", "unexpected")
        assert result.returncode == 75, (result.returncode, result.stderr)
        timestamp = re.search(r'started=([^, ]+)', result.stderr).group(1)
        assert timestamp.endswith('Z')
        datetime.datetime.fromisoformat(timestamp.replace('Z', '+00:00'))
        assert 'NPU 2' in result.stderr and 'name="detached"' in result.stderr, result.stderr
        assert 'estimate=1s' in result.stderr, result.stderr
        assert not (root / 'unexpected').exists()

    def read_pid(name):
        path = root / name
        return int(value) if path.exists() and (value := path.read_text()) else None

    def start_worker():
        for marker in ('main', 'worker', 'finish'):
            (root / marker).unlink(missing_ok=True)
        return subprocess.Popen(argv('2', 'detached', '1s', sys.executable, '-c', WORKER, tmp),
                                env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL)

    result = run('0,2', 'normal', '2h30m', '/bin/sh', '-c',
                 'printf "%s\\n" "$PWD" "$TEST_LITERAL" "$1"; exit 23', 'job', '${HOME}')
    assert result.returncode == 23, result.stderr
    assert result.stdout.splitlines() == [tmp, 'literal $HOME', '${HOME}'], result.stdout
    assert available('0,2')
    print('PASS: multi-card run, caller environment/cwd/arguments, exit code, normal release')

    result = run('0,99', 'missing card', '1h', '/usr/bin/touch', 'unexpected')
    assert result.returncode == 125 and 'npu-99.lock' in result.stderr, result.stderr
    result = run('0,2', 'bad executable', '1h', '/not-a-command')
    assert result.returncode == 127, result.stderr
    assert not (root / 'unexpected').exists()
    assert available('0,2')
    print('PASS: file and executable failures release all claimed cards')

    child = start_worker()
    try:
        main = until(lambda: read_pid('main'))
        worker = until(lambda: read_pid('worker'))
        time.sleep(1.1)  # Exceed the recorded estimate; it must not unlock or kill.
        busy('0,2')
        assert available('0'), 'a partial multi-card claim was not rolled back'
        os.kill(main, signal.SIGKILL)
        until(lambda: not pathlib.Path(f'/proc/{main}').exists())
        os.kill(worker, 0)
        busy('2')
        child.kill()  # Kill the calling CLI as well, not the manager.
        child.wait(timeout=5)
        busy('2')
        (root / 'finish').touch()
        until(lambda: available('2'))
        print('PASS: metadata, estimate advisory, multi-card rollback, detached worker surviving SIGKILL')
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
