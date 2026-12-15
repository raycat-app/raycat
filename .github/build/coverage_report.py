#!/usr/bin/env python3
"""Порог покрытия строк по JSON `cargo llvm-cov report --json --summary-only`.

Почему общий порог поднят и дополнен per-file baseline:

* `cargo llvm-cov` считает строки исходных файлов и сам исключает отдельные
  интеграционные тесты (`tests/`, `crates/*/tests/`). Inline-модули
  `#[cfg(test)] mod tests { ... }` находятся в тех же файлах, и LLVM не даёт
  надёжной границы модуля в отчёте. Вырезать их регуляркой по исходникам
  нельзя: она сломается на строках, комментариях и вложенных скобках, поэтому
  общий процент остаётся «с inline-тестами».
* Чтобы он не скрывал деградацию production-кода, общий порог поднят с 85 до
  90% (запас около 2,2 п.п. на текущем дереве), а для ключевых production-
  файлов заданы отдельные baseline-пороги с запасом ~2 п.п. от текущих
  значений. Строки тестов не могут вытянуть эти файлы выше их порога.
* Отчёт со всеми файлами и статусами сохраняется artifact-ом, чтобы было
  видно, из чего сложился итог.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

# Минимальное покрытие строк по всему workspace (текущее значение ~92,2%).
GLOBAL_MIN = 90.0

# Ключевые production-файлы: относительный путь -> минимальный процент строк.
# Значения ниже текущего покрытия примерно на 2 п.п., чтобы не ловить шум, но
# не давать незаметно просесть важным модулям.
KEY_FILES: dict[str, float] = {
    "crates/raycat/src/gateway.rs": 47.0,
    "crates/raycat/src/commands.rs": 40.0,
    "crates/raycat/src/daemon/control.rs": 70.0,
    "crates/raycat/src/daemon.rs": 80.0,
    "crates/raycat/src/tui.rs": 67.0,
    "crates/xray-api/src/client.rs": 58.0,
}


def relative(filename: str) -> str:
    path = Path(filename)
    try:
        return os.path.relpath(path, Path.cwd()).replace(os.sep, "/")
    except ValueError:
        return filename.replace("\\", "/")


def find_file(files: list[dict], relative_name: str) -> dict | None:
    for entry in files:
        if relative(entry["filename"]) == relative_name:
            return entry
    return None


def main() -> int:
    if len(sys.argv) != 3:
        print(
            "использование: coverage_report.py <summary.json> <report.md>",
            file=sys.stderr,
        )
        return 2
    summary_path = Path(sys.argv[1])
    report_path = Path(sys.argv[2])

    summary = json.loads(summary_path.read_text(encoding="utf-8"))
    data = summary["data"][0]
    totals = data["totals"]["lines"]
    total_percent = float(totals["percent"])
    files = data["files"]

    failures: list[str] = []
    if total_percent < GLOBAL_MIN:
        failures.append(
            f"общее покрытие строк {total_percent:.2f}% < {GLOBAL_MIN:.2f}%"
        )

    lines: list[str] = [
        "# Покрытие строк",
        "",
        (
            f"Всего по workspace: **{total_percent:.2f}%** "
            f"({totals['covered']} из {totals['count']} строк), "
            f"порог {GLOBAL_MIN:.2f}% — "
            f"{'OK' if total_percent >= GLOBAL_MIN else 'FAIL'}."
        ),
        "",
        "## Ключевые production-файлы",
        "",
        "| Файл | Покрыто | Всего | Процент | Порог | Итог |",
        "| --- | ---: | ---: | ---: | ---: | --- |",
    ]

    key_status: dict[str, str] = {}
    for relative_name, minimum in KEY_FILES.items():
        entry = find_file(files, relative_name)
        if entry is None:
            failures.append(f"{relative_name}: файл не найден в отчёте покрытия")
            lines.append(f"| `{relative_name}` | — | — | — | {minimum:.2f}% | FAIL |")
            key_status[relative_name] = "FAIL"
            continue
        stats = entry["summary"]["lines"]
        percent = float(stats["percent"])
        ok = percent >= minimum
        key_status[relative_name] = "OK" if ok else "FAIL"
        if not ok:
            failures.append(
                f"{relative_name}: покрытие {percent:.2f}% < {minimum:.2f}%"
            )
        lines.append(
            f"| `{relative_name}` | {stats['covered']} | {stats['count']} | "
            f"{percent:.2f}% | {minimum:.2f}% | {key_status[relative_name]} |"
        )

    lines.extend(
        [
            "",
            "## Все файлы",
            "",
            "| Файл | Покрыто | Всего | Процент |",
            "| --- | ---: | ---: | ---: |",
        ]
    )
    for entry in sorted(files, key=lambda item: relative(item["filename"])):
        stats = entry["summary"]["lines"]
        lines.append(
            f"| `{relative(entry['filename'])}` | {stats['covered']} | "
            f"{stats['count']} | {float(stats['percent']):.2f}% |"
        )

    lines.extend(
        [
            "",
            "## Что считается",
            "",
            "`cargo-llvm-cov` исключает отдельные интеграционные тесты и считает",
            "строки production-файлов; inline-модули `#[cfg(test)] mod tests`",
            "остаются в строках тех же файлов, потому что LLVM не выделяет их",
            "надёжной границей без разбора исходников. Поэтому общий порог",
            f"{GLOBAL_MIN:.2f}% поднят с запасом, а ключевые production-файлы",
            "дополнительно проверяются по своим baseline-порогам.",
            "",
        ]
    )

    report_path.parent.mkdir(parents=True, exist_ok=True)
    report_path.write_text("\n".join(lines), encoding="utf-8")

    print(
        f"Покрытие строк: {total_percent:.2f}% "
        f"({totals['covered']}/{totals['count']}), порог {GLOBAL_MIN:.2f}% — "
        f"{'OK' if total_percent >= GLOBAL_MIN else 'FAIL'}"
    )
    for relative_name, minimum in KEY_FILES.items():
        entry = find_file(files, relative_name)
        if entry is None:
            print(f"{relative_name}: нет в отчёте (порог {minimum:.2f}%) — FAIL")
            continue
        stats = entry["summary"]["lines"]
        print(
            f"{relative_name}: {float(stats['percent']):.2f}% "
            f"({stats['covered']}/{stats['count']}), порог {minimum:.2f}% — "
            f"{key_status[relative_name]}"
        )
    print(f"Отчёт: {report_path}")

    if failures:
        for failure in failures:
            print(f"ПРОВАЛ: {failure}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
