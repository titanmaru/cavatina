set shell := ["bash", "-euo", "pipefail", "-c"]

# Check pure-Rust core (works without GTK4/WebKitGTK dev headers)
check-core:
    cargo clippy -p browser-core --all-targets -- -D warnings
    cargo nextest run -p browser-core

# Check full workspace (requires libgtk-4-dev and libwebkitgtk-6.0-dev)
check:
    cargo clippy --all-targets -- -D warnings
    cargo nextest run

# Run the browser (optimized release build for snappy UI; defaults GSK_RENDERER=gl for Mesa/Wayland stability)
run:
    GSK_RENDERER="${GSK_RENDERER:-gl}" RUST_LOG=info cargo run --release -p shell-gtk --bin cavatina

# Run unoptimized debug build (fast compile for dev iteration)
dev:
    GSK_RENDERER="${GSK_RENDERER:-gl}" RUST_LOG=info cargo run -p shell-gtk --bin cavatina

# Verify Ubuntu system dependencies
check-deps:
    pkg-config --modversion gtk4 libadwaita-1 webkitgtk-6.0

# Build release binary and atomically install/upgrade user-level launcher + icon into ~/.local
# (preserves all cookies, cache, bookmarks, history, and config.toml)
install-desktop:
    cargo build --release -p shell-gtk --bin cavatina
    install -Dm755 target/release/cavatina "${HOME}/.local/bin/.cavatina.new"
    mv -f "${HOME}/.local/bin/.cavatina.new" "${HOME}/.local/bin/cavatina"
    mkdir -p "${HOME}/.local/share/applications"
    sed "s|^Exec=cavatina|Exec=${HOME}/.local/bin/cavatina|g" assets/dev.titanmaru.Cavatina.desktop > "${HOME}/.local/share/applications/dev.titanmaru.Cavatina.desktop"
    chmod 644 "${HOME}/.local/share/applications/dev.titanmaru.Cavatina.desktop"
    install -Dm644 assets/dev.titanmaru.Cavatina.svg "${HOME}/.local/share/icons/hicolor/scalable/apps/dev.titanmaru.Cavatina.svg"
    update-desktop-database "${HOME}/.local/share/applications" 2>/dev/null || true
    gtk-update-icon-cache -f -t "${HOME}/.local/share/icons/hicolor" 2>/dev/null || true

# Remove user-level launcher, icon, and installed binary from ~/.local
uninstall-desktop:
    rm -f "${HOME}/.local/bin/cavatina"
    rm -f "${HOME}/.local/share/applications/dev.titanmaru.Cavatina.desktop"
    rm -f "${HOME}/.local/share/icons/hicolor/scalable/apps/dev.titanmaru.Cavatina.svg"
    update-desktop-database "${HOME}/.local/share/applications" 2>/dev/null || true
