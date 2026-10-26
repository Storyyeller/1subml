#!/bin/bash
set -euo pipefail

IN_PATH="test.ml"
OUT_PATH="tests/$1.test"
cp "$IN_PATH" "$OUT_PATH"
UPDATE_TESTS=1 cargo test --test run -- --exact "run::$1.test"