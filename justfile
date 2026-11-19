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
