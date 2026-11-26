#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""
deploy_workshop.py —— 把 anki-gpui 的 release 构建发布到 C:\\workshop\\anki-gpui-<版本>。

逻辑与本机其他 Windows 应用（flowtary / vigorhub / desktop / twinkle /
taskinformer / taskinformer-slint）的 deploy_workshop 保持一致：

    0. 【构建前】justfile 先调 `--bump-only`：读 Cargo.toml 里 [package] 段的 version，
       把 patch 位 +1（如 0.1.0 -> 0.1.1）并写回，让接下来的 cargo build 带上新版本号；
    1. `--no-bump` 模式把 release exe 拷进 C:\\workshop\\anki-gpui-<ver>\\anki-gpui.exe；
    2. 自检「构建产物比 Cargo.toml 新」，抓「压根没重新构建」这种假部署。

    与别的项目的唯一区别：anki-gpui 用共享 target-dir（.cargo/config.toml 指向
    ../anki-desktop/out/rust），release exe 不在默认的 target/release/ 下，而在
    ../anki-desktop/out/rust/release/。路径在 BINARY / PROBE 里写死，改 target-dir
    时必须同步改这里。

版本号必须在构建**之前**推进：

    Cargo 把 package.version 编进产物（CARGO_PKG_VERSION）。如果「先构建、再 bump、
    再拷贝」，那么 anki-gpui-<ver> 目录里的 exe 其实带着 <ver-1> 的号 ——
    目录名与二进制内部版本对不上，回头根本分不清哪个目录是哪个构建。

为什么 bump 之后不能再加 --locked：

    Cargo.lock 里记着根包自己的版本号（name = "anki-gpui" 那一条）。改了
    Cargo.toml 的 version 而 lock 没跟着变时，cargo build --locked 会直接报
    「the lock file ... needs to be updated but --locked was passed」。
    这里只动版本号、不涉及依赖解析，让 cargo 自己更新 lock 即可。

用法（由 justfile 的 deploy-workshop 按此顺序调用）：

    python tools/deploy_workshop.py --bump-only   # 1) 先推进版本号并写回 Cargo.toml
    cargo build --release --bins                  # 2) 用新版本号构建（exe + probe）
    python tools/deploy_workshop.py --no-bump     # 3) 拷贝 + 自检
    python tools/deploy_workshop.py --run-latest  # 4) 启动版本号最新的那份部署
"""
import argparse
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)

CARGO_TOML = os.path.join(ROOT, "Cargo.toml")
# 共享 target-dir：见 .cargo/config.toml 的 [build] target-dir。
SHARED_TARGET = os.path.normpath(os.path.join(ROOT, "..", "anki-desktop", "out", "rust"))
BINARY = os.path.join(SHARED_TARGET, "release", "anki-gpui.exe")
PROBE = os.path.join(SHARED_TARGET, "release", "anki-gpui-probe.exe")

WORKSHOP = r"C:\workshop"
APP_NAME = "anki-gpui"
EXE_NAME = "anki-gpui.exe"
PROBE_NAME = "anki-gpui-probe.exe"

# ---------------- 版本号读写（只动 [package] 段，且逐字节保留其余内容） ----------------

def package_version_span(text):
    """定位 [package] 段里 version 的值区间，返回 (version, start, end)。

    必须限定在 [package] 段内：Cargo.toml 的依赖项（slint = "1.19.1" 等）也带
    version 字段，全局搜会抓错地方。$ 前必须容忍 \r —— 本机 autocrlf=true，
    检出的文件是 CRLF，[package]\r\n 会让 [ \t]*$ 匹配失败。
    """
    section = re.search(r"(?ms)^\[package\][ \t]*\r?$(.*?)(?=^\[|\Z)", text)
    if not section:
        raise SystemExit("Cargo.toml 里找不到 [package] 段")

    body_start = section.start(1)
    found = re.search(r'(?m)^[ \t]*version[ \t]*=[ \t]*"([^"]+)"', section.group(1))
    if not found:
        raise SystemExit("Cargo.toml 的 [package] 段里找不到 version")

    return found.group(1), body_start + found.start(1), body_start + found.end(1)


def bump_patch(version):
    """'0.1.0' -> '0.1.1'。只接受纯 x.y.z（带预发布后缀的一律拒绝，避免瞎猜）。"""
    parts = version.split(".")
    if len(parts) != 3 or not all(p.isdigit() for p in parts):
        raise SystemExit(f"版本号不是 x.y.z 形式，无法推进 patch：{version!r}")
    parts[2] = str(int(parts[2]) + 1)
    return ".".join(parts)


def read_file_raw(path):
    """按原样读（newline='' 关闭换行转换），避免写回时把 CRLF 变成 LF。"""
    with open(path, "r", encoding="utf-8", newline="") as fh:
        return fh.read()


def write_file_raw(path, text):
    with open(path, "w", encoding="utf-8", newline="") as fh:
        fh.write(text)


def bump_in_file():
    """把 Cargo.toml 的 patch 位 +1 并写回，返回 (旧版本, 新版本)。"""
    text = read_file_raw(CARGO_TOML)
    base, start, end = package_version_span(text)
    new = bump_patch(base)
    write_file_raw(CARGO_TOML, text[:start] + new + text[end:])
    return base, new


# ---------------- 启动最近一次部署 ----------------

def run_latest():
    """启动 C:\\workshop 下版本号最大的 anki-gpui-<ver>\\anki-gpui.exe。

    按版本数值排序而不是目录名字典序，否则 0.1.10 会排在 0.1.9 前面。
    DETACHED_PROCESS 让 GUI 进程脱离 shell，避免 just 一直等着不返回。
    """
    if not os.path.isdir(WORKSHOP):
        raise SystemExit(f"{WORKSHOP} 不存在 —— 请先执行 just deploy-workshop")

    candidates = []
    for name in os.listdir(WORKSHOP):
        if not name.startswith(APP_NAME + "-"):
            continue
        raw = name[len(APP_NAME) + 1:]
        parts = raw.split(".")
        if len(parts) != 3 or not all(p.isdigit() for p in parts):
            continue
        exe = os.path.join(WORKSHOP, name, EXE_NAME)
        if os.path.isfile(exe):
            candidates.append((tuple(map(int, parts)), name, exe))

    if not candidates:
        raise SystemExit(f"{WORKSHOP} 下没有可用的 {APP_NAME}-<版本>\\{EXE_NAME}")

    _, name, exe = max(candidates, key=lambda c: c[0])
    flags = 0
    if hasattr(subprocess, "DETACHED_PROCESS"):
        flags = subprocess.DETACHED_PROCESS | subprocess.CREATE_NEW_PROCESS_GROUP
    proc = subprocess.Popen(
        [exe], cwd=os.path.dirname(exe), creationflags=flags,
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL, close_fds=True,
    )
    print(f"[run] 已启动 {name}：{exe} (pid {proc.pid})")


# ---------------- 主流程 ----------------

def main() -> None:
    ap = argparse.ArgumentParser(
        description="把 anki-gpui 的 release 构建发布到 C:\\workshop\\anki-gpui-<版本>")
    ap.add_argument("--bump-only", action="store_true",
                    help="只把 Cargo.toml 的 patch +1 并写回（构建前调用），不做拷贝")
    ap.add_argument("--no-bump", action="store_true",
                    help="按 Cargo.toml 当前版本部署、不再 +1（版本号已由 --bump-only 推进）")
    ap.add_argument("--run-latest", action="store_true",
                    help="不构建、不部署，直接启动 C:\\workshop 下版本号最新的那份")
    args = ap.parse_args()

    if sum((args.bump_only, args.no_bump, args.run_latest)) > 1:
        raise SystemExit("--bump-only / --no-bump / --run-latest 只能单独使用")

    if args.run_latest:
        run_latest()
        return

    if args.bump_only:
        base, new = bump_in_file()
        print(f"[ver] 构建前先推进版本号：{base} -> {new}")
        return

    version, _, _ = package_version_span(read_file_raw(CARGO_TOML))
    if args.no_bump:
        print(f"[ver] 版本号: {version}（已由 --bump-only 提前推进，本次不再 +1）")
    else:
        base, version = bump_in_file()
        print(f"[ver] 版本号: {base} -> {version}（已写回 Cargo.toml）")

    if not os.path.isfile(BINARY):
        raise SystemExit(f"构建产物不存在：{BINARY}\n请先执行 cargo build --release --bins")

    target = os.path.join(WORKSHOP, f"{APP_NAME}-{version}")
    os.makedirs(target, exist_ok=True)
    dest_exe = os.path.join(target, EXE_NAME)
    # 不做 rmtree：版本化目录里可能还放着用户的东西，只覆盖 exe 本身。
    shutil.copy2(BINARY, dest_exe)
    print(f"[done] exe: {dest_exe}")

    # probe 与 exe 同批构建；有就一起带上，缺了只警告（probe 是辅助工具，不影响主程序）。
    if os.path.isfile(PROBE):
        dest_probe = os.path.join(target, PROBE_NAME)
        shutil.copy2(PROBE, dest_probe)
        print(f"[done] probe: {dest_probe}")
    else:
        print(f"[warn] probe 产物不存在：{PROBE}；主程序不受影响")

    # 自检：构建产物必须比 Cargo.toml 新（防止「根本没重新构建」就照旧拷贝）。
    if os.path.getmtime(BINARY) < os.path.getmtime(CARGO_TOML):
        print(f"[warn] release exe 比 Cargo.toml 还旧 —— 这次很可能没有真正重建。")
        print("       先跑 just release，再执行 deploy-workshop。")
        sys.exit(1)


if __name__ == "__main__":
    main()
