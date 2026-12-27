#!/bin/sh
# The server side of cc-switch remote mode: checks, builds, installs and runs the daemon.
#
# The app copies this file to ~/.cc-switch-server/bootstrap.sh and calls it over SSH. It reports
# in lines starting with "CCS "; everything else is ignored.
#
#   probe <build> <schema> [replace]
#                            what is missing, installed or running; with "replace", also go on
#                            if another app has replaced this build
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
# The first display number to try.
DISPLAY_NUMBER=97
DISPLAY_WAIT=10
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

# Where the next start will look, see `app_store.rs`: the folder chosen in the settings, if any.
database() {
    folder=$(sed -nE 's/.*"app_config_dir_override": *"(([^"\\]|\\.)*)".*/\1/p' \
        "${XDG_DATA_HOME:-$HOME/.local/share}/com.ccswitch.desktop/app_paths.json" 2>/dev/null |
        sed 's/\\\(.\)/\1/g')
    # shellcheck disable=SC2088
    case $folder in "~") folder=$HOME ;; "~/"*) folder=$HOME/${folder#??} ;; esac
    [ -n "$folder" ] && [ -e "$folder" ] || folder=$HOME/.cc-switch
    printf '%s' "$folder/cc-switch.db"
}

# SQLite keeps `user_version` in bytes 60-63 of the file.
database_version() {
    file=$(database)
    [ -s "$file" ] || { echo 0; return; }
    # shellcheck disable=SC2046
    set -- $(od -An -tu1 -j60 -N4 "$file")
    echo $(($1 * 16777216 + $2 * 65536 + $3 * 256 + $4))
}

# Whether a process belongs to our services. One that has just ended is in nobody's way either.
ours() { [ ! -e "/proc/$1/cgroup" ] || grep -q "/$UNIT" "/proc/$1/cgroup" 2>/dev/null; }

# Another program that uses cc-switch's data, usually cc-switch itself on this machine's desktop.
# Only one can run, and replacing the database under it would destroy what it has saved. Prints
# what the user has to do.
in_the_way() {
    pid=$(busctl --user --timeout=5 call org.freedesktop.DBus /org/freedesktop/DBus \
        org.freedesktop.DBus GetConnectionUnixProcessID s com.ccswitch.desktop.SingleInstance \
        2>/dev/null | tr -dc 0-9)
    if [ -n "$pid" ] && ! ours "$pid"; then
        echo "cc-switch is open on the server's desktop. Quit it there, also from its tray icon, and try again."
        return
    fi
    file=$(database)
    [ -f "$file" ] || return
    for open in $(find -L /proc/[0-9]*/fd -mindepth 1 -maxdepth 1 -samefile "$file" 2>/dev/null); do
        pid=${open#/proc/}
        pid=${pid%%/*}
        ours "$pid" && continue
        echo "$(cat "/proc/$pid/comm") (process $pid) is using cc-switch's data on the server. Close it and try again."
        return
    done
}

# Whether this version has run here and another app has put its own in its place, or is about to.
# Replacing that unasked would make two apps undo each other's work forever.
was_replaced() {
    grep -qx "$1" "$ROOT/installed" 2>/dev/null || return 1
    if job_active; then
        [ "$(cat "$JOB/id" 2>/dev/null)" != "$1" ]
    else
        now=$(readlink "$ROOT/current") && [ "$now" != "bin/$1" ]
    fi
}

# Without lingering, systemd ends the build and the service when the user logs out.
stays_after_logout() {
    [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null)" = yes ] ||
        loginctl --no-ask-password enable-linger 2>/dev/null
}

probe() {
    [ "$(uname -s)" = Linux ] || die "Remote mode needs a Linux server, but this is $(uname -s)."
    systemctl --user show-environment >/dev/null 2>&1 ||
        die "This server has no systemd user session, which the background service needs."
    if [ "${3:-}" != replace ] && was_replaced "$1"; then
        say replaced
        return
    fi
    problem=$(in_the_way)
    [ -z "$problem" ] || die "$problem"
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
        packages="sudo apt-get install --no-install-recommends$packages"
    fi
    stays_after_logout || packages="${packages:+$packages && }sudo loginctl enable-linger $(id -un)"
    [ -z "$packages" ] || say "packages $packages"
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
    build=$1
    set --
    # systemd would run it with its own environment, but `probe` found the tools with this one.
    for name in PATH CARGO_HOME RUSTUP_HOME PKG_CONFIG_PATH; do
        eval "value=\${$name-}"
        [ -z "$value" ] || set -- "$@" "--setenv=$name=$value"
    done
    systemd-run --user --quiet --collect --unit="$UNIT-install" "$@" \
        /bin/sh "$ROOT/bootstrap.sh" install "$build" 2>"$JOB/log" ||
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

# Both, so that the display always comes from the same version of this file as the service.
restart_units() { systemctl --user restart "$UNIT-display" "$UNIT"; }

run_current() {
    write_units && systemctl --user daemon-reload &&
        systemctl --user enable --quiet "$UNIT" && restart_units
}

switch_to() {
    step "Starting cc-switch on the server"
    # `probe` has looked already, but the build took a while.
    problem=$(in_the_way)
    [ -z "$problem" ] || give_up "$problem"
    previous=$(readlink current 2>/dev/null)
    if [ "$previous" = "bin/$1" ]; then
        if [ "$("$DAEMON" --remote-ping 2>/dev/null)" = "$1" ] || { run_current && answers "$1"; }; then
            remember "$1"
            return
        fi
        journalctl --user -u "$UNIT" -n 30 --no-pager -o cat
        give_up "cc-switch does not start on the server."
    fi
    [ -n "$previous" ] || save_cli_settings
    systemctl --user stop "$UNIT" 2>/dev/null
    save_database "$1" || go_on_with_previous "Could not back up the database."
    ln -sfn "bin/$1" current.new && mv -Tf current.new current ||
        go_on_with_previous "Could not switch to the new version."
    if run_current && answers "$1"; then
        remember "$1"
        clean_up "$1" "${previous#bin/}"
        return
    fi

    step "Going back to the previous version"
    journalctl --user -u "$UNIT" -n 30 --no-pager -o cat
    systemctl --user stop "$UNIT"
    # If another program got in between, that is why the new version did not start. The database
    # is in use then, and there is nothing to undo.
    problem=$(in_the_way)
    if [ -z "$problem" ]; then
        restore_database "$1"
        # Do not keep a version that does not start: the next attempt builds it again.
        rm -rf "${ROOT:?}/bin/${1:?}"
    fi
    if [ -n "$previous" ]; then
        ln -sfn "$previous" current.new && mv -Tf current.new current
        run_current
        [ -z "$problem" ] || give_up "$problem"
        answers "${previous#bin/}" ||
            give_up "The new version does not start, and neither does the previous one."
        give_up "The new version does not start. The previous one is running again."
    fi
    rm -f "${ROOT:?}/current"
    systemctl --user disable --quiet "$UNIT"
    give_up "${problem:-cc-switch does not start on the server.}"
}

# Nothing has changed yet except that the previous version was stopped. Its units are not written
# again: on a full disk that would leave them empty.
go_on_with_previous() {
    if [ -n "$previous" ]; then
        restart_units && answers "${previous#bin/}" ||
            give_up "$1 The previous version does not start again either."
    fi
    give_up "$1"
}

# For `was_replaced`.
remember() { grep -qx "$1" installed 2>/dev/null || echo "$1" >>installed; }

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
# The earlier copies stay until the new one is complete.
save_database() {
    file=$(database)
    rm -rf "${ROOT:?}/db-backup/new"
    if [ -f "$file" ]; then
        (umask 077; mkdir -p db-backup/new) && echo "$1" >db-backup/new/before || return 1
        for part in "" -wal -shm; do
            [ ! -f "$file$part" ] || cp -p "$file$part" "db-backup/new/db$part" ||
                { rm -rf "${ROOT:?}/db-backup/new"; return 1; }
        done
    fi
    rm -rf "${ROOT:?}/db-backup/previous"
    [ ! -d db-backup/latest ] || mv db-backup/latest db-backup/previous || return 1
    [ ! -d db-backup/new ] || mv db-backup/new db-backup/latest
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
ExecStartPre=/bin/rm -f "$ROOT/display"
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
}

# Every user of the server has a display of their own, and the number is only written down once
# this one is ready. The X server lets all local users in unless it has a file with a password: one
# entry for any address (65535), with the protocol's name and 16 random bytes.
display() {
    umask 077
    {
        printf '\377\377\0\0\0\0\0\022MIT-MAGIC-COOKIE-1\0\020'
        head -c 16 /dev/urandom
    } >"$ROOT/xauth" || exit 1
    while [ -e "/tmp/.X11-unix/X$DISPLAY_NUMBER" ] || [ -e "/tmp/.X$DISPLAY_NUMBER-lock" ]; do
        DISPLAY_NUMBER=$((DISPLAY_NUMBER + 1))
    done
    exec Xvfb ":$DISPLAY_NUMBER" -screen 0 800x600x24 -nolisten tcp -auth "$ROOT/xauth" \
        -displayfd 3 3>"$ROOT/display"
}

serve() {
    waited=0
    while [ ! -s "$ROOT/display" ]; do
        [ $waited -lt $((DISPLAY_WAIT * 5)) ] || { echo "The virtual display did not start." >&2; exit 1; }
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
    DISPLAY=:$(cat "$ROOT/display")
    export DISPLAY XAUTHORITY="$ROOT/xauth" GDK_BACKEND=x11 NO_AT_BRIDGE=1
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
    for name in current installed display xauth daemon.sock bus.sock bus.conf db-path bootstrap.sh; do
        rm -f "${ROOT:?}/${name:?}"
    done
    rmdir "$ROOT" 2>/dev/null || echo "Kept in $ROOT: $(ls "$ROOT" | tr '\n' ' ')"
    echo "Removed. Your cc-switch data in ~/.cc-switch is still there."
}

# What the login shell has printed before may not end with a newline.
case ${1:-} in probe | receive | start | follow) echo ;; esac
case ${1:-} in
probe) probe "$2" "$3" "${4:-}" ;;
receive) receive "$2" "$3" ;;
start) start "$2" ;;
follow) follow "$2" ;;
install) install "$2" ;;
serve) serve ;;
display) display ;;
uninstall) uninstall ;;
*) sed -n '2,/^set -u/s/^# \{0,1\}//p' "$0" ;;
esac
