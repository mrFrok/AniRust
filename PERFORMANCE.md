# Performance

What the neural pipeline is, what was changed, and what the measurements say.
`BENCHMARKS.md` has the raw tables and commands.

## Architecture

There is no PyTorch execution path in this repository. Playback is libmpv; the
neural work happens in a generated VapourSynth script, with the networks run by
vs-mlrt:

```text
decode (NVDEC copy-back) -> mpv frame -> VapourSynth RGBS
  -> RIFE (TensorRT-RTX / OpenVINO / MIGraphX / ncnn-Vulkan)
  -> optional upscale (Real-ESRGAN, or AnimeJaNai SPAN)
  -> YUV -> NVENC / x265
```

VapourSynth frames are host memory, so the decoder's copy-back and the
`RGBS`/`YUV` conversions are structural; there is no zero-copy
NVDEC -> TensorRT -> NVENC path in this design.

## Implemented

### TensorRT-RTX runtime cache

TensorRT-RTX compiles an engine's kernels when the first execution context is
created, not when the engine is built. The stock plugin paid that on every
process: 8.7 s for RIFE at 720p, 9.1 s at 1080p. `packaging/mlrt/patch-runtime-cache.py`
adds `IRuntimeConfig`/`IRuntimeCache`: the cache is read from
`<engine>.runtime-cache` before the contexts and written atomically after them.
Warm graph creation is **0.30 s**; a 10 s 720p x2 offline job falls from
11.3 s (cold) to **3.6 s** (warm). The cache is validated by TensorRT and
ignored if stale.

### Engine cache integrity

`prepare-models.py` patches `vsmlrt.py` so that:

- an engine is accepted only if it is a whole `vtrt` container whose header
  size matches the file (a 3000-byte truncated file used to be trusted
  forever);
- builds take a lock, write to `<engine>.tmp<pid>`, verify, and rename into
  place; stale temporary files are removed under the lock;
- all reuse checks use the same validation.

### Streams

TensorRT now uses **four** execution contexts in both live and offline paths.
The old eight streams were a workaround for the per-context kernel compile and
only added memory; once the runtime cache exists, four is the measured optimum
(720p: 153 / 240 / 250 / 256 fps at 1 / 2 / 4 / 8; 1080p: 57 / 82 / 89).
OpenVINO and MIGraphX keep their existing ceilings because no Intel/AMD
hardware was available to validate a change.

### Scene-change marker

The old marker measured the YUV difference as if it were a limited-range
picture, which shifted every average by about -0.073 and flagged **92.3%** of an
episode's frames as cuts or held drawings. `vsmlrt` returns the left source
frame on that flag, so RIFE was bypassed almost everywhere. The marker now
measures the picture in `RGBS` at quarter size, cuts on the average only, and
keeps held detection only for practically identical frames. The full episode
flags **3.63%** instead of 92.3%; the cut count (357) matches `ffmpeg scdet` at
threshold 10 (356). This restores interpolation and costs about 1.55x on a
segment that used to be mostly bypassed — the old speed was missing work, not
doing it faster.

### Other

- Model cache comparison is by bytes, not just size, so a same-length model
  replacement cannot keep a stale copy and engine.
- The generated Python script is compiled by a test before it reaches mpv.
- `player/examples/enhance.rs` accepts `--streams N` and `--span` so the
  benchmark is reproducible without the GUI.

### Automatic upscaling network

The network selector has an **Auto** choice. The first time neural upscaling
is enabled with it, the app starts a child process (`--auto-network-test`) that
measures Real-ESRGAN and AnimeJaNai on the 720p, 60 fps test source with the
upscale on. Real-ESRGAN is kept only if it reaches the player's 1.30 keep-up
line; otherwise AnimeJaNai is used. The answer is cached per engine in
`~/.cache/anirust/auto-network.json`, so the ~14 s measurement happens once.
Until it lands, the light network is used; the script falls back to Real-ESRGAN
where AnimeJaNai cannot run.

## Before / after

| | Before | After |
|---|---:|---:|
| 10 s 720p x2, four streams, stock plugin | 18.9 s | 3.4-3.6 s |
| 10 s 720p x2, one stream, stock plugin | 12.8 s | 5.1 s |
| Graph creation, warm RIFE 720p | 7.9 s | 0.30 s |
| Full-episode frames skipped by RIFE | 92.3% | 3.6% |
| Live 720p RIFE only, x2 | — | 5.00x realtime |
| Live 720p RIFE + SPAN, x2 | — | 1.61x realtime |
| Live 720p RIFE + Real-ESRGAN, x2 | — | 0.60x realtime |

## Failed experiments

- **Exact duplicate caching at the source.** Full-frame CRC32 found 120 exact
  duplicates in 34,286 transitions (0.35%). Lossy encoding turns held drawings
  into near-duplicates, so this is not worth building.
- **Duplicate reuse at the upscale input.** The temporal report measured 46-74%
  duplicate output frames under the old marker. After the marker fix the same
  segment has **0%** consecutive duplicates, so the premise disappeared.
- **fp16=True.** vsmlrt tries to convert the model through the `onnx` package at
  runtime and fails without it. Enabling fp16 would require converting the
  model I/O at packaging time and a quality gate; the weights are already fp16.
- **CUDA Graphs, `max_aux_streams`, `use_cudnn`, builder/tiling optimization
  levels.** All within +/-2% or worse; CUDA Graph adds a failure mode.
- **Timing cache.** TRT-RTX 1.3 writes 0 entries; it has no effect.
- **RIFE feature reuse.** The shared encoder is about 2% of the graph; model
  surgery is not justified.

## Remaining

- **Frame tail:** `video_in.num_frames` is unknown to the mpv VapourSynth source
  (134217727) and its fps is 0, so the last pair cannot be flushed cleanly; a
  240-frame input produces 477-478 frames, not 480. Appending `clip[-1]` inside
  the script was tried and does not change the count — mpv stops at the
  source's EOF and never requests the extra output. Fixing it needs an encoder
  path that drives the graph itself, not the mpv filter.
- **AddBorders/Crop:** two full RGBS copies for the model's alignment cost
  3-8% of an offline job. Moving the padding before the RGBS conversion was
  considered and is not a clear win: it trades an RGBS copy for a YUV copy plus
  a larger conversion. Removing the copies needs a plugin-level ROI or a
  stronger alignment guarantee.
- **VFR:** every source is forced to CFR with `AssumeFPS`/`-r`; the project only
  supports CFR anime today.
- **HDR:** not implemented, so colour tags are not preserved for HDR sources.
- **Packaging:** the runtime-cache plugin must be rebuilt and installed. A source
  checkout can use `target/mlrt`; the system `/usr/lib/anirust/mlrt` from 1.1.6
  is stock. Without the rebuilt plugin the four-stream default is slower than
  the old one-stream workaround.

## Diagnostic

The generated script is written to the cache and names the backend, model and
stream count:

```sh
ls ~/.cache/anirust/engines            # engine + .runtime-cache files
grep -E 'num_streams|fp16|RIFEModel' ~/.cache/anirust/rife-*.vpy
```

Engine names carry the shape, TensorRT version, I/O precision, GPU name and a
model checksum, for example
`rife_v4.26.onnx.1280x768_opt3_trt-1.3.0_I-fp32_O-fp32_NVIDIA-GeForce-RTX-4070-Ti-SUPER_rtx_dcf57d4c.engine`.
`fp16=False` refers to the network's I/O formats; the weights are fp16.
