#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fetches what the player's TensorRT path needs besides the plugin.

- vsmlrt.py, vs-mlrt's Python front end (GPL-3.0), at the commit the plugin
  is built from;
- the networks, from vs-mlrt's model releases: RIFE 4.26 and 4.25 lite for
  frame generation (MIT, Practical-RIFE), Real-ESRGAN AnimeVideo v3 ×2 for
  upscaling (BSD-3-Clause, Real-ESRGAN).

The networks are converted to fp16 here, keeping fp32 inputs and outputs.
TensorRT-RTX runs a network at the precision it is written in, and vsmlrt
would otherwise convert it on the user's machine, which takes the `onnx`
Python package there; done once at build time, the player needs nothing but
VapourSynth.

Two of vsmlrt's own habits are corrected here as well: it trusts any engine
file over a kilobyte, which a build killed halfway also is, and it lets two
processes build the same engine over each other. See `patch_engine_cache`.

Needs Python with `onnx` and `onnxconverter-common`, and `7z`.

    packaging/mlrt/prepare-models.py target/mlrt
"""

import hashlib
import pathlib
import subprocess
import sys
import tempfile
import urllib.request
import warnings

VS_MLRT_COMMIT = "44033da39922b7abebd9b680cd0cd42a9b6ca6de"
RELEASES = "https://github.com/AmusementClub/vs-mlrt/releases/download"
RIFE_WARP_STAMP = "models/rife/.split-warp"

# (release tag, archive, the file inside it, under models/)
MODELS = [
    ("external-models", "rife_v4.26.7z", "rife/rife_v4.26.onnx"),
    ("external-models", "rife_v4.25_lite.7z", "rife/rife_v4.25_lite.onnx"),
    ("model-20211209", "RealESRGANv2_v1.7z", "RealESRGANv2/RealESRGANv2-animevideo-xsx2.onnx"),
]

LICENSES = {
    "LICENSE-vs-mlrt": f"https://raw.githubusercontent.com/AmusementClub/vs-mlrt/{VS_MLRT_COMMIT}/LICENSE",
    "LICENSE-RIFE": "https://raw.githubusercontent.com/hzwer/Practical-RIFE/bbfd2ea90910789a860ea3e2b32a240cd577b75e/LICENSE",
    "LICENSE-Real-ESRGAN": "https://raw.githubusercontent.com/xinntao/Real-ESRGAN/a4abfb2979a7bbff3f69f58f58ae324608821e27/LICENSE",
}


def fetch(url: str, path: pathlib.Path) -> None:
    manifest = pathlib.Path(__file__).resolve().parents[1] / "sources.sha256"
    expected = [digest for digest, name in
                (line.split() for line in manifest.read_text().splitlines())
                if name == path.name]
    if len(expected) != 1:
        raise SystemExit(f"Missing or ambiguous checksum: {path.name}")
    with tempfile.TemporaryDirectory(dir=path.parent) as tmp:
        partial = pathlib.Path(tmp) / path.name
        digest = hashlib.sha256()
        with urllib.request.urlopen(url, timeout=120) as response, partial.open("wb") as out:
            for block in iter(lambda: response.read(1024 * 1024), b""):
                digest.update(block)
                out.write(block)
        if digest.hexdigest() != expected[0]:
            raise SystemExit(f"Checksum mismatch: {path.name}")
        partial.replace(path)


def patch_vsmlrt(path: pathlib.Path) -> None:
    """Lets an fp16 network be built as it is, without converting it.

    vsmlrt expects every TensorRT-RTX network to be fp32 and converts one
    itself when asked for fp16. The AnimeJaNai network the player fetches is
    fp16 already, with fp16 inputs and outputs, and its author publishes no
    fp32 copy. The conversion would need the `onnx` package on the viewer's
    machine; the plugin builds the network as it stands if the guard is
    lifted, which is what TensorRT-RTX does best anyway.
    """
    old = (
        "    elif fp16_io:\n"
        "        raise ValueError('tensorrt_rtx: \"fp16\" must be True.')"
    )
    new = (
        "    elif fp16_io:\n"
        "        # AniRust: the network is fp16 already; only its I/O\n"
        "        # formats need saying. No conversion, no onnx at run time.\n"
        "        pass"
    )
    text = path.read_text(encoding="utf-8")
    if old not in text:
        raise SystemExit(f"{path} has no fp16 guard to patch")
    path.write_text(text.replace(old, new), encoding="utf-8")


def replace_once(text: str, old: str, new: str, what: str) -> str:
    """Replace an anchor once, or stop: a moved anchor is a silent bug."""
    count = text.count(old)
    if count != 1:
        raise SystemExit(f"vsmlrt.py: expected one {what}, found {count}")
    return text.replace(old, new)


def patch_engine_cache(path: pathlib.Path) -> None:
    """Makes an engine appear whole or not at all, and builds it only once.

    vsmlrt decides an engine is usable when the file is readable and over a
    kilobyte. A build the user cut short -- closing the player while the
    first frame of a new size is compiling, a crash, a power cut -- leaves
    exactly such a file, and every later run trusts it: the plugin then
    fails with "invalid engine: malformed engine", and deleting the cache by
    hand is the only way out. Two processes (playback and an offline job, or
    two players) can also compile the same size at once and write over each
    other.

    A TensorRT-RTX engine is a "vtrt" container whose header states its own
    size, so a short file is detectable without loading it. Builds go to a
    file of this process's own, under an exclusive lock, and are renamed into
    place when the builder has exited and the file checks out.
    """
    text = path.read_text(encoding="utf-8")

    text = replace_once(
        text,
        "def get_engine_path(\n",
        '''def engine_ok(path: str) -> bool:
    """Whether a file is a whole TensorRT-RTX engine.

    A version 2 container starts with "vtrt" and says its own size at offset
    16; a file shorter than that was cut short. Older containers are taken
    on their magic alone.
    """
    try:
        size = os.path.getsize(path)
        if size < 1024:
            return False
        with open(path, "rb") as file:
            header = file.read(24)
        if len(header) < 24 or header[:4] != b"vtrt":
            return False
        if int.from_bytes(header[8:12], "little") == 2:
            return int.from_bytes(header[16:24], "little") == size
        return True
    except OSError:
        return False


def get_engine_path(
''',
        "definition of get_engine_path",
    )

    text = replace_once(
        text,
        '''        is_rtx=True,
        trt_version=trt_version,
        device_name=device_name,
    )

    if os.access(engine_path, mode=os.R_OK) and os.path.getsize(engine_path) >= 1024:
        return engine_path

    # do not consider alternative path when the engine_folder is given
    if engine_folder is None:
        alter_engine_path = os.path.join(
            tempfile.gettempdir(),
            os.path.splitdrive(engine_path)[1][1:]
        )

        if os.access(alter_engine_path, mode=os.R_OK) and os.path.getsize(alter_engine_path) >= 1024:
            return alter_engine_path

    try:
''',
        '''        is_rtx=True,
        trt_version=trt_version,
        device_name=device_name,
    )

    # AniRust: one builder per engine, into a file of its own, renamed into
    # place when it is whole. See patch_engine_cache in prepare-models.py.
    try:
        build_lock = open(f"{engine_path}.build-lock", "w")
    except OSError:
        build_lock = None

    if build_lock is not None:
        try:
            import fcntl
            fcntl.flock(build_lock, fcntl.LOCK_EX)
        except ImportError:
            try:
                import msvcrt
                msvcrt.locking(build_lock.fileno(), msvcrt.LK_LOCK, 1)
            except OSError:
                pass
        except OSError:
            pass

    # Another process may have finished it while this one waited.
    if engine_ok(engine_path):
        if build_lock is not None:
            build_lock.close()
        return engine_path

    # A build killed before its rename leaves its own file behind. No other
    # builder can be running for this engine while the lock is held.
    import glob
    for stale in glob.glob(glob.escape(engine_path) + ".tmp*"):
        try:
            os.remove(stale)
        except OSError:
            pass

    # do not consider alternative path when the engine_folder is given
    if engine_folder is None:
        alter_engine_path = os.path.join(
            tempfile.gettempdir(),
            os.path.splitdrive(engine_path)[1][1:]
        )

        if engine_ok(alter_engine_path):
            if build_lock is not None:
                build_lock.close()
            return alter_engine_path

    try:
''',
        "engine reuse check in tensorrt_rtx",
    )

    text = replace_once(
        text,
        '''    args = [
        tensorrt_rtx_path,
''',
        '''    tmp_engine_path = f"{engine_path}.tmp{os.getpid()}"
    args = [
        tensorrt_rtx_path,
''',
        "argument list of tensorrt_rtx",
    )

    text = replace_once(
        text,
        '''        f"--saveEngine={engine_path}",
        "--useGpu",
''',
        '''        f"--saveEngine={tmp_engine_path}",
        "--useGpu",
''',
        "--saveEngine of tensorrt_rtx",
    )

    text = replace_once(
        text,
        '''    env = {"CUDA_MODULE_LOADING": "LAZY"}
    env.update(**custom_env)
    subprocess.run(args, env=env, check=True, stdout=sys.stderr)

    return engine_path
''',
        '''    env = {"CUDA_MODULE_LOADING": "LAZY"}
    env.update(**custom_env)
    try:
        subprocess.run(args, env=env, check=True, stdout=sys.stderr)
        if not engine_ok(tmp_engine_path):
            raise RuntimeError(f"tensorrt_rtx wrote no whole engine to {tmp_engine_path}")
        os.replace(tmp_engine_path, engine_path)
    finally:
        try:
            os.remove(tmp_engine_path)
        except FileNotFoundError:
            pass
        if build_lock is not None:
            build_lock.close()

    return engine_path
''',
        "build call of tensorrt_rtx",
    )

    path.write_text(text, encoding="utf-8")


def patch_migraphx_errors(path: pathlib.Path) -> None:
    """Keeps the driver's own error, not just Python's exit status.

    vsmlrt runs `migraphx-driver` with check=True, so a failure surfaces as
    "CalledProcessError: Command ... returned non-zero exit status 1" and the
    driver's stderr is left in mpv's log. The player shows the last line of
    the traceback, so capturing the tail here puts the real reason there.
    """
    text = path.read_text(encoding="utf-8")
    text = replace_once(
        text,
        '''    subprocess.run(args, env=custom_env, check=True, stdout=sys.stderr)

    return mxr_path
''',
        '''    result = subprocess.run(
        args, env=custom_env, stdout=sys.stderr, stderr=subprocess.PIPE, text=True
    )
    if result.returncode != 0:
        detail = "\\n".join(result.stderr.strip().splitlines()[-8:])
        raise RuntimeError(
            f"migraphx-driver failed with status {result.returncode}: {detail}"
        )

    return mxr_path
''',
        "migraphx-driver call",
    )
    path.write_text(text, encoding="utf-8")


def split_rife_warp(model) -> None:
    """Warp the two frames separately in RIFE's first GridSample.

    TensorRT-RTX 1.3 miscompiles the batched first warp at 720p, producing
    distorted edges even between two identical frames. A pair of batch-one
    warps gives the same result as the ONNX graph without this artefact.
    """
    from onnx import TensorProto, helper

    graph = model.graph
    index = next(i for i, node in enumerate(graph.node) if node.op_type == "GridSample")
    warp = graph.node[index]
    fields = {attr.name: helper.get_attribute_value(attr) for attr in warp.attribute}
    graph.initializer.append(helper.make_tensor("warp_split", TensorProto.INT64, [2], [1, 1]))
    nodes = [
        helper.make_node(
            "Split", [warp.input[0], "warp_split"], ["warp_frame_a", "warp_frame_b"], axis=0
        ),
        helper.make_node(
            "Split", [warp.input[1], "warp_split"], ["warp_grid_a", "warp_grid_b"], axis=0
        ),
        helper.make_node("GridSample", ["warp_frame_a", "warp_grid_a"], ["warped_a"], **fields),
        helper.make_node("GridSample", ["warp_frame_b", "warp_grid_b"], ["warped_b"], **fields),
        helper.make_node("Concat", ["warped_a", "warped_b"], list(warp.output), axis=0),
    ]
    del graph.node[index]
    for offset, node in enumerate(nodes):
        graph.node.insert(index + offset, node)


def to_fp16(source: pathlib.Path, target: pathlib.Path, *, rife: bool) -> None:
    import onnx
    from onnxconverter_common.float16 import convert_float_to_float16

    model = onnx.load(source)
    if rife:
        split_rife_warp(model)
    with warnings.catch_warnings():
        # Every weight too small for fp16 is reported; there are thousands,
        # and rounding them to the nearest fp16 value is the point.
        warnings.simplefilter("ignore")
        model = convert_float_to_float16(model, keep_io_types=True)
    onnx.checker.check_model(model)
    target.parent.mkdir(parents=True, exist_ok=True)
    onnx.save(model, target)


def main() -> None:
    out = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else "target/mlrt")
    out.mkdir(parents=True, exist_ok=True)

    fetch(
        f"https://raw.githubusercontent.com/AmusementClub/vs-mlrt/{VS_MLRT_COMMIT}/scripts/vsmlrt.py",
        out / "vsmlrt.py",
    )
    patch_vsmlrt(out / "vsmlrt.py")
    patch_engine_cache(out / "vsmlrt.py")
    patch_migraphx_errors(out / "vsmlrt.py")
    for name, url in LICENSES.items():
        fetch(url, out / name)

    with tempfile.TemporaryDirectory() as tmp:
        tmp = pathlib.Path(tmp)
        stamp = out / RIFE_WARP_STAMP
        for tag, archive, member in MODELS:
            target = out / "models" / member
            rife = member.startswith("rife/")
            if target.is_file() and (not rife or stamp.is_file()):
                continue
            fetch(f"{RELEASES}/{tag}/{archive}", tmp / archive)
            subprocess.run(
                ["7z", "x", "-y", f"-o{tmp / 'x'}", str(tmp / archive)],
                check=True,
                stdout=subprocess.DEVNULL,
            )
            to_fp16(tmp / "x" / member, target, rife=rife)
            print(target)
        stamp.touch()


if __name__ == "__main__":
    main()
