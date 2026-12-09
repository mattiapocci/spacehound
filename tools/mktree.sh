#!/usr/bin/env bash
# tools/mktree.sh <dir>: build a deterministic test tree for tools/parity.sh.
#
# About 3,000 files on 6 levels, with: names containing spaces, '%', '_',
# accents and non-UTF-8 bytes; sparse files; hardlinks (same dir and across
# dirs); symlinks (file, dir, dangling); a FIFO; an empty dir; an unreadable
# dir; a pre-1970 fractional mtime. Hardlinked files have ASCII-only paths
# (parity.sh relies on it). File contents are spaces: only sizes matter.
set -euo pipefail

if [ $# -ne 1 ]; then
    echo "usage: $0 <dir>" >&2
    exit 2
fi
root=$1
if [ -e "$root" ] && [ -n "$(ls -A "$root")" ]; then
    echo "$0: $root exists and is not empty" >&2
    exit 1
fi
mkdir -p "$root"
export LC_ALL=C

n=0 # global file counter: drives names and sizes
# Builtins only (printf -v, no command substitution): ~3,000 files in seconds.

# size of file number $1 -> $size: 0..~70 KB, every 97th file 1-3 MB
size_of() {
    local i=$1
    if [ $((i % 97)) -eq 0 ]; then
        size=$(((1 + i % 3) * 1048576 + i))
    else
        size=$(((i * 7919) % 9973 * 7))
    fi
}

# name of file number $1 -> $fname
file_name() {
    local i=$1
    case $((i % 10)) in
        0) printf -v fname 'file %d.txt' "$i" ;;
        1) printf -v fname 'log_%d.log' "$i" ;;
        2) printf -v fname '100%%_%d.dat' "$i" ;;
        3) printf -v fname 'café-%d.md' "$i" ;;
        4) printf -v fname 'noext%d' "$i" ;;
        5) printf -v fname '.hidden%d' "$i" ;;
        6) printf -v fname 'x%d.verylongextension' "$i" ;;
        7) printf -v fname 'bin\xfe%d.bin' "$i" ;;
        8) printf -v fname 'UPPER%d.LOG' "$i" ;;
        9) printf -v fname 'data-%d.tar.gz' "$i" ;;
    esac
}

# name of the $2-th subdirectory at depth $1 -> $dname
dir_name() {
    local d=$1 k=$2
    case $(((d + k) % 6)) in
        0) printf -v dname 'dir%d_%d' "$d" "$k" ;;
        1) printf -v dname 'with space %d %d' "$d" "$k" ;;
        2) printf -v dname 'pct%%%d_%d' "$d" "$k" ;;
        3) printf -v dname 'àccénto %d-%d' "$d" "$k" ;;
        4) printf -v dname 'raw\xff%d-%d' "$d" "$k" ;;
        5) printf -v dname 'under_score.%d.%d' "$d" "$k" ;;
    esac
}

mkfile() { # <path> <bytes>: $2 spaces
    printf '%*s' "$2" '' >"$1"
}

branch=(3 3 3 2 2) # subdirs per level -> dirs at depths 1..5, files down to depth 6

# fill <dir> <depth>
fill() {
    local dir=$1 depth=$2 k count sub
    if [ "$depth" -lt 5 ]; then count=4; else count=24; fi
    for ((k = 0; k < count; k++)); do
        n=$((n + 1))
        file_name "$n"
        size_of "$n"
        mkfile "$dir/$fname" "$size"
    done
    if [ "$depth" -lt 5 ]; then
        for ((k = 0; k < branch[depth]; k++)); do
            dir_name "$depth" "$k"
            sub="$dir/$dname"
            mkdir "$sub"
            fill "$sub" $((depth + 1))
        done
    fi
}

fill "$root" 0

# --- special entries ---
cd "$root"

# names for search queries ("a/b", accents, ext edge cases)
mkdir -p a/b a/bb ab
mkfile a/b/inside.txt 1234
mkfile a/bb/other.txt 4321
mkfile ab/b.txt 99
mkfile 'Maiusc.ÉXT' 10                  # non-ASCII extension, uppercase
mkfile 'x.ééééééééééé' 11              # 11-char (22-byte) extension
mkfile 'y.abcdefghijkl' 12             # 12-char extension: too long
mkfile 'trailing.' 13
mkfile "$(printf 'new\nline.txt')" 14
mkfile "$(printf 'only\xff\xfe')" 15

# sparse files
mkdir sparse
truncate -s 1G sparse/big.img
truncate -s 100M sparse/partial.img
head -c 1048576 /dev/zero | dd of=sparse/partial.img conv=notrunc status=none

# hardlinks: same dir, across dirs, and one linked from a deep dir.
# Created so that readdir order (Python: first seen wins) and byte order
# (Rust: smallest path wins) disagree.
mkdir -p hl/sub hl2
mkfile hl/zz_orig.bin 2097152
ln hl/zz_orig.bin hl/aa_link.bin
mkfile hl2/target.dat 3145728
ln hl2/target.dat hl/sub/link.dat
ln hl2/target.dat hl2/A_link.dat
mkdir -p dir0_0/dir1_9/dir2_9/dir3_9/dir4_9
ln hl/zz_orig.bin dir0_0/dir1_9/dir2_9/dir3_9/dir4_9/hl_deep.bin

# cross-extension hardlink (a.log <-> bN.dat): the name readdir returns first
# must be the byte-larger one, so Python (first seen) and Rust (smallest path)
# pick different owners and the per-extension totals of /api/ext differ.
# readdir order depends on the filesystem (hash order on ext4): try names,
# asking os.scandir() exactly like the Python scanner does.
mkdir xl
mkfile xl/a.log 1048576
for ((k = 0; ; k++)); do
    ln xl/a.log "xl/b$k.dat"
    first=$(python3 -c 'import os, sys; print(next(os.scandir(sys.argv[1])).name)' xl)
    if [ "$first" = "b$k.dat" ]; then
        break
    fi
    if [ $k -ge 63 ]; then
        echo "$0: warning: no name found where readdir and byte order disagree" >&2
        break
    fi
    rm "xl/b$k.dat"
done

# symlinks
mkdir links
ln -s ../a/b/inside.txt links/to_file
ln -s ../a links/to_dir
ln -s /nonexistent/target links/dangling
ln -s "$(printf 'raw\xffsym')" links/sym_to_raw

# fifo, empty dir, unreadable dir, old fractional mtime
mkfifo misc_fifo
mkdir empty_dir
mkdir -p noaccess/hidden
mkfile noaccess/hidden/secret.txt 500
chmod 000 noaccess
mkfile old.txt 7
touch -d '1969-12-31 23:59:58.5 UTC' old.txt

# flush delayed allocation now: st_blocks must not change between the two scans
sync -f .

echo "$n generated files under $root" >&2
