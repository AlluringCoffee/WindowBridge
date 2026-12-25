# Contributing to WindowBridge

Thank you for your interest in contributing to **WindowBridge**! Every bug report, distro test, documentation improvement, and pull request helps make multi-PC workflows effortless for everyone.

## Prerequisites

- **Rust**: Pinned in `rust-toolchain.toml` (installed automatically by `rustup`).
- **Windows 10/11**: MSVC Build Tools (Visual Studio 2022 C++ workload).
- **Linux**: Standard C compiler (`gcc`/`clang`), `pkg-config`, and X11/Wayland/XKB development headers:
  ```bash
  # Ubuntu / Debian
  sudo apt-get install -y build-essential pkg-config libx11-dev libxcb1-dev libxkbcommon-dev libwayland-dev libasound2-dev ffmpeg libavcodec-dev libavutil-dev
  ```

## Building & Testing

```bash
# Build all workspace crates
cargo build --workspace

# Format and lint (CI enforces zero warnings)
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings

# Run unit & integration tests
cargo test --workspace
```

### Hardware & GUI Fixture Tests (Optional)

Tests marked `#[ignore]` require a live desktop session or NVIDIA GPU:

```bash
# Tile differ benchmark
cargo test -p wb-core --release -- --ignored --nocapture

# Windows NVIDIA NVENC hardware tests
cargo test -p wb-win32 --lib nvenc::tests -- --ignored --nocapture --test-threads=1

# Windows WGC capture / parking / input / resize fixture tests
cargo test -p wb-win32 --test capture_fixture -- --ignored --nocapture --test-threads=1
cargo test -p wb-win32 --test park_fixture -- --ignored --nocapture --test-threads=1
cargo test -p wb-win32 --test input_fixture -- --ignored --nocapture --test-threads=1
cargo test -p wb-win32 --test resize_fixture -- --ignored --nocapture --test-threads=1
```

## Pull Request Guidelines

1. Keep PRs focused and well-tested.
2. Ensure `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` pass cleanly.
3. Respect WindowBridge's **zero-telemetry, zero-cloud** privacy guarantee — never add outbound HTTP clients, analytics, or phone-home code.
4. By submitting a contribution, you agree that it is dual-licensed under `MIT OR Apache-2.0`.
