#!/usr/bin/env bash
set -euo pipefail

# Accept only a measured line percentage; never turn missing data into zero.
percent=$(jq --exit-status --raw-output '
  .data[0].totals.lines.percent |
  if type == "number" and . >= 0 and . <= 100 then
    (. * 100 | round) / 100
  else error("missing or invalid line coverage percentage") end
' "${1:?usage: coverage-badge.sh summary.json}")

cat <<EOF
<svg xmlns="http://www.w3.org/2000/svg" width="142" height="20" role="img" aria-label="coverage: ${percent}%">
  <title>Rust line coverage: ${percent}%</title>
  <rect width="142" height="20" rx="3" fill="#555"/>
  <path fill="#007ec6" d="M65 0h74q3 0 3 3v14q0 3-3 3H65z"/>
  <g fill="#fff" text-anchor="middle" font-family="Verdana,DejaVu Sans,sans-serif" font-size="11">
    <text x="33" y="14">coverage</text>
    <text x="103" y="14">${percent}%</text>
  </g>
</svg>
EOF
