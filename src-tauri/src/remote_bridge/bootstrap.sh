#!/bin/sh
# The server side of cc-switch remote mode: checks, builds, installs and runs the daemon.
#
# The app copies this file to ~/.cc-switch-server/bootstrap.sh and calls it over SSH. It reports
# in lines starting with "CCS "; everything else is ignored.
#
#   probe <build> <schema>   what is missing, installed or running
#   receive <build> <sha>    store the source bundle from standard input
#   start <build>            build and install in the background (survives a lost connection)
#   follow <build>           report progress until that is done
#   uninstall                stop the service and remove everything except cc-switch's own data
#
# By hand:  systemctl --user status cc-switch-remote
#           journalctl --user -u cc-switch-remote
#           sh ~/.cc-switch-server/bootstrap.sh uninstall
set -u

ROOT=$(cd "$(dirname "$0")" && pwd) || exit 1
# Everything below creates and removes files next to this script, so be sure where that is.
case $ROOT in
*/.cc-switch-server) ;;
*) echo "This script only works from the .cc-switch-server folder, not $ROOT." >&2; exit 1 ;;
esac
UNIT=cc-switch-remote
UNITS=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
DISPLAY_NUMBER=97
KEEP_WAITING=60
BUILD_ARGS=--release
BUILD_DIR=release
# Optional overrides for this machine, e.g. a proxy for cargo.
[ -f "$ROOT/env" ] && . "$ROOT/env"
# ldconfig lives in sbin, which commands run over SSH may not have.
PATH="$HOME/.cargo/bin:$PATH:/usr/sbin:/sbin"
export PATH XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" CC_SWITCH_REMOTE_ROOT="$ROOT"
JOB=$ROOT/job
DAEMON=$ROOT/current/cc-switch-remote

say() { printf 'CCS %s\n' "$*"; }
die() { say "error $*"; exit 0; }
job_active() { systemctl --user is-active --quiet "$UNIT-install"; }

# ─── probe ───────────────────────────────────────────────────────────────────

missing_packages() {
    command -v Xvfb >/dev/null || printf ' xvfb'
    ldconfig -p 2>/dev/null | grep -q 'libayatana-appindicator3\.so\.1' ||
        printf ' libayatana-appindicator3-1'
    [ -x "$ROOT/bin/$1/cc-switch-remote" ] && return
    command -v cc >/dev/null || printf ' build-essential'
    if command -v pkg-config >/dev/null; then
        pkg-config --exists webkit2gtk-4.1 || printf ' libwebkit2gtk-4.1-dev'
        pkg-config --exists openssl || printf ' libssl-dev'
    else
        printf ' pkg-config libwebkit2gtk-4.1-dev libssl-dev'
    fi
}

database() {
    if [ -s "$ROOT/db-path" ]; then cat "$ROOT/db-path"; else printf '%s' "$HOME/.cc-switch/cc-switch.db"; fi
}

# SQLite keeps `user_version` in bytes 60-63 of the file.
database_version() {
    file=$(database)
    [ -s "$file" ] || { echo 0; return; }
    # shellcheck disable=SC2046
    set -- $(od -An -tu1 -j60 -N4 "$file")
    echo $(($1 * 16777216 + $2 * 65536 + $3 * 256 + $4))
}

probe() {
    [ "$(uname -s)" = Linux ] || die "Remote mode needs a Linux server, but this is $(uname -s)."
    systemctl --user show-environment >/dev/null 2>&1 ||
        die "This server has no systemd user session, which the background service needs."
    data=$(database_version)
    [ "$data" -le "$2" ] ||
        die "The cc-switch data on this server is from a newer version ($data, this app knows $2). Update this app."
    if [ ! -x "$ROOT/bin/$1/cc-switch-remote" ] && ! command -v cargo >/dev/null; then
        die "Rust is not installed on this server. Install it from https://rustup.rs and try again."
    fi
    packages=$(missing_packages "$1")
    if [ -n "$packages" ]; then
        command -v apt-get >/dev/null ||
            die "Install these packages (Debian names) on the server and try again:$packages"
        say "packages sudo apt-get install --no-install-recommends$packages"
    fi
    running=$("$DAEMON" --remote-ping 2>/dev/null) && say "running $running"
    if [ -x "$ROOT/bin/$1/cc-switch-remote" ] || [ -f "$ROOT/incoming/$1.tar.gz" ]; then
        say source
    fi
    say ok
}

# ─── receive, start, follow ──────────────────────────────────────────────────

receive() {
    mkdir -p "$ROOT/incoming" && cat >"$ROOT/incoming/$1.part" ||
        die "Could not store the upload in $ROOT."
    echo "$2  $ROOT/incoming/$1.part" | sha256sum -c --status 2>/dev/null ||
        die "The upload was damaged. Try again."
    # A running build may still be reading an older bundle.
    job_active || rm -f "${ROOT:?}"/incoming/*.tar.gz
    mv "$ROOT/incoming/$1.part" "$ROOT/incoming/$1.tar.gz" && say ok
}

start() {
    mkdir -p "$JOB"
    if job_active; then
        [ "$(cat "$JOB/id" 2>/dev/null)" = "$1" ] && { say ok; return; }
        # Another version: its build can be cancelled, but switching over must finish, because it
        # may still have to go back to the previous program and database.
        while job_active && ! grep -q Building "$JOB/step" 2>/dev/null; do sleep 1; done
        systemctl --user stop "$UNIT-install" 2>/dev/null
    fi
    systemctl --user reset-failed "$UNIT-install" 2>/dev/null
    rm -f "${JOB:?}/result" "${JOB:?}/step"
    : >"$JOB/log"
    echo "$1" >"$JOB/id"
    systemd-run --user --quiet --collect --unit="$UNIT-install" \
        /bin/sh "$ROOT/bootstrap.sh" install "$1" 2>"$JOB/log" ||
        die "Could not start the installation: $(cat "$JOB/log")"
    say ok
}

follow() {
    last=
    while :; do
        # Order matters: a job that ends between the two checks has left its result.
        active=yes
        job_active || active=no
        if [ -f "$JOB/result" ]; then
            result=$(cat "$JOB/result")
            [ "$result" = ok ] && { say done; return; }
            say "failed $result"
            tr '\r' '\n' <"$JOB/log" | grep -v '^ *Building \[' | tail -n 40 | sed 's/^/CCS log /'
            return
        fi
        [ $active = yes ] || { say "failed The installation was interrupted."; return; }
        now="step $(cat "$JOB/step" 2>/dev/null || echo Preparing)"
        count=$(tail -c 2000 "$JOB/log" | tr '\r' '\n' |
            sed -n 's/^ *Building \[[^]]*\] *\([0-9]*\/[0-9]*\).*/\1/p' | tail -n 1)
        case $now in *Building*) [ -z "$count" ] || now="$now|$count" ;; esac
        [ "$now" = "$last" ] || say "$now"
        last=$now
        sleep 1
    done
}

# ─── install (runs as its own systemd job) ───────────────────────────────────

step() { echo "$*" >"$JOB/step"; echo "== $*"; }
give_up() { echo "== $*"; echo "$*" >"$JOB/result"; exit 1; }

install() {
    exec >>"$JOB/log" 2>&1
    cd "$ROOT" || give_up "Could not enter $ROOT."
    [ -x "bin/$1/cc-switch-remote" ] || build "$1"
    switch_to "$1"
    echo ok >"$JOB/result"
}

build() {
    step "Building cc-switch on the server"
    rm -rf "${ROOT:?}/src.new" && mkdir -p src.new bin || give_up "Could not write to $ROOT."
    # -m: with the archive's own dates cargo could mistake new files for ones it already built.
    tar -xzmf "incoming/$1.tar.gz" -C src.new || give_up "Could not unpack the source."
    # The daemon shows no pages, so a stub spares the server from needing Node.
    mkdir -p src.new/dist && echo '<!doctype html><title>cc-switch</title>' >src.new/dist/index.html
    rm -rf "${ROOT:?}/src" && mv src.new src || give_up "Could not write to $ROOT."
    (
        cd src/src-tauri &&
            CC_SWITCH_REMOTE_BUILD=$1 CARGO_TARGET_DIR=$ROOT/target CARGO_TERM_COLOR=never \
                CARGO_TERM_PROGRESS_WHEN=always CARGO_TERM_PROGRESS_WIDTH=100 \
                nice -n 10 cargo build $BUILD_ARGS --locked --features tauri/custom-protocol
    ) || give_up "Building cc-switch on the server failed."
    built=$ROOT/target/$BUILD_DIR/cc-switch
    [ "$("$built" --remote-build-id)" = "$1" ] || give_up "The build produced an unexpected version."
    rm -rf "${ROOT:?}/bin/${1:?}.new" && mkdir "bin/$1.new" &&
        cp "$built" "bin/$1.new/cc-switch-remote" && mv "bin/$1.new" "bin/$1" ||
        give_up "Could not install the new version."
}

answers() {
    waited=0
    while [ $waited -lt "$KEEP_WAITING" ]; do
        [ "$("$DAEMON" --remote-ping 2>/dev/null)" = "$1" ] && return 0
        sleep 1
        waited=$((waited + 1))
    done
    return 1
}

run_current() {
    write_units && systemctl --user daemon-reload &&
        systemctl --user enable --quiet "$UNIT" && systemctl --user restart "$UNIT"
}

switch_to() {
    step "Starting cc-switch on the server"
    previous=$(readlink current 2>/dev/null)
    if [ "$previous" = "bin/$1" ]; then
        [ "$("$DAEMON" --remote-ping 2>/dev/null)" = "$1" ] && return
        run_current && answers "$1" && return
        journalctl --user -u "$UNIT" -n 30 --no-pager -o cat
        give_up "cc-switch does not start on the server."
    fi
    [ -n "$previous" ] || save_cli_settings
    systemctl --user stop "$UNIT" 2>/dev/null
    save_database "$1"
    ln -sfn "bin/$1" current.new && mv -Tf current.new current ||
        give_up "Could not switch to the new version."
    if run_current && answers "$1"; then
        clean_up "$1" "${previous#bin/}"
        return
    fi

    step "Going back to the previous version"
    journalctl --user -u "$UNIT" -n 30 --no-pager -o cat
    systemctl --user stop "$UNIT"
    restore_database "$1"
    # Do not keep a version that does not start: the next attempt builds it again.
    rm -rf "${ROOT:?}/bin/${1:?}"
    if [ -n "$previous" ]; then
        ln -sfn "$previous" current.new && mv -Tf current.new current
        run_current && answers "${previous#bin/}" ||
            give_up "The new version does not start, and neither does the previous one."
        give_up "The new version does not start. The previous one is running again."
    fi
    rm -f "${ROOT:?}/current"
    systemctl --user disable --quiet "$UNIT"
    give_up "cc-switch does not start on the server."
}

# The first run imports, and may rewrite, the settings of the command-line tools.
save_cli_settings() {
    (
        umask 077
        for file in .claude/settings.json .claude.json .codex/config.toml .codex/auth.json \
            .gemini/settings.json .gemini/.env; do
            [ -f "$HOME/$file" ] || continue
            mkdir -p "first-install-backup/$(dirname "$file")"
            [ -e "first-install-backup/$file" ] || cp -p "$HOME/$file" "first-install-backup/$file"
        done
    )
}

# A new version may convert the database, and the old one cannot read the result.
save_database() {
    file=$(database)
    rm -rf "${ROOT:?}/db-backup/previous"
    [ -d db-backup/latest ] && mv db-backup/latest db-backup/previous
    [ -f "$file" ] || return 0
    (umask 077; mkdir -p db-backup/latest) && echo "$1" >db-backup/latest/before
    for part in "" -wal -shm; do
        [ ! -f "$file$part" ] || cp -p "$file$part" "db-backup/latest/db$part" ||
            give_up "Could not back up the database."
    done
}

restore_database() {
    [ "$(cat db-backup/latest/before 2>/dev/null)" = "$1" ] || return 0
    file=$(database)
    rm -f "${file:?}-wal" "${file:?}-shm"
    for part in "" -wal -shm; do
        [ ! -f "db-backup/latest/db$part" ] || cp -p "db-backup/latest/db$part" "$file$part"
    done
}

# Keep this version and the one before it.
clean_up() {
    for name in $(ls bin); do
        case $name in "$1" | "$2") ;; *) rm -rf "${ROOT:?}/bin/${name:?}" ;; esac
    done
    rm -f "${ROOT:?}/incoming/${1:?}.tar.gz"
}

# ─── service ─────────────────────────────────────────────────────────────────

write_units() {
    mkdir -p "$UNITS" || return 1
    # Separate units, stopped in reverse order: the daemon needs its display while it cleans up.
    cat >"$UNITS/$UNIT-display.service" <<UNITFILE || return 1
[Unit]
Description=Virtual display for the cc-switch remote service

[Service]
ExecStart=/bin/sh "$ROOT/bootstrap.sh" display
Restart=on-failure
UNITFILE
    cat >"$UNITS/$UNIT.service" <<UNITFILE || return 1
[Unit]
Description=cc-switch remote service
Requires=$UNIT-display.service
After=$UNIT-display.service

[Service]
ExecStart=/bin/sh "$ROOT/bootstrap.sh" serve
KillMode=mixed
TimeoutStopSec=60
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
UNITFILE
    # Without lingering the service would stop at logout.
    [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null)" = yes ] ||
        loginctl enable-linger 2>/dev/null || true
}

serve() {
    waited=0
    while [ ! -S "/tmp/.X11-unix/X$DISPLAY_NUMBER" ] && [ $waited -lt 50 ]; do
        sleep 0.2
        waited=$((waited + 1))
    done
    # On a server whose desktop is installed but not logged in, GTK waits 25 seconds for a desktop
    # service. Give it a bus without services, so that it gets its answer at once.
    if command -v dbus-daemon >/dev/null; then
        cat >"$ROOT/bus.conf" <<CONF
<busconfig>
  <type>session</type>
  <listen>unix:path=$ROOT/bus.sock</listen>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
CONF
        rm -f "${ROOT:?}/bus.sock"
        CC_SWITCH_REMOTE_GTK_BUS=$(dbus-daemon --config-file="$ROOT/bus.conf" --fork --nopidfile \
            --print-address) && export CC_SWITCH_REMOTE_GTK_BUS
    fi
    unset WAYLAND_DISPLAY
    export DISPLAY=":$DISPLAY_NUMBER" GDK_BACKEND=x11 NO_AT_BRIDGE=1
    exec "$DAEMON" --remote-serve
}

uninstall() {
    systemctl --user stop "$UNIT-install" 2>/dev/null
    systemctl --user disable --now "$UNIT" 2>/dev/null
    systemctl --user stop "$UNIT-display" 2>/dev/null
    rm -f "${UNITS:?}/${UNIT:?}.service" "${UNITS:?}/${UNIT:?}-display.service"
    systemctl --user daemon-reload
    # Named one by one, so that anything else in the folder survives.
    for name in bin src src.new target incoming job shims transfers db-backup; do
        rm -rf "${ROOT:?}/${name:?}"
    done
    for name in current daemon.sock bus.sock bus.conf db-path bootstrap.sh; do
        rm -f "${ROOT:?}/${name:?}"
    done
    rmdir "$ROOT" 2>/dev/null || echo "Kept in $ROOT: $(ls "$ROOT" | tr '\n' ' ')"
    echo "Removed. Your cc-switch data in ~/.cc-switch is still there."
}

case ${1:-} in
probe) probe "$2" "$3" ;;
receive) receive "$2" "$3" ;;
start) start "$2" ;;
follow) follow "$2" ;;
install) install "$2" ;;
serve) serve ;;
display) exec Xvfb ":$DISPLAY_NUMBER" -screen 0 800x600x24 -nolisten tcp ;;
uninstall) uninstall ;;
*) sed -n '2,/^set -u/s/^# \{0,1\}//p' "$0" ;;
esac
