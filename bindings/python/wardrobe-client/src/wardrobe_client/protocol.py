import json
import socket
import ssl
import struct
import threading
import time
from pathlib import Path

PROTOCOL_MAGIC = b"WD"
OPCODE_COMMAND = 0x01
OPCODE_RESULT = 0x02
OPCODE_ERROR = 0x03
DEFAULT_NETWORK_PORT = 24842
DEFAULT_MAX_CONNECTIONS = 1
DEFAULT_ACQUISITION_TIMEOUT = 30.0
DEFAULT_CONNECT_TIMEOUT = 10.0
DEFAULT_IO_TIMEOUT = 30.0
MAX_POOL_TIMEOUT = 24 * 60 * 60


def connection_target(connection_string):
    target = connection_string.strip()
    if not target:
        raise ValueError("Wardrobe connection string cannot be empty")

    for prefix in ("wardrobe://local/", "wardrobe+file://", "file://"):
        if target.startswith(prefix):
            if len(target) == len(prefix):
                raise ValueError("Local Wardrobe connection URI requires a file-system path")
            return "local", target

    for prefix in ("wardrobe+unix://", "wardrobe://unix/"):
        if target.startswith(prefix):
            path = target[len(prefix) :]
            if not path:
                raise ValueError("Unix socket Wardrobe connection URI requires a socket path")
            return "unix", path

    if target.startswith("wardrobe://"):
        authority = target[len("wardrobe://") :].strip("/")
        host, separator, port = authority.rpartition(":")
        if not separator:
            host, port = authority, str(DEFAULT_NETWORK_PORT)
        if not host or "/" in authority or not port.isascii() or not port.isdecimal():
            raise ValueError(f"Invalid Wardrobe network target: {target}")
        port_number = int(port)
        if port_number > 65535:
            raise ValueError(f"Invalid Wardrobe network port: {port}")
        return "tcp", (host.removeprefix("[").removesuffix("]"), port_number)

    if "://" in target:
        raise ValueError(f"Unsupported Wardrobe connection scheme: {target}")
    return "local", target


def read_profile(profile):
    try:
        import tomllib
    except ModuleNotFoundError:
        import tomli as tomllib

    profile = Path(profile)
    with profile.open("rb") as file:
        config = tomllib.load(file)
    return {
        "ca_cert": profile.parent / config["ca_cert"],
        "client_cert": profile.parent / config["client_cert"],
        "client_key": profile.parent / config["client_key"],
        "server_name": config["server_name"],
    }


def open_socket(connection_string, timeout=None, *, tls=None):
    kind, target = connection_target(connection_string)
    return connect(kind, target, timeout, tls)


def connect(kind, target, timeout, tls):
    if tls is not None and kind != "tcp":
        raise ValueError("Certificate profiles apply only to TCP Wardrobe connections")
    if kind == "unix":
        return open_unix_socket(target, timeout)
    if kind != "tcp":
        raise ValueError(f"Unsupported network connection string: {target}")
    if tls is None:
        return socket.create_connection(target, timeout=timeout)

    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cafile=tls["ca_cert"])
    context.load_cert_chain(tls["client_cert"], tls["client_key"])
    sock = socket.create_connection(target, timeout=timeout)
    try:
        return context.wrap_socket(sock, server_hostname=tls.get("server_name", target[0]))
    except BaseException:
        sock.close()
        raise


def open_unix_socket(socket_path, timeout):
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        sock.settimeout(timeout)
        sock.connect(socket_path)
    except BaseException:
        sock.close()
        raise
    return sock


def write_frame(sock, opcode, payload):
    payload_bytes = payload.encode("utf-8")
    header = PROTOCOL_MAGIC + bytes([opcode]) + struct.pack(">I", len(payload_bytes))
    sock.sendall(header + payload_bytes)


def read_frame(sock):
    header = read_exact(sock, 7)
    if header[:2] != PROTOCOL_MAGIC:
        raise ValueError("Invalid Wardrobe protocol magic bytes")
    opcode = header[2]
    payload_len = struct.unpack(">I", header[3:7])[0]
    payload = read_exact(sock, payload_len).decode("utf-8")
    return opcode, payload


def read_exact(sock, length):
    chunks = bytearray()
    while len(chunks) < length:
        chunk = sock.recv(length - len(chunks))
        if not chunk:
            raise ConnectionError("Wardrobe connection closed while reading protocol frame")
        chunks.extend(chunk)
    return bytes(chunks)


def execute(sock, command):
    request = json.dumps(command, separators=(",", ":"))
    transmitted = False
    try:
        write_frame(sock, OPCODE_COMMAND, request)
        transmitted = True
        opcode, payload = read_frame(sock)
        if opcode == OPCODE_RESULT:
            return json.loads(payload)
        if opcode == OPCODE_ERROR:
            error = RuntimeError(payload)
            error.wardrobe_server_error = True
            raise error
        raise ValueError(f"Wardrobe server returned unexpected opcode: {opcode}")
    except RuntimeError:
        raise
    except (OSError, ValueError, ConnectionError) as error:
        sock.close()
        if transmitted:
            raise ConnectionError(
                "Wardrobe remote operation outcome is unknown because the "
                f"connection failed after transmission began: {error}"
            ) from error
        raise


def _validate_timeout(name, timeout):
    if timeout is None or timeout <= 0:
        raise ValueError(f"Wardrobe client pool {name} must be greater than zero")
    if timeout > MAX_POOL_TIMEOUT:
        raise ValueError(f"Wardrobe client pool {name} must not exceed 24 hours")
    return float(timeout)


class ClientPoolConfig:
    def __init__(
        self,
        max_connections=DEFAULT_MAX_CONNECTIONS,
        acquisition_timeout=DEFAULT_ACQUISITION_TIMEOUT,
        connect_timeout=DEFAULT_CONNECT_TIMEOUT,
        io_timeout=DEFAULT_IO_TIMEOUT,
    ):
        if not isinstance(max_connections, int) or isinstance(max_connections, bool):
            raise ValueError("Wardrobe client pool max_connections must be an integer")
        if max_connections <= 0:
            raise ValueError("Wardrobe client pool max_connections must be greater than zero")
        self.max_connections = max_connections
        self.acquisition_timeout = _validate_timeout("acquisition_timeout", acquisition_timeout)
        self.connect_timeout = _validate_timeout("connect_timeout", connect_timeout)
        self.io_timeout = _validate_timeout("io_timeout", io_timeout)

    @classmethod
    def from_options(cls, timeout=None, pool=None):
        if pool is None:
            config = cls()
        elif isinstance(pool, cls):
            config = pool
        elif isinstance(pool, dict):
            config = cls(**pool)
        else:
            raise TypeError("pool must be a ClientPoolConfig or mapping")
        if timeout is not None:
            config = cls(
                max_connections=config.max_connections,
                acquisition_timeout=config.acquisition_timeout,
                connect_timeout=timeout,
                io_timeout=timeout,
            )
        return config


class RemoteConnectionPool:
    def __init__(self, kind, target, tls, config):
        self.kind = kind
        self.target = target
        self.tls = tls
        self.config = config
        self._lock = threading.Lock()
        self._available = threading.Condition(self._lock)
        self._idle = []
        self._open_count = 0
        self._closed = False
        self.connection_opens = 0
        warmup = self.acquire()
        self.release(warmup, True)

    def acquire(self):
        deadline = time.monotonic() + self.config.acquisition_timeout
        with self._available:
            while True:
                if self._closed:
                    raise RuntimeError("Wardrobe client pool is closed")
                if self._idle:
                    return self._idle.pop()
                if self._open_count < self.config.max_connections:
                    self._open_count += 1
                    break
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(
                        "Timed out waiting for a Wardrobe client pool connection"
                    )
                self._available.wait(remaining)
        try:
            sock = connect(self.kind, self.target, self.config.connect_timeout, self.tls)
            sock.settimeout(self.config.io_timeout)
            with self._available:
                self.connection_opens += 1
                if self._closed:
                    self._open_count = max(0, self._open_count - 1)
                    self._available.notify()
                    try:
                        sock.close()
                    except OSError:
                        pass
                    raise RuntimeError("Wardrobe client pool is closed")
            return sock
        except RuntimeError:
            raise
        except Exception:
            with self._available:
                self._open_count = max(0, self._open_count - 1)
                self._available.notify()
            raise

    def release(self, sock, healthy):
        with self._available:
            if self._closed or not healthy or sock.fileno() == -1:
                self._open_count = max(0, self._open_count - 1)
                try:
                    sock.close()
                except OSError:
                    pass
            else:
                self._idle.append(sock)
            self._available.notify()

    def execute(self, command, pinned=None):
        sock = pinned if pinned is not None else self.acquire()
        healthy = True
        try:
            return execute(sock, command), sock
        except RuntimeError:
            raise
        except Exception:
            healthy = False
            raise
        finally:
            if pinned is None:
                self.release(sock, healthy and sock.fileno() != -1)

    def close(self):
        with self._available:
            self._closed = True
            idle, self._idle = self._idle, []
            self._open_count = max(0, self._open_count - len(idle))
            self._available.notify_all()
        for sock in idle:
            try:
                sock.close()
            except OSError:
                pass
