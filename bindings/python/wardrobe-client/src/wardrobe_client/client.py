import json
from threading import Lock

from .model import (
    command_result,
    normalize_filter,
    normalize_options,
    normalize_payload_input,
    parse_json_str,
)
from .protocol import (
    ClientPoolConfig,
    RemoteConnectionPool,
    connection_target,
    execute,
    read_profile,
)


_READ_OPERATIONS = {"read", "inspect", "count", "backup", "status"}
_WRITE_OPERATIONS = {
    "upsert",
    "delete",
    "create",
    "alter",
    "drop",
    "compact",
    "restore",
    "grant",
    "revoke",
    "begin_transaction",
    "commit_transaction",
    "rollback_transaction",
}


def _command_requires_write(command):
    if not isinstance(command, dict) or len(command) != 1:
        return True
    operation, payload = next(iter(command.items()))
    if operation in _READ_OPERATIONS:
        return False
    if operation in _WRITE_OPERATIONS:
        return True
    if operation in ("execute", "execute_in_scope", "execute_for_tenant", "execute_in_transaction"):
        nested = payload.get("command") if isinstance(payload, dict) else None
        return _command_requires_write(nested)
    if operation == "batch":
        commands = payload.get("commands") if isinstance(payload, dict) else None
        if not isinstance(commands, list):
            return True
        return any(_command_requires_write(item) for item in commands)
    return True


def _contains_binary(value):
    if isinstance(value, (bytes, bytearray, memoryview)):
        return True
    if isinstance(value, dict):
        return any(_contains_binary(item) for item in value.values())
    if isinstance(value, (list, tuple)):
        return any(_contains_binary(item) for item in value)
    return False


def _parse_optional_filter_json(filter_json):
    if filter_json is None:
        return None
    if not isinstance(filter_json, str):
        raise TypeError("filter_json must be a UTF-8 JSON string")
    trimmed = filter_json.lstrip("\ufeff").lstrip()
    if not trimmed:
        return None
    if trimmed[0] in ('{', '[', '"'):
        return parse_json_str(filter_json, allow_scalars=True)
    return filter_json


class WardrobeClient:
    def __init__(self, sock=None, pool=None, access_mode="read_write"):
        self._sock = sock
        self._pool = pool
        self._engine = None
        self._lock = Lock()
        self._pinned = {}
        self._access_mode = access_mode

    @classmethod
    def open(
        cls,
        connection_string,
        timeout=None,
        *,
        access_mode="read_write",
        tls=None,
        profile=None,
        pool=None,
    ):
        if access_mode not in ("read_write", "read_only"):
            raise ValueError("Invalid Wardrobe access mode. Expected read_only or read_write")
        kind, target = connection_target(connection_string)
        if tls is not None and profile is not None:
            raise ValueError("Specify one Wardrobe TLS configuration or certificate profile")
        if (tls is not None or profile is not None) and kind != "tcp":
            raise ValueError("Certificate profiles apply only to TCP Wardrobe connections")

        if kind == "local":
            from wardrobe_embedded._native import WardrobeEmbeddedEngine

            return cls._from_engine(
                WardrobeEmbeddedEngine.open(target, access_mode), access_mode
            )

        if profile is not None:
            tls = read_profile(profile)
        config = ClientPoolConfig.from_options(timeout, pool)
        return cls(
            pool=RemoteConnectionPool(kind, target, tls, config),
            access_mode=access_mode,
        )

    @classmethod
    def _from_engine(cls, engine, access_mode="read_write"):
        client = cls(None, access_mode=access_mode)
        client._engine = engine
        return client

    def access_mode(self):
        return self._access_mode

    def pool_config(self):
        if self._pool is None:
            return None
        return self._pool.config

    def close(self):
        with self._lock:
            engine, self._engine = self._engine, None
            sock, self._sock = self._sock, None
            pool, self._pool = self._pool, None
            self._pinned.clear()
            if engine is not None:
                engine.close()
            if sock is not None:
                sock.close()
            if pool is not None:
                pool.close()

    def __enter__(self):
        if self._engine is None and self._sock is None and self._pool is None:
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
                normalized = normalize_payload_input(command)
                return json.loads(
                    self._engine.execute_json(json.dumps(normalized, separators=(",", ":")))
                )
            if self._pool is None:
                raise RuntimeError("Wardrobe client is closed")
            normalized = normalize_payload_input(command)
            if self._access_mode == "read_only" and _command_requires_write(normalized):
                raise PermissionError(
                    "command requires ReadWrite access but the configured mode is ReadOnly"
                )
            if _contains_binary(normalized):
                raise NotImplementedError(
                    "Remote Wardrobe transport does not support native binary payloads"
                )
            return self._execute_pooled(normalized)

    def execute_json(self, command_json):
        return self.execute(parse_json_str(command_json, allow_scalars=False))

    def execute_bson(self, command_bson):
        if isinstance(command_bson, str):
            command_bson = command_bson.encode("utf-8")
        if not isinstance(command_bson, (bytes, bytearray, memoryview)):
            raise TypeError("command_bson must be bytes, bytearray, memoryview, or str")
        with self._lock:
            if self._engine is not None:
                return self._engine.execute_bson(command_bson)
            if self._pool is None:
                raise RuntimeError("Wardrobe client is closed")
            raise NotImplementedError(
                "Remote Wardrobe transport does not support native BSON execution"
            )

    def _execute_pooled(self, command):
        transaction_id = None
        begin = False
        finish = False
        if isinstance(command, dict):
            if "begin_transaction" in command:
                begin = True
            elif "execute_in_transaction" in command:
                transaction_id = command["execute_in_transaction"].get("transaction_id")
            elif "commit_transaction" in command:
                transaction_id = command["commit_transaction"].get("transaction_id")
                finish = True
            elif "rollback_transaction" in command:
                transaction_id = command["rollback_transaction"].get("transaction_id")
                finish = True

        pinned = self._pinned.pop(transaction_id, None) if transaction_id else None
        sock = pinned if pinned is not None else self._pool.acquire()
        healthy = True
        try:
            result = execute(sock, command)
        except RuntimeError:
            result = None
            raise
        except Exception:
            healthy = False
            raise
        finally:
            keep_pinned = healthy and (
                begin
                or (pinned is not None and not finish)
            )
            if begin and healthy:
                transaction = result.get("transaction") if isinstance(result, dict) else None
                started_id = (
                    transaction.get("transaction_id") if isinstance(transaction, dict) else None
                )
                if started_id:
                    self._pinned[started_id] = sock
                else:
                    self._pool.release(sock, True)
            elif keep_pinned:
                self._pinned[transaction_id] = sock
            else:
                self._pool.release(sock, healthy and sock.fileno() != -1)
        return result

    def upsert(self, payload, filter=None, options=None):
        result = self.execute(
            {
                "upsert": {
                    "payload": normalize_payload_input(payload),
                    "filter": normalize_filter(filter),
                    "options": normalize_options(options),
                }
            }
        )
        return command_result(result, "upsert")

    def upsert_json(self, payload_json, filter=None, options=None):
        return self.upsert(parse_json_str(payload_json, allow_scalars=False), filter, options)

    def read(self, filter=None, options=None):
        result = self.execute(
            {"read": {"filter": normalize_filter(filter), "options": normalize_options(options)}}
        )
        return command_result(result, "read")

    def read_json(self, filter_json=None, options=None):
        return self.read(_parse_optional_filter_json(filter_json), options)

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

    def delete_json(self, filter_json=None, options=None):
        return self.delete(_parse_optional_filter_json(filter_json), options)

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

    def inspect_json(self, filter_json=None, options=None):
        return self.inspect(_parse_optional_filter_json(filter_json), options)

    def count(self, filter=None, options=None):
        result = self.execute(
            {"count": {"filter": normalize_filter(filter), "options": normalize_options(options)}}
        )
        return command_result(result, "count")

    def count_json(self, filter_json=None, options=None):
        return self.count(_parse_optional_filter_json(filter_json), options)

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

    def batch(self, commands):
        if not isinstance(commands, (list, tuple)):
            raise TypeError("batch commands must be a list or tuple")
        return command_result(self.execute({"batch": {"commands": list(commands)}}), "batch")

    def begin_transaction(self, scope=None):
        body = {} if scope is None else {"scope": scope}
        result = command_result(self.execute({"begin_transaction": body}), "transaction")
        return WardrobeTransaction(self, result["transaction_id"])


class WardrobeTransaction:
    def __init__(self, client, transaction_id):
        self._client = client
        self.id = transaction_id
        self._finished = False

    @property
    def finished(self):
        return self._finished

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, traceback):
        if not self._finished:
            try:
                self.rollback()
            except Exception:
                pass
        return False

    def execute(self, command):
        return self._client.execute(
            {
                "execute_in_transaction": {
                    "transaction_id": self.id,
                    "command": normalize_payload_input(command),
                }
            }
        )

    def upsert(self, payload, filter=None, options=None):
        result = self.execute(
            {
                "upsert": {
                    "payload": normalize_payload_input(payload),
                    "filter": normalize_filter(filter),
                    "options": normalize_options(options),
                }
            }
        )
        return command_result(result, "upsert")

    def upsert_json(self, payload_json, filter=None, options=None):
        return self.upsert(parse_json_str(payload_json, allow_scalars=False), filter, options)

    def read(self, filter=None, options=None):
        result = self.execute(
            {"read": {"filter": normalize_filter(filter), "options": normalize_options(options)}}
        )
        return command_result(result, "read")

    def read_json(self, filter_json=None, options=None):
        return self.read(_parse_optional_filter_json(filter_json), options)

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

    def delete_json(self, filter_json=None, options=None):
        return self.delete(_parse_optional_filter_json(filter_json), options)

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

    def inspect_json(self, filter_json=None, options=None):
        return self.inspect(_parse_optional_filter_json(filter_json), options)

    def count(self, filter=None, options=None):
        result = self.execute(
            {"count": {"filter": normalize_filter(filter), "options": normalize_options(options)}}
        )
        return command_result(result, "count")

    def count_json(self, filter_json=None, options=None):
        return self.count(_parse_optional_filter_json(filter_json), options)

    def commit(self):
        self._finished = True
        return command_result(
            self._client.execute({"commit_transaction": {"transaction_id": self.id}}),
            "transaction",
        )

    def rollback(self):
        self._finished = True
        return command_result(
            self._client.execute({"rollback_transaction": {"transaction_id": self.id}}),
            "transaction",
        )
