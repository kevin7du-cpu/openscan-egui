# OpenScan egui

OpenScan 0.3.1 Soft 3D Light provides scanner setup, page review, corrections,
optical character recognition, and PDF output. The standalone desktop app uses
egui, eframe, and wgpu. Its reusable `OpenScanUi` component can also be hosted
in another egui application.

## Build and run

Use Rust 1.99.1, the toolchain used for this release.

```sh
cargo build --locked -p openscan-egui --features standalone --bin openscan
cargo run --locked -p openscan-egui --features standalone --bin openscan
cargo test --locked -p openscan-egui --features standalone --all-targets
cargo test --locked -p openscan-core --features rust-ocr
```

Windows uses WIA and the installed scanner driver. On Linux, install `scanimage`
from SANE and configure your scanner first. Image import also works without
scanner hardware. On macOS, use image import or a separately configured SANE
scanner. Check [OCR model setup](models/README.md) for optional searchable PDFs.

The UI and standalone app are in [openscan-egui](crates/openscan-egui), with a
host example in [examples/standalone.rs](crates/openscan-egui/examples/standalone.rs).
The [OpenScan core](crates/openscan-core) and [scanner adapters](crates/scan-module)
carry out acquisition, cleanup, and export on background workers.

Based on [OpenScan](https://github.com/kevin7du-cpu/openscan). Project copyright
and dependency and asset attribution are in the [license files](LICENSE) and
[third-party notices](THIRD_PARTY_NOTICES.md).
