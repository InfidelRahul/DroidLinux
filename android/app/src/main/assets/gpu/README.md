# Path A Turnip KGSL Asset

This directory holds the runtime-extracted Adreno Turnip KGSL Vulkan ICD for **Path A** (`/dev/kgsl-3d0` `O_RDWR` devices with glibc rootfs dependencies):

- **File (gitignored):** `libvulkan_freedreno_kgsl.so` (ZIP-deflated inside the APK to ~4.0 MB)
- **Source:** `lfdevs/mesa-for-android-container` release `mesa-27.0.0-devel-20261129-r2` (`ubuntu_resolute_arm64`)
- **Tarball URL:** `https://github.com/lfdevs/mesa-for-android-container/releases/download/mesa-27.0.0-devel-20261129-r2/mesa-for-android-container_27.0.0-devel-20261129-r2_ubuntu_resolute_arm64.tar.gz`
- **Tarball SHA-256:** `96a1191afa179017579b6e0a6a1be391baf40349f4c455a71cdfd79177d3d367`
- **`.so` SHA-256:** `114931f115cb1dadf2f47cfa2bb1432eee89314d30913b4462a08aaa85728e77`
- **License:** Mesa upstream licenses (MIT/BSL/SGI; no GPL-3.0 patch set)
- **Compatibility:** `aarch64` glibc (`GLIBC_2.38` max, `GLIBCXX_3.4.29` max), `0x10000`-aligned `LOAD` segments, requires `libdisplay-info.so.3` and `zink_dri.so` in the guest rootfs (checked at runtime before enabling Path A).

To reproduce or refresh the asset locally before building the APK:

```bash
./tests/fetch_turnip_kgsl.sh
```

At runtime, DroidLinux never writes this library into the guest rootfs tarball or lower dir; it extracts it to `files/run/gpu/libvulkan_freedreno_kgsl.so` only when `/dev/kgsl-3d0` is readable/writable and the guest satisfies the shared library check. All other devices fall back to Path B (`gpu-host` + software renderer until full Venus/gfxstream command proxying is implemented).
