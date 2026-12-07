#!/usr/bin/env bash
# Reproducible build recipe for libblender_agent.so (Blender 5.3.0 headless library + C ABI shim).
#
# Builds stock Blender v5.3.0 (commit 02f0899d78e3) as a shared library with:
# - WITH_BLENDER_AGENT_LIB=ON (exports ba_* C ABI symbols in libblender_agent.so)
# - WITH_HEADLESS=ON (no X11/Wayland/SDL/audio)
# - WITH_VULKAN_BACKEND=ON (EEVEE on Vulkan headless)
# - WITH_CYCLES=ON + WITH_CYCLES_DEVICE_CUDA=ON + WITH_CYCLES_DEVICE_OPTIX=ON (RTX 5090)
# - WITH_PYTHON=ON (embedded Python enabled as an agent capability for python.* & addon.*)
# - USD, Alembic, OpenVDB, OpenSubdiv, OIDN, MaterialX, Fluid/Bullet/Jolt all ON.
#
# Measured clean build time on 32-core Linux (28 Ninja jobs + ld.lld): ~6m 27s.
#
# Overrides: BLENDER_DIR (source tree, e.g. a git worktree), BLENDER_BUILD_DIR, BLENDER_LIBDIR
# (precompiled libs, to share one checkout between trees), CCACHE (compiler launcher),
# BLENDER_CONFIGURE_ONLY=1 (stop after cmake).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC_ROOT="${BLENDER_SRC_ROOT:-$HOME/src}"
BLENDER_DIR="${BLENDER_DIR:-${SRC_ROOT}/blender}"
OPTIX_DIR="${SRC_ROOT}/optix-dev"
BUILD_DIR="${BLENDER_BUILD_DIR:-${SRC_ROOT}/build-blender-agent}"
LIBDIR="${BLENDER_LIBDIR:-${BLENDER_DIR}/lib/linux_x64}"
INSTALL_DIR="${BLENDER_AGENT_LIB_DIR:-$HOME/opt/blender-agent-lib}"
PORTABLE_BLENDER="${PORTABLE_BLENDER_DIR:-$HOME/opt/blender}"
JOBS="${JOBS:-28}"
BLENDER_TAG="v5.3.0"
BLENDER_COMMIT="02f0899d78e374b63e7181d9061e1f7ab03419cc"
OPTIX_TAG="v8.1.0"

export PATH="$HOME/.local/bin:$PATH"
mkdir -p "${SRC_ROOT}"

if [ ! -e "${BLENDER_DIR}/.git" ]; then
  git clone --depth 1 --branch "${BLENDER_TAG}" https://projects.blender.org/blender/blender.git "${BLENDER_DIR}"
fi
ACTUAL_COMMIT="$(git -C "${BLENDER_DIR}" rev-parse HEAD)"
if [ "${ACTUAL_COMMIT}" != "${BLENDER_COMMIT}" ]; then
  echo "WARNING: Blender HEAD is ${ACTUAL_COMMIT}, expected pinned ${BLENDER_COMMIT}" >&2
fi

if [ ! -e "${LIBDIR}/.git" ]; then
  git clone --depth 1 --branch blender-v5.3-release https://projects.blender.org/blender/lib-linux_x64.git "${LIBDIR}"
fi

EXTRA_ARGS=()
if [ -n "${BLENDER_LIBDIR:-}" ]; then
  EXTRA_ARGS+=("-DLIBDIR=${LIBDIR}")
fi
if [ -n "${CCACHE:-}" ]; then
  EXTRA_ARGS+=("-DCMAKE_C_COMPILER_LAUNCHER=${CCACHE}" "-DCMAKE_CXX_COMPILER_LAUNCHER=${CCACHE}")
fi

if [ ! -d "${OPTIX_DIR}/.git" ]; then
  git clone --depth 1 --branch "${OPTIX_TAG}" https://github.com/NVIDIA/optix-dev.git "${OPTIX_DIR}"
fi

# Apply our C ABI shim patch idempotently
if [ ! -f "${BLENDER_DIR}/source/creator/ba_shim.h" ]; then
  git -C "${BLENDER_DIR}" apply "${REPO_ROOT}/patches/blender-5.3-ba-lib.patch"
fi

cmake -S "${BLENDER_DIR}" -B "${BUILD_DIR}" -G Ninja \
  -C "${BLENDER_DIR}/build_files/cmake/config/blender_headless.cmake" \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX="${INSTALL_DIR}" \
  -DWITH_INSTALL_PORTABLE=ON \
  -DWITH_BLENDER_AGENT_LIB=ON \
  -DWITH_HEADLESS=ON \
  -DWITH_PYTHON=ON \
  -DWITH_PYTHON_INSTALL=ON \
  -DWITH_VULKAN_BACKEND=ON \
  -DWITH_OPENGL_BACKEND=OFF \
  -DWITH_CYCLES=ON \
  -DWITH_CYCLES_DEVICE_CUDA=ON \
  -DWITH_CYCLES_DEVICE_OPTIX=ON \
  -DWITH_CYCLES_CUDA_BINARIES=OFF \
  -DWITH_CUDA_DYNLOAD=ON \
  -DOPTIX_ROOT_DIR="${OPTIX_DIR}" \
  -DWITH_CYCLES_DEVICE_HIP=OFF \
  -DWITH_CYCLES_DEVICE_ONEAPI=OFF \
  -DWITH_CYCLES_DEVICE_METAL=OFF \
  -DWITH_XR_OPENXR=OFF \
  -DWITH_SDL=OFF \
  -DWITH_GHOST_WAYLAND=OFF \
  -DWITH_GHOST_X11=OFF \
  -DWITH_BLENDER_THUMBNAILER=OFF \
  -DWITH_DOC_MANPAGE=OFF \
  -DCMAKE_SHARED_LINKER_FLAGS="-fuse-ld=lld" \
  -DCMAKE_EXE_LINKER_FLAGS="-fuse-ld=lld" \
  "${EXTRA_ARGS[@]}"

if [ -n "${BLENDER_CONFIGURE_ONLY:-}" ]; then
  exit 0
fi

ninja -C "${BUILD_DIR}" -j "${JOBS}" install

# Copy precompiled Blender 5.3.0 Cycles CUDA/OptiX kernels when available locally
if [ -d "${PORTABLE_BLENDER}/5.3/scripts/addons_core/cycles/lib" ]; then
  mkdir -p "${INSTALL_DIR}/5.3/scripts/addons_core/cycles/lib"
  cp -n "${PORTABLE_BLENDER}"/5.3/scripts/addons_core/cycles/lib/kernel_sm_*.cubin.zst \
        "${PORTABLE_BLENDER}"/5.3/scripts/addons_core/cycles/lib/kernel_compute_*.ptx.zst \
        "${PORTABLE_BLENDER}"/5.3/scripts/addons_core/cycles/lib/kernel_optix*.ptx.zst \
        "${INSTALL_DIR}/5.3/scripts/addons_core/cycles/lib/" 2>/dev/null || true
fi

echo "Installed libblender_agent.so -> ${INSTALL_DIR}/libblender_agent.so"
ls -lh "${INSTALL_DIR}/libblender_agent.so" "${INSTALL_DIR}/include/ba_shim.h"
