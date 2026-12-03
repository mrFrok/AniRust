# vs-mlrt for AniRust

The player's TensorRT path is vs-mlrt's `vstrt_rtx` plugin and `vsmlrt.py`,
built and fetched here:

- `build-vstrt.sh` — the plugin, from the pinned vs-mlrt commit, ported to
  VapourSynth API 4 by `port-api4.py` and given the runtime cache by
  `patch-runtime-cache.py`;
- `prepare-models.py` — `vsmlrt.py` and the networks, converted to fp16 once
  here so the viewer needs no Python packages, with two corrections to
  vsmlrt applied in the same place;
- `prepare-models.py` also makes the engine cache safe to share: builds are
  serialized with an exclusive lock, written to a private file, checked, and
  renamed into place.

## The two caches

**Engines.** `vsmlrt.py` keeps compiled engines in the folder the player
passes as `engine_folder` (`~/.cache/anirust/engines` on Linux). A name looks like

```
rife_v4.26.onnx.1280x768_opt3_trt-1.3.0_I-fp32_O-fp32_NVIDIA-GeForce-RTX-4070-Ti-SUPER_rtx_dcf57d4c.engine
```

It holds the model file name, the exact input size, the precision and I/O
formats, the builder optimization level and auxiliary streams, the
TensorRT-RTX version, the GPU name, and an Adler-32 of the model bytes. One
engine is therefore built per model, size, precision, runtime version and
GPU; a video that pads to the same size (RIFE 4.26 pads 1080 to 1088) shares
one. The checksum is what makes a new network, or a new conversion of it,
rebuild rather than silently reuse the old engine.

An engine is only reused when it is whole: the file starts with `vtrt` and
its header at offset 16 states its final size, so a build killed halfway is
detected and rebuilt instead of being trusted for being over a kilobyte.
`<engine>.build-lock` serializes builders; a second player or an offline job
waits for the first instead of writing over it.

**Runtime cache.** `<engine>.runtime-cache` (3–4 MB) is written by the plugin.
TensorRT-RTX compiles the kernels it needs for the GPU on first creating an
execution context, not when saving the engine. RIFE at 720p spends about
eight seconds there in every new process, at 1080p about nine; with the cache
the same load is 0.3 s. Deleting the file is safe — TensorRT-RTX ignores a
cache that does not match the GPU, runtime version, driver or compute-in-
graphics state, and the plugin writes a new one. If it ever grows past
100 MB, delete it (NVIDIA's guidance).

The timing cache (`<engine>.cache`, 172 bytes) is not used by TensorRT-RTX:
its API is deprecated and has no effect on the built engine, so the files are
only noise.

## Measured

RTX 4070 Ti SUPER 16 GB, driver 620.73.04, TensorRT-RTX 1.3.0.35. The desktop
compositor (wallpaper engine) held about a quarter of the GPU during these
runs, so throughput is a little below what a quiet card gives. `vspipe`
reports output frames per second; RIFE `multi=2` makes two output frames per
source frame.

| RIFE 4.26 | 720p (1280×768) | 1080p (1920×1088) |
| --- | --- | --- |
| engine load, no runtime cache | 7.9 s | 9.1 s |
| engine load, runtime cache | 0.32 s | 0.33 s |
| throughput, 1 stream | 144 fps | 57 fps |
| throughput, 2 streams | 222 fps | 82 fps |
| throughput, 4 streams | 241 fps | 89 fps |
| throughput, 8 streams | 250 fps | 83–91 fps |
| peak VRAM over idle, 4 streams | — | +2.1 GiB |

Loads are with one stream; each extra execution context adds about 0.1 s.
Two streams are the knee; four add a little; eight add nothing measurable and
about four gigabytes of contexts at 1080p. Real-ESRGAN AnimeVideo ×2 at
720p→1440p saturates at two streams (32 fps on one, 39 on two and above).
CUDA graphs (`use_cuda_graph=True`) and `max_aux_streams`, `use_cudnn` and
`builder_optimization_level=5` were measured within noise of the defaults and
are not used.

Building a 1600×960 RIFE engine takes 1.3 s (`Engine built in 1.27823 sec` in
the builder's log). The wait users see on a new size is the kernel compile
above, not the build.

End to end, through the player's own offline path (a 10 s 1280×720 clip,
RIFE 4.26 ×2, NVENC), once the runtime cache exists, four streams took
18.9 s with the stock plugin and 3.4 s with it; one stream took 12.8 s and
5.1 s. The first run of an engine still compiles — that is when the cache is
written. The extra streams used to cost seconds each while they compiled
kernels, which is why one stream could look faster; with the cache they cost
about 0.1 s and four are the fastest.

## Clearing

```sh
rm -rf ~/.cache/anirust/engines
```

Everything there is rebuilt on demand: an engine in about 1–3 seconds, its
runtime cache while the first frame loads.
