import json

from wardrobe_client.model import (
    command_result,
    normalize_filter,
    normalize_options,
    normalize_order_direction,
    normalize_return_shape,
    relationship_request,
)


def encode_command(command):
    return json.dumps(command, separators=(",", ":"))


def decode_result(result_json):
    return json.loads(result_json)
