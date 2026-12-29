# What the scripts here share; sourced.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../.." && pwd)
# Where everything is kept that they build, download and measure.
work=${HEADSTART_WORK:-$HOME/.cache/headstart}
release=0.1.22
# What virtax calls this server's processors: a machine runs only on a server of its own architecture.
architecture=x86-64
[ "$(uname -m)" != aarch64 ] || architecture=arm64
mkdir -p "$work/bin" "$work/ours" "$work/logs"
export PATH="$work/bin:$HOME/.local/bin:$HOME/.cargo/bin:$PATH"

now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }'; }
say() { echo "== $*" >&2; }
die() { echo "headstart: $*" >&2; exit 1; }
# Runs a command that says much: only its last lines, and only when it fails.
quietly() {
    local log=$work/logs/$1.log
    shift
    "$@" >"$log" 2>&1 || { tail -40 "$log" >&2; die "failed: $* (all of it is in $log)"; }
}
# One line of a table kept in a file: what it says may have commas in it.
row() { local IFS=$'\t'; echo "$*"; }
# The bucket of Amazon S3 that is used in place of the stand-in, if one is: its name and its region.
real=$work/real-bucket
# Whether the cluster was made here by these scripts: on this very machine, whose home may be another's too.
made_here() { [ -s "$work/cluster/made-here" ] && cmp -s "$work/cluster/made-here" /etc/machine-id; }
both_run() { systemctl is-active --quiet virtax-worker && systemctl is-active --quiet virtax-storage; }
address() { ip -4 -o route get 1.1.1.1 | sed -n 's/.* src \([0-9.]*\).*/\1/p'; }
interface() { ip -4 -o route get 1.1.1.1 | sed -n 's/.* dev \([^ ]*\).*/\1/p'; }

# The cluster, once it is up.
v() { VIRTAX_API=$(address) VIRTAX_API_KEY=$(cat "$work/cluster/.virtax-state/api-key") timeout "${WITHIN:-180}" vx "$@" </dev/null; }
j() { v --json "$@"; }
phase() { j machine get "$1" | jq -r .phase; }
until_phase() {
    local end=$((SECONDS + ${3:-180}))
    until [ "$(phase "$1")" = "$2" ]; do
        [ $SECONDS -lt $end ] || die "machine $1 is $(phase "$1"), not $2: $(j machine get "$1" | jq -c .waiting)"
        sleep 0.05
    done
}
# What is wrong with this server's disk, if anything: virtax holds its machines' writes back while less than its reserve is free.
disk_is_short() {
    local free
    free=$(df --output=avail -BG /var/lib | tail -1 | tr -dc 0-9)
    [ "$free" -ge "$1" ] || echo "only $free GB of this disk are free: virtax holds its machines' writes back while it lacks its reserve, 20 GB, and they may hang"
}
# Until the first command the machine answers.
answers() {
    local end=$((SECONDS + ${2:-180})) short
    until v machine exec "$1" -- true >/dev/null 2>&1; do
        [ $SECONDS -lt $end ] || { short=$(disk_is_short 21); die "machine $1 does not answer${short:+: $short}"; }
        sleep 0.005
    done
}
hibernated() { v machine hibernate "$1" >/dev/null; until_phase "$1" hibernated; }
# Until the cluster knows this server to have the memory for one more machine of $1 GiB: it hears a little later of what was let go.
has_room() {
    local end=$((SECONDS + 120))
    until j node list | jq -e --argjson most "$(($1 << 30))" '.members[] | select(.kind == "worker") | .memoryTotal - .memoryInUse >= $most' >/dev/null; do
        [ $SECONDS -lt $end ] || { say "this server has no room for a machine of $1 GiB"; return 1; }
        sleep 0.5
    done
}
# When the last of the memory asked for since $1 had come from the bucket, in seconds after it, as the storage server says;
# 0.000 before any has.
memory_here() {
    sleep "${2:-0.5}"
    sudo journalctl -u virtax-storage --since "@${1%.*}" -o short-unix --no-pager | grep "a layer of memory was brought" |
        awk -v at="$1" '$1 > at { last = $1 } END { printf "%.3f", last ? last - at : 0 }'
}
# Asks the program that holds the machine's memory: `check` reads every page of it.
ask() { local machine=$1; shift; v machine exec "$machine" -- /mem ask "$@"; }

# Puts the program in machine $1, holding $2 MiB, unless it runs there already. It works with its memory for a few seconds then, as
# any program will have done before its machine is put to sleep for the first time.
filled() {
    ask "$1" set 1 >/dev/null 2>&1 && return
    v machine fs write "$1" /mem --input "$work/ours/mem" --mode 755 >/dev/null || die "the program that fills memory is not put in"
    v machine exec "$1" -- sh -c "setsid /mem serve $2 >/tmp/mem.log 2>&1 </dev/null &"
    # It writes about 100 MiB a second where virtax's machines are nested in one.
    local end=$((SECONDS + 120 + $2 / 40))
    until ask "$1" set 1 >/dev/null 2>&1; do
        [ $SECONDS -lt $end ] || die "the program that fills memory does not run in $1: $(v machine exec "$1" -- tail -2 /tmp/mem.log 2>&1)"
        sleep 0.2
    done
    for _ in $(seq 6); do
        ask "$1" set "${SET:-2000}" >/dev/null
        sleep 1
    done
}

# Sets `machine` to the one of $1 GiB with $2 MiB of checked memory, made if it is not there; it runs then.
machine_with() {
    local gib=$1 mib=$2 name=mem-$1-$2 net disk
    machine=$(j machine list | jq -r --arg n "$name" '.machines[]? | select(.name == $n) | .id' | head -1)
    if [ -z "$machine" ]; then
        net=$(j network list | jq -r '.networks[]? | select(.name == "bench") | .id' | head -1)
        [ -n "$net" ] || net=$(j network create --name bench | jq -r .id)
        disk=$(j disk from-image "${IMAGE:-public.ecr.aws/docker/library/alpine:3.21}" --architecture "$architecture" --name "$name" | jq -r .id)
        [ -n "$disk" ] || die "no disk is made from the image"
        v disk wait "$disk" >/dev/null || die "disk $disk is not ready"
        has_room "$gib"
        machine=$(j machine create "$disk" --name "$name" --cpus "${CPUS:-2}" --memory "${gib}G" --net "eth0=$net" -- sleep infinity | jq -r .id)
        [ -n "$machine" ] || die "no machine is made"
        answers "$machine"
    fi
    [ "$(phase "$machine")" = running ] || { has_room "$gib"; v machine wake "$machine" >/dev/null 2>&1 || v machine start "$machine" >/dev/null; answers "$machine"; }
    filled "$machine" "$mib"
}
# Removes the machine with its disks, and waits until its memory is this server's again.
removed() {
    [ "$(phase "$1")" = hibernated ] || { v machine stop "$1" >/dev/null 2>&1; until_phase "$1" stopped; }
    v machine remove "$1" --disks all >/dev/null
    local end=$((SECONDS + 60))
    while v machine get "$1" >/dev/null 2>&1 && [ $SECONDS -lt $end ]; do sleep 0.1; done
}
