# anki-gpui 构建入口。仓库惯例：一律走 just，不要裸 cargo。
# 共享 cargo target-dir 由 .cargo/config.toml 指向 ../anki-desktop/out/rust。

default:
    @just --list

# 调试构建（含 probe）
build:
    cargo build --bins

# 运行（不隐式构建；构建走 just build）
run *ARGS:
    cargo build --bins
    ../anki-desktop/out/rust/debug/anki-gpui.exe {{ARGS}}

# 无头探针：开集合 → 取卡 → 编译 IR → 打印节点数，不开窗口
probe *ARGS:
    cargo build --bins
    ../anki-desktop/out/rust/debug/anki-gpui-probe.exe {{ARGS}}

# 全量测试（vectors/pairing/discovery/transport/round/ankiconnect + lib）
test:
    cargo test

# 图标一致性：每个 icon() 调用的名字都要在内嵌表里，每份 SVG 都要合法
check-icons:
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/check_icons.ps1

# 门禁：构建 + 全量测试 + 图标一致性。切片完成前必须绿。
verify:
    cargo build --bins
    cargo test
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/check_icons.ps1

# 发布构建（shared target-dir 下的 release exe）
release:
    cargo build --release --bins

# 打包 dist 产物（先跑 release；脚本会做新鲜度检查）
package:
    cargo build --release --bins
    powershell -ExecutionPolicy Bypass -File scripts/package.ps1

# 推进 Cargo.toml 的 patch 版本号（deploy-workshop 会在构建前调用）
bump-version:
    python tools/deploy_workshop.py --bump-only

# bump 必须在 cargo build 之前 —— 否则目录名是 0.1.1、里面的 exe 还带着 0.1.0 的号
# （版本号是编译期常量 CARGO_PKG_VERSION）。--no-bump 阶段会核对 exe 产物比
# Cargo.toml 新，抓「压根没重新构建」的假部署。
# 发布构建并部署到 C:\workshop\anki-gpui-<版本>\（每次 PATCH +1，带 exe + probe）。
deploy-workshop: bump-version
    cargo build --release --bins
    python tools/deploy_workshop.py --no-bump

# 启动最近一次部署到 workshop 的构建（不重新构建）。
# 直接从版本化目录启动，避免误跑共享 target-dir 里的开发产物。
run-workshop:
    @python tools/deploy_workshop.py --run-latest
