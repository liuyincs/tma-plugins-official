#!/usr/bin/env python3
"""扫描 plugins/ 一级子目录发现插件并做契约校验，输出 CI matrix JSON。

用法：
    scripts/discover-plugins.py [--root <仓库根>]

契约（.github/workflows/test.yml 的 discover job 消费本脚本输出）：
- 扫描 <root>/plugins/ 的一级、非隐藏子目录（`.` 开头跳过）；symlink
  一律失败（插件目录必须是真实目录）；plugins/ 不存在或扫不到任何
  插件目录即失败；任一目录不合规整个发现失败；
- 目录名须为单个安全路径段（[A-Za-z0-9_-]+），拒绝 `./`/`..`/`$(` 等
  会改变路径或触发 shell 展开的名字；
- 每个插件目录必须同时含 manifest.json 与 Cargo.toml；
- manifest.json 必须是合法 JSON object，且 id/name/version 均为非空
  字符串；id 还须满足 docs/authoring.md 的规则：[A-Za-z0-9_] 按点
  分段、禁空段、≤200 字符；
- 版本一致性：manifest.json 的 version 须与 Cargo.toml `[package].version`
  及 Cargo.lock 里本 crate 的 `[[package]].version` 完全一致（三处同源，
  防止只改一处让发布校验/产物脱节）；
- abi 区间：manifest.json 的 abi 须为 {min, max}，各含整数 major/minor，
  且 min <= max（闭区间自洽；具体区间由各插件 tests/ 的 manifest 契约
  断言锁定）；
- 全部插件 id 全局唯一。

全部通过后向 stdout 打印单行 {"dir":["<目录名>",...]}（目录名字典序，
输出稳定），供 workflow 里 `matrix: ${{ fromJSON(...) }}` 直接消费。
错误一律写 stderr 并以非零退出。

--root 便于用临时 fixture 目录验证失败路径；缺省为脚本推导的仓库根。
"""

import argparse
import json
import pathlib
import re
import sys

try:
    import tomllib
except ImportError:  # Python < 3.11
    sys.exit("error: 需要 Python >= 3.11（tomllib 解析 Cargo.toml/Cargo.lock）")

ROOT = pathlib.Path(__file__).resolve().parents[1]
ID_RE = re.compile(r"^[A-Za-z0-9_]+(\.[A-Za-z0-9_]+)*$")
ID_MAX_LEN = 200
DIR_RE = re.compile(r"^[A-Za-z0-9_-]+$")
# SemVer 2.0.0 官方正则（semver.org）：拒绝前导零、空标识等非法形态。
SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)


def die(msg: str) -> "SystemExit":
    return SystemExit(f"error: {msg}")


def check_manifest(plugin_dir: pathlib.Path) -> tuple[str, str]:
    manifest_path = plugin_dir / "manifest.json"
    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except Exception as e:
        raise die(f"插件目录 {plugin_dir.name} 的 manifest.json 不是合法 JSON：{e}")
    if not isinstance(manifest, dict):
        raise die(f"插件目录 {plugin_dir.name} 的 manifest.json 不是 JSON object")
    for key in ("id", "name", "version"):
        value = manifest.get(key)
        if not isinstance(value, str) or not value.strip():
            raise die(
                f"插件目录 {plugin_dir.name} 的 manifest.json 字段 {key} "
                "缺失或不是非空字符串"
            )
    plugin_id = manifest["id"]
    if len(plugin_id) > ID_MAX_LEN or not ID_RE.fullmatch(plugin_id):
        raise die(
            f"插件目录 {plugin_dir.name} 的 id {plugin_id!r} 非法"
            "（要求 [A-Za-z0-9_] 按点分段、禁空段、≤200 字符）"
        )
    version = manifest["version"]
    if not SEMVER_RE.fullmatch(version):
        raise die(f"插件目录 {plugin_dir.name} 的 version {version!r} 不是合法 SemVer")
    check_abi(plugin_dir.name, manifest.get("abi"))
    return plugin_id, version


def check_abi(name: str, abi) -> None:
    """abi 闭区间自洽性：min/max 都是整数 major/minor 且 min <= max。"""
    if not isinstance(abi, dict):
        raise die(f"插件目录 {name} 的 manifest.json 缺 abi 区间对象")
    points = {}
    for bound in ("min", "max"):
        point = abi.get(bound)
        if not isinstance(point, dict):
            raise die(f"插件目录 {name} 的 abi.{bound} 缺失或不是 object")
        for part in ("major", "minor"):
            value = point.get(part)
            if (
                isinstance(value, bool)
                or not isinstance(value, int)
                or value < 0
                or value > 0xFFFFFFFF
            ):
                raise die(
                    f"插件目录 {name} 的 abi.{bound}.{part} 须为 u32 范围整数，"
                    f"收到 {value!r}"
                )
        points[bound] = (point["major"], point["minor"])
    if points["min"] > points["max"]:
        raise die(
            f"插件目录 {name} 的 abi 区间倒置：min {points['min']} > max {points['max']}"
        )


def check_versions(plugin_dir: pathlib.Path, manifest_version: str) -> None:
    """manifest / Cargo.toml / Cargo.lock 三处版本须完全一致。"""
    try:
        cargo = tomllib.loads((plugin_dir / "Cargo.toml").read_text(encoding="utf-8"))
    except Exception as e:  # noqa: BLE001 - 失败即报具体文件
        raise die(f"插件目录 {plugin_dir.name} 的 Cargo.toml 解析失败：{e}")
    package = cargo.get("package") or {}
    crate_name = package.get("name")
    cargo_version = package.get("version")
    if not isinstance(crate_name, str) or not crate_name:
        raise die(f"插件目录 {plugin_dir.name} 的 Cargo.toml 缺 [package].name")
    if cargo_version != manifest_version:
        raise die(
            f"插件目录 {plugin_dir.name} 版本不一致：manifest.json {manifest_version!r} "
            f"≠ Cargo.toml {cargo_version!r}"
        )
    lock_path = plugin_dir / "Cargo.lock"
    if not lock_path.is_file():
        raise die(f"插件目录 {plugin_dir.name} 缺 Cargo.lock（--locked 构建无法通过）")
    try:
        lock = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    except Exception as e:  # noqa: BLE001
        raise die(f"插件目录 {plugin_dir.name} 的 Cargo.lock 解析失败：{e}")
    own = [
        entry
        for entry in lock.get("package", [])
        if entry.get("name") == crate_name
    ]
    if len(own) != 1:
        raise die(
            f"插件目录 {plugin_dir.name} 的 Cargo.lock 里 {crate_name!r} 条目应恰有 1 条，"
            f"实际 {len(own)} 条"
        )
    if own[0].get("version") != manifest_version:
        raise die(
            f"插件目录 {plugin_dir.name} 版本不一致：Cargo.lock {crate_name} "
            f"{own[0].get('version')!r} ≠ manifest.json {manifest_version!r}"
        )


def discover(plugins_dir: pathlib.Path) -> list:
    if not plugins_dir.is_dir():
        raise die(f"缺插件根目录 {plugins_dir}")
    dirs = []
    for entry in sorted(plugins_dir.iterdir()):
        if entry.name.startswith("."):
            continue
        if entry.is_symlink():
            raise die(f"{entry} 是符号链接，插件目录必须是真实目录")
        if entry.is_dir():
            dirs.append(entry)
    if not dirs:
        raise die(f"{plugins_dir} 下没有任何插件目录")

    seen = {}  # plugin id -> 目录名
    names = []
    for plugin_dir in dirs:
        if not DIR_RE.fullmatch(plugin_dir.name):
            raise die(
                f"插件目录名 {plugin_dir.name!r} 非法"
                "（要求 [A-Za-z0-9_-]+，单个路径段）"
            )
        for filename in ("manifest.json", "Cargo.toml"):
            if not (plugin_dir / filename).is_file():
                raise die(f"插件目录 {plugin_dir.name} 缺 {filename}")
        plugin_id, version = check_manifest(plugin_dir)
        check_versions(plugin_dir, version)
        if plugin_id in seen:
            raise die(
                f"插件 id {plugin_id!r} 重复：目录 {seen[plugin_id]} 与 "
                f"{plugin_dir.name}"
            )
        seen[plugin_id] = plugin_dir.name
        names.append(plugin_dir.name)
    return names


def main() -> None:
    ap = argparse.ArgumentParser(
        description="发现 plugins/ 下插件并输出 CI matrix JSON"
    )
    ap.add_argument("--root", help="仓库根（缺省为脚本所在仓库）")
    args = ap.parse_args()
    root = pathlib.Path(args.root).resolve() if args.root else ROOT
    names = discover(root / "plugins")
    print(json.dumps({"dir": names}, separators=(",", ":")))


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except Exception as e:  # noqa: BLE001 - 脚本化失败打印一行即可
        print(f"error: {e}", file=sys.stderr)
        raise SystemExit(1)
