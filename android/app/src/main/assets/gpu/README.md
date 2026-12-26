# Path A Turnip KGSL Asset

This directory holds the runtime-extracted Adreno Turnip KGSL Vulkan ICD for **Path A** (`/dev/kgsl-3d0` `O_RDWR` devices with glibc >= 2.38 rootfs dependencies):

- **File (gitignored):** `libvulkan_freedreno_kgsl.so` (~12 MB raw, ZIP-deflated inside the APK)
- **Source:** `lfdevs/mesa-for-android-container` release `mesa-27.0.0-devel-20261129-r2` (`debian_trixie_arm64`)
- **Tarball URL:** `https://github.com/lfdevs/mesa-for-android-container/releases/download/mesa-27.0.0-devel-20261129-r2/mesa-for-android-container_27.0.0-devel-20261129-r2_debian_trixie_arm64.tar.gz`
- **Tarball SHA-256:** `1ac857cee1c491689f24b6cba77ac13cd255e26dc082e666e66b806c13192e44`
- **`.so` SHA-256:** `71274aa1c08007c937ab1be3641af1bfc1132b36f5c3b6d9b39dc778f5af8b41`
- **License:** Mesa upstream licenses (MIT/BSL/SGI; no GPL-3.0 patch set)
- **Compatibility:** `aarch64` glibc (`GLIBC_2.38` max, `GLIBCXX_3.4.29` max), `0x10000`-aligned `LOAD` segments, **no `libdisplay-info` dependency** (works across Debian 13 Trixie, Debian Testing/Sid, and other `glibc >= 2.38` ARM64 distros providing `zink_dri.so`, `libvulkan.so.1`, `libdrm.so.2`, `libzstd.so.1`, `libxcb-dri3.so.0`, `libxshmfence.so.1`, and `libwayland-client.so.0`).

To reproduce or refresh the asset locally before building the APK:

```bash
./tests/fetch_turnip_kgsl.sh
```

At runtime, DroidLinux never writes this library into the guest rootfs tarball or lower dir; it extracts it to `files/run/gpu/libvulkan_freedreno_kgsl.so` only when `/dev/kgsl-3d0` is readable/writable and the guest satisfies the shared library check. All other devices fall back to Path B (`gpu-host` + software renderer until full Venus/gfxstream command proxying is implemented).
