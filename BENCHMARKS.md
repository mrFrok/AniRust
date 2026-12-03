# Benchmarks

Measured on the development machine, with the plugin built from this tree and
its TensorRT-RTX runtime cache warm unless a row says otherwise.

## Machine

| | |
|---|---|
| GPU | NVIDIA GeForce RTX 4070 Ti SUPER, 16 GB |
| Driver / CUDA | 620.73.04 / 13.5 |
| TensorRT-RTX | 1.3.0.35 |
| CPU | AMD Ryzen 7 5700X, 16 threads |
| RAM | 31 GB |
| VapourSynth | R81 |
| mpv / FFmpeg | 0.42 / n9.0.2 |
| Models | RIFE 4.26 (fp16 weights, fp32 I/O), Real-ESRGAN AnimeVideo xsx2, AnimeJaNai HD V3.1 Performance SPAN |

The desktop (wallpaper engine, browser, compositor) was running throughout, so
absolute numbers are conservative. Ratios within a table were measured
back-to-back.

## Reproduce

```sh
cargo build -p anirust-player --example enhance --example bench

# offline: 20 s 720p, RIFE 4.26 x2, four streams
ANIRUST_MLRT_DIR=$PWD/target/mlrt \
  target/debug/examples/enhance clip720.mp4 out.mkv --frames x2 --streams 4

# with the fetched AnimeJaNai network
ANIRUST_MLRT_DIR=$PWD/target/mlrt \
  target/debug/examples/enhance clip720.mp4 out.mkv --frames x2 --streams 4 --upscale --span

# with Real-ESRGAN
ANIRUST_MLRT_DIR=$PWD/target/mlrt \
  target/debug/examples/enhance clip720.mp4 out.mkv --frames x2 --streams 4 --upscale

# live playback ratio (above 1.3 is the player's "keeps up" line)
ANIRUST_MLRT_DIR=$PWD/target/mlrt \
  target/debug/examples/bench --tensorrt --double
```

`target/mlrt` in this checkout is a locally built copy of the plugin with the
runtime cache (see `PERFORMANCE.md`); the installed `/usr/lib/anirust/mlrt` is
the stock 1.1.6 build.

## Offline, warm runtime cache

Output is a picture-only Matroska, NVENC `hevc_nvenc` p4/cq19, no audio.
Wall time includes process start, model copy check, engine deserialisation and
the first frame; it is not a pure inference benchmark.

| Job | Streams | Wall | Output fps | Peak VRAM | Peak RSS |
|---|---:|---:|---:|---:|---:|
| 720p 20 s, RIFE x2 (960 frames) | 1 | 8.65 s | 111 | 4.4 GB | 1.8 GB |
| 720p 20 s, RIFE x2 | 2 | 6.24 s | 154 | 4.6 GB | 1.9 GB |
| 720p 20 s, RIFE x2 | 4 | **5.59 s** | **172** | 5.1 GB | 2.2 GB |
| 1080p 20 s, RIFE x2 (960 frames) | 1 | 27.56 s | 35 | 4.8 GB | 4.1 GB |
| 1080p 20 s, RIFE x2 | 4 | **11.07 s** | **87** | 6.2 GB | 3.6 GB |
| 720p 10 s, RIFE x2 + SPAN to 1440p (600 frames) | 1 | 8.80 s | 68 | 4.8 GB | 2.3 GB |
| 720p 10 s, RIFE x2 + SPAN to 1440p | 4 | **6.96 s** | **86** | 6.2 GB | 3.2 GB |
| 720p 10 s, RIFE x2 + Real-ESRGAN to 1440p (600 frames) | 1 | 19.05 s | 31 | 4.9 GB | 2.4 GB |
| 720p 10 s, RIFE x2 + Real-ESRGAN to 1440p | 4 | **15.56 s** | **39** | 6.6 GB | 3.4 GB |

Runtime cache effect, 720p 10 s RIFE x2, four streams:

| Runtime cache | Wall | Output fps |
|---|---:|---:|
| cold (first start for this engine) | 11.30 s | 53 |
| warm | **3.56 s** | **168** |

The cold run pays about 8 s of execution-context kernel compilation; that work
is what `packaging/mlrt/patch-runtime-cache.py` keeps in
`<engine>.runtime-cache`.

## Live playback

720p `testsrc2`, 23.976 fps source, 6 s measurement after warm-up. The figure is
seconds of picture per second of wall time; the player's threshold is 1.30.

| Filters | x2 | 60 fps |
|---|---:|---:|
| RIFE only | **5.00** | **2.13** |
| RIFE + AnimeJaNai SPAN | **1.61** | 1.22 |
| RIFE + Real-ESRGAN | 0.60 | 0.49 |

At 720p live, Real-ESRGAN does not keep up; SPAN does at x2 and is marginal at
60. The network selector's **Auto** therefore measures both once on this
machine (720p, 60 fps, upscale on) in a child process and keeps Real-ESRGAN only
when it reaches the player's 1.30 keep-up line; otherwise it uses AnimeJaNai.
The answer is cached in `~/.cache/anirust/auto-network.json` per engine.
Real-ESRGAN remains the shipped fallback and the manual sharper option.

## Temporal marker

The scene-change marker was measured on a 1430 s, 34,287-frame 720p episode and
on a 12 s segment. `_SceneChangeNext` makes both RIFE backends return the left
source frame instead of interpolating.

| | Before fix | After fix |
|---|---:|---:|
| Full episode frames flagged | 92.3% | **3.63%** |
| 12 s segment flagged | 94.3% | **2.1%** |
| Consecutive duplicate output frames on the segment | 51.7% | **0.0%** |
| Segment wall (one stream) | 12.0 s | 18.6 s |

The before-fix percentage came from treating the YUV difference as
limited-range, which shifted every average by about -0.073 and made the "held"
test true almost everywhere. The cut detector now uses the average only
(357 frames on the episode, against 356 from `ffmpeg scdet` at threshold 10)
and the held detector requires a practically identical picture.

## Known gaps

- No 4K measurement; the live path caps neural upscaling at 1080p sources.
- HDR is not implemented in the player, so only SDR was measured.
- All sources were CFR; VFR is forced to CFR by `AssumeFPS`.
- The offline picture is a few frames short of `source_frames * 2` at EOF
  (477-478 instead of 480 for a 240-frame clip). Appending frames inside the
  VapourSynth script does not help: mpv stops requesting at the source's EOF,
  so the extra output frames are never encoded. A fix needs an encoder path
  that drives the graph itself (vspipe or a frame-indexed writer), not the mpv
  filter. See `PERFORMANCE.md`.
- No PSNR/SSIM/LPIPS suite yet; the marker comparison uses duplicate rates and
  the cut-count agreement with `scdet`, not a full quality metric.
