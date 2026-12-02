#!/usr/bin/env python3
"""ProDoc 文档图重排与几何自检（自左向右的树）。

按「分层在 x、兄弟在 y」的规则重算 `document/` 下所有 `.md` 参数区的 `x` / `y` /
`link`，并用**真实渲染器几何**校验结果。规则的理由写在
`document/documentation-guide.md`「坐标：一棵自左向右的树」一节；本脚本是那套
规则的唯一实现。

用法:
    python3 tools/prodoc_layout.py                   # 只打印排布表（dry-run）
    python3 tools/prodoc_layout.py --write            # 落盘（只改 x / y / link 三行）
    python3 tools/prodoc_layout.py --verify           # 校验「按本次规则落盘」是否干净
    python3 tools/prodoc_layout.py --write --verify   # 落盘并校验
    python3 tools/prodoc_layout.py --verify --from-disk   # 校验磁盘上的现有坐标

    --docrenderer PATH   DocRenderer 仓库路径（校验用；默认自动探测）
    --json PATH          把图数据另存一份 JSON（调试用）

校验需要 [DocRenderer] 检出：贝塞尔路由、分层布局的长边拐点一律调用它的
`prodoc-core` 源码，绝不在这里复写一份——复写会与渲染器静默漂移，届时校验通过
而画布上照样穿框，比没有校验更糟。

退出码: 0 干净 / 1 校验发现问题或断链 / 2 环境或输入错误
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path

# ---------------------------------------------------------------- 布局规则
# 与 documentation-guide.md「坐标：一棵自左向右的树」一一对应。

#: 层距（列）：框宽 220 + 80 间隙。间隙要放得下贝塞尔的控制点
#: （`max(24, min(距离×0.45, 96))`），否则相邻两列的边会叠在一起。
DX = 300

#: 兄弟距（行）：框高 96 + 72 间隙。同一列里兄弟之间不需要弧顶空间，
#: 只要标签（若有）不压下一框。
DY = 168

#: 两棵树之间的额外留白：一个空行的 60%。同层不同子树的框挨太近，
#: 读者会误以为它们是兄弟。
FAMILY_GAP = 100

#: 画布左上留白。
BASE_X = 48
BASE_Y = 48

#: 显式连接边。缺省交给渲染器自动选边——树是自左向右画的，父在左子在右，
#: 两框的 x 区间不重叠，渲染器（`direction: lr`）必然选「右出左进」。
#: 这里只列自动选边会出错的那些：`源边>目标边`。
SIDES: dict[tuple[str, str], str] = {}

#: 框尺寸取渲染器缺省值（不在参数区声明 w/h 时）。
BOX_W, BOX_H = 220, 96

#: 流向。写进图数据的 JSON 交给校验脚本，让它按同一套出/入边采样。
DIRECTION = "lr"

DEFAULT_DOC_ROOT = Path(__file__).resolve().parent.parent / "document"
VERIFY_SCRIPT = Path(__file__).resolve().parent / "prodoc_verify.mjs"
DOCRENDERER_CANDIDATES = [
    Path.home() / "src/DocRenderer",
    Path.home() / "code_file/gitlab/echo-tech/DocRenderer",
    Path.home() / "DocRenderer",
]

#: 面板上跑的 prodoc-core 构建产物（`pure.js`）。它是校验的首选来源：
#: 校验要和**画布上真正在跑的那份**对齐，而不是与上游源码对齐。
PANEL_CORE_CANDIDATES = [
    Path.home() / "work/agent-module-prodoc/panel-ui/vendor/prodoc-core/pure.js",
]


def fail(message: str):
    """输入或环境错误：打印原因并以退出码 2 结束。"""
    print(message, file=sys.stderr)
    raise SystemExit(2)


# ---------------------------------------------------------------- 参数区
def split_front(text: str):
    """拆出参数区行与正文；无参数区返回 (None, text)。"""
    lines = text.split("\n")
    if not lines or lines[0].strip() != "---":
        return None, text
    for i in range(1, len(lines)):
        if lines[i].strip() == "---":
            return lines[1:i], "\n".join(lines[i + 1:])
    return None, text


def unquote(value: str) -> str:
    value = value.strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
        return value[1:-1]
    return value


def split_list(inner: str):
    """按逗号切内联列表，尊重引号。"""
    parts, buf, quote = [], "", None
    for ch in inner:
        if quote:
            buf += ch
            if ch == quote:
                quote = None
        elif ch in "\"'":
            quote = ch
            buf += ch
        elif ch == ",":
            parts.append(buf.strip())
            buf = ""
        else:
            buf += ch
    if buf.strip():
        parts.append(buf.strip())
    return [p for p in parts if p]


def parse_value(key: str, raw: str):
    raw = raw.strip()
    if raw.startswith("[") and raw.endswith("]"):
        return [unquote(p) for p in split_list(raw[1:-1].strip())]
    if key in ("x", "y", "w", "h") or re.fullmatch(r"-?\d+", raw):
        try:
            return int(raw)
        except ValueError:
            pass
    return unquote(raw)


def read_docs(root: Path) -> dict:
    docs = {}
    for path in sorted(root.rglob("*.md")):
        text = path.read_text(encoding="utf-8")
        front, body = split_front(text)
        rel = str(path.relative_to(root))
        if front is None:
            docs[rel] = {"path": path, "rel": rel, "fm": None, "body": text}
            continue

        keys, raw = [], {}
        for line in front:
            match = re.match(r"^([A-Za-z_][\w-]*):\s*(.*)$", line)
            if match:
                keys.append(match.group(1))
                raw[match.group(1)] = match.group(2)

        links = []
        for entry in parse_value("link", raw["link"]) if "link" in raw else []:
            bits = [b.strip() for b in entry.split("|")]
            links.append({
                "to": unquote(bits[0]),
                "label": unquote(bits[1]) if len(bits) > 1 and bits[1] else None,
                "side": bits[2] if len(bits) > 2 and bits[2] else None,
            })

        docs[rel] = {
            "path": path,
            "rel": rel,
            "fm": front,
            "keys": keys,
            "raw": raw,
            "body": body,
            "id": unquote(raw.get("id", rel[:-3])),
            "x": parse_value("x", raw["x"]) if "x" in raw else None,
            "y": parse_value("y", raw["y"]) if "y" in raw else None,
            "links": links,
        }
    return docs


def compute_layout(by_id: dict) -> dict:
    """返回 {id: (x, y)}。一棵（或几棵）自左向右的树。

    三条规则，都不依赖具体文档 id（换一批文档照样成立）：

    1. **x 只由深度决定**：`x = BASE_X + depth * DX`。深度 = 从根往下数
       第几层（`link` 的方向），同层的框因此在同一列——读者沿 x 轴读到的
       就是「读到第几跳」。
    2. **y 按树的遍历顺序分配**：叶子依次占行，父取**第一个与最后一个子
       的中点**（经典 tidy 树）。这样父框永远落在自己子树的正中，从父出发
       的边是短的扇形，而不是一条长斜线穿到最远的子。
    3. **多棵树之间留一个空行**：`document/` 有几个根（`index` + 可能被
       断链隔开的子图）时，各占一段行区间，段间留 `FAMILY_GAP`——挨得太齐
       会让读者以为它们是兄弟。
    """
    # by_id 以**相对路径**为键（同 id 的另一份文件不该覆盖它），排布按 id 走。
    parent, children = {}, {d["id"]: [] for d in by_id.values()}
    for doc in by_id.values():
        for link in doc["links"]:
            if link["to"] not in by_id:
                continue
            if link["to"] in parent:
                fail(
                    f"doc {link['to']} 有多个父节点（{parent[link['to']]} / {doc['id']}）；"
                    "文档规范要求一个框只被一条 link 指向"
                )
            parent[link["to"]] = doc["id"]
            children[doc["id"]].append(link["to"])

    # 环检测：`link` 是**导航**不是引用。子文档指回父文档（或任意 A→…→A）
    # 会让渲染器把环上成员塞进同一个强连通分量、排在同一层，"父子"关系在
    # 画布上就消失了。这里在排序之前先查，报出整条环路径。
    state: dict = {i: 0 for i in children}     # 0=未访问 1=在栈上 2=已完成

    def assert_acyclic(node: str, stack: list):
        state[node] = 1
        stack.append(node)
        for kid in children[node]:
            if state.get(kid) == 1:
                loop = stack[stack.index(kid):] + [kid]
                fail("检测到循环连线：" + " → ".join(loop) +
                     "\n  画布 `link` 只表达主干导航（父 → 直接子文档）；"
                     "交叉引用请写正文相对链接")
            if state.get(kid) == 0:
                assert_acyclic(kid, stack)
        stack.pop()
        state[node] = 2

    for node in children:
        if state[node] == 0:
            assert_acyclic(node, [])

    # 根：没有父节点的框。按 `link` 的书写顺序（父文档 fork 的顺序）遍历，
    # 而不是按文件路径——否则改个文件名就会让画布上的上下次序变掉。
    roots = [d["id"] for d in by_id.values() if d["id"] not in parent]

    pos: dict = {}
    cursor = 0.0     # 行游标（y）。细分到 0.5 是为了让父落在两个子的正中。

    def place(node: str, depth: int) -> float:
        """排布 node 的子树，返回 node 的 y。"""
        nonlocal cursor
        kids = children[node]
        if not kids:
            y = cursor
            cursor += DY
        else:
            first = place(kids[0], depth + 1)
            for kid in kids[1:]:
                place(kid, depth + 1)
            last = pos[kids[-1]][1]
            y = (first + last) / 2
        pos[node] = (BASE_X + depth * DX, y)
        return y

    for index, root in enumerate(roots):
        if index > 0:
            cursor += FAMILY_GAP
        place(root, 0)

    # 兜底：环上成员或断链隔开的子图（正常情况下前面已经 fail 掉）
    for node in children:
        if node not in pos:
            pos[node] = (BASE_X, cursor)
            cursor += DY

    return {node: (int(round(x)), int(round(y))) for node, (x, y) in pos.items()}


# ---------------------------------------------------------------- 落盘
def write_layout(by_id: dict, pos: dict) -> None:
    """只改 `x` / `y` / `link` 三行，其余参数与正文原样保留。"""
    for doc in by_id.values():
        x, y = pos[doc["id"]]
        out, seen_pos = [], False
        for key in doc["keys"]:
            if key == "x":
                out.append(f"x: {x}")
                seen_pos = True
            elif key == "y":
                out.append(f"y: {y}")
            elif key == "link":
                entries = []
                for link in doc["links"]:
                    side = SIDES.get((doc["id"], link["to"]))
                    bits = [link["to"]]
                    if link["label"]:
                        bits.append(link["label"])
                    if side:
                        bits.append(side)
                    entries.append(" | ".join(bits))
                if entries:
                    body = ", ".join(f'"{e}"' if " " in e else e for e in entries)
                    out.append(f"link: [{body}]")
                else:
                    out.append("link: []")
            else:
                out.append(f"{key}: {doc['raw'][key]}")
        if not seen_pos:
            out.extend([f"x: {x}", f"y: {y}"])
        text = "---\n" + "\n".join(out) + "\n---\n" + doc["body"]
        doc["path"].write_text(text, encoding="utf-8")


# ---------------------------------------------------------------- 图数据
def build_graph(by_id: dict, pos: dict) -> dict:
    boxes = [
        {
            "id": d["id"],
            "x": pos[d["id"]][0],
            "y": pos[d["id"]][1],
            "w": BOX_W,
            "h": BOX_H,
        }
        for d in by_id.values()
    ]
    relations, broken = [], []
    for doc in by_id.values():
        for link in doc["links"]:
            if link["to"] not in by_id:
                broken.append(f"{doc['id']} -> {link['to']}")
                continue
            side = SIDES.get((doc["id"], link["to"]))
            from_side, to_side = side.split(">") if side else (None, None)
            relations.append({
                "from": doc["id"],
                "to": link["to"],
                "fromSide": from_side,
                "toSide": to_side,
            })
    return {"direction": DIRECTION, "boxes": boxes, "relations": relations, "broken": broken}


# ---------------------------------------------------------------- 自检
def resolve_core(explicit: str | None) -> Path:
    """定位校验用的几何实现。

    顺序：`--docrenderer` → `PRODOC_CORE` → `PRODOC_RENDERER` → 内置候选。
    前两者可以指向 **JS bundle**（`pure.js`）或 **TS 源码目录**；后两者是检出目录。
    """
    for raw, label in ((explicit, "--docrenderer"), (os.environ.get("PRODOC_CORE"), "PRODOC_CORE")):
        if not raw:
            continue
        path = Path(raw).expanduser()
        if path.is_file() or (path.is_dir() and (path / "edge-router.ts").is_file()):
            return path
        if path.is_dir() and (path / "packages/prodoc-core/src").is_dir():
            return path / "packages/prodoc-core/src"
        fail(f"{label} 指向的路径不是可用的 prodoc-core：{path}\n"
             f"  需要 JS bundle（含 bezierRouter）或含 edge-router.ts 的源码目录")

    env = os.environ.get("PRODOC_RENDERER")
    if env:
        path = Path(env).expanduser() / "packages/prodoc-core/src"
        if (path / "edge-router.ts").is_file():
            return path
        fail(f"PRODOC_RENDERER={env} 下没有 packages/prodoc-core/src/edge-router.ts")

    for bundle in PANEL_CORE_CANDIDATES:
        if bundle.is_file():
            return bundle
    for candidate in DOCRENDERER_CANDIDATES:
        path = candidate / "packages/prodoc-core/src"
        if (path / "edge-router.ts").is_file():
            return path
    fail(
        "找不到可用的 prodoc-core（校验需要真实的贝塞尔路由与分层布局）。\n"
        "  两种给法：\n"
        "    PRODOC_CORE=<prodoc 模块的 vendor/prodoc-core/pure.js>   # 面板上跑的那份\n"
        "    --docrenderer <DocRenderer 检出>                          # 上游源码\n"
        "  候选路径：" + "、".join(str(p) for p in DOCRENDERER_CANDIDATES) + "\n"
        "  校验故意不降级：复写一份路由算法必然与渲染器漂移，那样的通过比不校验更有害。"
    )


def verify(graph: dict, core: Path) -> int:
    """把图数据喂给 `prodoc_verify.mjs`。

    `core` 可以是 **JS 构建产物**（`pure.js` 这类 bundle，直接 import），也可以是
    **TypeScript 源码目录**（`prodoc-core/src`，要用 `--import tsx` 跑）。
    bundle 更常用：它正是面板上跑的那份代码，校验与画布不会有两套说法。
    """
    env = dict(os.environ, PRODOC_CORE=str(core))
    command = [os.environ.get("NODE", "node")]
    if core.is_dir():
        command += ["--import", "tsx"]
    command.append(str(VERIFY_SCRIPT))
    result = subprocess.run(
        command,
        input=json.dumps(graph, ensure_ascii=False),
        text=True,
        env=env,
    )
    return result.returncode


def main() -> int:
    parser = argparse.ArgumentParser(description="ProDoc 文档图重排（自左向右）")
    parser.add_argument("--root", default=str(DEFAULT_DOC_ROOT), help="文档根目录")
    parser.add_argument("--write", action="store_true", help="落盘（只改 x / y / link）")
    parser.add_argument("--verify", action="store_true", help="按渲染器几何自检")
    parser.add_argument("--from-disk", action="store_true",
                        help="校验磁盘上的现有坐标，而不是本次排布结果")
    parser.add_argument("--docrenderer", default=None, help="DocRenderer 检出路径")
    parser.add_argument("--json", default=None, help="把图数据另存一份 JSON")
    args = parser.parse_args()

    root = Path(args.root).expanduser()
    if not root.is_dir():
        fail(f"文档根目录不存在: {root}")

    docs = read_docs(root)
    # 下游（布局 / 落盘 / 图数据）一律按 **id** 寻址：`link` 写的是 id。
    # 没有参数区的文件不参与——它们不是图上的框。
    by_id = {d["id"]: d for d in docs.values() if d.get("fm") is not None}
    if not by_id:
        fail(f"{root} 下没有带参数区的 .md")

    if args.from_disk:
        missing = [i for i, d in by_id.items() if d["x"] is None or d["y"] is None]
        if missing:
            print(f"提示：{len(missing)} 个框没有显式坐标，按 (0,0) 参与校验", file=sys.stderr)
        pos = {i: (d["x"] if d["x"] is not None else 0,
                   d["y"] if d["y"] is not None else 0)
               for i, d in by_id.items()}
    else:
        pos = compute_layout(by_id)
        if args.write:
            write_layout(by_id, pos)
            print(f"已落盘 {len(pos)} 个框 → {root}")

    graph = build_graph(by_id, pos)
    if graph["broken"]:
        print("断链（link 指向不存在的 id）：", file=sys.stderr)
        for item in graph["broken"]:
            print("  - " + item, file=sys.stderr)
        return 1

    # 排布表
    print(f"框 {len(graph['boxes'])} · 连线 {len(graph['relations'])} · 流向 {DIRECTION}")
    by_layer: dict = {}
    for doc in by_id.values():
        x = pos[doc["id"]][0]
        by_layer.setdefault(x, []).append(doc["id"])
    for x in sorted(by_layer):
        print(f"  x={x:<6} {len(by_layer[x]):>2} 个  " + " ".join(sorted(by_layer[x])[:6])
              + (" …" if len(by_layer[x]) > 6 else ""))

    if args.json:
        Path(args.json).write_text(json.dumps(graph, ensure_ascii=False, indent=1), encoding="utf-8")
        print(f"图数据已存 {args.json}")

    if not args.verify:
        return 0

    return verify(graph, resolve_core(args.docrenderer))


if __name__ == "__main__":
    raise SystemExit(main())
