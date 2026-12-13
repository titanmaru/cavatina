# Cavatina — Repository Agent Instructions

## Overview
Cavatina is a fast, minimal, classic-Opera-inspired web browser written in Rust for Ubuntu 26.04 (Wayland/GNOME).

## Architecture
- `crates/browser-core`: 100% engine-agnostic pure Rust (zero GTK/WebKit/CEF dependencies). Owns TOML config, SQLite storage, workspace/tab/hibernation state machine, omnibox + Opera keyword bangs, command registry, and adblock list management.
- `crates/shell-gtk`: Thin GTK4 + WebKitGTK 6.0 Wayland shell binding `browser-core` to the UI and rendering engine. Designed so a future `crates/shell-cef` can drop onto `browser-core` without rewriting core logic.

## Engineering Standards
- Rust edition 2024. Use explicit error handling (`thiserror`), never `.unwrap()` / `.expect()` in production paths (tests are fine).
- All SQLite queries must be parameterized and migrations must be idempotent.
- Run `cargo clippy --all-targets` and `cargo nextest run` after edits (`-p browser-core` if system GTK4/WebKit6 dev headers are not yet installed).
- Keep dependencies lean and avoid bloat.

## Orchestration Convention
- Lead agent plans architecture, defines module/trait contracts, reviews diffs, and runs verification.
- Delegate bounded module implementations and unit tests to `flash` subagents with disjoint file ownership; use `flash_lite` for mechanical scaffolding/templates.
