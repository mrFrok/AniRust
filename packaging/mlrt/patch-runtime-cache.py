#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Keeps TensorRT-RTX's JIT results for an engine, so the next start is quick.

TensorRT-RTX compiles the kernels an engine needs for the GPU it runs on
when the first execution context is created. For RIFE at 720p that is around
eight seconds on an idle RTX 4070 Ti SUPER, paid again by every process:
opening a video with frame generation, or an offline job, waits that long
before the first frame. TensorRT-RTX 1.3 can serialize that work into a
"runtime cache"; loading it brings the same wait under a second.

The plugin never used the API. This gives it one: `<engine>.runtime-cache`
beside the engine (a few megabytes), read before the contexts are made and
written through a temporary file after they are. A cache that does not fit
the engine is ignored by TensorRT and replaced, and a missing one only costs
what the load cost before.

Run on the ported vstrt source, before cmake:

    packaging/mlrt/patch-runtime-cache.py target/mlrt-build/vs-mlrt/vstrt
"""

import pathlib
import sys

GUARD = "#if defined(TRT_MAJOR_RTX) && NV_TENSORRT_VERSION >= 10100"


def replace_once(text: str, old: str, new: str, what: str) -> str:
    count = text.count(old)
    if count != 1:
        raise SystemExit(f"patch-runtime-cache: expected one {what}, found {count}")
    return text.replace(old, new)


def patch_tensorrt(directory: pathlib.Path) -> None:
    path = directory / "vs_tensorrt.cpp"
    text = path.read_text(encoding="utf-8")
    if "AniRust: the kernels TensorRT-RTX compiles" in text:
        return

    text = replace_once(
        text,
        "#include <cstdio>\n",
        "#include <cstdio>\n#include <chrono>\n#include <filesystem>\n",
        "stdio include",
    )

    text = replace_once(
        text,
        """    std::unique_ptr<nvinfer1::IRuntime> runtime;
    std::vector<std::unique_ptr<nvinfer1::ICudaEngine>> engines;
""",
        f"""    std::unique_ptr<nvinfer1::IRuntime> runtime;
    std::vector<std::unique_ptr<nvinfer1::ICudaEngine>> engines;
{GUARD}
    std::unique_ptr<nvinfer1::IRuntimeConfig> runtime_config;
    std::unique_ptr<nvinfer1::IRuntimeCache> runtime_cache;
    std::filesystem::path runtime_cache_path;
#endif
""",
        "runtime members",
    )

    text = replace_once(
        text,
        """    d->instances.reserve(d->num_streams);
    for (int i = 0; i < d->num_streams; ++i) {
        auto maybe_instance = getInstance(
            d->engines.back(),
            maybe_profile_index,
            tile_size,
            d->use_cuda_graph,
            is_dynamic
        );
""",
        f"""    // AniRust: the kernels TensorRT-RTX compiles for this GPU are kept in
    // <engine>.runtime-cache. Creating the contexts is what compiles them,
    // so the cache is read first and written after. See
    // packaging/mlrt/patch-runtime-cache.py.
{GUARD}
    d->runtime_cache_path = std::filesystem::path(translateName(engine_path));
    d->runtime_cache_path += ".runtime-cache";
    bool runtime_cache_loaded = false;
    d->runtime_config.reset(d->engines[0]->createRuntimeConfig());
    if (d->runtime_config) {{
        d->runtime_cache.reset(d->runtime_config->createRuntimeCache());
        if (d->runtime_cache) {{
            std::ifstream cache_stream {{ d->runtime_cache_path, std::ios::binary | std::ios::ate }};
            if (cache_stream.good()) {{
                auto cache_size = cache_stream.tellg();
                if (cache_size > 0 && cache_size <= 256 * 1024 * 1024) {{
                    std::vector<char> cache_data(static_cast<size_t>(cache_size));
                    cache_stream.seekg(0, std::ios::beg);
                    cache_stream.read(cache_data.data(), static_cast<std::streamsize>(cache_data.size()));
                    if (cache_stream.gcount() != cache_size ||
                        !d->runtime_cache->deserialize(cache_data.data(), cache_data.size())) {{
                        d->runtime_cache->reset();
                    }} else {{
                        runtime_cache_loaded = true;
                    }}
                }}
            }}
            d->runtime_config->setRuntimeCache(*d->runtime_cache);
        }}
        d->runtime_config->setExecutionContextAllocationStrategy(
            is_dynamic ?
            nvinfer1::ExecutionContextAllocationStrategy::kUSER_MANAGED :
            nvinfer1::ExecutionContextAllocationStrategy::kON_PROFILE_CHANGE
        );
    }}
#endif

    d->instances.reserve(d->num_streams);
    for (int i = 0; i < d->num_streams; ++i) {{
        auto maybe_instance = getInstance(
            d->engines.back(),
            maybe_profile_index,
            tile_size,
            d->use_cuda_graph,
#if defined(TRT_MAJOR_RTX) && NV_TENSORRT_VERSION >= 10100
            d->runtime_config.get(),
#endif
            is_dynamic
        );
""",
        "execution context loop",
    )

    text = replace_once(
        text,
        """    d->semaphore.init(d->num_streams);
""",
        f"""    // AniRust: keep what the context creation compiled. A temporary file
    // and a rename, so a reader never sees half a cache; last writer wins.
{GUARD}
    if (d->runtime_cache && (!runtime_cache_loaded || is_dynamic)) {{
        auto cache_blob = d->runtime_cache->serialize();
        if (cache_blob && cache_blob->size() > 0) {{
            std::filesystem::path temporary_cache_path = d->runtime_cache_path;
            temporary_cache_path += ".tmp" + std::to_string(
                std::chrono::steady_clock::now().time_since_epoch().count());
            {{
                std::ofstream cache_out {{ temporary_cache_path, std::ios::binary | std::ios::trunc }};
                cache_out.write(static_cast<const char *>(cache_blob->data()),
                                static_cast<std::streamsize>(cache_blob->size()));
            }}
            std::error_code rename_error;
            std::filesystem::rename(temporary_cache_path, d->runtime_cache_path, rename_error);
        }}
        delete cache_blob;
    }}
#endif

    d->semaphore.init(d->num_streams);
""",
        "ticket setup",
    )

    path.write_text(text, encoding="utf-8")


def patch_utils(directory: pathlib.Path) -> None:
    path = directory / "trt_utils.h"
    text = path.read_text(encoding="utf-8")
    if "nvinfer1::IRuntimeConfig * runtime_config," in text:
        return

    text = replace_once(
        text,
        """    const TileSize & tile_size,
    bool use_cuda_graph,
#if NV_TENSORRT_MAJOR < 10 && !defined(TRT_MAJOR_RTX)
""",
        f"""    const TileSize & tile_size,
    bool use_cuda_graph,
{GUARD}
    nvinfer1::IRuntimeConfig * runtime_config,
#endif
#if NV_TENSORRT_MAJOR < 10 && !defined(TRT_MAJOR_RTX)
""",
        "getInstance signature",
    )

    text = replace_once(
        text,
        """#if NV_TENSORRT_MAJOR >= 10 || defined(TRT_MAJOR_RTX)
        engine->createExecutionContext(
            is_dynamic ?
            nvinfer1::ExecutionContextAllocationStrategy::kUSER_MANAGED :
            nvinfer1::ExecutionContextAllocationStrategy::kON_PROFILE_CHANGE
        )
#else
""",
        f"""#if NV_TENSORRT_MAJOR >= 10 || defined(TRT_MAJOR_RTX)
#if defined(TRT_MAJOR_RTX) && NV_TENSORRT_VERSION >= 10100
        runtime_config ?
        engine->createExecutionContext(runtime_config) :
        engine->createExecutionContext(
            is_dynamic ?
            nvinfer1::ExecutionContextAllocationStrategy::kUSER_MANAGED :
            nvinfer1::ExecutionContextAllocationStrategy::kON_PROFILE_CHANGE
        )
#else
        engine->createExecutionContext(
            is_dynamic ?
            nvinfer1::ExecutionContextAllocationStrategy::kUSER_MANAGED :
            nvinfer1::ExecutionContextAllocationStrategy::kON_PROFILE_CHANGE
        )
#endif
#else
""",
        "execution context creation",
    )

    path.write_text(text, encoding="utf-8")


def main() -> None:
    directory = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    patch_tensorrt(directory)
    patch_utils(directory)
    print("patched runtime cache", directory)


if __name__ == "__main__":
    main()
