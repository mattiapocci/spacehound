#!/usr/bin/env bash
# tools/parity.sh: run DiskWatch (the Python original) and
# target/release/spacehound on the same generated tree (tools/mktree.sh) and
# diff their API JSON.
#
# The DiskWatch script is $DISKWATCH_PY, or the first argument, or
# legacy/diskwatch.py when that exists (it is not part of the published repo).
#
# Prints "PARITY OK" and exits 0 when every response matches, otherwise shows
# the differences and exits 1. Needs python3, curl, jq and a release build
# (`cargo build --release`). Both servers listen on 127.0.0.1 only; everything
# lives in a mktemp dir removed on exit (kept with PARITY_KEEP=1); only the PIDs started here are killed.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
bin=$repo/target/release/spacehound
PY_PORT=18765
RS_PORT=18766

die() {
    echo "parity: $*" >&2
    exit 2
}

diskwatch_py=${DISKWATCH_PY:-${1:-}}
if [ -z "$diskwatch_py" ] && [ -f "$repo/legacy/diskwatch.py" ]; then
    diskwatch_py=$repo/legacy/diskwatch.py
fi
[ -n "$diskwatch_py" ] || die "DiskWatch script not found: set DISKWATCH_PY=/path/to/diskwatch.py (or pass it as argument)"
[ -f "$diskwatch_py" ] || die "$diskwatch_py: no such file"
[ -x "$bin" ] || die "$bin missing: run cargo build --release"
for tool in python3 curl jq; do
    command -v "$tool" >/dev/null || die "$tool not found"
done
for port in $PY_PORT $RS_PORT; do
    if (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null; then
        die "port $port already in use"
    fi
done

work=$(mktemp -d)
pids=()
# shellcheck disable=SC2317 # invoked by the EXIT trap
cleanup() {
    local p
    for p in "${pids[@]}"; do
        kill "$p" 2>/dev/null || true
    done
    for p in "${pids[@]}"; do
        wait "$p" 2>/dev/null || true
    done
    chmod -R u+rwx "$work" 2>/dev/null || true
    if [ -n "${PARITY_KEEP:-}" ]; then
        echo "parity: kept $work" >&2
    else
        rm -rf "$work"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

tree=$work/tree
"$repo/tools/mktree.sh" "$tree" 2>/dev/null
mkdir "$work/py" "$work/rs"

DISKWATCH_DATA_DIR=$work/py python3 "$diskwatch_py" \
    --root "$tree" --host 127.0.0.1 --port $PY_PORT >"$work/py.log" 2>&1 &
pids+=($!)
SPACEHOUND_DATA_DIR=$work/rs "$bin" \
    --root "$tree" --host 127.0.0.1 --port $RS_PORT --file-manager true >"$work/rs.log" 2>&1 &
pids+=($!)

# --- wait for both tokens and both scans ---
wait_ready() { # <name> <pid> <port> <token file>
    local i tok
    for ((i = 0; i < 600; i++)); do
        kill -0 "$2" 2>/dev/null || { cat "$work/$1.log" >&2; die "$1 server exited"; }
        if [ -s "$4" ]; then
            tok=$(<"$4")
            if curl -sf -H "X-Token: $tok" "http://127.0.0.1:$3/api/status" 2>/dev/null |
                jq -e '.scan.running == false and .meta.root != null' >/dev/null 2>&1; then
                return 0
            fi
        fi
        sleep 0.2
    done
    die "$1 scan did not finish in 120 s"
}
wait_ready py "${pids[0]}" $PY_PORT "$work/py/token"
wait_ready rs "${pids[1]}" $RS_PORT "$work/rs/token"
PY_TOKEN=$(<"$work/py/token")
RS_TOKEN=$(<"$work/rs/token")

# --- requests ---
fetch() { # <port> <token> <url>: one JSON record {req, status, body}
    local code
    code=$(curl -sS -o "$work/body" -w '%{http_code}' -H "X-Token: $2" "http://127.0.0.1:$1$3")
    if jq -e . "$work/body" >/dev/null 2>&1; then
        jq -c --arg r "$3" --argjson s "$code" '{req: $r, status: $s, body: .}' "$work/body"
    else
        jq -Rsc --arg r "$3" --argjson s "$code" '{req: $r, status: $s, body: .}' "$work/body"
    fi
}
both() { # <url>: append each server's record to py.jsonl / rs.jsonl
    fetch $PY_PORT "$PY_TOKEN" "$1" >>"$work/py.jsonl"
    fetch $RS_PORT "$RS_TOKEN" "$1" >>"$work/rs.jsonl"
}
enc() { jq -rn --arg v "$1" '$v | @uri'; }

: >"$work/py.jsonl"
: >"$work/rs.jsonl"
both "/api/status"

# /api/dir for every folder, walking the tree as Python indexed it
queue=("$tree")
ndirs=0
while [ ${#queue[@]} -gt 0 ]; do
    d=${queue[0]}
    queue=("${queue[@]:1}")
    both "/api/dir?limit=5000&path=$(enc "$d")"
    ndirs=$((ndirs + 1))
    mapfile -t kids < <(tail -n 1 "$work/py.jsonl" |
        jq -r '.body.children[]? | select(.kind == 1 or .kind == 4) | .path')
    queue+=("${kids[@]}")
done
both "/api/dir"
both "/api/dir?path=$(enc "$tree/does not exist")"

# /api/search: 10 fixed queries
under=$(enc "$tree/dir0_0")
searches=(
    "q=$(enc 'ext:log')&limit=5000"
    "q=$(enc '>1M')&limit=5000"
    "q=$(enc '%')&limit=5000"
    "q=$(enc 'a/b')&limit=5000"
    "q=file&under=$under&limit=5000"
    "q=_&sort=name&limit=5000"
    "q=$(enc 'café')&limit=5000"
    "q=file+ext:txt,md&kind=file&sort=name&limit=5000"
    "q=under&min=10K&kind=dir&sort=mtime&limit=5000"
    "q=$(enc '\xff')&limit=5000"
)
for s in "${searches[@]}"; do
    both "/api/search?$s"
done

both "/api/top"
both "/api/top?limit=5000"
both "/api/top?limit=5000&under=$under"
both "/api/ext"
both "/api/suggest"

# --- hardlinks (spec "Chiarimenti dopo la revisione" / constraints.md) ---
# Python gives an inode's blocks to the first path met in readdir order,
# Rust to the byte-wise smallest path. So, and only for these paths:
# - a hardlinked file and every folder containing one (root excluded: its
#   totals must match exactly) may differ in size by the blocks of the
#   hardlinked inodes below it, and in nfiles by their count;
# - an extension sharing an inode with another extension may differ in
#   /api/ext size by that inode's blocks.
# Everything else in those rows (name, kind, mtime, err, asize, path, ext
# counts) is still compared exactly.
# (find fails on the unreadable test folder: expected)
find "$tree" -type f -links +1 -printf '%i\t%b\t%p\n' 2>/dev/null >"$work/hl.tsv" || true
jq -Rn '[inputs | split("\t") | {ino: .[0], b: (.[1] | tonumber), path: .[2]}]' \
    <"$work/hl.tsv" >"$work/hlt.json"
# path -> {size, n} allowances
jq --arg root "$tree" '
    . as $l
    | ($l | map(.path | split("/") as $c
        | [range($root | split("/") | length; $c | length - 1) as $i | $c[:$i + 1] | join("/")])
        | add // [] | unique) as $dirs
    | ($l | map({key: .path, value: {size: (.b * 512), n: 0}}) | from_entries)
    + ($dirs | map(. as $d | ($l | map(select(.path | startswith($d + "/")))) as $in
        | {key: $d, value: {size: ($in | unique_by(.ino) | map(.b * 512) | add), n: ($in | length)}})
        | from_entries)
' "$work/hlt.json" >"$work/hl.json"
# ext -> bytes allowance: inodes whose paths have more than one extension
# (ext rule of legacy ext_of(); hardlinked names are ASCII)
jq '
    def ext_of: (split("/") | last) as $n | ($n | rindex(".")) as $i
        | if $i == null or $i <= 0 or ($n | length) - $i > 12 then "" else $n[$i + 1:] | ascii_downcase end;
    group_by(.ino) | map({b: (.[0].b * 512), exts: (map(.path | ext_of) | unique)})
    | map(select(.exts | length > 1) | .b as $b | .exts[] | {ext: ., b: $b})
    | group_by(.ext) | map({key: .[0].ext, value: (map(.b) | add)}) | from_entries
' "$work/hlt.json" >"$work/xe.json"

entries='[.[] | select(.req | startswith("/api/dir?limit")) | .body | (.entry, .children[]?)]
    | map({key: .path, value: .}) | from_entries'
jq -s "$entries" "$work/py.jsonl" >"$work/py.entries"
jq -s "$entries" "$work/rs.jsonl" >"$work/rs.entries"

# 1) checks that need both sides (or the constraint on Rust alone)
cat >"$work/check.jq" <<'EOF'
def abs: if . < 0 then -. else . end;
def aff: type == "object" and (.path | type) == "string" and $hl[.path] != null;
def masked: .size = "~hardlink" | .nfiles = "~hardlink";
# membership of a size-ordered/filtered list may depend on hardlink owners
def sizefiltered: startswith("/api/top") or test("[?&]min=") or test("[?&]q=[^&]*(%3E|%3C|>|<)");
($hlt | map({key: .path, value: .ino}) | from_entries) as $ino
# a) folders and files: bounded size/nfiles difference
| ($hl | to_entries[] | .key as $p | .value as $a
    | if ($py[$p] == null or $rs[$p] == null) then "dir: \($p): missing (py \($py[$p] != null), rs \($rs[$p] != null))"
      elif (($py[$p].size - $rs[$p].size) | abs) > $a.size or (($py[$p].nfiles - $rs[$p].nfiles) | abs) > $a.n
      then "dir: \($p): size py \($py[$p].size) rs \($rs[$p].size), nfiles py \($py[$p].nfiles) rs \($rs[$p].nfiles), allowed ±\($a.size) / ±\($a.n)"
      else empty end),
# b) global constraint, on Rust alone: blocks go to the byte-wise smallest path
#    (jq compares strings by code point = UTF-8 byte order)
  ($hlt | group_by(.ino)[] | (map(.path) | min) as $own | .[] | .path as $p
    | $rs[$p].size as $s
    | if $s == null then "owner: \($p): missing in rust"
      elif $p == $own and $s == 0 then "owner: \($p): smallest path but size 0 in rust"
      elif $p != $own and $s != 0 then "owner: \($p): not the smallest path (\($own)) but size \($s) in rust"
      else empty end),
# c) /api/ext: bounded size difference for cross-extension hardlinks
  (($pyr | map(select(.req == "/api/ext"))[0].body.results | map({key: .ext, value: .}) | from_entries) as $pe
  | ($rsr | map(select(.req == "/api/ext"))[0].body.results | map({key: .ext, value: .}) | from_entries) as $re
  | ($xe | to_entries[] | .key as $e | .value as $b
    | if $pe[$e] == null or $re[$e] == null then "ext: \($e): missing (py \($pe[$e] != null), rs \($re[$e] != null))"
      elif $pe[$e].n != $re[$e].n or (($pe[$e].size - $re[$e].size) | abs) > $b
      then "ext: \($e): py n=\($pe[$e].n) size=\($pe[$e].size), rs n=\($re[$e].n) size=\($re[$e].size), allowed ±\($b)"
      else empty end)),
# d) a hardlink-affected path shows the same row wherever it appears on one
#    side (/api/dir entry and children, every result list): its masked
#    copies are then covered by the /api/dir diff and by (a)
  (($pyr, $rsr) as $recs
    | [$recs[] | .body | (.entry?, .children[]?, .results[]?) | select(aff)]
    | group_by(.path)[] | select(unique | length > 1)
    | "row: \(.[0].path): differs between its occurrences: \(unique | map({size, nfiles, mtime, name}))"),
# e) size-filtered lists: affected rows on both sides compare equal (masked);
#    a row on one side only is allowed only for an affected path, and each
#    inode keeps the same number of rows on both sides
  (range($pyr | length) as $i | $pyr[$i] as $a | $rsr[$i] as $b
    | if $a.req != $b.req then "request order mismatch: \($a.req) / \($b.req)"
      elif ($a.req | sizefiltered) | not then empty
      else
        ([$a.body.results[]? | select(aff)] | map({key: .path, value: masked}) | from_entries) as $pa
        | ([$b.body.results[]? | select(aff)] | map({key: .path, value: masked}) | from_entries) as $pb
        | (([$pa, $pb] | map(keys) | add | unique)[] as $p
            | select($pa[$p] != null and $pb[$p] != null and $pa[$p] != $pb[$p])
            | "list: \($a.req): \($p) differs"),
          ([[$pa, $pb][] | [keys[] | $ino[.] // empty] | group_by(.) | map({key: .[0], value: length}) | from_entries]
            | select(.[0] != .[1]) | "list: \($a.req): rows per hardlinked inode differ: py \(.[0]) rs \(.[1])")
      end)
EOF
violations=$(jq -rn --slurpfile hl "$work/hl.json" --slurpfile hlt "$work/hlt.json" --slurpfile xe "$work/xe.json" \
    --slurpfile py "$work/py.entries" --slurpfile rs "$work/rs.entries" \
    --slurpfile pyr <(jq -s . "$work/py.jsonl") --slurpfile rsr <(jq -s . "$work/rs.jsonl") \
    '$hl[0] as $hl | $hlt[0] as $hlt | $xe[0] as $xe | $py[0] as $py | $rs[0] as $rs
     | $pyr[0] as $pyr | $rsr[0] as $rsr | '"$(cat "$work/check.jq")")

# 2) normalization, identical on both sides
cat >"$work/norm.jq" <<'EOF'
def strip: walk(if type == "object" then del(.code, .key, .ms) else . end);
# hardlink-affected rows (see above): size and nfiles masked, moved to the
# end sorted by path (their rank may change). In size-filtered lists their
# membership may change too: there they are left to check (e) above.
def aff: type == "object" and (.path | type) == "string" and $hl[0][.path] != null;
def mask: if aff then .size = "~hardlink" | .nfiles = "~hardlink" else . end;
def resort: [.[] | select(aff | not)] + ([.[] | select(aff) | mask] | sort_by(.path));
def sizefiltered: startswith("/api/top") or test("[?&]min=") or test("[?&]q=[^&]*(%3E|%3C|>|<)");
.req as $req
| .body |= (strip
  | if type == "object" then
      # timing values and free space drift between the two calls
      (if has("scan") then del(.scan.elapsed, .meta.scanned_at, .meta.duration, .disk.used, .disk.free) else . end)
      | (if has("children") then .entry |= mask | .children |= resort else . end)
      | (if has("results") then
           if $req == "/api/ext" then
             # cross-extension hardlinks: size bounded by check (c), rank may change
             .results = ([.results[] | select($xe[0][.ext] == null)]
               + ([.results[] | select($xe[0][.ext] != null) | .size = "~hardlink"] | sort_by(.ext)))
           elif ($req | sizefiltered) then .results |= map(select(aff | not))
           else .results |= resort end
         else . end)
    else . end)
EOF
for side in py rs; do
    jq -S --slurpfile hl "$work/hl.json" --slurpfile xe "$work/xe.json" -f "$work/norm.jq" \
        "$work/$side.jsonl" >"$work/$side.txt"
done

nreq=$(wc -l <"$work/py.jsonl")
echo "requests: $nreq ($ndirs folders), hardlink-affected paths: $(jq length "$work/hl.json"), cross-ext hardlink exts: $(jq -c keys "$work/xe.json")"
status=0
if [ -n "$violations" ]; then
    echo "hardlink checks failed:"
    echo "$violations"
    status=1
fi
if ! diff -u --label python --label rust "$work/py.txt" "$work/rs.txt"; then
    status=1
fi
if [ $status -eq 0 ]; then
    echo "PARITY OK"
fi
exit $status
