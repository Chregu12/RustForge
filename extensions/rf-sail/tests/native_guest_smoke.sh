#!/usr/bin/env bash
# Run from a macOS arm64 or Linux arm64/KVM host. The prepared guest has no NIC.
set -Eeuo pipefail

sail=${1:?usage: native_guest_smoke.sh /path/to/rf-sail /path/to/pinned-fixture-settings.json}
settings=${2:?provide settings for the verified Debian root disk, kernel and guest rf-sail}
debugfs=${RF_SAIL_NATIVE_DEBUGFS:-debugfs}
trial=$(mktemp -d "${RF_SAIL_NATIVE_SCRATCH_ROOT:-/tmp}/rfvm.XXXXXXXX")
state=$trial/vm
config=$trial/Sail.vm.toml
vm() { "$sail" vm --file "$config" native --state "$state" "$@"; }
finish() {
    result=$?
    trap - EXIT
    if [[ -f $state/vm.json ]] && ! vm stop; then
        echo "Could not stop the private guest. Its state remains in $trial." >&2
        exit 1
    fi
    if (( result != 0 )); then
        if [[ -f $state/serial.log ]]; then tail -n 50 "$state/serial.log" >&2; fi
        echo "Private test artifacts remain in $trial" >&2
    else
        rm -rf -- "$trial"
    fi
    exit "$result"
}
trap finish EXIT

python3 - "$settings" "$trial/settings.json" <<'PY'
import json, sys
with open(sys.argv[1]) as source:
    settings = json.load(source)
settings.pop('forward', None)
settings.update(service='serve.sh', guest_port=8420)
with open(sys.argv[2], 'w') as destination:
    json.dump(settings, destination)
PY
cat > "$config" <<'TOML'
box_name = "private-debian"
memory = 896
cpus = 1
provision = "provision.sh"
TOML
cat > "$trial/provision.sh" <<'BASH'
set -euo pipefail
[[ $(id -u) == 10000 && $(id -g) == 10000 ]]
printf 'initialized\n' >> "$RF_SAIL_GUEST_DATA/provisioned"
BASH
cat > "$trial/serve.sh" <<'BASH'
set -euo pipefail
[[ $(id -u) == 10000 && $(id -g) == 10000 ]]
printf 'service-started\n' >> "$RF_SAIL_GUEST_DATA/starts"
exec python3 -m http.server "$RF_SAIL_GUEST_PORT" --bind "$RF_SAIL_GUEST_BIND" --directory "$RF_SAIL_GUEST_DATA"
BASH

vm prepare --settings "$trial/settings.json" --allow-project-import --include provision.sh --include serve.sh
vm status | grep -qx Stopped
vm start
vm status | grep -q 'service ready'
if vm start; then
    echo 'Second start unexpectedly succeeded' >&2
    exit 1
fi
vm stop
vm start
vm status | grep -q 'service ready'
vm stop
vm status | grep -qx Stopped
[[ $("$debugfs" -R 'cat /var/lib/rf-sail-native/data/provisioned' "$state/os.ext4") == initialized ]]
[[ $("$debugfs" -R 'cat /var/lib/rf-sail-native/data/starts' "$state/os.ext4") == $'service-started\nservice-started' ]]
echo 'Private native Sail VM provisioned once, started twice and retained its data'
