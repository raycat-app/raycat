#!/usr/bin/env bash
# Полный прогон тестов с инструментацией LLVM и проверка порогов покрытия.
# Запуск: COVERAGE_JSON=... COVERAGE_REPORT=... bash .github/build/coverage.sh
set -euo pipefail

json=${COVERAGE_JSON:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/raycat-coverage-summary.json}
report=${COVERAGE_REPORT:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/raycat-coverage-report.md}

# Сначала тесты (без отчёта), затем один и тот же снимок профиля читают JSON и итоговый отчёт.
cargo llvm-cov --workspace --all-features --locked --no-report
cargo llvm-cov report --json --summary-only --output-path "$json"
python3 .github/build/coverage_report.py "$json" "$report"
