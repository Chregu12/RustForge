"""Private ARM64 QEMU guest operator. Invoked by rf-sail with Python isolated mode."""
import fcntl
import hashlib
import json
import os
import platform
from pathlib import Path
import re
import secrets
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import time


def require(condition, error):
    if not condition:
        raise ValueError(error)


def relative(path):
    parts = path.split('/')
    require(all(re.fullmatch(r'[A-Za-z0-9_.-]+', p) and p not in ('.', '..', '.git', '.rustforge', '.env')
                and not p.startswith('.env.') for p in parts), f'unsafe project path: {path}')
    return parts


def digest(path):
    result = hashlib.sha256()
    with path.open('rb') as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b''):
            result.update(chunk)
    return result.hexdigest()


def asset(spec, dest, root_disk=False):
    require(isinstance(spec, dict) and spec.keys() == {'path', 'sha256'}
            and isinstance(spec.get('sha256'), str) and re.fullmatch(r'[0-9a-f]{64}', spec['sha256']),
            f'supply a path and SHA-256 for {dest.name}')
    path = Path(spec['path']).resolve(strict=True)
    require(path.is_file() and digest(path) == spec['sha256'], f'{dest.name} source SHA-256 mismatch')
    if root_disk:
        flags = ['-c'] if sys.platform == 'darwin' else ['--reflink=auto', '--sparse=always']
        subprocess.run(['/bin/cp', *flags, path, dest], check=True, timeout=90)
    else:
        shutil.copyfile(path, dest)
    require(digest(dest) == spec['sha256'], f'{dest.name} copied SHA-256 mismatch')
    dest.chmod(0o600)


def snapshot(root_fd, names, target):
    limits = {'entries': 4096, 'bytes': 256 * 1024 * 1024}

    def transfer(parent_fd, name, destination, descend):
        limits['entries'] -= 1
        require(limits['entries'] >= 0, 'project snapshot has too many files')
        observed = os.stat(name, dir_fd=parent_fd, follow_symlinks=False)
        mode = observed.st_mode
        require(stat.S_ISDIR(mode) or stat.S_ISREG(mode), f'project entry is not a directory or regular file: {name}')
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
        if stat.S_ISDIR(mode):
            flags |= os.O_DIRECTORY
        fd = os.open(name, flags, dir_fd=parent_fd)
        try:
            metadata = os.fstat(fd)
            require(metadata.st_ino == observed.st_ino and metadata.st_dev == observed.st_dev, f'project entry changed: {name}')
            if stat.S_ISDIR(mode):
                destination.mkdir(mode=0o700, exist_ok=True)
                if descend:
                    for child in sorted(os.listdir(fd)):
                        relative(child)
                        transfer(fd, child, destination / child, True)
            else:
                if destination.exists():
                    return
                limits['bytes'] -= metadata.st_size
                require(limits['bytes'] >= 0, 'project snapshot exceeds 256 MiB')
                with os.fdopen(os.dup(fd), 'rb') as source, destination.open('xb') as output:
                    remaining = metadata.st_size
                    while remaining:
                        block = source.read(min(1024 * 1024, remaining))
                        require(block, f'project file shrank: {name}')
                        output.write(block)
                        remaining -= len(block)
                    require(not source.read(1), f'project file grew: {name}')
                destination.chmod(0o700 if mode & 0o100 else 0o600)
        finally:
            os.close(fd)

    def selected(parent_fd, parts, destination):
        first, *rest = parts
        if not rest:
            transfer(parent_fd, first, destination / first, True)
            return
        fd = os.open(first, os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY, dir_fd=parent_fd)
        try:
            dest = destination / first
            dest.mkdir(mode=0o700, exist_ok=True)
            selected(fd, rest, dest)
        finally:
            os.close(fd)

    target.mkdir(mode=0o700)
    for item in names:
        selected(root_fd, relative(item), target)


def executable(value):
    require(isinstance(value, str) and value, 'expected a host tool path')
    location = shutil.which(value)
    require(location, f'host tool not found: {value}')
    return str(Path(location).resolve(strict=True))


def port(value):
    require(type(value) is int and 1024 <= value <= 65535, 'VM service ports must be between 1024 and 65535')
    return value


def prepare(state, project_file, settings_file, includes, guest_script):
    require(not (state / 'vm.json').exists(), 'VM is already prepared; select a new private state directory')
    spec = json.loads(settings_file.read_text())
    required = {'kernel', 'rootfs', 'guest_sail', 'service', 'guest_port'}
    allowed = required | {'qemu', 'firmware', 'mke2fs', 'forward', 'boot_timeout_secs'}
    require(isinstance(spec, dict) and required <= spec.keys() <= allowed, 'unknown or missing Native VM settings')
    qemu = executable(spec.get('qemu', 'qemu-system-aarch64'))
    mke2fs = executable(spec.get('mke2fs', 'mke2fs'))
    firmware = spec.get('firmware')
    if firmware is not None:
        firmware = str(Path(firmware).resolve(strict=True))
        require(Path(firmware).is_dir(), 'firmware path must be a directory')
    service = spec['service']
    require(isinstance(service, str), 'service must name an imported shell script')
    relative(service)
    guest_port = port(spec['guest_port'])
    boot_timeout = spec.get('boot_timeout_secs', 60)
    require(type(boot_timeout) is int and 15 <= boot_timeout <= 600, 'boot_timeout_secs must be between 15 and 600')
    forward = spec.get('forward')
    if forward is not None:
        require(isinstance(forward, dict) and forward.keys() == {'host_port', 'server_name', 'ca'}, 'invalid TLS forward settings')
        port(forward['host_port'])
        require(isinstance(forward['server_name'], str) and re.fullmatch(r'[A-Za-z0-9.-]{1,253}', forward['server_name']), 'invalid TLS server name')
    vm_file = project_file.name
    with tempfile.TemporaryDirectory(prefix='prepare-', dir=state) as scratch:
        staging = Path(scratch)
        payload = staging / 'payload'
        payload.mkdir()
        project = project_file.parent.resolve(strict=True)
        project_fd = os.open(project, os.O_RDONLY | os.O_DIRECTORY)
        try:
            snapshot(project_fd, [vm_file, *includes], payload / 'project')
        finally:
            os.close(project_fd)
        require((payload / 'project' / service).is_file(), 'service script must be selected with --include')
        asset(spec['rootfs'], staging / 'os.ext4', root_disk=True)
        asset(spec['kernel'], staging / 'kernel')
        asset(spec['guest_sail'], payload / 'rf-sail')
        (payload / 'start.sh').write_text(guest_script)
        bind = '10.0.2.15' if forward else '127.0.0.1'
        (payload / 'guest.env').write_text(f"vm_file='{vm_file}'\nservice='{service}'\nbind={bind}\nport={guest_port}\n")
        payload_disk = staging / 'payload.ext4'
        subprocess.run([mke2fs, '-q', '-m', '0', '-t', 'ext4', '-L', 'rf-vm-inputs', '-d', payload, payload_disk, '352M'], check=True, timeout=60)
        payload_disk.chmod(0o400)
        files = ['os.ext4', 'kernel', 'payload.ext4']
        if forward:
            asset(forward['ca'], staging / 'forward-ca.pem')
            files.append('forward-ca.pem')
        config = {'qemu': qemu, 'firmware': firmware, 'guest_port': guest_port, 'boot_timeout_secs': boot_timeout,
                  'host_port': forward['host_port'] if forward else None,
                  'server_name': forward['server_name'] if forward else None}
        for name in files:
            (staging / name).replace(state / name)
        (staging / 'vm.json').write_text(json.dumps(config))
        (staging / 'vm.json').replace(state / 'vm.json')
    print('Prepared private VM')


def qmp(state):
    endpoint = state / 'qmp.sock'
    if not endpoint.exists():
        return None
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(1.5)
        try:
            client.connect(str(endpoint))
        except (FileNotFoundError, ConnectionRefusedError):
            return None
        with client.makefile('rb') as lines:
            greeting = json.loads(lines.readline(8192))
            require('QMP' in greeting, 'invalid QEMU monitor greeting')
            for operation in ('qmp_capabilities', 'query-status'):
                client.sendall(json.dumps({'execute': operation}).encode() + b'\r\n')
                for _ in range(32):
                    reply = json.loads(lines.readline(8192))
                    if 'event' not in reply:
                        break
                require('return' in reply, f'QEMU monitor rejected {operation}')
            return reply['return']['status']


def markers(state):
    nonce = (state / 'boot-id').read_text().strip()
    require(re.fullmatch(r'[a-f0-9]{32}', nonce), 'invalid boot identity')
    with (state / 'serial.log').open('rb') as output:
        output.seek(max(0, output.seek(0, os.SEEK_END) - 65536))
        lines = output.read().decode(errors='replace').splitlines()
    ready = f'RF_SAIL_READY_{nonce}' in lines
    prefix = f'RF_SAIL_EXIT_{nonce}='
    outcome = next((line.removeprefix(prefix) for line in reversed(lines) if line.startswith(prefix)), None)
    return nonce, ready, outcome


def probe_forward(state, config, executable_path):
    if config['host_port'] is None:
        return
    result = subprocess.run([executable_path, '__probe-native-vm-tls', str(config['host_port']),
                             config['server_name'], state / 'forward-ca.pem'],
                            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, timeout=4)
    require(result.returncode == 0, 'forwarded service failed verified pure ML-KEM-768 TLS: '
            + result.stderr.strip()[:400])


def await_shutdown(state):
    nonce, _, _ = markers(state)
    deadline = time.monotonic() + 20
    with socket.socket(socket.AF_UNIX) as serial:
        serial.settimeout(2)
        try:
            serial.connect(str(state / 'serial.sock'))
            serial.sendall(f'\nstop {nonce}\n'.encode())
        except (FileNotFoundError, ConnectionRefusedError, BrokenPipeError):
            require(qmp(state) is None, 'running VM has no usable shutdown channel')
            return
        while time.monotonic() < deadline:
            if qmp(state) is None:
                return
            time.sleep(0.2)
    raise ValueError('guest did not shut down; the VM and data disk are still intact')


def start(state, config, executable_path):
    require(qmp(state) is None, 'native VM is already running')
    require(platform.machine().lower() in ('arm64', 'aarch64'), 'native VM requires an ARM64 host')
    if sys.platform == 'darwin':
        accelerator = 'hvf'
    else:
        require(os.access('/dev/kvm', os.R_OK | os.W_OK), 'native VM requires readable and writable /dev/kvm')
        accelerator = 'kvm'
    for endpoint in ('qmp.sock', 'serial.sock'):
        path = state / endpoint
        if path.exists():
            require(stat.S_ISSOCK(path.lstat().st_mode), f'unexpected VM endpoint: {endpoint}')
            path.unlink()
    nonce = secrets.token_hex(16)
    (state / 'boot-id').write_text(nonce)
    serial = state / 'serial.log'
    if serial.exists():
        require(stat.S_ISREG(serial.lstat().st_mode), 'unexpected VM serial log')
    serial.write_bytes(b'')
    args = [config['qemu']]
    if config['firmware']:
        args += ['-L', config['firmware']]
    args += ['-machine', f'virt,accel={accelerator}', '-cpu', 'host', '-smp', '1', '-m', '896',
             '-display', 'none', '-nodefaults', '-no-reboot', '-monitor', 'none', '-daemonize',
             '-kernel', 'kernel', '-append', 'console=ttyAMA0 root=/dev/vda rw rootwait '
             'init=/usr/local/bin/rf-guest-init panic=1 loglevel=4 rustforge.private_vm=1 rf_sail.boot=' + nonce,
             '-drive', 'if=none,id=root,format=raw,file=os.ext4',
             '-drive', 'if=none,id=inputs,format=raw,readonly=on,file=payload.ext4',
             '-device', 'virtio-blk-device,drive=inputs', '-device', 'virtio-blk-device,drive=root',
             '-qmp', 'unix:qmp.sock,server=on,wait=off', '-chardev',
             'socket,id=control,path=serial.sock,server=on,wait=off,logfile=serial.log', '-serial', 'chardev:control']
    if config['host_port'] is None:
        args += ['-nic', 'none']
    else:
        host, guest = port(config['host_port']), port(config['guest_port'])
        args += ['-netdev', f'user,id=isolated,restrict=on,ipv6=off,hostfwd=tcp:127.0.0.1:{host}-10.0.2.15:{guest}',
                 '-device', 'virtio-net-device,netdev=isolated']
    subprocess.run(args, cwd=state, check=True, timeout=15)
    deadline = time.monotonic() + config.get('boot_timeout_secs', 60)
    try:
        while time.monotonic() < deadline:
            _, ready, outcome = markers(state)
            require(outcome is None and qmp(state) is not None, 'guest exited before its service became ready; see serial.log')
            if ready:
                probe_forward(state, config, executable_path)
                print('Running (service ready)')
                return
            time.sleep(0.2)
        raise ValueError('guest service readiness timed out; see serial.log')
    except (ValueError, OSError, subprocess.SubprocessError):
        if qmp(state) is not None:
            await_shutdown(state)
        raise


def status(state, config, executable_path):
    actual = qmp(state)
    if actual is None:
        if (state / 'boot-id').is_file():
            _, _, outcome = markers(state)
            require(outcome in (None, '0'), 'guest stopped after its service failed; see serial.log')
        print('Stopped')
        return
    require(actual == 'running', f'guest is {actual}')
    _, ready, outcome = markers(state)
    require(ready and outcome is None, 'guest is running but its service is unavailable; see serial.log')
    probe_forward(state, config, executable_path)
    print('Running (service ready)')


def main():
    raw, project_file, executable_path, guest_script, action, *args = sys.argv[1:]
    os.umask(0o077)
    requested = Path(raw)
    require(not requested.is_symlink(), 'VM state must not be a symlink')
    state = requested.resolve()
    require(len(os.fsencode(state / 'serial.sock')) < 100, 'VM state location is too long for Unix sockets')
    if action == 'prepare':
        state.mkdir(mode=0o700, exist_ok=True)
    info = state.stat()
    require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o077,
            'VM state must be a private directory owned by the current user')
    with os.fdopen(os.open(state / 'operation.lock', os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600), 'wb') as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise ValueError('another native VM operation is running') from error
        if action == 'prepare':
            prepare(state, Path(project_file), Path(args[0]), args[1:], guest_script)
            return
        require((state / 'vm.json').is_file(), 'prepare the native VM first')
        config = json.loads((state / 'vm.json').read_text())
        if action == 'start':
            start(state, config, executable_path)
        elif action == 'status':
            status(state, config, executable_path)
        elif action == 'stop':
            if qmp(state) is not None:
                await_shutdown(state)
            print('Stopped (disk retained)')
        else:
            raise ValueError('unknown native VM operation')


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        raise SystemExit(f'rf-sail native VM: {exc}') from exc
