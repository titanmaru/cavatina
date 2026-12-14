set shell := ["bash", "-euo", "pipefail", "-c"]

# Check pure-Rust core (works without GTK4/WebKitGTK dev headers)
check-core:
    cargo clippy -p browser-core --all-targets -- -D warnings
    cargo nextest run -p browser-core

# Check full workspace (requires libgtk-4-dev and libwebkitgtk-6.0-dev)
check:
    cargo clippy --all-targets -- -D warnings
    cargo nextest run

# Run the browser (optimized release build for snappy UI; defaults GSK_RENDERER=ngl for Mesa/Wayland stability)
run:
    GSK_RENDERER="${GSK_RENDERER:-ngl}" RUST_LOG=info cargo run --release -p shell-gtk --bin cavatina

# Run unoptimized debug build (fast compile for dev iteration)
dev:
    GSK_RENDERER="${GSK_RENDERER:-ngl}" RUST_LOG=info cargo run -p shell-gtk --bin cavatina

# Verify Ubuntu system dependencies
check-deps:
    pkg-config --modversion gtk4 libadwaita-1 webkitgtk-6.0
