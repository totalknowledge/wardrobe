import base64
import json
import math
import struct

SUPPORTED_OPERATIONS = (
    "read",
    "upsert",
    "delete",
    "inspect",
    "count",
    "compact",
    "create",
    "alter",
    "drop",
    "backup",
    "restore",
    "grant",
    "revoke",
    "status",
)


def _is_binary_input(value):
    return isinstance(value, (bytes, bytearray, memoryview))


def _to_bytes(value):
    if isinstance(value, bytes):
        return value
    if isinstance(value, (bytearray, memoryview)):
        return bytes(value)
    if isinstance(value, str):
        return value.encode("utf-8")
    raise TypeError("Expected bytes, bytearray, memoryview, or str")


def _read_bson_cstring(data, offset, end):
    nul = data.find(b"\x00", offset, end)
    if nul == -1:
        raise ValueError("unterminated BSON cstring")
    return data[offset:nul].decode("utf-8"), nul + 1


def _read_bson_document(data, start, limit, *, as_array=False):
    if start + 5 > limit:
        raise ValueError("truncated BSON document")
    (doc_len,) = struct.unpack_from("<i", data, start)
    end = start + doc_len
    if doc_len < 5 or end > limit or data[end - 1] != 0x00:
        raise ValueError("invalid BSON document length")

    offset = start + 4
    result = [] if as_array else {}
    expected_index = 0

    while offset < end - 1:
        elem_type = data[offset]
        offset += 1
        key, offset = _read_bson_cstring(data, offset, end - 1)

        if elem_type == 0x01:
            if offset + 8 > end - 1:
                raise ValueError("truncated BSON double")
            (value,) = struct.unpack_from("<d", data, offset)
            if not math.isfinite(value):
                raise ValueError("non-finite BSON double")
            offset += 8
        elif elem_type == 0x02:
            if offset + 4 > end - 1:
                raise ValueError("truncated BSON string")
            (str_len,) = struct.unpack_from("<i", data, offset)
            offset += 4
            if str_len < 1 or offset + str_len > end - 1 or data[offset + str_len - 1] != 0x00:
                raise ValueError("invalid BSON string")
            value = data[offset : offset + str_len - 1].decode("utf-8")
            offset += str_len
        elif elem_type == 0x03:
            value, offset = _read_bson_document(data, offset, end - 1, as_array=False)
        elif elem_type == 0x04:
            value, offset = _read_bson_document(data, offset, end - 1, as_array=True)
        elif elem_type == 0x05:
            if offset + 5 > end - 1:
                raise ValueError("truncated BSON binary")
            (bin_len,) = struct.unpack_from("<i", data, offset)
            offset += 4
            subtype = data[offset]
            offset += 1
            if bin_len < 0 or offset + bin_len > end - 1:
                raise ValueError("invalid BSON binary")
            raw = data[offset : offset + bin_len]
            offset += bin_len
            value = {
                "$binary": {
                    "base64": base64.b64encode(raw).decode("ascii"),
                    "subType": f"{subtype:02x}",
                }
            }
        elif elem_type == 0x08:
            if offset + 1 > end - 1:
                raise ValueError("truncated BSON boolean")
            raw = data[offset]
            if raw not in (0, 1):
                raise ValueError("invalid BSON boolean")
            value = raw == 1
            offset += 1
        elif elem_type == 0x0A:
            value = None
        elif elem_type == 0x10:
            if offset + 4 > end - 1:
                raise ValueError("truncated BSON int32")
            (value,) = struct.unpack_from("<i", data, offset)
            offset += 4
        elif elem_type == 0x12:
            if offset + 8 > end - 1:
                raise ValueError("truncated BSON int64")
            (value,) = struct.unpack_from("<q", data, offset)
            offset += 8
        else:
            raise ValueError(f"unsupported BSON element type 0x{elem_type:02x}")

        if as_array:
            if key != str(expected_index):
                raise ValueError("invalid BSON array index")
            result.append(value)
            expected_index += 1
        else:
            result[key] = value

    if offset != end - 1 or data[offset] != 0x00:
        raise ValueError("missing BSON document terminator")
    return result, end


def _try_decode_bson_document(data):
    if len(data) < 5:
        return False, None
    (declared_len,) = struct.unpack_from("<i", data, 0)
    if declared_len < 5 or declared_len != len(data) or data[-1] != 0x00:
        return False, None
    try:
        doc, next_offset = _read_bson_document(data, 0, len(data), as_array=False)
    except (ValueError, UnicodeDecodeError, struct.error):
        return False, None
    if next_offset != len(data):
        return False, None
    return True, doc


def _strip_utf8_bom_and_whitespace(data):
    if data.startswith(b"\xef\xbb\xbf"):
        data = data[3:]
    idx = 0
    while idx < len(data) and data[idx] in (0x20, 0x09, 0x0A, 0x0D):
        idx += 1
    return data[idx:]


def _starts_with_allowed_json_token(first_byte, allow_scalars):
    if first_byte in (0x7B, 0x5B):
        return True
    if not allow_scalars:
        return False
    return (
        first_byte in (0x22, 0x2D, 0x74, 0x66, 0x6E)
        or (0x30 <= first_byte <= 0x39)
    )


def _normalize_extended_json_value(value):
    if isinstance(value, list):
        return [_normalize_extended_json_value(item) for item in value]
    if isinstance(value, dict):
        if len(value) == 1:
            if "$numberInt" in value and isinstance(value["$numberInt"], str):
                parsed = int(value["$numberInt"])
                if parsed < -2147483648 or parsed > 2147483647:
                    raise ValueError(f"Invalid Extended JSON $numberInt '{value['$numberInt']}'")
                return parsed
            if "$numberLong" in value and isinstance(value["$numberLong"], str):
                parsed = int(value["$numberLong"])
                if parsed < -(1 << 63) or parsed > (1 << 63) - 1:
                    raise ValueError(f"Invalid Extended JSON $numberLong '{value['$numberLong']}'")
                return parsed
            if "$numberDouble" in value and isinstance(value["$numberDouble"], str):
                parsed = float(value["$numberDouble"])
                if not math.isfinite(parsed):
                    raise ValueError("Non-finite floating-point value is not supported")
                return parsed
            if "$binary" in value:
                return value
        return {k: _normalize_extended_json_value(v) for k, v in value.items()}
    return value


def _normalize_bytes_input(raw, *, allow_scalars):
    data = _to_bytes(raw)
    ok, doc = _try_decode_bson_document(data)
    if ok:
        return doc
    trimmed = _strip_utf8_bom_and_whitespace(data)
    if not trimmed:
        raise ValueError("Invalid BSON or JSON payload: input is empty")
    if not _starts_with_allowed_json_token(trimmed[0], allow_scalars):
        raise ValueError("Invalid BSON or JSON payload: expected a BSON document or UTF-8 JSON")
    try:
        text = trimmed.decode("utf-8")
    except UnicodeDecodeError as error:
        raise ValueError(f"Invalid BSON or JSON payload: invalid UTF-8: {error}") from error
    try:
        return _normalize_extended_json_value(json.loads(text))
    except (json.JSONDecodeError, ValueError) as error:
        raise ValueError(f"Invalid BSON or JSON payload: {error}") from error


def normalize_payload_input(payload):
    if _is_binary_input(payload) or isinstance(payload, str):
        return _normalize_bytes_input(payload, allow_scalars=False)
    return payload


def normalize_filter_bytes(raw):
    return _normalize_bytes_input(raw, allow_scalars=True)


def parse_json_str(raw, *, allow_scalars=False):
    if not isinstance(raw, str):
        raise TypeError("Expected UTF-8 JSON string")
    trimmed = _strip_utf8_bom_and_whitespace(raw.encode("utf-8"))
    if not trimmed:
        raise ValueError("Invalid JSON payload: input is empty")
    if not _starts_with_allowed_json_token(trimmed[0], allow_scalars):
        raise ValueError("Invalid JSON payload: expected JSON object or array")
    return _normalize_extended_json_value(json.loads(trimmed.decode("utf-8")))


def _starts_with_json_container(text):
    trimmed = _strip_utf8_bom_and_whitespace(text.encode("utf-8"))
    return bool(trimmed) and trimmed[0] in (0x7B, 0x5B)


def relationship_request(drawer_name, field_name, target_drawer):
    return {
        "SchemaRule": {
            "drawer_name": drawer_name,
            "action": "add",
            "kind": "relationship",
            "field_name": field_name,
            "payload": {"type": "M:1", "target_drawer": target_drawer},
        }
    }


def normalize_filter(filter_value=None):
    if filter_value is None:
        return "None"

    if _is_binary_input(filter_value):
        return normalize_filter(normalize_filter_bytes(filter_value))

    if isinstance(filter_value, str):
        if filter_value == "None":
            return "None"
        if _starts_with_json_container(filter_value):
            return normalize_filter(normalize_filter_bytes(filter_value))
        if filter_value.startswith("@"):
            if ":" in filter_value:
                return {"Pointer": filter_value}
            return {"Drawer": filter_value[1:]}
        return {"Drawer": filter_value}

    if isinstance(filter_value, list):
        return {"Many": [normalize_filter(item) for item in filter_value]}

    if isinstance(filter_value, dict):
        if not filter_value:
            return "None"
        if len(filter_value) == 1:
            key = next(iter(filter_value))
            if key in ("Drawer", "Pointer", "Query"):
                return filter_value
            if key == "Many" and isinstance(filter_value["Many"], list):
                return {"Many": [normalize_filter(item) for item in filter_value["Many"]]}
        if isinstance(filter_value.get("_id"), str):
            return normalize_filter(filter_value["_id"])
        if "drawer" in filter_value:
            return {"Drawer": filter_value["drawer"]}
        if "pointer" in filter_value:
            return {"Pointer": filter_value["pointer"]}
        if "query" in filter_value:
            return {"Query": filter_value["query"]}
        return {"Query": filter_value}

    return {"Query": filter_value}


def normalize_options(options=None):
    if options is None:
        return {}
    if _is_binary_input(options) or isinstance(options, str):
        options = normalize_payload_input(options)

    return {
        "multi": options.get("multi"),
        "atomic": options.get("atomic"),
        "create_if_missing": options.get("create_if_missing", options.get("createIfMissing")),
        "return_shape": normalize_return_shape(
            options.get("return_shape", options.get("returnShape"))
        ),
        "hydrate": options.get("hydrate"),
        "exclude_hydration": options.get("exclude_hydration", options.get("excludeHydration")),
        "projection": options.get("projection", options.get("select", options.get("fields"))),
        "limit": options.get("limit"),
        "offset": options.get("offset"),
        "order_by": options.get("order_by", options.get("orderBy")),
        "order_direction": normalize_order_direction(
            options.get("order_direction", options.get("orderDirection"))
        ),
        "cursor": options.get("cursor"),
        "page": options.get("page"),
        "page_size": options.get("page_size", options.get("pageSize")),
        "include_diagnostics": options.get(
            "include_diagnostics", options.get("includeDiagnostics")
        ),
    }


def normalize_return_shape(return_shape):
    if not isinstance(return_shape, str):
        return return_shape
    return {
        "default": "Default",
        "records": "Records",
        "record": "Record",
        "pointers": "Pointers",
        "exists": "Exists",
        "diagnostics": "Diagnostics",
    }.get(return_shape.lower(), return_shape)


def normalize_order_direction(order_direction):
    if not isinstance(order_direction, str):
        return order_direction
    return {
        "asc": "Ascending",
        "ascending": "Ascending",
        "desc": "Descending",
        "descending": "Descending",
    }.get(order_direction.lower(), order_direction)


def command_result(result, key):
    if key not in result:
        raise ValueError(f"Expected Wardrobe command result '{key}', got {result!r}")
    return result[key]
