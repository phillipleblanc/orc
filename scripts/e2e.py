#!/usr/bin/env python3
"""Exercise a real isolated runtime through the compiled CLI and PTYs.

Requires ORC_RUNTIME_DIR and ORC_CONFIG_DIR pointing to disposable profiles.
No existing session is altered. Only sessions created by this invocation are closed.
"""
import asyncio
import base64
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import uuid
from urllib.parse import parse_qs, urlparse

ROOT = Path(__file__).resolve().parents[1]
CLI = str(Path(os.environ.get('ORC_TEST_CLI', ROOT / 'cli/target/debug/orc')).resolve())
assert os.environ.get('ORC_RUNTIME_DIR'), 'Use an isolated runtime profile'
assert os.environ.get('ORC_CONFIG_DIR'), 'Use an isolated Orc client profile'
assert Path(os.environ['ORC_RUNTIME_DIR']).resolve() != Path.home() / '.config/orc/runtime', 'Refusing the daily runtime profile'
assert Path(os.environ['ORC_CONFIG_DIR']).resolve() != Path.home() / '.config/orc', 'Refusing the daily Orc client credentials'
meta = json.loads((Path(os.environ['ORC_RUNTIME_DIR']) / 'orca-runtime.json').read_text())

def rpc(method, params):
    endpoint = next(t['endpoint'] for t in meta['transports'] if t['kind'] == 'unix')
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(20)
        s.connect(endpoint)
        request_id = str(uuid.uuid4())
        s.sendall(json.dumps(dict(id=request_id, authToken=meta['authToken'], method=method, params=params)).encode() + b'\n')
        f = s.makefile('rb')
        while True:
            result = json.loads(f.readline())
            if result.get('_keepalive'): continue
            assert result['ok'], result.get('error')
            return result['result']

def cli(*args):
    return subprocess.check_output([CLI, *args], text=True, timeout=30)

def proxied_profile(directory, port):
    """An environment whose runtime profile routes the WebSocket through `port`. Orc's saved access
    is bound to a profile and its server key, so the stand-in profile gets both."""
    directory = Path(directory).resolve()
    proxy_meta = json.loads(json.dumps(meta))
    for transport in proxy_meta['transports']:
        if transport['kind'] == 'websocket': transport['endpoint'] = f'ws://127.0.0.1:{port}'
    p = directory / 'orca-runtime.json'; p.write_text(json.dumps(proxy_meta)); p.chmod(0o600)
    key = directory / 'orca-e2ee-keypair.json'
    shutil.copyfile(Path(os.environ['ORC_RUNTIME_DIR']) / 'orca-e2ee-keypair.json', key); key.chmod(0o600)
    config = directory / 'config'; config.mkdir(mode=0o700)
    connection = json.loads((Path(os.environ['ORC_CONFIG_DIR']) / 'connection.json').read_text())
    connection['profilePath'] = str(directory)
    c = config / 'connection.json'; c.write_text(json.dumps(connection)); c.chmod(0o600)
    return dict(os.environ, ORC_RUNTIME_DIR=str(directory), ORC_CONFIG_DIR=str(config))

def alternate_screen(data):
    active = False
    for modes, action in re.findall(rb'\x1b\[\?([0-9;]+)([hl])', data):
        if any(mode in (b'47', b'1047', b'1049') for mode in modes.split(b';')):
            active = action == b'h'
    return active

def keyboard_flags(data):
    """Track the terminal's separate normal/alternate Kitty keyboard stacks."""
    stacks, screen = [[0], [0]], 0
    for match in re.finditer(rb'\x1b\[\?([0-9;]+)([hl])|\x1b\[([<=>])([0-9;]*)u', data):
        modes, action, operation, values = match.groups()
        if modes:
            if any(mode in (b'47', b'1047', b'1049') for mode in modes.split(b';')):
                screen = int(action == b'h')
            continue
        fields = values.split(b';')
        value = int(fields[0] or (b'1' if operation == b'<' else b'0'))
        stack = stacks[screen]
        if operation == b'>': stack.append(value)
        elif operation == b'<':
            stacks[screen] = stack[:-value] if value else stack
            if not stacks[screen]: stacks[screen] = [0]
        else:
            mode = int(fields[1]) if len(fields) > 1 else 1
            if mode == 1: stack[-1] = value
            elif mode == 2: stack[-1] |= value
            elif mode == 3: stack[-1] &= ~value
    return stacks[screen][-1]

class Terminal:
    def __init__(self, handle=None, cols=100, rows=30, extra=(), env=None):
        self.master, self.slave = pty.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
        self.before = termios.tcgetattr(self.slave)
        selector = [] if handle is None else [handle]
        self.process = subprocess.Popen([CLI, 'attach', *selector, *extra], stdin=self.slave, stdout=self.slave, stderr=self.slave,
                                        env=env, start_new_session=True)
        self.transcript = b''
    def read_until(self, text, timeout=15):
        expected = text.encode()
        data = b''
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if select.select([self.master], [], [], 0.2)[0]:
                try: chunk = os.read(self.master, 65536)
                except OSError: break
                if not chunk: break
                data += chunk; self.transcript += chunk
                if expected in data: return data
            if self.process.poll() is not None: break
        raise AssertionError(f'missing {text!r}; exit={self.process.poll()}; output={data[-3000:]!r}')
    def send(self, text): os.write(self.master, text.encode())
    def attached(self, name):
        marker = ('[orc] Attaching to ' + name + '.').encode()
        data = self.read_until(marker.decode())
        # Picker cleanup also emits a synchronized-output terminator. Wait for
        # the snapshot after the new attachment's banner before sending input.
        if b'\x1b[?2026l' not in data.split(marker, 1)[1]: self.read_until('\x1b[?2026l')
    def resize(self, cols, rows):
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, cols, 0, 0))
        os.kill(self.process.pid, signal.SIGWINCH)
    def close(self, graceful=True, expected_code=0):
        if self.process.poll() is None:
            if graceful is True: self.send('\x1d')
            elif graceful is False: self.process.send_signal(signal.SIGTERM)
            # A real terminal continues consuming output while its command exits.
            # Waiting without draining the PTY can deadlock on a full output buffer.
            deadline = time.monotonic() + 10
            while self.process.poll() is None and time.monotonic() < deadline:
                if select.select([self.master], [], [], 0.1)[0]:
                    try: self.transcript += os.read(self.master, 65536)
                    except OSError: break
            if self.process.poll() is None:
                self.process.kill(); self.process.wait()
                raise AssertionError('attach did not exit after detach')
        after = termios.tcgetattr(self.slave)
        assert self.before == after, 'attach did not restore terminal settings'
        assert self.process.returncode == expected_code, f'attach exit {self.process.returncode}'
        assert not alternate_screen(self.transcript), 'detach must restore the normal terminal screen'
        assert keyboard_flags(self.transcript) == 0, 'detach must restore ordinary keyboard encoding'
        os.close(self.master); os.close(self.slave)

class Proxy:
    def __init__(self, target):
        self.target = target
        self.loop = asyncio.new_event_loop()
        self.writers = set()
        self.ready = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start(); assert self.ready.wait(5)
    def run(self):
        asyncio.set_event_loop(self.loop)
        self.server = self.loop.run_until_complete(asyncio.start_server(self.connect, '127.0.0.1', 0))
        self.port = self.server.sockets[0].getsockname()[1]
        self.ready.set(); self.loop.run_forever()
    async def connect(self, reader, writer):
        remote_reader, remote_writer = await asyncio.open_connection('127.0.0.1', self.target)
        self.writers.update([writer, remote_writer])
        async def pump(source, destination):
            try:
                while data := await source.read(65536): destination.write(data); await destination.drain()
            except (ConnectionError, asyncio.CancelledError): pass
            finally: destination.close()
        await asyncio.gather(pump(reader, remote_writer), pump(remote_reader, writer))
        self.writers.difference_update([writer, remote_writer])
    def drop(self):
        self.loop.call_soon_threadsafe(lambda: [w.transport.abort() for w in list(self.writers)])
    def close(self):
        self.drop(); self.loop.call_soon_threadsafe(self.server.close)

handles, terminals = [], []
try:
    # A session on another Mac, reached through the host Orc.app saved from that Mac's pairing link: the link's address
    # and grant, with no runtime profile of this Mac's. An empty profile catches any request that goes to this Mac.
    paired = rpc('slim.pairing.create', {'scope': 'runtime', 'name': 'e2e viewer'})
    code = parse_qs(urlparse(paired['link']).query)['code'][0]
    offer = json.loads(base64.urlsafe_b64decode(code + '=' * (-len(code) % 4)))
    host_id = str(uuid.uuid4())
    hosts = Path(os.environ['ORC_CONFIG_DIR']) / 'hosts'
    hosts.mkdir(mode=0o700, exist_ok=True)
    host_file = hosts / (host_id + '.json')
    host_file.write_text(json.dumps({'id': host_id, 'name': 'e2e-host', 'endpoint': offer['endpoint'],
                                     'publicKeyB64': offer['publicKeyB64'], 'deviceToken': offer['deviceToken']}))
    host_file.chmod(0o600)
    try:
        with tempfile.TemporaryDirectory(prefix='orc-no-runtime-') as nowhere:
            elsewhere = dict(os.environ, ORC_RUNTIME_DIR=nowhere)
            remote_name = 'orc-remote-' + uuid.uuid4().hex[:8]
            remote = json.loads(cli('new', '--name', remote_name, '--project', 'path:' + str(ROOT),
                                    '--command', "exec env PS1='__REMOTE__ ' /bin/sh -i", '--json'))['handle']
            handles.append(remote)
            t = Terminal(remote_name, extra=('--host', 'e2e-host', '--no-session-switch'), env=elsewhere); terminals.append(t)
            t.attached(remote_name)
            t.send("printf '__REMOTE_%s__\\n' TYPED\r"); t.read_until('__REMOTE_TYPED__')
            t.close(); terminals.remove(t)
            rpc('slim.pairing.revoke', {'deviceId': paired['deviceId']})
            t = Terminal(remote_name, extra=('--host', 'e2e-host', '--no-session-switch'), env=elsewhere); terminals.append(t)
            t.read_until('refused this Mac')
            t.close(expected_code=1); terminals.remove(t)
    finally: host_file.unlink()
    print('PASS attach to a session on another Mac through its saved host, and refusal once its grant is revoked', flush=True)
    exit_suffix = uuid.uuid4().hex[:8]

    def exit_test_session(label):
        name = 'orc-exit-' + exit_suffix + '-' + label
        handle = json.loads(cli('new', '--name', name, '--project', 'path:' + str(ROOT),
                                '--command', "exec /bin/sh -c 'PS1=$(printf \"__EXIT_%s__ \" READY); export PS1; exec /bin/sh -i'",
                                '--json'))['handle']
        handles.append(handle)
        return name, handle

    survivor_name, survivor = exit_test_session('survivor')
    for choose_first in (False, True):
        name, exiting = exit_test_session('picker' if choose_first else 'direct')
        flags = ('--read-only', '--no-reconnect') if choose_first else ()
        t = Terminal(None if choose_first else exiting, extra=flags); terminals.append(t)
        if choose_first:
            t.read_until('Orc — Attach to a session')
            t.send(name + '\r')
        t.attached(name)
        if b'__EXIT_READY__' not in t.transcript: t.read_until('__EXIT_READY__')
        if choose_first:
            rpc('terminal.close', {'terminal': exiting})
            handles.remove(exiting)
        else:
            t.send('exit\r')
        screen = t.read_until('Orc — Attach to a session').split('Orc — Attach to a session'.encode(), 1)[1]
        assert t.process.poll() is None, 'Session exit must keep the CLI running in the picker'
        assert name.encode() not in screen and exiting.encode() not in screen, 'The picker must omit the ended session'
        assert survivor_name.encode() in screen, 'The picker must refresh remaining sessions'
        assert keyboard_flags(t.transcript) == 0, 'Session exit must restore ordinary picker keyboard mode'
        t.send(survivor_name + '\r'); t.attached(survivor_name)
        if choose_first:
            with tempfile.TemporaryDirectory(prefix='orc-exit-readonly-') as directory:
                marker = Path(directory) / 'must-not-exist'
                t.send('touch ' + shlex.quote(str(marker)) + '\r')
                rpc('terminal.send', {'terminal': survivor, 'text': "printf '__EXIT_%s__\\n' READONLY", 'enter': True})
                t.read_until('__EXIT_READONLY__')
                assert not marker.exists(), 'Returning after session exit must preserve --read-only'
            t.send('\x1b[39;5u'); t.read_until('Orc — Attach to a session')
            t.send('\x1b'); t.close(None)
        else:
            t.send("printf '__EXIT_%s__\\n' SWITCHED\r"); t.read_until('__EXIT_SWITCHED__')
            t.close()
        terminals.remove(t)
        assert next(s for s in json.loads(cli('list', '--json')) if s['handle'] == survivor)['connected']
    print('PASS shell exit and remote closure return to a refreshed picker; next attach, flags, detach, and cancel work', flush=True)
    name, exiting = exit_test_session('embedded')
    t = Terminal(exiting, extra=('--no-session-switch',)); terminals.append(t)
    t.attached(name)
    if b'__EXIT_READY__' not in t.transcript: t.read_until('__EXIT_READY__')
    t.send('exit\r')
    t.read_until('Session ended.')
    t.close(None); terminals.remove(t)
    assert 'Orc — Attach to a session'.encode() not in t.transcript, 'Embedded views must finish when their session ends'
    print('PASS embedded session exit ends attachment without opening a picker', flush=True)

    initial = json.loads(cli('list', '--json'))
    with tempfile.TemporaryDirectory(prefix='orc-picker-new-') as directory:
        config = Path(directory) / 'config.json'
        connection = Path(directory) / 'connection.json'
        shutil.copyfile(Path(os.environ['ORC_CONFIG_DIR']) / 'connection.json', connection)
        connection.chmod(0o600)
        env = dict(os.environ, ORC_CONFIG_DIR=directory)
        # Creation needs a default project; the agent type keeps its default, Codex.
        config.write_text(json.dumps(dict(defaultProject='spiceai-project')))

        def created_in_picker(picker, expected_type, project='spiceai-project'):
            start = len(picker.transcript)
            picker.send('nnn')
            picker.read_until('[orc] Attaching to ')
            output = picker.transcript[start:]
            created = re.search(rb"Created ([a-z]{3,5}-[a-z]{3,5}) \((\w+), " + re.escape(project.encode()) + rb"\).*?orc attach '([a-z]{3,5}-[a-z]{3,5})'", output, re.S)
            assert created and created.group(1) == created.group(3), output[-2000:]
            name, agent = created.group(1).decode(), created.group(2).decode()
            handle = next(s['handle'] for s in json.loads(cli('list', '--json')) if s['title'] == name)
            handles.append(handle)
            assert agent == expected_type
            assert output.count(b'Created ') == 1, 'One key action must create one session'
            if b'\x1b[?2026l' not in output.split(b'[orc] Attaching to ', 1)[1]:
                picker.read_until('\x1b[?2026l')
            session = next(s for s in json.loads(cli('list', '--json')) if s['handle'] == handle)
            assert session['title'] == name and session['connected']
            assert Path(session['worktreePath']).name == project
            return handle

        picker = Terminal(env=env); terminals.append(picker)
        picker.read_until('Orc — Attach to a session')
        if not initial:
            assert b'No running sessions.' in picker.transcript, 'Empty runtimes must still offer the picker'
            print('PASS empty picker offers session creation', flush=True)
        picker.send('/nn'); picker.read_until('Filter: nn')
        picker.send('\x15'); picker.read_until('n New')
        picker.send('\x1b[200~n\x1b[201~'); picker.read_until('Filter: n')
        assert {s['handle'] for s in json.loads(cli('list', '--json'))} == {s['handle'] for s in initial}, 'Searching or pasting n must not create sessions'
        picker.send('\x15'); picker.read_until('n New')
        default_handle = created_in_picker(picker, 'codex')
        deadline = time.monotonic() + 20
        while next(s for s in json.loads(cli('list', '--json')) if s['handle'] == default_handle).get('agentIdentity') != 'codex':
            assert time.monotonic() < deadline, 'Default Codex agent did not start'
            time.sleep(.1)
        config.write_text(json.dumps(dict(defaultSessionType='terminal', defaultProject=ROOT.name)))
        picker.send('\x1b[39;5u'); picker.read_until('Orc — Attach to a session')
        new_handle = created_in_picker(picker, 'terminal', project=ROOT.name)
        assert new_handle != default_handle
        picker.send("printf '__PICKER_NEW_%s__\\n' SHELL\r"); picker.read_until('__PICKER_NEW_SHELL__')
        picker.close(); terminals.remove(picker)
        assert all(s['connected'] for s in json.loads(cli('list', '--json')) if s['handle'] in (default_handle, new_handle))
        readonly = Terminal(extra=('--read-only', '--no-reconnect'), env=env); terminals.append(readonly)
        readonly.read_until('Orc — Attach to a session')
        readonly_handle = created_in_picker(readonly, 'terminal', project=ROOT.name)
        marker = Path(directory) / 'must-not-write'
        readonly.send('touch ' + shlex.quote(str(marker)) + '\r')
        rpc('terminal.send', {'terminal': readonly_handle, 'text': "printf '__NEW_%s__\\n' READONLY", 'enter': True})
        readonly.read_until('__NEW_READONLY__')
        assert not marker.exists(), 'Creation must preserve read-only attachment'
        readonly.close(); terminals.remove(readonly)
        before_error = {s['handle'] for s in json.loads(cli('list', '--json'))}
        config.write_text('{"defaultSessionType":"terminal","defaultProject":"unknown-project"}')
        missing = Terminal(env=env); terminals.append(missing)
        missing.read_until('Orc — Attach to a session')
        missing.send('n'); missing.read_until('not registered')
        missing.close(None, expected_code=1); terminals.remove(missing)
        assert {s['handle'] for s in json.loads(cli('list', '--json'))} == before_error, 'Missing configured project must not create a session elsewhere'
        config.write_text('{')
        failed = Terminal(env=env); terminals.append(failed)
        failed.read_until('Orc — Attach to a session')
        failed.send('n'); failed.read_until('Cannot read ')
        failed.close(None, expected_code=1); terminals.remove(failed)
        assert {s['handle'] for s in json.loads(cli('list', '--json'))} == before_error, 'Invalid config must not create a session'
        print('PASS picker n creates/attaches, reloads defaults on switching, preserves search/paste and read-only, and restores tty after errors', flush=True)
    suffix = uuid.uuid4().hex[:8]
    created = json.loads(cli('new', 'terminal', '--name', 'orc-e2e-' + suffix, '--project', 'path:' + str(ROOT), '--json'))
    handle = created['handle']; handles.append(handle)
    listed = json.loads(cli('list', '--json'))
    assert any(s['handle'] == handle and s['connected'] for s in listed)
    print('PASS create and list the same live session', flush=True)
    second = json.loads(cli('new', 'terminal', '--name', 'orc-e2e-' + suffix + '-second', '--project', 'path:' + str(ROOT), '--json'))['handle']
    handles.append(second)
    rpc('terminal.send', {'terminal': second, 'text': "printf '__PICKER_%s__\\n' SECOND", 'enter': True})
    non_tty = subprocess.run([CLI, 'attach'], capture_output=True, text=True, timeout=15)
    assert non_tty.returncode != 0 and 'interactive terminal' in non_tty.stderr
    picker = Terminal(); terminals.append(picker)
    picker.read_until('Orc — Attach to a session')
    picker.send('orc-e2e-' + suffix); picker.read_until('Filter: orc-e2e-' + suffix)
    picker.send('\x1b'); time.sleep(0.02); picker.send('[B')
    picker.read_until('\x1b[1;7m> orc-e2e-' + suffix + '-second')
    assert b'2/2' in picker.transcript.rsplit(b'Attach to a session', 1)[-1], 'the second of two matches is selected'
    picker.send('\r'); picker.read_until('__PICKER_SECOND__')
    picker.send("printf '__PICKER_%s__\\n' INPUT\r"); picker.read_until('__PICKER_INPUT__')
    picker.close(); terminals.remove(picker)
    readonly = Terminal(extra=('--read-only', '--no-reconnect')); terminals.append(readonly)
    readonly.read_until('Orc — Attach to a session')
    readonly.send('orc-e2e-' + suffix + '-second'); readonly.read_until('1/1')
    readonly.send('\r'); readonly.read_until('__PICKER_INPUT__')
    readonly.close(); terminals.remove(readonly)
    for cancellation in ('escape', 'signal'):
        picker = Terminal(); terminals.append(picker)
        picker.read_until('Orc — Attach to a session')
        picker.send('/no-match-' + suffix); picker.read_until('No matching sessions.')
        picker.send('\r'); picker.resize(65, 15); picker.read_until('No matching sessions.')
        assert picker.process.poll() is None, 'Enter with no matches must not attach or exit'
        picker.send('\x15'); picker.send('orc-e2e-' + suffix); picker.read_until('Filter: orc-e2e-' + suffix)
        if cancellation == 'escape': picker.send('\x1b'); picker.close(None)
        else: picker.close(False)
        terminals.remove(picker)
    assert all(next(s for s in json.loads(cli('list', '--json')) if s['handle'] == h)['connected'] for h in (handle, second))
    print('PASS picker filtering, split arrow sequence, selection, flags, empty results, resize, Escape/SIGTERM, and tty restoration', flush=True)
    t = Terminal('orc-e2e-' + suffix); terminals.append(t)
    t.read_until('\x1b[?2026l')
    assert not alternate_screen(t.transcript), 'normal sessions need scrollback; alternate screen turns the wheel into arrow keys'
    t.send("printf '__ORC_%s__\\n' INPUT\r")
    t.read_until('__ORC_INPUT__')
    print('PASS live keyboard input and terminal output', flush=True)
    t.resize(112, 36)
    t.send("printf '__SIZE_'; stty size\r")
    t.read_until('__SIZE_36 112')
    assert next(s for s in json.loads(cli('list', '--json')) if s['handle'] == handle)['title'] == 'orc-e2e-' + suffix, 'Shell output must not erase the session name'
    print('PASS window resize reaches the PTY', flush=True)
    t.send("python3 -c 'for n in range(1, 181): print(\"__SCROLL_%03d__\" % n)'\r")
    t.read_until('__SCROLL_180__')
    t.close(); terminals.remove(t)
    assert next(s for s in json.loads(cli('list', '--json')) if s['handle'] == handle)['connected']
    t = Terminal(handle, 112, 36); terminals.append(t)
    t.read_until('\x1b[?2026l')
    if b'__SCROLL_001__' not in t.transcript: t.read_until('__SCROLL_001__')
    assert b'__ORC_INPUT__' in t.transcript
    assert not alternate_screen(t.transcript), 'reattaching a normal session must preserve native scrollback'
    t.send("printf '__ORC_%s__\\n' REATTACH\r")
    t.read_until('__ORC_REATTACH__')
    print('PASS detach preserves session and reattach restores screen with retained scrollback', flush=True)
    watcher = Terminal(handle, 50, 10, ('--read-only',)); terminals.append(watcher)
    watcher.read_until('\x1b[?2026l')
    assert b'__ORC_REATTACH__' in watcher.transcript
    marker = '/tmp/orc-readonly-' + suffix
    watcher.send('touch ' + marker + '\r')
    t.send("printf '__WATCH_'; stty size\r")
    t.read_until('__WATCH_36 112')
    assert not Path(marker).exists()
    watcher.close(); terminals.remove(watcher)
    print('PASS concurrent read-only client neither writes nor resizes', flush=True)
    t.close(False); terminals.remove(t)
    print('PASS SIGTERM restores raw terminal state without killing session', flush=True)
    from urllib.parse import urlparse
    target = urlparse(next(t['endpoint'] for t in meta['transports'] if t['kind'] == 'websocket')).port
    proxy = Proxy(target)
    with tempfile.TemporaryDirectory(prefix='orc-proxy-') as directory:
        env = proxied_profile(directory, proxy.port)
        t = Terminal(handle, env=env); terminals.append(t)
        t.read_until('\x1b[?2026l')
        reconnect_start = len(t.transcript)
        proxy.drop()
        t.read_until('Reconnecting')
        t.read_until('\x1b[?2026l')
        if b'__SCROLL_001__' not in t.transcript[reconnect_start:]: t.read_until('__SCROLL_001__')
        assert not alternate_screen(t.transcript), 'reconnecting a normal session must preserve native scrollback'
        t.send("printf '__ORC_%s__\\n' RECONNECTED\r")
        t.read_until('__ORC_RECONNECTED__')
        t.close(); terminals.remove(t)
        t = Terminal(handle, extra=('--read-only', '--no-reconnect'), env=env); terminals.append(t)
        t.read_until('\x1b[?2026l')
        t.send('\x1b[39;5u'); t.read_until('Orc — Attach to a session')
        t.send('orc-e2e-' + suffix + '-second\r'); t.attached('orc-e2e-' + suffix + '-second')
        readonly_marker = str(Path(directory) / 'must-not-exist')
        t.send('touch ' + shlex.quote(readonly_marker) + '\r')
        rpc('terminal.send', {'terminal': second, 'text': "printf '__SWITCH_%s__\\n' READONLY", 'enter': True})
        t.read_until('__SWITCH_READONLY__')
        assert not Path(readonly_marker).exists(), 'Switching must preserve --read-only'
        proxy.drop(); t.read_until('orc: ')
        t.close(None, expected_code=1); terminals.remove(t)
    proxy.close()
    print('PASS automatic reconnect after real socket loss', flush=True)
    print('PASS switching preserves read-only and no-reconnect flags', flush=True)
    handle = json.loads(cli('new', '--name', 'orc-tui-' + suffix, '--project', 'path:' + str(ROOT),
                            '--command', 'python3 -u ' + shlex.quote(str(ROOT / 'scripts/tui-fixture.py')), '--json'))['handle']
    handles.append(handle)
    deadline = time.monotonic() + 15
    while '__TUI_READY__' not in json.dumps(rpc('terminal.read', {'terminal': handle})):
        assert time.monotonic() < deadline, 'TUI did not start before attach'
        time.sleep(.1)
    t = Terminal(handle); terminals.append(t)
    t.read_until('\x1b[?2026l')
    if b'__TUI_READY__' not in t.transcript: t.read_until('__TUI_READY__')
    assert alternate_screen(t.transcript), 'remote full-screen applications must retain their alternate screen'
    assert keyboard_flags(t.transcript) == 3, 'initial snapshot must restore modified-key encoding'
    keystrokes = "'\x1b[A🌊한글\x03\x1b[13;2u\x1b[13;5u\x1b[200~pasted '\x1b[39;5u\x1d\x1b[201~"
    t.send(keystrokes + '\r')
    t.read_until('__TUI_INPUT_' + keystrokes.encode().hex() + '__')
    t.resize(110, 40); t.read_until('__TUI_SIZE_40_110__')
    t.close(); terminals.remove(t)
    embedded = Terminal(handle, extra=('--no-session-switch',)); terminals.append(embedded)
    embedded.read_until('\x1b[?2026l')
    assert keyboard_flags(embedded.transcript) == 3, 'embedded terminals also need snapshot keyboard mode'
    embedded.send('\x1b[39;5u\r'); embedded.read_until('__TUI_INPUT_1b5b33393b3575__')
    embedded.send('\x1b[93;5u'); embedded.close(None); terminals.remove(embedded)
    print('PASS embedded views keep their session and extended Ctrl-] detaches', flush=True)
    t = Terminal(handle, 110, 40); terminals.append(t)
    t.read_until('\x1b[?2026l')
    assert b'__TUI_READY__' in t.transcript
    assert alternate_screen(t.transcript), 'reattaching a full-screen application must restore its alternate screen'
    assert keyboard_flags(t.transcript) == 3, 'reattaching must restore modified-key encoding'
    late_name = 'orc-switch-' + suffix
    late = json.loads(cli('new', '--name', late_name, '--project', 'path:' + str(ROOT),
                          '--command', "printf '__SWITCH_%s__\\n' READY; exec /bin/sh", '--json'))['handle']
    handles.append(late)
    t.send('\x1b'); time.sleep(.02); t.send('[39;5u')
    picker_screen = t.read_until('Orc — Attach to a session')
    if b'\x1b[?2026l' not in picker_screen.split('Orc — Attach to a session'.encode(), 1)[1]:
        picker_screen += t.read_until('\x1b[?2026l')
    assert keyboard_flags(t.transcript) == 0, 'the picker must use ordinary keyboard encoding'
    assert late_name.encode() in picker_screen, 'Returning to the picker must refresh sessions'
    assert b'\x1b[1;7m> orc-tui-' + suffix.encode() + b'\x1b[0m' in picker_screen, 'The previous session must stay selected'
    t.send(late_name + '\r'); t.attached(late_name)
    if b'__SWITCH_READY__' not in t.transcript: t.read_until('__SWITCH_READY__')
    assert keyboard_flags(t.transcript) == 0, 'switching to a shell must clear the TUI keyboard mode'
    t.send("printf '__SWITCH_%s__\\n' SHELL\r"); t.read_until('__SWITCH_SHELL__')
    t.send('\x1b[27;5;39~'); t.read_until('Orc — Attach to a session')
    t.send('orc-tui-' + suffix + '\r'); t.attached('orc-tui-' + suffix)
    assert keyboard_flags(t.transcript) == 3, 'switching back must restore modified-key encoding'
    t.send('\r'); t.read_until('__TUI_INPUT___')
    t.send('\x1b'); time.sleep(.2); t.send('q\r'); t.read_until('__TUI_INPUT_1b71__')
    t.send('\x1b[39;5u'); t.read_until('Orc — Attach to a session')
    t.send('\x1b'); t.close(None); terminals.remove(t)
    assert all(s['connected'] for s in json.loads(cli('list', '--json')) if s['handle'] in handles)
    print('PASS repeated switching, refreshed picker, selected session, shortcut isolation, bare Escape, and cancel cleanup', flush=True)
    proxy = Proxy(target)
    try:
        with tempfile.TemporaryDirectory(prefix='orc-keyboard-proxy-') as directory:
            t = Terminal(handle, env=proxied_profile(directory, proxy.port)); terminals.append(t)
            t.read_until('\x1b[?2026l')
            assert keyboard_flags(t.transcript) == 3
            proxy.drop(); t.read_until('Reconnecting')
            replay = t.read_until('\x1b[?2026l')
            assert keyboard_flags(replay) == 3, 'reconnect snapshot must restore keyboard mode independently'
            t.send('\x1b[13;2u\r'); t.read_until('__TUI_INPUT_1b5b31333b3275__')
            t.close(); terminals.remove(t)
    finally: proxy.close()
    print('PASS snapshot keyboard mode on attach, reattach, reconnect, embedded views, and session switches', flush=True)
    t = Terminal(handle, 110, 40); terminals.append(t)
    t.read_until('\x1b[?2026l')
    t.send('\x18'); t.read_until('__TUI_DONE__')
    assert not alternate_screen(t.transcript), 'exiting the remote TUI must restore scrollback'
    t.close(); terminals.remove(t)
    print('PASS raw TUI, Unicode, arrow/control keys, bracketed paste, alternate-screen restore, and resize', flush=True)
finally:
    for terminal in terminals:
        try: terminal.close()
        except Exception as error: print('cleanup:', error, file=sys.stderr)
    for handle in handles:
        # Sessions that exited during the suite are already gone.
        if any(t['handle'] == handle for t in rpc('terminal.list', {})['terminals']):
            rpc('terminal.close', {'terminal': handle})
