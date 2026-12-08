# NAS Folder Sync — build and install helpers.
# `just install` installs for the current user into ~/.local (no root needed).

prefix := env_var_or_default("PREFIX", env_var("HOME") / ".local")
bindir := prefix / "bin"
datadir := prefix / "share"
app_id := "dev.rabol.nas-folder-sync"
systemd_user_dir := env_var_or_default("XDG_CONFIG_HOME", env_var("HOME") / ".config") / "systemd/user"

default: build-release

build-release:
    cargo build --release --workspace

test:
    cargo test --workspace

# Run the sync service in the foreground with debug logging.
run-daemon:
    RUST_LOG=info,nas_sync_core=debug,nas_folder_syncd=debug cargo run -p nas-folder-syncd

# Run the app (it starts the service from the build folder if it is not running).
run:
    cargo build -p nas-folder-syncd
    cargo run -p cosmic-ext-nas-folder-sync

install: build-release
    install -Dm755 target/release/nas-folder-syncd {{bindir}}/nas-folder-syncd
    install -Dm755 target/release/cosmic-ext-nas-folder-sync {{bindir}}/cosmic-ext-nas-folder-sync
    install -Dm644 res/{{app_id}}.desktop {{datadir}}/applications/{{app_id}}.desktop
    install -Dm644 res/icons/{{app_id}}.svg {{datadir}}/icons/hicolor/scalable/apps/{{app_id}}.svg
    install -Dm644 res/icons/{{app_id}}-symbolic.svg {{datadir}}/icons/hicolor/symbolic/apps/{{app_id}}-symbolic.svg
    install -d {{datadir}}/dbus-1/services {{systemd_user_dir}}
    sed 's|@bindir@|{{bindir}}|' res/{{app_id}}.Daemon.service > {{datadir}}/dbus-1/services/{{app_id}}.Daemon.service
    sed 's|@bindir@|{{bindir}}|' res/nas-folder-syncd.service > {{systemd_user_dir}}/nas-folder-syncd.service
    systemctl --user daemon-reload
    systemctl --user enable --now nas-folder-syncd.service
    @echo "Installed. Open “NAS Folder Sync” from the app library."

uninstall:
    -systemctl --user disable --now nas-folder-syncd.service
    rm -f {{bindir}}/nas-folder-syncd {{bindir}}/cosmic-ext-nas-folder-sync
    rm -f {{datadir}}/applications/{{app_id}}.desktop
    rm -f {{datadir}}/icons/hicolor/scalable/apps/{{app_id}}.svg
    rm -f {{datadir}}/icons/hicolor/symbolic/apps/{{app_id}}-symbolic.svg
    rm -f {{datadir}}/dbus-1/services/{{app_id}}.Daemon.service
    rm -f {{systemd_user_dir}}/nas-folder-syncd.service
    -systemctl --user daemon-reload
    @echo "Removed. Settings (~/.config/nas-folder-sync) and sync state (~/.local/share/nas-folder-sync) were kept."
