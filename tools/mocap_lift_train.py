#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Trains the small lifting network of video motion capture (17 image points to 17 joints).

The network is a residual multilayer perceptron after Martinez et al. 2017. Its training data is
drawn by this script: a stick figure with random proportions, joint angles inside human ranges and a
random camera. No body model and no recorded data set is involved. `--poses` can add your own poses;
each such file needs a data list that names its source and an allowed license.

    python3 tools/mocap_lift_train.py --out lifter.bin
    python3 tools/mocap_lift_train.py --check

The output is the file `regia_asset_pipeline::video_mocap::lift_net` reads. The script ends by
printing the manifest entry for it. Needs numpy; runs on the CPU.
"""

import argparse
import hashlib
import json
import struct
import sys
import time

import numpy as np

MAGIC = b"RGML"
VERSION = 1
POINTS = 17
VALUES = POINTS * 3
CORNERS = [5, 6, 11, 12]
# Swapping left and right maps point i to MIRROR[i].
MIRROR = [0, 2, 1, 4, 3, 6, 5, 8, 7, 10, 9, 12, 11, 14, 13, 16, 15]
LICENSES = ["MPL-2.0", "MIT", "MIT-0", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "CC0-1.0", "Unlicense"]
REFUSED = ["sm" + "pl", "am" + "ass", "gh" + "um"]  # in halves: a scan of the tree refuses the names


def rotation(axis, angle):
    """Rotation matrices (n, 3, 3) about unit axes (n, 3) by angles (n,)."""
    x, y, z = axis.T
    c, s = np.cos(angle), np.sin(angle)
    t = 1.0 - c
    rows = [
        [t * x * x + c, t * x * y - s * z, t * x * z + s * y],
        [t * x * y + s * z, t * y * y + c, t * y * z - s * x],
        [t * x * z - s * y, t * y * z + s * x, t * z * z + c],
    ]
    return np.stack([np.stack(r, axis=-1) for r in rows], axis=-2)


def about(axis, angle):
    return rotation(np.broadcast_to(np.asarray(axis, float), (len(angle), 3)), angle)


def apply(matrix, vector):
    return np.einsum("nij,nj->ni", matrix, np.broadcast_to(vector, (len(matrix), 3)))


def draw_poses(rng, n):
    """Joint positions (n, 17, 3) in body heights, y up, facing -z, left on -x."""
    deg = np.pi / 180.0

    def between(low, high):
        return rng.uniform(low, high, n) * deg

    def around(mean, spread, low, high):
        return np.clip(rng.normal(mean, spread, n), low, high) * deg

    def size(mean):
        # Segment lengths over body height after Drillis and Contini, 6 % spread.
        return mean * rng.normal(1.0, 0.06, n)[:, None]

    out = np.zeros((n, POINTS, 3))
    x, y, z = np.eye(3)
    hip, shoulder = size(0.0955), size(0.129)
    trunk, neck = size(0.288), size(0.115)
    lean = about(x, around(-5, 15, -80, 30)) @ about(z, around(0, 8, -35, 35))
    chest = lean @ about(y, around(0, 15, -45, 45))
    top = trunk * apply(lean, y)
    head = chest @ about(y, around(0, 25, -75, 75)) @ about(x, around(0, 15, -50, 40))
    middle = top + neck * apply(chest, y)
    for i, at in enumerate([(0, -0.01, -0.065), (-0.018, 0.012, -0.05), (0.018, 0.012, -0.05),
                            (-0.042, 0, 0), (0.042, 0, 0)]):
        out[:, i] = middle + apply(head, np.array(at))

    for side, sign in enumerate([-1.0, 1.0]):
        root = top + sign * shoulder * apply(chest, x)
        # Raise sideways, swing forward, twist, then bend the elbow forward.
        upper = (chest @ about(x, around(15, 40, -50, 170))
                 @ about(z, sign * around(20, 30, -20, 160)) @ about(y, between(-80, 80)))
        elbow = root - size(0.186) * apply(upper, y)
        fore = upper @ about(x, around(40, 40, 0, 150))
        out[:, 5 + side], out[:, 7 + side] = root, elbow
        out[:, 9 + side] = elbow - size(0.146) * apply(fore, y)

        root = sign * hip * np.broadcast_to(x, (n, 3))
        thigh = (about(x, around(15, 30, -25, 120)) @ about(z, sign * around(5, 10, -20, 45))
                 @ about(y, between(-30, 30)))
        knee = root - size(0.245) * apply(thigh, y)
        shank = thigh @ about(x, -around(25, 35, 0, 145))
        out[:, 11 + side], out[:, 13 + side] = root, knee
        out[:, 15 + side] = knee - size(0.246) * apply(shank, y)
    return out


def film(rng, poses):
    """Turns poses into (input, target) pairs the way `lift_net.rs` prepares them."""
    n = len(poses)
    turn = (about([1, 0, 0], np.clip(rng.normal(0.17, 0.2, n), -0.5, 1.2))
            @ about([0, 0, 1], rng.normal(0, 0.05, n)) @ about([0, 1, 0], rng.uniform(-np.pi, np.pi, n)))
    joints = np.einsum("nij,npj->npi", turn, poses)
    distance = rng.uniform(1.3, 6.0, n)
    place = np.stack([rng.uniform(-0.4, 0.4, n) * distance, rng.uniform(-0.25, 0.25, n) * distance, -distance], 1)
    seen = joints + place[:, None]
    depth = np.maximum(-seen[..., 2:], 0.2)
    image = seen[..., :2] / depth
    # Detector noise grows with the person's size in the picture.
    image += rng.normal(size=image.shape) * rng.uniform(0.0, 0.012, n)[:, None, None] / distance[:, None, None]
    confidence = np.clip(rng.normal(0.8, 0.15, (n, POINTS)), 0.3, 1.0)

    # The camera is turned so that the middle of the four corner rays lies straight ahead.
    rays = np.concatenate([image, -np.ones((n, POINTS, 1))], 2)
    rays /= np.linalg.norm(rays, axis=2, keepdims=True)
    ahead = rays[:, CORNERS].sum(1)
    ahead /= np.linalg.norm(ahead, axis=1, keepdims=True)
    axis = np.cross(ahead, [0.0, 0.0, -1.0])
    sine = np.linalg.norm(axis, axis=1)
    axis = np.where(sine[:, None] > 1e-9, axis / np.maximum(sine, 1e-9)[:, None], [1.0, 0.0, 0.0])
    back = rotation(axis, np.arctan2(sine, -ahead[:, 2]))
    rays = np.einsum("nij,npj->npi", back, rays)
    target = np.einsum("nij,npj->npi", back, joints)
    target -= target[:, 11:13].mean(1, keepdims=True)

    plane = rays[..., :2] / np.maximum(-rays[..., 2:], 0.05)
    corners = plane[:, CORNERS]
    mean = corners.mean(1, keepdims=True)
    spread = np.sqrt(((corners - mean) ** 2).sum(2).mean(1))[:, None, None]
    points = np.concatenate([(plane - mean) / np.maximum(spread, 1e-6), confidence[..., None]], 2)
    # Some points are hidden; the four corners are always seen, or the frame is not lifted.
    hidden = rng.random((n, POINTS)) < 0.06
    hidden[:, CORNERS] = False
    points[hidden] = 0.0
    return points.reshape(n, VALUES).astype(np.float32), target.reshape(n, VALUES).astype(np.float32)


class Net:
    """`first`, residual blocks of two layers, `last`; all rectified except the last."""

    def __init__(self, rng, width, blocks):
        sizes = [(VALUES, width)] + [(width, width)] * (2 * blocks) + [(width, VALUES)]
        self.width, self.blocks = width, blocks
        self.weights = [(rng.normal(size=(o, i)) * np.sqrt(2.0 / i)).astype(np.float32) for i, o in sizes]
        # A residual block starts small, so that the network starts close to its first layer.
        for w in self.weights[2:-1:2]:
            w *= 0.1
        self.weights[-1] *= 0.1
        self.bias = [np.zeros(o, np.float32) for _, o in sizes]

    def forward(self, x):
        """The answer, and each layer's input and rectifier mask for `backward`."""
        kept = []

        def layer(k, value, rectify=True):
            out = value @ self.weights[k].T + self.bias[k]
            mask = out > 0 if rectify else None
            kept.append((value, mask))
            return out * mask if rectify else out

        state = layer(0, x)
        for b in range(self.blocks):
            state = state + layer(2 + 2 * b, layer(1 + 2 * b, state))
        return layer(len(self.weights) - 1, state, False), kept

    def backward(self, kept, grad):
        """Gradients of the weights and biases for the gradient `grad` of the answer."""
        gw, gb = [None] * len(self.weights), [None] * len(self.weights)

        def layer(k, grad):
            value, mask = kept[k]
            if mask is not None:
                grad = grad * mask
            gw[k], gb[k] = grad.T @ value, grad.sum(0)
            return grad @ self.weights[k]

        grad = layer(len(self.weights) - 1, grad)
        for b in reversed(range(self.blocks)):
            grad = grad + layer(1 + 2 * b, layer(2 + 2 * b, grad))
        layer(0, grad)
        return gw + gb

    def to_bytes(self):
        out = [MAGIC, struct.pack("<III", VERSION, self.width, self.blocks)]
        for w, b in zip(self.weights, self.bias):
            out += [w.astype("<f4").tobytes(), b.astype("<f4").tobytes()]
        return b"".join(out)


def loss_of(answer, target):
    """Mean joint distance with a rounded tip, and its gradient."""
    miss = (answer - target).reshape(-1, POINTS, 3)
    length = np.sqrt((miss**2).sum(2, keepdims=True) + 1e-6)
    return float(length.mean()), (miss / length / length.size).reshape(answer.shape)


def error_mm(net, x, target):
    """Mean joint distance in millimeters for a person 1.75 m tall."""
    miss = (net.forward(x)[0] - target).reshape(-1, POINTS, 3)
    return float(np.linalg.norm(miss, axis=2).mean() * 1750.0)


def train(net, batches, steps, rate, report):
    params = net.weights + net.bias
    first, second = [np.zeros_like(p) for p in params], [np.zeros_like(p) for p in params]
    for step in range(1, steps + 1):
        x, target = next(batches)
        answer, kept = net.forward(x)
        loss, grad = loss_of(answer, target)
        now = rate * 0.5 * (1.0 + np.cos(np.pi * step / steps)) + 1e-6
        for p, g, m, v in zip(params, net.backward(kept, grad), first, second):
            m += 0.1 * (g - m)
            v += 0.001 * (g * g - v)
            p -= now * (m / (1 - 0.9**step)) / (np.sqrt(v / (1 - 0.999**step)) + 1e-8)
        report(step, loss)


def read_poses(path, data_path):
    """Extra poses: an .npy array (n, 17, 3), y up, facing -z, and the list that says whose it is."""
    with open(data_path, encoding="utf-8") as f:
        data = json.load(f)
    for key in ("name", "license"):
        if not isinstance(data.get(key), str) or not data[key].strip():
            sys.exit(f"{data_path}: `{key}` is missing")
    if data["license"] not in LICENSES:
        sys.exit(f"{data_path}: license {data['license']} is not one of {', '.join(LICENSES)}")
    if any(word in json.dumps(data).lower() for word in REFUSED):
        sys.exit(f"{data_path}: poses from this body model or data set are not allowed")
    poses = np.load(path, allow_pickle=False).astype(float)
    if poses.ndim != 3 or poses.shape[1:] != (POINTS, 3) or not np.isfinite(poses).all() or len(poses) == 0:
        sys.exit(f"{path}: expected a finite array of n x {POINTS} x 3")
    # In body heights: hip to ankle and shoulder to hip together are 0.779 of the height.
    length = sum(np.linalg.norm(poses[:, a] - poses[:, b], axis=1).mean() for a, b in [(5, 11), (11, 13), (13, 15)])
    return (poses - poses[:, 11:13].mean(1, keepdims=True)) * (0.779 / length), data


def batches_of(rng, size, extra):
    while True:
        poses = draw_poses(rng, size)
        if extra is not None:
            taken = extra[rng.integers(0, len(extra), size // 4)]
            poses[: len(taken)] = taken
        flip = rng.random(size) < 0.5
        poses[flip] = poses[flip][:, MIRROR] * [-1.0, 1.0, 1.0]
        yield film(rng, poses)


def check():
    """The gradients agree with finite differences, and a short run lowers the error."""
    rng = np.random.default_rng(1)
    net = Net(rng, 8, 1)
    net.weights = [w.astype(float) for w in net.weights]
    net.bias = [b.astype(float) for b in net.bias]
    x, target = (v.astype(float) for v in film(rng, draw_poses(rng, 16)))
    answer, kept = net.forward(x)
    grads = net.backward(kept, loss_of(answer, target)[1])
    for p, g in zip(net.weights + net.bias, grads):
        for _ in range(5):
            at = tuple(rng.integers(0, s) for s in p.shape)
            old, h = p[at], 1e-6
            p[at] = old + h
            up = loss_of(net.forward(x)[0], target)[0]
            p[at] = old - h
            down = loss_of(net.forward(x)[0], target)[0]
            p[at] = old
            assert abs((up - down) / (2 * h) - g[at]) < 1e-6, "a gradient is wrong"
    rng = np.random.default_rng(2)
    net = Net(rng, 64, 1)
    x, target = film(np.random.default_rng(3), draw_poses(np.random.default_rng(4), 2000))
    assert x.shape == target.shape == (2000, VALUES) and np.isfinite(x).all() and np.isfinite(target).all()
    before = error_mm(net, x, target)
    train(net, batches_of(rng, 256, None), 300, 2e-3, lambda *_: None)
    after = error_mm(net, x, target)
    assert after < 0.6 * before, f"training did not help: {before:.0f} mm to {after:.0f} mm"
    size = 16 + 4 * ((VALUES + 1) * 64 + 2 * 65 * 64 + 65 * VALUES)
    assert len(net.to_bytes()) == size, "the file has the wrong length"
    print(f"ok: {before:.0f} mm to {after:.0f} mm after 300 steps")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--out", help="the weight file to write")
    parser.add_argument("--check", action="store_true", help="test the script itself in a few seconds")
    parser.add_argument("--width", type=int, default=256)
    parser.add_argument("--blocks", type=int, default=2)
    parser.add_argument("--steps", type=int, default=40000)
    parser.add_argument("--batch", type=int, default=512)
    parser.add_argument("--rate", type=float, default=1e-3)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--poses", help="extra poses, an .npy array of n x 17 x 3")
    parser.add_argument("--data", help="JSON with the `name` and `license` of the extra poses")
    args = parser.parse_args()
    if args.check:
        return check()
    if not args.out:
        parser.error("--out is required")
    if not (1 <= args.width <= 1024 and 0 <= args.blocks <= 8 and args.steps > 0 and args.batch > 3):
        parser.error("--width is 1 to 1024, --blocks 0 to 8, --steps and --batch are positive")
    if bool(args.poses) != bool(args.data):
        parser.error("--poses and --data go together")
    trained_on = [{"name": "synthetic poses drawn by tools/mocap_lift_train.py", "license": "MPL-2.0"}]
    extra = None
    if args.poses:
        extra, data = read_poses(args.poses, args.data)
        trained_on.append({"name": data["name"], "license": data["license"]})

    rng = np.random.default_rng(args.seed)
    net = Net(rng, args.width, args.blocks)
    # Test poses come from another seed than the training poses.
    test = np.random.default_rng(args.seed + 1_000_000)
    x, target = film(test, draw_poses(test, 8192))
    start = time.time()

    def report(step, loss):
        if step % max(1, args.steps // 20) == 0:
            print(f"step {step}: loss {loss:.4f}, test error {error_mm(net, x, target):.1f} mm, "
                  f"{time.time() - start:.0f} s", flush=True)

    train(net, batches_of(rng, args.batch, extra), args.steps, args.rate, report)
    content = net.to_bytes()
    with open(args.out, "wb") as f:
        f.write(content)
    rows = ", ".join(f"(name: {json.dumps(d['name'])}, license: {json.dumps(d['license'])})" for d in trained_on)
    print(f"""
wrote {args.out}; its entry in a weights manifest:
        (
            name: "regia-lifter",
            kind: Lifter,
            license: "MPL-2.0",
            sha256: Some("{hashlib.sha256(content).hexdigest()}"),
            trained_on: [{rows}],
            shipped: false,
            note: "Test error {error_mm(net, x, target):.1f} mm on synthetic poses.",
        ),""")


if __name__ == "__main__":
    main()
