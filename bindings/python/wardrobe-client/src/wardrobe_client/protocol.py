import json
import socket
import ssl
import struct
from pathlib import Path

PROTOCOL_MAGIC = b"WD"
OPCODE_COMMAND = 0x01
OPCODE_RESULT = 0x02
OPCODE_ERROR = 0x03
DEFAULT_NETWORK_PORT = 24842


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
    try:
        write_frame(sock, OPCODE_COMMAND, request)
        opcode, payload = read_frame(sock)
        if opcode == OPCODE_RESULT:
            return json.loads(payload)
        if opcode == OPCODE_ERROR:
            raise RuntimeError(payload)
        raise ValueError(f"Wardrobe server returned unexpected opcode: {opcode}")
    except (OSError, ValueError):
        sock.close()
        raise
