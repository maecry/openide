# OpenIDE

OpenIDE is a native code editor written in Rust: a VS Code style layout, the opencode look, and a coding agent that works with the model provider you choose. The interface is built on [Rune](https://github.com/anomalyco/rune), so there is no browser engine inside.

**Status: pre-alpha.** Windows comes first; other systems are untested.

**What works today:** a file tree, tabs, an editor with find, quick open and a command palette, an agent panel that asks before it changes a file or runs a command, editing the selection with an instruction (Ctrl+K), a terminal, and follow mode.

**Follow mode:** while the built-in agent works, or Claude Code, opencode, Codex, aider, Gemini CLI, Amp or Goose runs in the terminal, each file it changes comes up in the editor as a diff and then settles with marks beside the changed lines. The keyboard stays where you are, and a file you are typing in is not covered. `N files changed` in the status bar lists the changes and can revert them one by one; the `Follow` switch turns it on or off by hand.

| Keys | Action |
| --- | --- |
| Ctrl+K | Edit the selection: type an instruction, then accept (Enter) or reject (Escape) the change |
| Ctrl+P, Ctrl+Shift+P, Ctrl+G | Go to file, show all commands, go to line |
| Ctrl+F, F3, Shift+F3 | Find, next, previous |
| Ctrl+O, Ctrl+S, Ctrl+W, Ctrl+Shift+W | Open folder, save, close editor, close window |
| Ctrl+B, Ctrl+Alt+B, Ctrl+, | Side bar, agent panel, settings |

**Build:** install Rust 1.100 or newer with the MSVC tools, then run `cargo run -p openide`. The first build takes a few minutes. If a debug build prints `D3D12CreateDevice: The parameter is incorrect`, set the environment variable `WGPU_VALIDATION=0`.

**Adding a provider:** open Settings (Ctrl+,), enter the provider's address and API key, and choose a model. Keys are stored in the Windows Credential Manager, never in a file.

Licensed under MIT. See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) for the work it builds on.
