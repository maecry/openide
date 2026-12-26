# OpenIDE

OpenIDE is a native code editor written in Rust: a VS Code style layout, the opencode look, and a coding agent that works with the model provider you choose. The interface is built on [Rune](https://github.com/anomalyco/rune), so there is no browser engine inside.

**Status: pre-alpha.** Today it opens one window with a file tree and an editor. Windows comes first; other systems are untested.

**Build:** install Rust 1.100 or newer with the MSVC tools, then run `cargo run -p openide`. The first build takes a few minutes. If a debug build prints `D3D12CreateDevice: The parameter is incorrect`, set the environment variable `WGPU_VALIDATION=0`.

**Adding a provider:** not available yet. The plan is a settings screen where you enter a provider's address and API key; keys will be stored in the Windows Credential Manager, never in a file.

Licensed under MIT. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for the work it builds on.
