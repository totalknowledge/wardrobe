import json
from threading import Lock

from .model import command_result, normalize_filter, normalize_options
from .protocol import connect, connection_target, execute, read_profile


def _contains_binary(value):
    if isinstance(value, (bytes, bytearray, memoryview)):
        return True
    if isinstance(value, dict):
        return any(_contains_binary(item) for item in value.values())
    if isinstance(value, (list, tuple)):
        return any(_contains_binary(item) for item in value)
    return False


class WardrobeClient:
    def __init__(self, sock):
        self._sock = sock
        self._engine = None
        self._lock = Lock()

    @classmethod
    def open(cls, connection_string, timeout=None, *, access_mode="read_write", tls=None, profile=None):
        if access_mode not in ("read_write", "read_only"):
            raise ValueError("Invalid Wardrobe access mode. Expected read_only or read_write")
        kind, target = connection_target(connection_string)
        if kind != "local" and access_mode == "read_only":
            raise ValueError("Remote ReadOnly access is not supported")
        if tls is not None and profile is not None:
            raise ValueError("Specify one Wardrobe TLS configuration or certificate profile")
        if (tls is not None or profile is not None) and kind != "tcp":
            raise ValueError("Certificate profiles apply only to TCP Wardrobe connections")

        if kind == "local":
            from wardrobe_embedded._native import WardrobeEmbeddedEngine

            return cls._from_engine(WardrobeEmbeddedEngine.open(target, access_mode))

        if profile is not None:
            tls = read_profile(profile)
        return cls(connect(kind, target, timeout, tls))

    @classmethod
    def _from_engine(cls, engine):
        client = cls(None)
        client._engine = engine
        return client

    def close(self):
        with self._lock:
            engine, self._engine = self._engine, None
            sock, self._sock = self._sock, None
            if engine is not None:
                engine.close()
            if sock is not None:
                sock.close()

    def __enter__(self):
        if self._engine is None and self._sock is None:
            raise RuntimeError("Wardrobe client is closed")
        return self

    def __exit__(self, exc_type, exc, traceback):
        self.close()
        return False

    def execute(self, command):
        with self._lock:
            if self._engine is not None:
                if hasattr(self._engine, "execute_value"):
                    return self._engine.execute_value(command)
                return json.loads(
                    self._engine.execute_json(json.dumps(command, separators=(",", ":")))
                )
            if self._sock is None or self._sock.fileno() == -1:
                raise RuntimeError("Wardrobe client is closed")
            if _contains_binary(command):
                raise NotImplementedError(
                    "Remote Wardrobe transport does not support native binary payloads"
                )
            return execute(self._sock, command)

    def execute_bson(self, command_bson):
        if not isinstance(command_bson, (bytes, bytearray, memoryview)):
            raise TypeError("command_bson must be bytes, bytearray, or memoryview")
        with self._lock:
            if self._engine is not None:
                return self._engine.execute_bson(command_bson)
            if self._sock is None or self._sock.fileno() == -1:
                raise RuntimeError("Wardrobe client is closed")
            raise NotImplementedError(
                "Remote Wardrobe transport does not support native BSON execution"
            )

    def upsert(self, payload, filter=None, options=None):
        result = self.execute(
            {
                "upsert": {
                    "payload": payload,
                    "filter": normalize_filter(filter),
                    "options": normalize_options(options),
                }
            }
        )
        return command_result(result, "upsert")

    def read(self, filter=None, options=None):
        result = self.execute(
            {"read": {"filter": normalize_filter(filter), "options": normalize_options(options)}}
        )
        return command_result(result, "read")

    def delete(self, filter=None, options=None):
        result = self.execute(
            {
                "delete": {
                    "filter": normalize_filter(filter),
                    "options": normalize_options(options),
                }
            }
        )
        return command_result(result, "delete")

    def inspect(self, filter=None, options=None):
        result = self.execute(
            {
                "inspect": {
                    "filter": normalize_filter(filter),
                    "options": normalize_options(options),
                }
            }
        )
        return command_result(result, "inspect")

    def count(self, filter=None, options=None):
        result = self.execute(
            {"count": {"filter": normalize_filter(filter), "options": normalize_options(options)}}
        )
        return command_result(result, "count")

    def compact(self, request):
        return command_result(self.execute({"compact": request}), "compact")

    def clean(self, request=None):
        return self.compact(request)

    def create(self, request):
        return command_result(self.execute({"create": request}), "create")

    def alter(self, request):
        return command_result(self.execute({"alter": request}), "alter")

    def drop(self, request):
        return command_result(self.execute({"drop": request}), "drop")

    def backup(self, source_path):
        return command_result(self.execute({"backup": {"source_path": source_path}}), "backup")

    def restore(self, destination_path, archive):
        return command_result(
            self.execute({"restore": {"destination_path": destination_path, "archive": archive}}),
            "restore",
        )

    def grant(self, request):
        return command_result(self.execute({"grant": request}), "grant")

    def revoke(self, request):
        return command_result(self.execute({"revoke": request}), "revoke")

    def status(self, request="Storage"):
        return command_result(self.execute({"status": request}), "status")
