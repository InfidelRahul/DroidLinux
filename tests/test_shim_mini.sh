#!/usr/bin/env bash
# Self-contained live Phase 1/2/4 verification on Android arm64 without requiring
# an extracted Ubuntu 26.04.1 tarball. Compiles a tiny freestanding arm64 ELF64 guest
# binary and runs it under `linuxshim` to verify:
#   - seccomp-BPF + SIGSYS handler + userland ELF64 loading
#   - VFS rootfs translation, `..` clamping, absolute symlink re-anchoring
#   - /proc/self/exe virtualization & synthetic /proc/mounts memfd
#   - default virtual uid=1000 and `--root` virtual uid=0
#   - SysV IPC memfd fallback (shmget/shmat/shmdt/shmctl) on Android 15
#   - 2-layer OverlayFS (lower read, upper override, `.wh.<name>` whiteout)
#   - `#!` shebang execution

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SHIM="$ROOT/target/aarch64-linux-android/release/linuxshim"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

if [[ ! -x "$SHIM" ]]; then
    cargo build --release --manifest-path "$ROOT/Cargo.toml" --target aarch64-linux-android -p shim-core
fi

LOWER="$TMP/lower"
UPPER="$TMP/upper"
RUN_DIR="$TMP/run"
mkdir -p "$LOWER/bin" "$LOWER/etc" "$LOWER/usr/bin" "$UPPER" "$RUN_DIR/shm" "$RUN_DIR/user-1000"
chmod 0700 "$RUN_DIR/user-1000"

cat > "$LOWER/etc/os-release" <<'EOF'
NAME="Ubuntu"
VERSION="26.04.1 LTS (DroidLinux mini test)"
EOF
echo "lower-secret-file" > "$LOWER/etc/delete-me.txt"
ln -s /etc/os-release "$LOWER/etc/os-link"

# Write a freestanding aarch64 ELF64 guest probe (no libc, pure svc #0).
cat > "$TMP/guest.c" <<'EOF'
#include <stddef.h>
#include <stdint.h>

#define SYS_OPENAT     56
#define SYS_CLOSE      57
#define SYS_READ       63
#define SYS_WRITE      64
#define SYS_UNLINKAT   35
#define SYS_READLINKAT 78
#define SYS_CHDIR      49
#define SYS_GETCWD     17
#define SYS_EXIT_GROUP 94
#define SYS_GETUID     174
#define SYS_GETEUID    175
#define SYS_GETGID     176
#define SYS_SHMGET     194
#define SYS_SHMAT      196
#define SYS_SHMDT      197
#define SYS_SHMCTL     195
#define AT_FDCWD       (-100)
#define O_RDONLY       0
#define IPC_PRIVATE    0
#define IPC_CREAT      01000
#define IPC_RMID       0

static inline long sc6(long nr, long a0, long a1, long a2, long a3, long a4, long a5) {
    register long x8 __asm__("x8") = nr;
    register long x0 __asm__("x0") = a0;
    register long x1 __asm__("x1") = a1;
    register long x2 __asm__("x2") = a2;
    register long x3 __asm__("x3") = a3;
    register long x4 __asm__("x4") = a4;
    register long x5 __asm__("x5") = a5;
    __asm__ volatile("svc #0"
                     : "+r"(x0)
                     : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
                     : "memory");
    return x0;
}

static size_t slen(const char *s) {
    size_t n = 0;
    while (s[n]) n++;
    return n;
}

static int seq(const char *a, const char *b) {
    while (*a && *a == *b) { a++; b++; }
    return *a == *b;
}

static void puts_fd(int fd, const char *s) {
    sc6(SYS_WRITE, fd, (long)s, (long)slen(s), 0, 0, 0);
}

static void fail(int code, const char *msg) {
    puts_fd(2, "FAIL: ");
    puts_fd(2, msg);
    puts_fd(2, "\n");
    sc6(SYS_EXIT_GROUP, code, 0, 0, 0, 0, 0);
}

static int check_arg(int argc, char **argv, const char *flag) {
    for (int i = 1; i < argc; i++) {
        if (seq(argv[i], flag)) return 1;
    }
    return 0;
}

void guest_main(int argc, char **argv) {
    int expect_root = check_arg(argc, argv, "--expect-root");
    int test_overlay = check_arg(argc, argv, "--test-overlay");

    // 1. Virtual credentials check
    long uid = sc6(SYS_GETUID, 0, 0, 0, 0, 0, 0);
    long euid = sc6(SYS_GETEUID, 0, 0, 0, 0, 0, 0);
    long gid = sc6(SYS_GETGID, 0, 0, 0, 0, 0, 0);
    long expect = expect_root ? 0 : 1000;
    if (uid != expect || euid != expect || gid != expect) fail(10, "unexpected uid/gid");

    // 2. Absolute symlink re-anchored to rootfs + `..` clamping
    long fd = sc6(SYS_OPENAT, AT_FDCWD, (long)"/../../../../etc/os-link", O_RDONLY, 0, 0, 0);
    if (fd < 0) fail(11, "openat /../../../../etc/os-link failed");
    char buf[128];
    long n = sc6(SYS_READ, fd, (long)buf, sizeof(buf) - 1, 0, 0, 0);
    sc6(SYS_CLOSE, fd, 0, 0, 0, 0, 0);
    if (n <= 0) fail(12, "read os-link failed");
    buf[n] = 0;
    int found = 0;
    for (int i = 0; i + 6 <= n; i++) {
        if (buf[i]=='U' && buf[i+1]=='b' && buf[i+2]=='u' && buf[i+3]=='n' && buf[i+4]=='t' && buf[i+5]=='u') {
            found = 1;
            break;
        }
    }
    if (!found) fail(13, "os-release content mismatch");

    // 3. chdir + getcwd clamping at guest root
    if (sc6(SYS_CHDIR, (long)"/../../../../../../etc", 0, 0, 0, 0, 0) != 0) fail(14, "chdir /etc failed");
    char cwd[128];
    if (sc6(SYS_GETCWD, (long)cwd, sizeof(cwd), 0, 0, 0, 0) <= 0) fail(15, "getcwd failed");
    if (!seq(cwd, "/etc")) fail(16, "getcwd did not return /etc");

    // 4. Virtual /proc/self/exe
    char exe[128];
    long en = sc6(SYS_READLINKAT, AT_FDCWD, (long)"/proc/self/exe", (long)exe, sizeof(exe) - 1, 0, 0);
    if (en <= 0) fail(17, "readlink /proc/self/exe failed");
    exe[en] = 0;
    if (!seq(exe, "/bin/guest")) fail(18, "/proc/self/exe mismatch");

    // 5. Synthetic /proc/mounts memfd
    long mfd = sc6(SYS_OPENAT, AT_FDCWD, (long)"/proc/mounts", O_RDONLY, 0, 0, 0);
    if (mfd < 0) fail(19, "open /proc/mounts failed");
    long mn = sc6(SYS_READ, mfd, (long)buf, sizeof(buf) - 1, 0, 0, 0);
    sc6(SYS_CLOSE, mfd, 0, 0, 0, 0, 0);
    if (mn <= 10) fail(20, "read /proc/mounts too short");

    // 6. SysV IPC memfd fallback (must survive Android Zygote seccomp!)
    long shmid = sc6(SYS_SHMGET, IPC_PRIVATE, 4096, IPC_CREAT | 0600, 0, 0, 0);
    if (shmid <= 0) fail(21, "shmget fallback failed");
    volatile uint32_t *ptr = (volatile uint32_t *)sc6(SYS_SHMAT, shmid, 0, 0, 0, 0, 0);
    if ((long)ptr < 0 && (long)ptr >= -4095) fail(22, "shmat fallback failed");
    *ptr = 0xCAFEBABEU;
    if (*ptr != 0xCAFEBABEU) fail(23, "shmat roundtrip failed");
    if (sc6(SYS_SHMDT, (long)ptr, 0, 0, 0, 0, 0) != 0) fail(24, "shmdt fallback failed");
    if (sc6(SYS_SHMCTL, shmid, IPC_RMID, 0, 0, 0, 0) != 0) fail(25, "shmctl IPC_RMID failed");

    // 7. OverlayFS whiteout verification
    if (test_overlay) {
        if (sc6(SYS_UNLINKAT, AT_FDCWD, (long)"/etc/delete-me.txt", 0, 0, 0, 0) != 0) {
            fail(26, "overlay unlinkat failed");
        }
        long gone = sc6(SYS_OPENAT, AT_FDCWD, (long)"/etc/delete-me.txt", O_RDONLY, 0, 0, 0);
        if (gone != -2) fail(27, "overlay whiteout did not hide lower file");
    }

    puts_fd(1, "PASS\n");
    sc6(SYS_EXIT_GROUP, 0, 0, 0, 0, 0, 0);
}

__asm__(
    ".global _start\n"
    "_start:\n"
    "    ldr x0, [sp]\n"
    "    add x1, sp, #8\n"
    "    bl guest_main\n"
    "    mov x8, #94\n"
    "    mov x0, #1\n"
    "    svc #0\n"
);
EOF

clang -target aarch64-linux-android28 -ffreestanding -O2 -nostdlib -static -fuse-ld=lld \
    -Wl,-e,_start "$TMP/guest.c" -o "$LOWER/bin/guest"

cat > "$LOWER/bin/shebang-test" <<'EOF'
#!/bin/guest
EOF
chmod 0755 "$LOWER/bin/shebang-test" "$LOWER/bin/guest"

echo "==> Test 1: default non-root uid=1000, VFS, symlinks, /proc, SysV fallback"
out1="$("$SHIM" --rootfs "$LOWER" --run-dir "$RUN_DIR" -- /bin/guest)"
[[ "$out1" == "PASS" ]]
echo "    OK ($out1)"

echo "==> Test 2: --root virtual uid=0 mode"
out2="$("$SHIM" --root --rootfs "$LOWER" --run-dir "$RUN_DIR" -- /bin/guest --expect-root)"
[[ "$out2" == "PASS" ]]
echo "    OK ($out2)"

echo "==> Test 3: #! shebang recursion into ELF64 guest"
out3="$("$SHIM" --rootfs "$LOWER" --run-dir "$RUN_DIR" -- /bin/shebang-test)"
[[ "$out3" == "PASS" ]]
echo "    OK ($out3)"

echo "==> Test 4: 2-layer OverlayFS write & .wh.<name> whiteout (lower stays untouched)"
out4="$("$SHIM" --overlay-lower "$LOWER" --overlay-upper "$UPPER" --run-dir "$RUN_DIR" -- /bin/guest --test-overlay)"
[[ "$out4" == "PASS" ]]
[[ -f "$LOWER/etc/delete-me.txt" ]]
[[ -f "$UPPER/etc/.wh.delete-me.txt" ]]
echo "    OK ($out4, lower preserved, upper whiteout created)"

echo "==> Test 5: long path > 1500 bytes (verifies PATH_MAX_LEN=4096)"
DEEP="$LOWER"
GUEST_DEEP=""
for i in $(seq 1 32); do
    SEG="dir_segment_${i}_abcdefghijklmnopqrstuvwxyz0123456789"
    DEEP="$DEEP/$SEG"
    GUEST_DEEP="$GUEST_DEEP/$SEG"
done
mkdir -p "$DEEP"
printf 'LONG_PATH_OK' > "$DEEP/leaf.txt"
FULL_GUEST="$GUEST_DEEP/leaf.txt"
[[ "${#FULL_GUEST}" -gt 1500 ]]
cat > "$TMP/longpath.c" <<EOF
#include <stdint.h>
static inline long sc6(long nr, long a0, long a1, long a2, long a3, long a4, long a5) {
    register long x8 __asm__("x8") = nr;
    register long x0 __asm__("x0") = a0;
    register long x1 __asm__("x1") = a1;
    register long x2 __asm__("x2") = a2;
    register long x3 __asm__("x3") = a3;
    register long x4 __asm__("x4") = a4;
    register long x5 __asm__("x5") = a5;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5) : "memory");
    return x0;
}
void _start(void) {
    char buf[64];
    long fd = sc6(56, -100, (long)"$FULL_GUEST", 0, 0, 0, 0);
    if (fd < 0) sc6(94, 1, 0, 0, 0, 0, 0);
    long n = sc6(63, fd, (long)buf, 12, 0, 0, 0);
    sc6(57, fd, 0, 0, 0, 0, 0);
    if (n != 12) sc6(94, 2, 0, 0, 0, 0, 0);
    sc6(64, 1, (long)"PASS\n", 5, 0, 0, 0);
    sc6(94, 0, 0, 0, 0, 0, 0);
}
EOF
clang -target aarch64-linux-android28 -ffreestanding -O2 -nostdlib -static -fuse-ld=lld \
    -Wl,-e,_start "$TMP/longpath.c" -o "$LOWER/bin/longpath"
chmod 0755 "$LOWER/bin/longpath"
out5="$("$SHIM" --rootfs "$LOWER" --run-dir "$RUN_DIR" -- /bin/longpath)"
[[ "$out5" == "PASS" ]]
echo "    OK ($out5, guest path len=${#FULL_GUEST})"

echo "ALL MINI ROOTFS SHIM-CORE TESTS PASSED!"
