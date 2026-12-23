"""Generate the 4-frame temporal-difference test model with Python 3."""

from pathlib import Path
import struct


def varint(value):
    result = bytearray()
    while value >= 128:
        result.append((value & 127) | 128)
        value >>= 7
    result.append(value)
    return bytes(result)


def integer(field, value):
    return varint(field << 3) + varint(value)


def message(field, content):
    if isinstance(content, str):
        content = content.encode("ascii")
    return varint((field << 3) | 2) + varint(len(content)) + content


def tensor_type(name, shape):
    dimensions = b"".join(message(1, integer(1, dim)) for dim in shape)
    tensor = integer(1, 1) + message(2, dimensions)
    return message(1, name) + message(2, message(1, tensor))


def node(operation, inputs, output):
    return (
        b"".join(message(1, name) for name in inputs)
        + message(2, output)
        + message(4, operation)
    )


weights = [-3, 0, 0, -1, 0, 0, 1, 0, 0, 3, 0, 0]
initializer = (
    integer(1, 12) + integer(1, 1) + integer(2, 1)
    + message(8, "weights") + message(9, struct.pack("<12f", *weights))
)
graph = (
    message(1, node("Flatten", ["input"], "window"))
    + message(1, node("MatMul", ["window", "weights"], "output"))
    + message(2, "gmv-temporal-difference")
    + message(5, initializer)
    + message(11, tensor_type("input", [1, 4, 3, 1, 1]))
    + message(12, tensor_type("output", [1, 1]))
)
model = integer(1, 10) + message(2, "epimore-gmv") + message(7, graph) + message(8, integer(2, 13))
Path(__file__).with_name("temporal-difference.onnx").write_bytes(model)
