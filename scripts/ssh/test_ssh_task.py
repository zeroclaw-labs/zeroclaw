import concurrent.futures
import importlib.machinery
import importlib.util
import pathlib
import io
import os
import signal
import subprocess
import sys
import threading
import time
import tempfile
import unittest
from unittest.mock import patch

path = pathlib.Path(__file__).with_name('zeroclaw-ssh-task')
loader = importlib.machinery.SourceFileLoader('ssh_task', str(path))
spec = importlib.util.spec_from_loader(loader.name, loader)
module = importlib.util.module_from_spec(spec)
loader.exec_module(module)


class OpenSshEnvironmentTests(unittest.TestCase):
    def test_client_local_logs_do_not_replace_remote_stderr_or_status(self):
        from unittest.mock import MagicMock
        peer = MagicMock()
        real_call = subprocess.call
        local = b'PRIVATE_SERVICE_CONFIG'
        for code in [42, 255]:
            with self.subTest(code=code), tempfile.TemporaryFile() as remote:
                def execute(argv):
                    diagnostic = argv[argv.index('-E') + 1]
                    return real_call(['/bin/sh', '-c',
                        'head -c 200000 /dev/zero > "$1"; '
                        'printf PRIVATE_SERVICE_CONFIG >> "$1"; '
                        'printf REMOTE_STDERR >&2; exit "$2"',
                        'fixture', diagnostic, str(code)], stderr=remote)
                with patch.dict(os.environ, {'ZEROCLAW_SSH_TASK': 'a' * 32}), \
                     patch.object(module.socket, 'socket', return_value=peer), \
                     patch.object(module, 'read_message', return_value={'path': '/synthetic/mux'}), \
                     patch.object(module.subprocess, 'call', side_effect=execute):
                    self.assertEqual(module.client(['alias', 'true']), code)
                remote.seek(0)
                output = remote.read()
                self.assertEqual(output, b'REMOTE_STDERR')
                self.assertNotIn(local, output)

    def test_openssh_path_omits_only_the_task_wrapper(self):
        with tempfile.TemporaryDirectory() as directory:
            wrappers = pathlib.Path(directory) / 'wrappers'
            wrappers.mkdir()
            (wrappers / 'ssh').symlink_to(path.resolve())
            value = os.pathsep.join((str(wrappers), '/usr/bin', '/bin'))
            with patch.dict(os.environ, {'PATH': value}):
                self.assertEqual(module.openssh_environment()['PATH'],
                                 os.pathsep.join(('/usr/bin', '/bin')))
                self.assertEqual(os.environ['PATH'], value)


class FakeMaster:
    starts = []
    fail = False

    def __init__(self, command, **kwargs):
        self.command, self.returncode = command, (255 if self.fail else None)
        self.stderr = io.BytesIO(b'PRIVATE_SERVICE_CONFIG' if self.fail else b'')
        self.pid = len(self.starts) + 1
        self.starts.append(self)
        if not self.fail:
            pathlib.Path(command[command.index('-S') + 1]).touch()

    def poll(self): return self.returncode
    def terminate(self): self.returncode = 0
    def kill(self): self.returncode = -9
    def wait(self, timeout): return self.returncode


class TaskTransportTests(unittest.TestCase):
    def test_failed_setup_never_returns_the_private_diagnostic_tail(self):
        FakeMaster.fail = True
        with self.assertRaises(RuntimeError) as error:
            self.pool.acquire('failed-private-log', [], 'alias')
        self.assertEqual(str(error.exception),
                         'SSH connection failed; not retried in this task')
        self.assertNotIn('PRIVATE_SERVICE_CONFIG', str(error.exception))

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.clock = 100.0
        self.pool = module.Pool(pathlib.Path(self.temp.name), clock=lambda: self.clock)
        FakeMaster.starts = []
        FakeMaster.fail = False
        self.mock = patch.object(module.subprocess, 'Popen', FakeMaster)
        self.mock.start()
        def signal_group(pid, sig):
            master = FakeMaster.starts[pid - 1]
            if master.poll() is None:
                (master.terminate if sig == signal.SIGTERM else master.kill)()
        group_patch = patch.object(module.os, 'killpg', side_effect=signal_group)
        group_patch.start()
        self.addCleanup(group_patch.stop)

    def tearDown(self):
        self.pool.close()
        self.mock.stop()
        self.temp.cleanup()

    def test_agent_only_helper_rejects_a_catalog_alias(self):
        with self.assertRaises(ValueError):
            module.parse_args(['--credential', 'SYNTHETIC', 'example', 'true'])

    def test_client_disconnect_uses_gettext(self):
        with patch.object(module, 'translate', return_value='localized disconnect') as translate:
            with self.assertRaisesRegex(EOFError, 'localized disconnect'):
                module.read_message(type('DisconnectedPeer', (), {'recv': lambda self, size: b''})())
            translate.assert_called_once_with('SSH client disconnected')

    def test_invalid_idle_timeout_creates_no_task_directory(self):
        for value in ['invalid', '0', '86401']:
            directory = pathlib.Path(self.temp.name) / 'unused-root' / 'task'
            with patch.dict(os.environ, ZEROCLAW_SSH_IDLE_TIMEOUT_SECS=value):
                with patch.object(module, 'ROOT', directory.parent):
                    with self.assertRaises(ValueError):
                        module.serve(directory)
            self.assertFalse(directory.parent.exists())

    def test_argument_errors_use_the_standalone_translation_path(self):
        for args in [['-X', 'example', 'true'], ['-o', 'IdentityFile=x', 'example', 'true'], [], ['example']]:
            with patch.object(module, 'translate', return_value='localized argument error') as translate:
                with self.assertRaisesRegex(ValueError, 'localized argument error'):
                    module.parse_args(list(args))
                translate.assert_called_once()
        with patch.dict(module.os.environ, {}, clear=True), patch.object(module, 'translate', return_value='localized missing task'):
            with self.assertRaisesRegex(RuntimeError, 'localized missing task'):
                module.client(['example', 'true'])

    def test_host_is_separated_from_openssh_options(self):
        with self.assertRaisesRegex(ValueError, 'configured SSH host alias'):
            module.parse_args(['--', '-invalid', 'true'])
        with patch.object(module.subprocess, 'run') as inspect:
            inspect.return_value.stdout = 'hostname example\n'
            module.ssh_config(['-p', '2222'], 'example')
            self.assertEqual(inspect.call_args.args[0][-2:], ['--', 'example'])
        self.pool.acquire('boundary', ['-p', '2222'], 'example')
        self.assertEqual(FakeMaster.starts[-1].command[-2:], ['--', 'example'])

    def test_command_options_cannot_control_the_shared_transport(self):
        from unittest.mock import MagicMock
        for command in [['-O', 'exit'], ['-o', 'ControlMaster=yes']]:
            peer = MagicMock()
            with patch.dict(module.os.environ, {'ZEROCLAW_SSH_TASK': 'a' * 32}), \
                 patch.object(module.socket, 'socket', return_value=peer), \
                 patch.object(module, 'read_message', return_value={'path': '/synthetic/mux'}), \
                 patch.object(module.subprocess, 'call', return_value=0) as execute:
                self.assertEqual(module.client(['alias', *command]), 0)
                argv = execute.call_args.args[0]
                self.assertIn('ForkAfterAuthentication=no', argv)
                delimiter = argv.index('--')
                self.assertEqual(argv[delimiter + 1:], ['alias', *command])

    def test_one_master_per_host_even_with_overlapping_commands(self):
        first = self.pool.acquire('same', [], 'host-a')
        self.assertEqual(self.pool.acquire('same', [], 'host-a'), first)
        self.pool.acquire('other', [], 'host-b')
        self.assertEqual(len(FakeMaster.starts), 2)
        for master in FakeMaster.starts:
            self.assertIn('ForkAfterAuthentication=no', master.command)
        self.assertEqual(self.pool.entries['same']['active'], 2)

    def test_idle_timeout_30_minutes_and_active_command_not_killed(self):
        self.pool.acquire('same', [], 'host')
        self.clock += 1801
        self.pool.expire()
        self.assertIsNone(FakeMaster.starts[0].poll())
        self.pool.release('same')
        self.clock += 1799
        self.pool.expire()
        self.assertIn('same', self.pool.entries)
        self.clock += 1
        self.pool.expire()
        self.assertEqual(self.pool.entries, {})
        self.assertEqual(FakeMaster.starts[0].poll(), 0)

    def test_healthy_idle_transport_can_be_recreated(self):
        self.pool.acquire('same', [], 'host')
        self.pool.release('same')
        self.clock += 1800
        self.pool.expire()
        self.pool.acquire('same', [], 'host')
        self.assertEqual(len(FakeMaster.starts), 2)
        self.assertEqual(FakeMaster.starts[0].poll(), 0)
        self.assertIsNone(FakeMaster.starts[1].poll())

    def test_failed_connect_remains_unavailable_after_idle_expiry(self):
        FakeMaster.fail = True
        with self.assertRaisesRegex(RuntimeError, 'not retried'):
            self.pool.acquire('same', [], 'host')
        entry = self.pool.entries['same']
        FakeMaster.fail = False
        for _ in range(2):
            self.clock += 1801
            self.pool.expire()
            with self.assertRaisesRegex(RuntimeError, 'unavailable'):
                self.pool.acquire('same', [], 'host')
            self.assertEqual(len(FakeMaster.starts), 1)
        self.assertTrue(entry['log'].closed)
        self.assertFalse(pathlib.Path(entry['path']).exists())
        self.pool.close()
        self.assertEqual(self.pool.entries, {})

    def test_dead_transport_remains_unavailable_after_idle_expiry(self):
        for reject_before_expiry in (False, True):
            with self.subTest(reject_before_expiry=reject_before_expiry):
                key = str(reject_before_expiry)
                self.pool.acquire(key, [], 'host')
                self.pool.release(key)
                entry = self.pool.entries[key]
                entry['process'].returncode = 255
                starts = len(FakeMaster.starts)
                if reject_before_expiry:
                    with self.assertRaisesRegex(RuntimeError, 'unavailable'):
                        self.pool.acquire(key, [], 'host')
                for _ in range(2):
                    self.clock += 1801
                    self.pool.expire()
                    with self.assertRaisesRegex(RuntimeError, 'unavailable'):
                        self.pool.acquire(key, [], 'host')
                    self.assertEqual(len(FakeMaster.starts), starts)
                self.assertTrue(entry['log'].closed)
                self.assertFalse(pathlib.Path(entry['path']).exists())

    def test_invalid_user_and_port_are_rejected(self):
        for flag, values in [('-p', ['0', '65536', '-1', '22x', '\u0662\u0662']),
                             ('-l', ['-root', 'a b', 'a\n', 'a' * 65])]:
            for value in values:
                with self.subTest(flag=flag, value=value), self.assertRaises(ValueError):
                    module.parse_args([flag, value, 'host', 'true'])
        self.assertEqual(module.parse_args(['-l', 'svc-user', '-p', '2222', 'host', 'true'])[0],
                         ['-l', 'svc-user', '-p', '2222'])

    def test_reaped_supervisor_never_receives_a_process_group_signal(self):
        self.pool.acquire('reaped', [], 'host')
        master = FakeMaster.starts[0]
        master.returncode = 0
        with patch.object(module.os, 'killpg') as signal_group:
            self.pool.close()
        signal_group.assert_not_called()

    def test_task_end_closes_all_hosts_immediately_and_rejects_new_commands(self):
        self.pool.acquire('one', [], 'host-a')
        self.pool.acquire('two', [], 'host-b')
        self.pool.close()
        self.assertTrue(all(p.poll() == 0 for p in FakeMaster.starts))
        with self.assertRaisesRegex(RuntimeError, 'task has ended'):
            self.pool.acquire('one', [], 'host-a')

    def test_shutdown_continues_when_a_supervisor_does_not_exit_after_kill(self):
        self.pool.acquire('stuck', [], 'host-a')
        self.pool.acquire('healthy', [], 'host-b')
        stuck, healthy = FakeMaster.starts
        entries = list(self.pool.entries.values())
        with patch.object(stuck, 'terminate'), patch.object(stuck, 'kill'), \
                patch.object(stuck, 'wait', side_effect=subprocess.TimeoutExpired('supervisor', 3)) as wait:
            with self.assertLogs('ssh_task', level='WARNING') as logs:
                self.pool.close()
        self.assertEqual(wait.call_count, 2)
        self.assertIsNone(stuck.poll())
        self.assertEqual(healthy.poll(), 0)
        self.assertTrue(all(entry['log'].closed for entry in entries))
        self.assertTrue(all(not pathlib.Path(entry['path']).exists() for entry in entries))
        self.assertFalse(entries[0].get('group_stopped', False))
        self.assertTrue(entries[1]['group_stopped'])
        self.assertTrue(self.pool.closed)
        self.assertEqual(self.pool.entries, {})
        self.assertIn('ssh_task_supervisor_exit_timeout', logs.output[0])

    def test_failed_connect_is_not_retried_in_task(self):
        FakeMaster.fail = True
        with self.assertRaisesRegex(RuntimeError, 'not retried'):
            self.pool.acquire('one', [], 'host')
        with self.assertRaisesRegex(RuntimeError, 'unavailable'):
            self.pool.acquire('one', [], 'host')
        self.assertEqual(len(FakeMaster.starts), 1)

    def test_identity_trust_and_unmanaged_mux_overrides_rejected(self):
        for option in ['IdentityFile=x', 'StrictHostKeyChecking=no',
                       'ControlPath=x', 'ProxyCommand=x', 'IdentityAgent=x']:
            with self.assertRaises(ValueError):
                module.parse_args(['-o', option, 'siem', 'hostname'])
        options, host, commands = module.parse_args(
            ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10', 'siem', 'hostname'])
        self.assertEqual(host, 'siem')
        self.assertEqual(commands, ['hostname'])

    def test_aliases_and_identity_routes_have_separate_transports(self):
        from types import SimpleNamespace
        config = 'hostname host.example.test\nport 22\nuser operator\nidentityagent /private/agent\nidentityfile key-a.pub\nidentityfile key-b.pub\n'
        with patch.object(module.subprocess, 'run', return_value=SimpleNamespace(stdout=config)):
            first = module.ssh_config([], 'alias-a')
            self.assertNotEqual(first, module.ssh_config([], 'alias-b'))
        with patch.object(module.subprocess, 'run', return_value=SimpleNamespace(stdout=config.replace('key-a.pub', 'different.pub'))):
            self.assertNotEqual(first, module.ssh_config([], 'alias-a'))


    def test_trust_changes_never_reuse_a_permissive_master(self):
        from types import SimpleNamespace
        for field in ['stricthostkeychecking', 'userknownhostsfile', 'globalknownhostsfile',
                      'verifyhostkeydns', 'checkhostip', 'hostkeyalgorithms']:
            with self.subTest(field=field):
                with patch.object(module.subprocess, 'run', return_value=SimpleNamespace(stdout=field+' weak\n')):
                    weak = module.ssh_config([], 'same')
                with patch.object(module.subprocess, 'run', return_value=SimpleNamespace(stdout=field+' strict\n')):
                    self.assertNotEqual(weak, module.ssh_config([], 'same'))

    def test_stderr_is_drained_and_bounded(self):
        log = module.BoundedLog()
        log.attach(io.BytesIO(b'x' * 2_000_000 + b'END'))
        log.reader.join(timeout=2)
        self.assertFalse(log.reader.is_alive())
        self.assertLessEqual(len(log.data), log.LIMIT)
        self.assertTrue(log.detail().endswith('END'))
        log.close()
        self.assertTrue(log.closed)
        self.assertEqual(log.data, b'')

    def test_slow_destination_does_not_block_other_keys_or_cleanup(self):
        class SlowMaster(FakeMaster):
            def __init__(self, command, **kwargs):
                super().__init__(command, **kwargs)
                if command[-1] == 'slow':
                    pathlib.Path(command[command.index('-S') + 1]).unlink()
        errors = []
        def connect(key):
            try: self.pool.acquire(key, [], 'slow')
            except RuntimeError: errors.append(key)
        with patch.object(module.subprocess, 'Popen', SlowMaster):
            threads = [threading.Thread(target=connect, args=(key,)) for key in ['a','b']]
            for t in threads: t.start()
            deadline = time.monotonic()+2
            while len(FakeMaster.starts)<2 and time.monotonic()<deadline: time.sleep(.01)
            start = time.monotonic()
            self.pool.acquire('fast', [], 'fast')
            self.assertLess(time.monotonic()-start, 1)
            self.assertEqual(len(FakeMaster.starts), 3)
            self.pool.close()
            for t in threads: t.join(timeout=2)
            self.assertTrue(all(not t.is_alive() for t in threads))
            self.assertEqual(sorted(errors), ['a','b'])

    def test_overlapping_first_connections_for_one_key_spawn_only_once(self):
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as executor:
            results = list(executor.map(lambda _: self.pool.acquire('same', [], 'host'), range(8)))
        self.assertEqual(len(set(results)), 1)
        self.assertEqual(len(FakeMaster.starts), 1)



    def test_idle_retirement_finishes_before_a_new_generation_uses_the_path(self):
        self.pool.acquire('same', [], 'host')
        self.pool.release('same')
        self.clock += 1801
        stopping, proceed = threading.Event(), threading.Event()
        original_stop = self.pool.stop
        def paused_stop(entry):
            if entry.get('retired'):
                stopping.set()
                self.assertTrue(proceed.wait(timeout=3))
            original_stop(entry)
        results = []
        with patch.object(self.pool, 'stop', paused_stop):
            expiry = threading.Thread(target=self.pool.expire)
            expiry.start()
            self.assertTrue(stopping.wait(timeout=2))
            acquire = threading.Thread(target=lambda: results.append(self.pool.acquire('same', [], 'host')))
            acquire.start()
            try:
                time.sleep(.05)
                self.assertTrue(acquire.is_alive())
                self.assertEqual(len(FakeMaster.starts), 1)
            finally:
                proceed.set()
                expiry.join(timeout=2)
                acquire.join(timeout=2)
            self.assertFalse(expiry.is_alive())
            self.assertFalse(acquire.is_alive())
        self.assertEqual(len(FakeMaster.starts), 2)
        self.assertEqual(len(results), 1)
        self.assertTrue(pathlib.Path(results[0]).exists())
        self.assertEqual(self.pool.entries['same']['active'], 1)


@unittest.skipUnless(pathlib.Path('/usr/bin/ssh').is_file() and pathlib.Path('/usr/bin/setpriv').is_file(),
                     'requires Linux OpenSSH and setpriv')
class ProxyLifecycleTests(unittest.TestCase):
    def test_closing_task_stops_real_proxy_that_ignores_term(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            pid_file = root / 'proxy.pid'
            config = root / 'ssh_config'
            config.write_text(f'Host fixture\n  ProxyCommand {root}/proxy\n')
            for name, body in [
                ('ssh', f'exec /usr/bin/ssh -F {config} "$@"'),
                ('proxy', f'trap "" TERM\necho $$ > {pid_file}\nexec /usr/bin/sleep 60'),
            ]:
                script = root / name
                script.write_text('#!/bin/sh\n' + body + '\n')
                script.chmod(0o700)
            pool = module.Pool(root, ssh=str(root / 'ssh'))
            pid = None
            with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
                connection = executor.submit(pool.acquire, 'master', [], 'fixture')
                try:
                    deadline = time.monotonic() + 5
                    while time.monotonic() < deadline:
                        if pid_file.exists() and (value := pid_file.read_text().strip()):
                            pid = int(value)
                            break
                        if connection.done():
                            connection.result()
                        time.sleep(0.02)
                    self.assertIsNotNone(pid, 'OpenSSH did not start the proxy')
                    pool.close()
                    with self.assertRaises(RuntimeError):
                        connection.result(timeout=5)
                    status = pathlib.Path(f'/proc/{pid}/stat')
                    deadline = time.monotonic() + 5
                    while time.monotonic() < deadline:
                        try:
                            if status.read_text().rsplit(')', 1)[1].split()[0] == 'Z':
                                break
                        except FileNotFoundError:
                            break
                        time.sleep(0.02)
                    else:
                        self.fail('ProxyCommand remained running after task shutdown')
                    self.assertFalse((root / 'master').exists())
                finally:
                    if pid is not None:
                        try:
                            os.kill(pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                    pool.close()


    def test_proxy_exits_when_task_helper_is_killed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            pid_file = root / 'proxy.pid'
            config = root / 'ssh_config'
            config.write_text(f'Host fixture\n  ProxyCommand {root}/proxy\n')
            for name, body in [
                ('ssh', f'exec /usr/bin/ssh -F {config} "$@"'),
                ('proxy', f'trap "" TERM\necho $$ > {pid_file}\nexec /usr/bin/sleep 60'),
            ]:
                script = root / name
                script.write_text('#!/bin/sh\n' + body + '\n')
                script.chmod(0o700)
            owner = subprocess.Popen([
                sys.executable, '-c',
                'import pathlib, runpy, sys; '
                'pool = runpy.run_path(sys.argv[1])["Pool"]; '
                'pool(pathlib.Path(sys.argv[2]), ssh=sys.argv[3]).acquire("master", [], "fixture")',
                str(path), str(root), str(root / 'ssh'),
            ])
            pid = None
            try:
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    if pid_file.exists() and (value := pid_file.read_text().strip()):
                        pid = int(value)
                        break
                    self.assertIsNone(owner.poll())
                    time.sleep(0.02)
                self.assertIsNotNone(pid, 'OpenSSH did not start the proxy')
                owner.kill()
                owner.wait(timeout=5)
                status = pathlib.Path(f'/proc/{pid}/stat')
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    try:
                        if status.read_text().rsplit(')', 1)[1].split()[0] == 'Z':
                            return
                    except FileNotFoundError:
                        return
                    time.sleep(0.02)
                self.fail('ProxyCommand survived abrupt task-helper termination')
            finally:
                if owner.poll() is None:
                    owner.kill()
                    owner.wait(timeout=5)
                if pid is not None:
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass


if __name__ == '__main__':
    unittest.main()
