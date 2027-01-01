#!/usr/bin/env python3
"""把单个插件的发布条目 upsert 进仓库根 catalog.json。

用法：
    scripts/update-catalog.py plugins/<name> [--version X.Y.Z] [--tag TAG]
                              [--download-url URL] [--public-key-url URL]
                              [--repo-slug OWNER/REPO]

数据来源（目录声明必须与最终签名包一致）：
- plugins/<name>/dist/<name>.tmap：build-package.sh 产出的最终签名包，
  目录条目从包内 manifest.json 的原始字节解析而来（不是仅信源码树）；
- plugins/<name>/manifest.json：自述清单，须与签名包内 manifest.json
  逐字节一致（防止打包后改了源码清单导致目录声明与签名包脱节）；
- plugins/<name>/dist/<name>.tmap.sha256：build-package.sh 的产物校验和，
  须与 dist/<name>.tmap 实际 sha256 一致（防陈旧校验和入库）；
- 仓库根 public-key.txt：base64 ed25519 官方签名公钥，fingerprint =
  "sha256:" + sha256hex(base64decode(文件内容))。

`--check-manifest` 只做发布前校验（不改 catalog.json、不依赖 public-key.txt）：
在 tag 工作树里确认 dist 包的 sha / 归档成员 / 包内 manifest 与源码树
`manifest.json` 逐字节一致。发布流程把它放在创建 Release **之前**，避免
Release 已创建后才发现清单漂移。

说明：回写 catalog（不带 `--check-manifest`）只信最终签名包内的 manifest，
不再比对 main 工作树里的 `manifest.json`——回写时工作树已切到最新 main，
而签名包来自 tag；两者时间点不同，main 上的后续改动不应阻断已发布包的
目录回写（发布并发/顺序由发布流程串行保证）。

缺省推导（与 .github/workflows/release.yml 约定一致）：
- version：manifest.json 的 version；
- tag：<name>-v<version>（<name> 为 plugins/ 下目录名）；
- download_url：https://github.com/<repo>/releases/download/<tag>/<name>.tmap；
- public_key_url：https://raw.githubusercontent.com/<repo>/<tag>/public-key.txt；
- <repo>：origin remote 的 github.com slug，解析失败回落 DEFAULT_REPO。
"""

import argparse
import base64
import hashlib
import json
import pathlib
import re
import subprocess
import sys
import zipfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
DEFAULT_REPO = "liuyincs/tma-plugins-official"
# SemVer 2.0.0 官方正则（semver.org）：拒绝前导零、空标识等非法形态。
SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)


def repo_slug() -> str:
    try:
        url = subprocess.run(
            ["git", "remote", "get-url", "origin"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
    except Exception:
        return DEFAULT_REPO
    m = re.search(r"github\.com[:/]([^/]+)/([^/]+?)(?:\.git)?$", url)
    return f"{m.group(1)}/{m.group(2)}" if m else DEFAULT_REPO


def die(msg: str) -> "SystemExit":
    return SystemExit(f"error: {msg}")


# `.tmap` 归档必需条目（与 tma-plugin-sdk `pack` 布局一致）。
REQUIRED_ENTRIES = ("manifest.json", "plugin.wasm", "SIGNATURE.sig")
ICON_ENTRIES = ("icon.svg", "icon.png")


def read_packaged_manifest_bytes(tmap: pathlib.Path) -> bytes:
    """读最终签名包内 `manifest.json` 原始字节（验签输入的事实源）。

    校验归档成员完整且不重名（同名 `manifest.json` 会让按名读取只看到
    一份，不能证明与签名输入一致），返回原始字节供解析或逐字节比对。
    """
    try:
        with zipfile.ZipFile(tmap) as zf:
            names = zf.namelist()
            for entry in REQUIRED_ENTRIES:
                count = names.count(entry)
                if count != 1:
                    raise die(f"{tmap} 必需条目 {entry} 应恰有 1 份，实际 {count} 份")
            icons = [name for name in ICON_ENTRIES if name in names]
            if len(icons) > 1:
                raise die(f"{tmap} 同时含 {icons}（包格式至多一个 icon 条目）")
            return zf.read("manifest.json")
    except zipfile.BadZipFile as e:
        raise die(f"{tmap} 不是合法 .tmap 归档：{e}")


def parse_packaged_manifest(packaged_bytes: bytes, tmap: pathlib.Path) -> dict:
    try:
        manifest = json.loads(packaged_bytes)
    except Exception as e:  # noqa: BLE001 - 包内清单必须是合法 JSON
        raise die(f"{tmap} 包内 manifest.json 不是合法 JSON：{e}")
    if not isinstance(manifest, dict):
        raise die(f"{tmap} 包内 manifest.json 不是 JSON object")
    return manifest


def main() -> None:
    ap = argparse.ArgumentParser(description="upsert 插件条目进 catalog.json")
    ap.add_argument("plugin_dir", help="plugins/<name> 插件目录")
    ap.add_argument("--version", help="发布版本（缺省取签名包内 manifest.json 的 version，须与之一致）")
    ap.add_argument("--tag", help="release tag（缺省 <name>-v<version>）")
    ap.add_argument("--download-url", help="覆盖 .tmap 下载地址")
    ap.add_argument("--public-key-url", help="覆盖公钥文件地址")
    ap.add_argument("--repo-slug", help="覆盖 github.com 的 owner/repo")
    ap.add_argument(
        "--check-manifest",
        action="store_true",
        help="发布前校验：包 sha/归档成员/包内 manifest 与源码树 manifest 逐字节一致，不写 catalog",
    )
    args = ap.parse_args()

    plugin_dir = (ROOT / args.plugin_dir).resolve()
    name = plugin_dir.name

    manifest_path = plugin_dir / "manifest.json"
    if not manifest_path.is_file():
        raise die(f"缺 {manifest_path}（参数应为 plugins/<name> 插件目录）")

    sha_file = plugin_dir / "dist" / f"{name}.tmap.sha256"
    if not sha_file.is_file():
        raise die(f"缺 {sha_file}（先跑 scripts/build-package.sh {args.plugin_dir}）")
    sha = sha_file.read_text().split()[0].strip()
    if len(sha) != 64 or any(c not in "0123456789abcdefABCDEF" for c in sha):
        raise die(f"非法 SHA-256：{sha!r}")
    tmap = plugin_dir / "dist" / f"{name}.tmap"
    if not tmap.is_file():
        raise die(
            f"缺 {tmap}（先跑 scripts/build-package.sh {args.plugin_dir}，"
            "目录声明只能来自最终签名包）"
        )
    actual = hashlib.sha256(tmap.read_bytes()).hexdigest()
    if actual != sha.lower():
        raise die(f"{tmap} 实际 sha256 与 {sha_file} 不一致（产物陈旧？）")

    packaged_bytes = read_packaged_manifest_bytes(tmap)
    if args.check_manifest:
        if packaged_bytes != manifest_path.read_bytes():
            raise die(
                f"{tmap} 包内 manifest.json 与 {manifest_path} 不一致"
                f"（源码清单在打包后被改动，先重跑 scripts/build-package.sh）"
            )
        parse_packaged_manifest(packaged_bytes, tmap)
        print(f"ok: {tmap} sha / 归档成员 / 包内 manifest 与 {manifest_path} 一致")
        return

    # 目录声明的事实源：最终签名包内 manifest.json（验签输入原样字节）。
    manifest = parse_packaged_manifest(packaged_bytes, tmap)
    for key in ("id", "version", "abi"):
        if key not in manifest:
            raise die(f"{manifest_path} 缺必填字段 {key}")

    packaged_version = manifest["version"]
    version = args.version or packaged_version
    if version != packaged_version:
        raise die(
            f"--version {version!r} 与包内 manifest.json 的 version "
            f"{packaged_version!r} 不一致"
        )
    if not SEMVER_RE.match(version):
        raise die(f"version {version!r} 不是合法 SemVer")
    tag = args.tag or f"{name}-v{version}"
    slug = args.repo_slug or repo_slug()
    download_url = args.download_url or (
        f"https://github.com/{slug}/releases/download/{tag}/{name}.tmap"
    )
    public_key_url = args.public_key_url or (
        f"https://raw.githubusercontent.com/{slug}/{tag}/public-key.txt"
    )

    pubkey_path = ROOT / "public-key.txt"
    if not pubkey_path.is_file():
        raise die(
            f"缺 {pubkey_path}（官方签名公钥，tma-plugin-dev pubkey 导出后提交）"
        )
    try:
        pubkey_bytes = base64.b64decode(
            "".join(pubkey_path.read_text().split()), validate=True
        )
    except Exception as e:
        raise die(f"{pubkey_path} 不是合法 base64：{e}")
    fingerprint = f"sha256:{hashlib.sha256(pubkey_bytes).hexdigest()}"

    # 字段顺序与既有 catalog 样例一致；manifest 未声明的可选键不占位。
    entry = {
        "id": manifest["id"],
        "name": manifest.get("name"),
        "version": version,
        "description": manifest.get("description"),
        "author": manifest.get("author"),
        "homepage": manifest.get("homepage")
        or f"https://github.com/{slug}/tree/main/plugins/{name}",
        "abi": manifest["abi"],
        "permissions": manifest.get("permissions", []),
        "download_url": download_url,
        "sha256": sha,
        "public_key_url": public_key_url,
        "public_key_fingerprint": fingerprint,
    }
    entry = {k: v for k, v in entry.items() if v is not None}

    # 目录声明与最终签名包逐字段一致（entry 即由包内清单构造，这里再对
    # 一遍防未来改字段时漏掉包内事实源）。
    for key in ("id", "version", "abi", "permissions"):
        expected = packaged_version if key == "version" else manifest.get(key, [])
        if entry.get(key) != expected:
            raise die(
                f"catalog 条目 {key} 与签名包内 manifest 不一致："
                f"{entry.get(key)!r} ≠ {expected!r}"
            )

    catalog_path = ROOT / "catalog.json"
    catalog = json.loads(catalog_path.read_text())
    plugins = catalog.setdefault("plugins", [])
    for i, existing in enumerate(plugins):
        if existing.get("id") == entry["id"]:
            plugins[i] = entry
            verb = "updated"
            break
    else:
        plugins.append(entry)
        verb = "added"
    catalog_path.write_text(
        json.dumps(catalog, ensure_ascii=False, indent=2) + "\n"
    )
    print(f"catalog.json: {verb} {entry['id']} {version} (tag {tag})")


if __name__ == "__main__":
    try:
        main()
    except SystemExit:
        raise
    except Exception as e:  # noqa: BLE001 - 脚本化失败打印一行即可
        print(f"error: {e}", file=sys.stderr)
        raise SystemExit(1)
