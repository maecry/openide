# RSCode's extension host crates

Five crates of [RSCode](https://github.com/rokartur/rscode) without a user interface. They start VS Code's extension
host and speak its protocol. `tools/vendor_rscode.py` writes this folder; only this file, `.gitignore` and
`openide.patch` are written by hand.

| From | Commit | License |
|---|---|---|
| `rokartur/rscode` | `408c9e284dbfa3ce12127391db5fb3cbb55e3b5d` | Apache-2.0, `LICENSE.txt`, `NOTICE.txt` |
| `microsoft/vscode` 1.151.0, one file in `upstream/` | `b0a88f1ae0e77a6c2f8c67a67ff4f514ab307a97` | MIT, `upstream/LICENSE.txt` |

The folders are RSCode's, so that its relative `include!`s hold. Do not set `VSCODE_SRC` for a build: without it the crates
read `upstream/`. `port/patches` and `port/tools` are for building the host's JavaScript, not for the crates.

## Our changes

All are in `openide.patch`, and each changed file says so in its first line, but `port/product.json`, which can hold no comment.

| Place | Change |
|---|---|
| `port/product.json` | our names and addresses, `release` 0, no `extensionEnabledApiProposals` |
| `native/Cargo.toml` | only what these five crates use |
| `exthost/src/session.rs` | `URL_PROTOCOL` is `openide`, and its tests; `Session::begin` is `start` without the wait; limits for the log, for buffers in the JSON of one message, and no reply is kept that nobody asked for |
| `exthost/src/rpc.rs` | a message with more than about 1 million values is an error before they are read |
| `exthost/src/frame.rs` | a frame over 16 MB is an error as soon as its header is there |
| `exthost/src/request/windows.rs` | the user agent is `OpenIDE` |
| `exthost/src/stores/static_registry.rs` | the registry's state is in `.openide/registries` |
| `exthost/src/lib.rs` | the program's name on a Mac, and the text about a Bun that cannot run, and their tests |
| `exthost/src/lib.rs` | `HostOptions::program`: which file runs, and who starts it and hears of its end; the reader hands on 256 messages or 64 MB and then waits, and ends at what is no frame (`ExtensionHost::fault`); `Closed` is given again each time; what arrives after `HostShutdown::close` is read and dropped; on Windows the end of the process is the end of the connection, also if another program holds the pipe; closing during the start ends the whole group; a host that ends as it starts is seen at once |
| `exthost/src/{exit_tests,bin/exthost-probe}.rs` | `program: None` |
| `exthost/src/zip.rs` | `Entry::size` and `Entry::compressed_size`, to look at before unpacking; `Archive::open` takes 50,000 entries |
| `exthost/src/extension_management.rs` | `UserExtensions::install_archive`, for a package that is read already; `write_whole` for `extensions.json` and `.obsolete`, which tries again for half a second if another program holds the file; `folder_size` does not call itself |
| `exthost/src/{extension_management,extension_validator}/tests.rs` | our name in the expected texts |
| `config/src/service.rs` | only `.vscode` holds a folder's settings; one test in place of two |
| `config/src/registry.rs` | our name in a description |

`engines.rscode` and `rscodeWasm` stay as they are: they belong to RSCode's own registry.

## Changing something here

Edit the files here, then, from the root of the repository, with `<rscode>` and `<vscode>` as checkouts at the two commits:

```sh
python -I tools/vendor_rscode.py <rscode> <vscode> --check   # names what you changed, and fills target/vendor-rscode
git -C target/vendor-rscode --work-tree=../../vendor/rscode diff --default-prefix --output=../../vendor/rscode/openide.patch
python -I tools/vendor_rscode.py <rscode> <vscode> --check   # says nothing now
```

Without `--check` the script puts back what `openide.patch` says, and an edit that is not in it is lost. A new file of ours needs
`git -C target/vendor-rscode --work-tree=../../vendor/rscode add -N <file>` before the `diff`.

## How to update

1. Check out the new commit of RSCode, and the commit of VS Code that it is made for.
2. Change the two constants in `tools/vendor_rscode.py`, the table above and `exthost.json`.
3. Run the script. If a part of `openide.patch` does not fit, it stops and leaves this folder alone. The rest is applied in
   `target/vendor-rscode`, with the parts that were rejected in `*.rej`. Mend the files there, delete the `*.rej`, then
   `git -C target/vendor-rscode diff --default-prefix --output=../../vendor/rscode/openide.patch`, and run the script again.
4. Build the bundle again (`tools/exthost.py`) **in the same commit**: crates and bundle speak one protocol.
5. Run the tests of the app and those below, and try a real extension: install, start, a command, the Output panel.

## The crates' own tests

```sh
CARGO_TARGET_DIR=target/vendor cargo test --manifest-path vendor/rscode/native/Cargo.toml -p exthost -- frame rpc zip scan session targz job tests::closing tests::what_is tests::the_end
```

They compile without RSCode's fixtures. These fail here, and not for a fault in the code:

- `zed_manifest::..::an_installed_package_s_scan_reads_its_large_files_once`: reads `port/fixtures/zed-toml`, which is not here.
- `stores::static_registry::..::sideload_and_rescan_check_the_four_part_engine` and `..::signed_registry_search_install_restart_and_update`:
  want a `release` of 1 or more in `port/product.json`.
- `targz::..::keeps_a_link_inside_the_package` on Windows without the right to make symbolic links.

Not run: the tests of `files` and `search`, some of which read files of a whole VS Code tree (`files/src/encoding.rs`,
`search/src/text_search.rs`), and the other tests of `exthost`.
