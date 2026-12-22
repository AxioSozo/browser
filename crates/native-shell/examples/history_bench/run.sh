#!/bin/sh
# Repeats the measurement of the C model on macOS: ./run.sh <work dir> 200000 600000   (about 5 minutes, about 300 MB)
# <work dir> must hold sqlite3.h and libsqlite3.a of SQLite 3.55.0, as rusqlite's `bundled` build leaves them.
set -eu; src=$(cd "$(dirname "$0")" && pwd); cd "$1"; n=$2
python3 "$src/gen.py" "$n" "$3" base.sqlite
for x in ab_b sh prop_b write; do xcrun clang -O2 -w -I. "$src/$x.c" libsqlite3.a -o $x; done
cp base.sqlite cand.sqlite; ./sh cand.sqlite "$src/vb.sql"
for i in 1 2 3; do ./ab_b base.sqlite cand.sqlite "$src/trace.txt" "run_$n.$i.tsv"; done
./prop_b "$src/vb_schema.sql" "$src/base_schema.sql" 25 2000
