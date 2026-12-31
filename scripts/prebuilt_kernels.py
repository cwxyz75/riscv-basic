#!/usr/bin/env python3
"""The kernel images CI builds once and boots in other jobs (`.github/actions/prebuilt-kernels`; TESTING.md, Budgets).

  result RESULT           exit 1 unless the build job's result is `success`
  pack TAR PATH...        put target/PATH... into TAR, with the commit they were built from and their checksums
  unpack TAR              extract into target/, and exit 1 unless the commit is the one checked out and every checksum holds
  --self-test             the negative controls of all three
"""
import hashlib, io, json, os, subprocess, sys, tarfile, tempfile

MANIFEST = "prebuilt.json"


def die(why):
    print(f"prebuilt_kernels: {why}", file=sys.stderr)
    sys.exit(1)


def head():
    return subprocess.run(["git", "rev-parse", "HEAD"], check=True, capture_output=True, text=True).stdout.strip()


def digest(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for part in iter(lambda: f.read(1 << 20), b""):
            h.update(part)
    return h.hexdigest()


def result(value):
    if value != "success":
        die(f"the build job did not succeed (result {value!r}): there is no kernel to boot, and this job fails")


def pack(tar, paths, commit, target="target"):
    # (the names of the user programs' functions go with each kernel that has them: `kernel/build.rs`)
    paths = paths + [p + ".syms" for p in paths if os.path.exists(os.path.join(target, p + ".syms"))]
    files = {p: digest(os.path.join(target, p)) for p in paths}
    manifest = json.dumps({"commit": commit, "files": files}).encode()
    with tarfile.open(tar, "w") as t:
        info = tarfile.TarInfo(MANIFEST)
        info.size = len(manifest)
        t.addfile(info, io.BytesIO(manifest))
        for p in paths:
            t.add(os.path.join(target, p), arcname=p)
    for p, d in files.items():
        print(f"prebuilt_kernels: {os.path.getsize(os.path.join(target, p))} bytes {d[:16]} {p}")
    print(f"prebuilt_kernels: {os.path.getsize(tar)} bytes in {tar}, from {commit}")


def unpack(tar, commit, target="target"):
    with tarfile.open(tar) as t:
        manifest = json.load(t.extractfile(MANIFEST))
        if manifest["commit"] != commit:
            die(f"the kernels were built from {manifest['commit']}, and {commit} is checked out")
        names = sorted(n for n in t.getnames() if n != MANIFEST)
        if not names or names != sorted(manifest["files"]) or any(n.startswith("/") or ".." in n.split("/") for n in names):
            die(f"the archive holds {names}, and its manifest names {sorted(manifest['files'])}")
        for n in names:
            out = os.path.join(target, n)
            os.makedirs(os.path.dirname(out), exist_ok=True)
            # (a file the cargo cache restored goes first: nothing but the archive's bytes can be booted)
            if os.path.lexists(out):
                os.remove(out)
            with t.extractfile(n) as src, open(out, "wb") as dst:
                dst.write(src.read())
    for n, d in manifest["files"].items():
        if digest(os.path.join(target, n)) != d:
            die(f"{n} is not what the build job made (checksum)")
        print(f"prebuilt_kernels: {n} from {commit}")


def self_test():
    def fails(f, *a):
        try:
            f(*a)
        except SystemExit as e:
            return e.code == 1
        return False

    result("success")
    bad = [v for v in ("failure", "cancelled", "skipped", "") if not fails(result, v)]
    with tempfile.TemporaryDirectory() as d:
        src, dst, tar = os.path.join(d, "a"), os.path.join(d, "b"), os.path.join(d, "k.tar")
        os.makedirs(os.path.join(src, "x"))
        with open(os.path.join(src, "x", "kernel"), "w") as f:
            f.write("image")
        pack(tar, ["x/kernel"], "c1", src)
        os.makedirs(os.path.join(dst, "x"))
        with open(os.path.join(dst, "x", "kernel"), "w") as f:
            f.write("stale")
        unpack(tar, "c1", dst)
        if digest(os.path.join(dst, "x", "kernel")) != digest(os.path.join(src, "x", "kernel")):
            bad.append("a stale file was kept")
        if not fails(unpack, tar, "c2", dst):
            bad.append("another commit's kernels were taken")
        data = open(tar, "rb").read()
        with open(tar, "wb") as f:
            f.write(data.replace(b"image", b"imagf"))
        if not fails(unpack, tar, "c1", dst):
            bad.append("a changed kernel was taken")
    if bad:
        die(f"self-test: {bad}")
    print("prebuilt_kernels self-test: ok")


def main(argv):
    if argv == ["--self-test"]:
        self_test()
    elif len(argv) == 2 and argv[0] == "result":
        result(argv[1])
    elif len(argv) >= 3 and argv[0] == "pack":
        pack(argv[1], argv[2:], head())
    elif len(argv) == 2 and argv[0] == "unpack":
        unpack(argv[1], head())
    else:
        die(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
