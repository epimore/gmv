"""Offline YOLOX Nano preparation. Requires onnx 1.14.1 and NumPy 1.24.4."""
import hashlib
import sys
from pathlib import Path

import numpy as np
import onnx
from onnx import TensorProto, helper, numpy_helper

# Megvii-BaseDetection/YOLOX release 0.1.1rc0, yolox_nano.onnx
source, destination = map(Path, sys.argv[1:])
data = source.read_bytes()
if hashlib.sha256(data).hexdigest() != "c789161ed43c8269fcd4e67c67eeeb4e80c622da2eb296a20bc6007bd18a0b7d":
    raise ValueError("unexpected pretrained YOLOX Nano artifact")
model = onnx.load_from_string(data)
graph = model.graph


def const(name, values, dtype=np.int64):
    graph.initializer.append(numpy_helper.from_array(np.asarray(values, dtype), name))
    return name


def op(kind, name, *inputs, **attributes):
    graph.node.append(helper.make_node(kind, list(inputs), [name], **attributes))
    return name


# AVAI supplies RGB, the original graph expects BGR.
graph.input[0].name = "rgb"
graph.node.insert(0, helper.make_node("Gather", ["rgb", const("bgr", [2, 1, 0])], ["images"], axis=1))
grid = [(x, y, stride) for stride in (8, 16, 32)
        for y in range(416 // stride) for x in range(416 // stride)]
stride = const("scale_xy", [[s / 416] for _, _, s in grid], np.float32)
offset = const("grid_xy", [[x, y] for x, y, _ in grid], np.float32)
xy = op("Gather", "xy", "output", const("xy_idx", [0, 1]), axis=2)
wh = op("Gather", "wh", "output", const("wh_idx", [2, 3]), axis=2)
center = op("Mul", "center", op("Add", "shifted", xy, offset), stride)
half = op("Mul", "half", op("Exp", "size", wh),
          op("Mul", "half_stride", stride, const("factor", [0.5], np.float32)))
lo = op("Sub", "lo", center, half)
hi = op("Add", "hi", center, half)
# COCO car, motorcycle, bus, truck. Combine objectness and class confidence.
obj = op("Gather", "objectness", "output", const("obj_idx", [4]), axis=2)
cls = op("Gather", "classes", "output", const("cls_idx", [7, 8, 10, 12]), axis=2)
scores = op("Mul", "scores", obj, cls)
best = op("ReduceMax", "best", scores, axes=[2], keepdims=1)
label = op("Cast", "label", op("ArgMax", "which", scores, axis=2), to=TensorProto.FLOAT)
rows = op("Concat", "rows", lo, hi, best, label, axis=2)
flat = op("Squeeze", "flat", rows, axes=[0])
ranks = op("Squeeze", "ranks", best, axes=[2])
graph.node.append(helper.make_node("TopK", [ranks, const("k", [300])], ["top", "indices"], axis=1))
op("Gather", "vehicles", flat, "indices", axis=0)
graph.output[0].CopyFrom(helper.make_tensor_value_info("vehicles", TensorProto.FLOAT, [1, 300, 6]))
onnx.checker.check_model(model)
destination.write_bytes(model.SerializeToString())
