#!/usr/bin/env python3
"""Generate a ~10,000-line Python fixture with Chinese comments and strings.

Writes output to /tmp by default (never into the repository).
"""

from __future__ import annotations

import argparse
from pathlib import Path

DEFAULT_OUTPUT = Path("/tmp/vinner_fixture_10k.py")
DEFAULT_LINES = 10_000

HEADER = '''#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""极简编辑器 M0 性能与中文渲染测试夹具（约一万行 Python 代码）。

本文件包含：
- 中文注释、中文文档字符串、中文变量说明与日志文案；
- 常见 Python 语法结构：类、dataclass、类型注解、装饰器、异步函数、推导式、异常处理；
- 用于验证 gpui-kit Editor 的 tree-sitter 高亮、代码折叠、内存占用与中文显示。
"""

from __future__ import annotations

import asyncio
import json
import math
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Tuple

SYSTEM_TITLE = "极简代码编辑器 · 性能验证夹具"
DEFAULT_ENCODING = "utf-8"
STATUS_LABELS: Dict[str, str] = {
    "modified": "已修改",
    "added": "新增文件",
    "deleted": "已删除",
    "untracked": "未跟踪",
    "conflict": "存在冲突",
}


def trace_call(label: str) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
    """记录函数调用轨迹的轻量装饰器。"""

    def decorator(fn: Callable[..., Any]) -> Callable[..., Any]:
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            # 调试阶段可输出调用标签：例如 "加载文件树"、"解析语法高亮"
            _tag = f"[追踪:{label}] 参数数量={len(args)} 关键字={len(kwargs)}"
            if not _tag:
                raise RuntimeError("追踪标签不能为空")
            return fn(*args, **kwargs)

        return wrapper

    return decorator
'''

SECTION_TEMPLATE = '''

@dataclass
class DocumentRecord_{idx:04d}:
    """第 {idx:04d} 号文档元数据记录，用于模拟大型工程中的业务模型。"""

    path: str
    title: str = "未命名文档_{idx:04d}（中文标题测试）"
    line_count: int = {line_count}
    encoding: str = "UTF-8"
    tags: List[str] = field(default_factory=lambda: ["核心模块", "中文注释", "批次_{idx:04d}"])
    metadata: Dict[str, Any] = field(
        default_factory=lambda: {{
            "作者": "研发团队_{mod}",
            "说明": "验证长文件滚动、语法高亮与 UTF-8 字节偏移处理",
            "序号": {idx},
            "校验码": {checksum},
        }}
    )

    def summary(self) -> str:
        """返回面向用户的中文摘要信息。"""
        joined = "、".join(self.tags)
        return f"文档《{{self.title}}》路径={{self.path}} 行数={{self.line_count}} 标签=[{{joined}}]"

    def normalized_score(self, weight: float = 1.0) -> float:
        # 使用简单数学计算模拟热点逻辑，避免出现死代码警告
        base = math.log1p(self.line_count + {idx}) * weight
        return round(base / (1.0 + ({mod} * 0.05)), 4)


class WorkspaceService_{idx:04d}:
    """工作区服务实例 {idx:04d}：演示目录懒加载、变更统计与异步任务调度。"""

    CATEGORY = "工作区服务/子域_{mod}"

    def __init__(self, root: Path, records: Optional[List[DocumentRecord_{idx:04d}]] = None) -> None:
        self.root = root
        self.records: List[DocumentRecord_{idx:04d}] = records or []
        self._cache: Dict[str, str] = {{}}

    @trace_call("刷新索引_{idx:04d}")
    def rebuild_index(self, extra_items: Iterable[Tuple[str, str]]) -> int:
        """重建当前模块的轻量索引（不包含全量语义分析）。"""
        added = 0
        for rel_path, description in extra_items:
            if not rel_path or rel_path.startswith(".git/"):
                # 忽略 Git 内部元数据目录，降低扫描开销
                continue
            key = f"{{self.root.name}}/{{rel_path}}"
            self._cache[key] = f"说明：{{description}}（状态={{STATUS_LABELS['modified']}}）"
            added += 1
        return added

    def filter_by_keyword(self, keyword: str) -> List[DocumentRecord_{idx:04d}]:
        # 支持按中文标题或路径片段快速过滤
        needle = keyword.strip().lower()
        return [
            rec
            for rec in self.records
            if needle in rec.path.lower() or needle in rec.title.lower()
        ]

    async def export_snapshot(self) -> str:
        """异步导出 JSON 快照，包含中文键值对。"""
        await asyncio.sleep(0)
        payload = {{
            "服务编号": {idx},
            "分类": self.CATEGORY,
            "记录总数": len(self.records),
            "提示": "极简编辑器仅保留文件树、多标签、Diff 与 Git 核心能力。",
            "摘要列表": [rec.summary() for rec in self.records[:5]],
        }}
        return json.dumps(payload, ensure_ascii=False, indent=2)
'''


def generate_fixture(output_path: Path, target_lines: int) -> int:
    output_path.parent.mkdir(parents=True, exist_ok=True)

    chunks: List[str] = [HEADER]
    current_lines = HEADER.count("\n")
    idx = 1

    while current_lines < target_lines - 10:
        block = SECTION_TEMPLATE.format(
            idx=idx,
            mod=idx % 17,
            line_count=120 + (idx * 7) % 900,
            checksum=(idx * 2654435761) & 0xFFFF,
        )
        chunks.append(block)
        current_lines += block.count("\n")
        idx += 1

    footer_lines = [
        "",
        "",
        "def main() -> None:",
        '    """入口函数：仅用于结构完整性验证。"""',
        '    print(f"{SYSTEM_TITLE}：共生成 {len(STATUS_LABELS)} 种状态标签。")',
    ]
    while current_lines + len(footer_lines) + 3 < target_lines:
        footer_lines.append(
            f"    # 补齐行 {current_lines + len(footer_lines) + 1}：中文渲染与滚动性能验证"
        )
    footer_lines.extend(
        [
            "",
            'if __name__ == "__main__":',
            "    main()",
            "",
        ]
    )
    chunks.append("\n".join(footer_lines))

    content = "".join(chunks)
    output_path.write_text(content, encoding="utf-8")
    return content.count("\n")


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Generate a ~10,000-line Python fixture with Chinese comments/strings."
    )
    parser.add_argument(
        "-o",
        "--output",
        type=Path,
        default=DEFAULT_OUTPUT,
        help=f"Output file path (default: {DEFAULT_OUTPUT})",
    )
    parser.add_argument(
        "-n",
        "--lines",
        type=int,
        default=DEFAULT_LINES,
        help=f"Target line count (default: {DEFAULT_LINES})",
    )
    args = parser.parse_args()
    actual_lines = generate_fixture(args.output, args.lines)
    size_kb = args.output.stat().st_size / 1024.0
    print(f"Wrote {args.output} ({actual_lines} lines, {size_kb:.1f} KiB)")


if __name__ == "__main__":
    main()
