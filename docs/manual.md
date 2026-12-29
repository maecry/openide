# OpenIDE: the manual

Everything OpenIDE does, each key, rule and limit. For a short tour see the [README](../README.md).

OpenIDE is a native code editor written in Rust: a VS Code style layout, the opencode look, and a coding agent that works with the model provider you choose. The interface is built on [Rune](https://github.com/anomalyco/rune), so there is no browser engine inside.

**Status: pre-alpha.** Windows comes first; other systems are untested.

## Contents

- [What works today](#what-works-today)
- [Follow mode](#follow-mode)
- [Keyboard shortcuts](#keyboard-shortcuts)
- [Keys in the terminal](#keys-in-the-terminal)
- [The window](#the-window)
- [Build and run](#build-and-run)
- [Releasing](#releasing)
- [Adding a provider](#adding-a-provider)
- [Saved keys](#saved-keys)
- [Settings file](#settings-file)
- [Your own keys](#your-own-keys)
- [Preview tabs](#preview-tabs)
- [Two editors side by side](#two-editors-side-by-side)
- [File icons](#file-icons)
- [Editor settings](#editor-settings)
- [What the agent may do](#what-the-agent-may-do)
- [Not in this version](#not-in-this-version)
- [Auto save](#auto-save)
- [Staging, discarding and committing](#staging-discarding-and-committing)
- [Branches](#branches)
- [Changed lines](#changed-lines)
- [Language servers](#language-servers)
- [Extensions](#extensions)
- [Known limits](#known-limits)
- [Licence](#licence)

## What works today

A file tree with new folders, moving by drag, copy and paste, tabs, an editor with find and replace, untitled files and Save As, suggestions, parameter hints, problems, definitions, references, renaming and formatting from language servers, editor settings, your own keys, files from outside the open folder (Open File), search and replace across the open folder, quick open and a command palette, an agent panel that asks before it changes a file or runs a command, editing the selection with an instruction (Ctrl+I), a terminal, a Source Control view that shows what changed in a git repository, stages it and commits it, bars beside the lines that differ from the last commit, switching branches, and follow mode.

## Follow mode

While the built-in agent works, or Claude Code, opencode, Codex, aider, Gemini CLI, Amp or Goose runs in the terminal, each file it changes comes up in the editor as a diff and then settles with marks beside the changed lines. The keyboard stays where you are, and a file you are typing in is not covered. `N files changed` in the status bar lists the changes and can revert them one by one; the `Follow` switch turns it on or off by hand.

## Keyboard shortcuts

The keys are those of VS Code on Windows. Two keys with a space between are pressed one after the other: Ctrl+K, let go, then the second.

| Keys | Action |
| --- | --- |
| **General** | |
| Ctrl+Shift+P, F1 | Show all commands |
| Ctrl+P, Ctrl+E | Go to file |
| Ctrl+, | Settings |
| Ctrl+K Ctrl+S | Your own keys (`keybindings.json`) |
| Ctrl+Shift+W, Alt+F4 | Close window |
| **Editing** | |
| Ctrl+Z, Ctrl+Y | Undo, redo |
| Ctrl+X, Ctrl+C, Ctrl+V, Ctrl+A | Cut, copy, paste, select all |
| Alt+Up, Alt+Down | Move the line, or the selected lines, up or down |
| Shift+Alt+Up, Shift+Alt+Down | Copy the line up or down |
| Ctrl+Shift+K | Delete the line |
| Ctrl+Enter, Ctrl+Shift+Enter | Insert a line below, above |
| Ctrl+], Ctrl+[ | Indent, outdent the line |
| Ctrl+L | Select the line, and then the next |
| Ctrl+Shift+\ | Go to the other bracket |
| Ctrl+Space | Suggestions from the language server: Up and Down choose, Enter or Tab takes one, Escape closes the list |
| Ctrl+Shift+Space | Show the parameters of the call around the caret |
| Ctrl+K Ctrl+I | Show the card about the word at the caret |
| Alt+click | Add a caret |
| Ctrl+/, Shift+Alt+A | Line comment, block comment on or off |
| Alt+Z | Word wrap |
| Ctrl+I | Edit the selection: type an instruction, then accept (Enter) or reject (Escape) the change |
| **Search** | |
| Ctrl+F, F3, Shift+F3 | Find, next, previous |
| Ctrl+H | Find with the Replace field: Enter replaces the match and goes to the next, Replace All changes the whole file as one undo step and does not save it |
| Alt+C, Alt+W, Alt+R in the find bar | Match case, whole word, regular expression |
| Ctrl+Shift+F | Search in all files of the folder: Enter searches, a click on a result opens it |
| Ctrl+Shift+H | The same with the Replace field: replace one result, all in a file, or all that was found |
| **Editors** | |
| Ctrl+G | Go to line |
| Ctrl+W, Ctrl+F4 | Close the tab |
| Ctrl+K Ctrl+W, Ctrl+K U | Close all tabs, close those without unsaved changes |
| Ctrl+K F | Close the folder |
| Ctrl+K Enter | Keep the tab, if it is a preview |
| Ctrl+Shift+T | Open the tab again that was closed last |
| Ctrl+PageDown, Ctrl+PageUp, or Ctrl+Tab, Ctrl+Shift+Tab | Next tab, previous tab, in the order of the tabs, first those of the left group and then those of the right |
| Alt+1 to Alt+9, Alt+0 | Tab 1 to 9, the last tab, of the group you are in |
| Ctrl+\ | Split the editor: the tab in front moves to a second group on the right |
| Ctrl+1, Ctrl+2 | Go to the first editor group, to the second (splits the editor if there is only one) |
| Ctrl+K Ctrl+Left, Ctrl+K Ctrl+Right | Go to the left group, to the right one |
| Ctrl+Alt+Left, Ctrl+Alt+Right | Move the tab to the left group, to the right one |
| Ctrl+0 | Go to the side bar |
| F12, Ctrl+click | Go to the definition of the name at the caret, or of the one clicked |
| Shift+F12 | List the places that use the name at the caret |
| F2 | In the editor: rename the symbol at the caret, in all files |
| Shift+Alt+F | Format the file |
| Alt+Left | Go back to where the last jump began |
| F8, Shift+F8 | Next problem, previous problem: selects its place and shows the message above the editor. After the last one of a file it goes on to the next file that has any, in the order of the list, and after the last file to the first |
| **Files** | |
| Ctrl+N | New untitled file |
| Ctrl+O, Ctrl+K Ctrl+O | Open a file, open a folder |
| Ctrl+S, Ctrl+Shift+S, Ctrl+K S | Save, save under another name, save all |
| Ctrl+K P, Ctrl+K R | Copy the path of the file in front, show it in the File Explorer |
| **View** | |
| F11 | Full screen |
| Ctrl+=, Ctrl+-, Ctrl+NumPad0 | Larger, smaller, usual size of the text in the editor |
| Ctrl+B, Ctrl+Alt+B, Ctrl+J | Side bar, agent panel, the panel at the bottom |
| Ctrl+Shift+E | Go to the file tree |
| Ctrl+Shift+G | Source Control: the changed files, staged or not. A click or Enter shows the change over the editor, Escape closes it. Ctrl+Enter in the message field commits what is staged |
| Ctrl+Shift+X | Extensions: what is installed, and installing from a file |
| Ctrl+Shift+M | Problems: opens the list, or closes the panel if the keyboard is in it. A click on a problem shows its place, Enter or a double click goes there |
| Ctrl+Shift+U | Output: opens it, or closes the panel if the keyboard is in it. Escape goes back to the editor |
| Ctrl+Alt+I | Go to the agent |
| **File tree** | |
| F2, Delete, Ctrl+C, Ctrl+V | Rename, move to the recycle bin (asks first), copy, paste into the selected folder |
| Shift+Alt+C | Copy the path |
| **Terminal** | |
| Ctrl+` | Show or hide the terminal |
| Ctrl+Shift+` | New terminal |
| Ctrl+Shift+C, Ctrl+Shift+V | Copy and paste in the terminal |

## Keys in the terminal

In the terminal the program gets every key, also Ctrl+K, but for these, which stay OpenIDE's as in VS Code: Ctrl+P, F1, Ctrl+Shift+P, Ctrl+B, Ctrl+J, Ctrl+1, Ctrl+2, Ctrl+Shift+E, F, G and X, Ctrl+Tab, Ctrl+PageUp, Ctrl+PageDown, Ctrl+` and Ctrl+Shift+`. So Ctrl+P and Ctrl+B no longer reach a shell; Up and Left do the same there.

## The window

The parts are where VS Code has them.

- The menu bar: File, Edit, Selection, View, Go, Terminal and Help, each row with its key, also one of your own. F10 opens the first menu and closes an open one, and Alt with the underlined letter opens a menu. In the terminal these keys go to the program. Beside it are the names of the file and the folder.
- The activity bar at the left edge switches between Explorer, Search, Source Control and Extensions, and shows or hides the agent and the terminal. The gear at the bottom opens the settings.
- The side bar. In the Explorer, the bar with the folder's name closes the list of files, and has New File, New Folder, Refresh and Collapse Folders.
- The tabs, each with a close button that is a dot while the file has unsaved changes, and below them the path of the file in the folder.
- The panel at the bottom, with the tabs Problems, Output and Terminal. Several terminals have a list of their own beside them. Drag the bottom edge of the editor up to open the panel, and its top edge down to close it; the side bar and the agent panel open and close by their edges too.
- Output says what OpenIDE does in the background, in channels that you choose from the list at the right. **Language Servers**: when each server starts, is ready and stops, and why, and what it writes itself. **Git**: the git commands that OpenIDE runs for you and to see what changed, how long each took, and the message of one that failed; not those for the bars beside changed lines. **Extension Host**: which extensions started, how long that took and why one did not, what they write to their console, and what they asked for that OpenIDE does not have yet ([the list](extension-services.md)); a click on the extensions in the status bar opens it. Below it are the channels that extensions make themselves, 100 at most, each with the last 256 kB of its text; they go when the extensions stop or start again. A user name and password in an address (`https://name:password@host`), the values of `token=` and `password=`, and what follows `Authorization:` are taken out; other secrets that a server, a hook or an extension prints are not recognized, so read a log before you pass it on. A password that begins with digits and a `/` is taken for a port and stays. The button beside the list empties the channel that shows. The view follows the end until you scroll up. A channel keeps its last 5,000 lines, 2 MB at most, until the window closes; a line is cut at 4 kB, and a message of a server or an extension at 50 lines or 8 kB. If they write very much at once, some messages are left out, and a line says how many.
- Commands of extensions are in the command palette (`Ctrl+Shift+P`), each with `Extension:` and the name of its extension, 5,000 at most. Commands that have the words as you typed them come first, and among those the ones of OpenIDE. If one fails, the notice names the extension. An extension can run commands of other extensions, but of OpenIDE's only those that show a view, the output or the settings, or hide the side bar: one each time you choose its command, or press its button or its item in the status bar, within two seconds, and only if you have pressed no other key or button since.
- Messages of extensions show at the lower right, three at a time, and begin with `Extension:` and the name that the extension gave itself; as all extensions share one process, one can use the name of another. One without buttons goes after 12 seconds; that time stands still while a dialog or a list is open, or while the keyboard is on a message. They do not take the keyboard, and a click counts half a second after a message came or moved. Some come as a dialog: Escape closes it, and **Stop Extensions** stops all of them until you run **Restart Extension Host**. After three dialogs within ten seconds, or three in a row while you press nothing of an extension, the next ones show at the lower right. If more than three messages wait there, **Stop Extensions** shows above them.
- The status bar: the branch, the number of errors and warnings (a click opens Problems), then the line and column (a click asks for a line), indent, encoding, line endings, the state of the language server and language, the extensions that run, follow mode and the agent. Items of extensions sit in the middle, see [Extensions](#extensions).

## Build and run

Install Rust 1.100 or newer with the MSVC tools, then run `cargo run -p openide`. To open a folder or file at once: `cargo run -p openide -- <folder>`. Without one, the last folder opens, with the tabs it had when OpenIDE was last closed. `cargo build -p openide --release` makes a release build, `target/release/openide.exe`. The flags for runs without a window, such as `--snap`, work in debug builds only. The first build takes a few minutes. If a debug build prints `D3D12CreateDevice: The parameter is incorrect`, set the environment variable `WGPU_VALIDATION=0`.

Extensions need a folder that is not part of the repository: `python -I tools/exthost.py` makes it, `target/exthost`, with Python 3.12 or newer, and a debug build finds it there. It downloads about 180 MB, once. A release build looks for `exthost` beside `openide.exe`, and the environment variable `OPENIDE_EXTHOST_DIR` names another place for either. Without that folder OpenIDE works and says that extensions are off; a click on that in the status bar shows why. After an update of OpenIDE run the script again: a folder from before lacks what was added since, and one of other versions is refused.

## Releasing

Each push to `v1` that passes all checks on GitHub becomes a release, `v1.<number of commits>`, unless it changes only documents. `tools/licenses.py` writes the licences of all crates in it. These releases come without the runtime for extensions. One with it needs `exthost` beside `openide.exe`, made with `python -I tools/exthost.py --build --out target/release/exthost`. That needs Python 3.12 or newer and Git for Windows, and builds the extension host from VS Code's sources. The folder that the script makes without `--build` comes out of RSCode's release, for developers only: do not pass it on.

Open: Bun contains JavaScriptCore and other parts under the LGPL. The script puts Bun's licence text into `exthost/licenses`; what else a release has to add for the LGPL is not settled, and has to be before the first release with that folder.

## Adding a provider

Open Settings (Ctrl+,) and choose Add Provider. There are presets for OpenAI, OpenRouter, Anthropic, Google Gemini, Groq, DeepSeek, Ollama and LM Studio; Custom takes the address of any other server with an OpenAI-compatible API. Paste the API key, press Fetch Models or type a model's name, and click a model to use it. Local servers need no key. Instead of saving a key you can name an environment variable that holds it; it must be set when OpenIDE starts. A key from such a variable goes to whatever server the provider names.

## Saved keys

A key is stored in the Windows Credential Manager, never in a file, together with the server it was saved for, and is sent to no other.

- If a provider gets another server, in Settings or in `config.json`, the key stays but is held back, and nothing is sent. Use the Saved Key for This Server, in Settings, lets it go to the new server and no longer to the old one. With the old address back it is used again without asking.
- A key saved by an earlier OpenIDE has no server noted, so it is held back until you press that button once, whatever the address. An older OpenIDE cannot use keys saved by this version.
- Only Delete Key and Remove Provider and Key, both in Settings, delete a key. Saving another key replaces it.
- A provider removed only in `config.json` leaves its key in the store. To delete that, add a provider of the same name again and press Delete Key.

## Settings file

It is `%APPDATA%\openide\config.json` on Windows. Set the environment variable `OPENIDE_CONFIG_DIR` to keep `config.json` and `keybindings.json` in another folder. Open User Settings (JSON) in the File menu opens it. What you save there in OpenIDE counts at once; what another program writes counts at the next start, and stays when OpenIDE saves a setting. The agent's tools do not write these two files, also if they lie in the open folder, and neither read nor write a hard link to one of them; a command that you allow it can.

## Your own keys

Open Keyboard Shortcuts (JSON) in the File menu, or Ctrl+K Ctrl+S, opens `keybindings.json`, beside `config.json`. It is a list, and counts as soon as you save it in OpenIDE:

```json
[
  { "key": "f9", "command": "workbench.action.showCommands" },
  { "key": "ctrl+k n", "command": "explorer.newFile" }
]
```

- The commands have VS Code's names where it has the same one; the others start with `openide.`. Every command in the palette can have a key. The answers to a question cannot, and nothing can be bound that approves what the agent wants to do.
- A key is one key with its modifiers. It needs Ctrl or Alt, except F1 to F24. Two of them with a space between (more spaces count as one), such as `ctrl+k ctrl+o`, are pressed one after the other; the second can be any key but Escape. The 0 of the number pad is `numpad0`. With Alt, the digits of the number pad type a character by its code and are never a key. VS Code's `when` and `args`, and a command with `-` before it, are not supported.
- Your key comes before a default on the same key, wherever your command works. A command keeps its default key too, unless you give that key to another command. A default key cannot be switched off without giving it to something else. If you bind `ctrl+k` alone, the default keys that begin with Ctrl+K are gone wherever that command works. If you bind keys in two steps that begin with `ctrl+s`, Ctrl+S no longer saves there but waits for the second key.
- A key does not change where a command works. In the terminal only the commands listed above for it have keys, and none in two steps.
- An entry that cannot be used is left out, and OpenIDE says why. If the file is not valid JSON, the default keys count. OpenIDE never changes this file. Comments and a comma after the last entry are allowed. The first 1,000 entries count, and a file over 1 MB is not read.

## Preview tabs

A file that you only look at (one click in the file tree, a search result, a problem, a definition or reference, Go Back, a file named in the terminal) opens in a tab with its name in italics, and the next such file takes that tab. The tab stays once you edit or save the file, double-click it in the tree or on its tab, open it with Enter, drag the tab, or press Ctrl+K Enter. A file with unsaved changes never loses its tab, nor does one that was deleted or can no longer be read. A tab that another file took does not come back with Ctrl+Shift+T. `"workbench.editor.enablePreview": false` in `config.json` turns this off; `"workbench.editor.enablePreviewFromQuickOpen": true` also makes files from Ctrl+P open that way.

## Two editors side by side

Ctrl+\, View > Split Editor or the button at the right of the tabs moves the tab in front into a second group. If it is the only tab, it stays, and the next file opens beside it. New files open in the group you are in; a file that is open in the other group is shown there, as a file is open only once. Each group has its own preview tab. A group closes with its last tab, an empty one with Ctrl+W. To drag a tab across, first pull it down out of its strip, then take it to the other group: over the tabs there a gap shows its place, over the text it becomes the last tab. With one group and more than one tab, letting go over the right half of the text makes the second group. Anywhere else, or with Escape, the tab goes back. Drag the line between the groups to give one more room. Find, Go to Line, the language server and the status bar are about the group you are in.

## File icons

They are those of Material Icon Theme, under the MIT License (see [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)). For plain ones put `"workbench.iconTheme": null` into `config.json`; without that line, or with `"material-icon-theme"`, you have the coloured ones.

## Editor settings

Settings has an Editor page: font size, what the Tab key inserts, line wrapping, auto save, and what a save tidies up (spaces at the ends of lines, a missing last line break). Each counts at once. None of them changes a file until that file is saved. In `config.json` they are under `editor`; the font size goes from 8 to 40, the spaces for a Tab from 1 to 16 and the delay of auto save from 200 to 60,000 milliseconds, and a number outside that counts as the nearest one. For anything there that OpenIDE cannot use, such as text for a number, the default counts. The file keeps what you wrote until you change that setting in OpenIDE.

## What the agent may do

It reads, lists and searches files in the open folder without asking. It asks before each change to a file and before each command. "Allow for session" stops the questions, for changes or for commands, until you start a new chat, open another folder, or choose another model or server. Another model or server counts from your next message, not during a reply that is running. The agent's file tools cannot leave the open folder. A file from outside it that you have open, or an untitled one, is named to the agent by its file name only; its text is sent only if you select some and tick the selection, or use Ctrl+I on it. A command you allow can: it runs with your rights, like one you type yourself.

What the agent reads is sent to the provider you chose. It can read any text file in the open folder without asking, also those in `.gitignore`: only its search skips them. So a `.env` file with secrets can be sent.

## Not in this version

What language servers can do besides problems, suggestions, parameter hints, the card about a word, definitions, references, renaming a symbol and formatting a file, a marketplace for extensions and most of what extensions can do (see [Extensions](#extensions)), a debugger, git push, pull and merge and making, renaming or deleting branches (use the terminal), staging parts of a file, and more than two editor groups. macOS and Linux are untested.

## Auto save

Auto save is off unless you turn it on. *After a delay* writes a file once you have typed nothing for that long, without tidying it up. *When leaving the editor* writes all unsaved files but OpenIDE's own settings files, and tidies them up, when the keyboard goes to another part of the window or to another window. The find bar, another tab, a menu and a dialog do not count. It never asks and never writes over what another program did: an untitled file, a file that changed on disk or was deleted, and everything while a dialog is open stay unsaved until you save them. If a save fails, OpenIDE says so once and tries again after your next edit.

## Staging, discarding and committing

Staging, discarding and committing in Source Control: the buttons in a row, or its right-click menu, act on that file; the same menu on a group acts on all files in it.

- **Discard cannot be undone.** After a question it gives a file the text that is staged, or else that of the last commit, and what you changed since is gone. Only new files, which Git does not know yet, go to the recycle bin instead. A file with unsaved edits is refused, and one that was written or got another state since the question is left alone. So is a link, one with another file or folder in its place, a file announced with `git add -N`, a file with a conflict and a repository inside this one: use the terminal for these.
- Commit runs the repository's hooks, like `git commit` in a terminal, but without the variables that hold the keys of your providers. If a hook refuses, OpenIDE shows the last 2,000 bytes of what it said and keeps your message. A commit may take 120 seconds; then Git and the programs of its hooks are ended. If only a hook that runs after the commit took too long, the commit is made, and OpenIDE says so. Staging, unstaging and discarding may take 30 seconds. The window cannot be closed while one of these runs.
- Staging and unstaging run the repository's `post-index-change` hook, and discarding runs that and `post-checkout`, if it has them.
- Stage All, and Stage on the group, leave out files in conflict and name them: staging such a file tells Git that it is resolved, so use its own button for that.
- Commit takes all that is staged in the repository. If the open folder is only a part of it, that includes staged files outside the folder. The view does not list those, but says how many there are.
- If Git was stopped in the middle, for example at the end of its time, it can leave a file `.git/index.lock`, and says so the next time. Delete that file if no other Git is running.

## Branches

The status bar shows the branch that is checked out, or the short commit if there is none. A click there, or Switch Branch in the command palette, lists the branches in this repository, and picking one switches to it.

- Git refuses to switch if that would lose changes on the disk, and OpenIDE shows what it says. It also refuses if an ignored file would be replaced, which `git switch` in a terminal does not.
- Open files follow the new branch. One that the branch does not have stays open with its text. A file with unsaved edits keeps them in its tab; saving it asks first if the switch changed the file, and auto save leaves it alone.
- Switching runs the repository's `post-checkout` hook, without the variables that hold the keys of your providers, and its filters. Checked-out submodules stay as they are.
- A switch may take 60 seconds, and the window cannot be closed meanwhile. One that had to be stopped can leave files of both branches, so look at Source Control before you commit. What an agent writes during a switch and for 3 seconds after it does not show in follow mode.
- If the open folder is only a part of the repository, a switch changes files in all of it, also outside the folder. If a link to another folder (a junction) stands in the place of a folder that Git tracks, Git writes through it, but only over text that equals the commit.
- If commits made without a branch are on no branch after a switch, OpenIDE names the last one: `git branch <name> <that id>` in the terminal keeps them.
- Branches named `-` or `@` cannot be picked, and branches of a server show only once there is one here.

## Changed lines

Bars beside the line numbers show where the text in the editor, saved or not, differs from the last commit: added, changed, and lines missing just above. They follow a moment after you type; when the number of lines changes they go until then. Where follow mode marks what an agent changed, its marks show instead.

- There are none in a new file, a file outside the folder or without a name, one over 512 kB, and one that is not text in the last commit. Differences in line endings alone do not count.
- For a file that Git converts, such as one in Git LFS or with `working-tree-encoding`, they can show differences that Git does not see.
- They wait until a commit or a switch that is running has ended.

## Language servers

When you open a file of these kinds in the open folder and its server is installed, OpenIDE can start it. Nothing is downloaded: install the server yourself, so that it is on the `PATH`.

| Files | Server |
| --- | --- |
| `.rs` | `rust-analyzer` |
| `.ts` `.mts` `.cts` `.tsx` `.js` `.mjs` `.cjs` `.jsx` | `typescript-language-server` |
| `.py` `.pyi` | `pyright-langserver` |
| `.go` | `gopls` |
| `.c` `.h` `.cc` `.cpp` `.cxx` `.hpp` `.hh` | `clangd` |

- **OpenIDE asks once for each folder**, before the first server starts there, because a language server may run code from the folder, such as build scripts. The question names the server that is about to start, but **Start counts for the folder and so for all servers**: another one, for files of another kind, starts later without a question. A folder inside an allowed one is asked about by itself. Escape answers nothing, and the question comes again after the next start.
- The answers are in `config.json` under `language_server_folders`: the path of each folder with `true` or `false`. Change or remove one there and save the file in OpenIDE. Without `true`, the servers of the open folder end at once; without an entry it is asked about again. What another program or another OpenIDE window changes there counts as soon as this window saves any setting or opens a folder. While the file cannot be read, no folder in it counts as allowed, and OpenIDE asks again. If your answer could not be written, for example because the file is unreadable or read-only, it holds until OpenIDE ends, also if the file is repaired without the entry.
- A server starts only for a file you go to yourself, never for one that an agent changed and follow mode shows, and not for untitled files and files outside the folder. A program that is in the open folder is never started as a server, even if the `PATH` leads there.
- The status bar shows the server of the file in front, left of the language: its name, with `starting`, `stopped` or `not found`. One that stops is started again by itself, up to three times within three minutes. After that, or once you have installed a missing one, run Restart Language Server in the command palette. In a folder that was not asked about yet it starts nothing: open the file again, and OpenIDE asks.
- To use another server or other arguments, add it to `config.json`. These entries come before the table, and an empty `command` switches the server for those extensions off:

```json
"language_servers": [
  { "language": "rust", "command": "C:\\tools\\rust-analyzer.exe", "args": [], "extensions": ["rs"] },
  { "language": "python", "command": "", "extensions": ["py", "pyi"] }
]
```

- `command` is a name on the `PATH` or an absolute path. A server that runs already stays as it is until Restart Language Server or the next start. Nothing in the open folder, such as `.vscode/settings.json`, can name a server.
- Servers run with your rights, but without the variables that hold the keys of your providers.
- **Problems** that a server finds are underlined in the editor, red for errors, yellow for warnings, blue for information, dotted for hints, and listed under Problems in the panel. Hints are not listed or counted. After an edit the lines may stand a little off until the server has looked again.
- **Suggestions** come up as you type a word or a character such as `.`, or with Ctrl+Space. The first 2,000 of a server are looked at, and the best 100 show. One is put in only while the text around the word is still the one the server was asked about; with several carets or a selection there are none.
- **Parameter hints** come up with the bracket of a call and go with its end, another line, or Escape.
- **The card about a word** comes when the pointer rests on it for half a second: first the problems there, then what the server says, cut at 200 lines or 20,000 bytes. It goes with a key, a click, scrolling, or when the pointer leaves both. Its links do nothing and its pictures are not loaded. It does not come while suggestions or a parameter hint show.
- **Go to Definition** opens the place, or lists the places if there are several. **Go to References** always lists them: the first 200, and of the first 1,000 those that go with what you type. The line's text shows for open files only. An answer that comes after you pressed another key, changed the text or went to another tab or to the other editor group is dropped.
- A definition outside the folder, such as in a library, opens as a file from outside: no server works there, so go back with Alt+Left. One on another computer (`\\server\share`) or in no file is not opened, and OpenIDE says so. A mapped network drive counts as a local path. A link inside the folder that leads to a share is followed.
- **Go Back** remembers the last 50 places that you left through a definition, a reference, a problem, a search result, Go to File or Go to Line, until another folder opens. There is no Go Forward, and also no peek view, no Go to Declaration, Type Definition or Implementation, and no list of the symbols in a file.
- **Rename Symbol** asks for the new name and sends it with Enter. If only the file in front changes, the change is made in the editor and not saved. If other files change too, OpenIDE asks first, with the number of places and files and the names of the first three files: files without unsaved edits are then written to disk, those with unsaved edits are changed and not saved. All of it is refused, and nothing changes, if a file was edited since the request, a place does not fit its text exactly, a file that is not open begins with a byte order mark and has a place in its first line, or the server names a file outside the folder, behind a link, in `.git` or of OpenIDE's settings, or wants to make, rename or delete files. A changed file that is not open cannot be undone here. There is no preview of the places. Another tab in the same editor group before the answer drops it; going to the other group does not.
- **Format Document** formats the file in front as one undo step and saves nothing. A place that the server puts past the end of a line or of the file counts as that end. The server gets the tab size and spaces or tabs from the settings. There is no formatting of a selection, on save or while typing.
- One answer may change at most 2,000 files with 50,000 places, and a server has 30 seconds for it.
- Not supported in suggestions: taking one by typing a character such as `(` or `;` (commit characters), places to fill in (snippets go in as plain text), documentation, and what a server only says about a single one when asked again, which for some servers is the import that goes with it.
- A server is told what is in the open files of its kind, also unsaved text and files that an agent changed, 200 milliseconds after the last key. Files over 1 MiB, untitled ones and those outside the folder are not told about.
- Problems outside the open folder are left out. At most 1,000 for a file (errors first), 10,000 in all and 2,000 files are kept; what comes after that is left out until a server reports the file again. A message is cut at 2,000 bytes. When a server ends, its problems go.
- A server that asks for it hears of changes on disk, but not in `.git`, `target` and `node_modules`, and of at most 5,000 files at a time. After a larger change, such as a switch of the branch, it may need Restart Language Server.
- Closing the window ends the servers. One that does not listen holds the window up for about four seconds, five at most.
- In a folder on a network drive, or one of WSL (`\\wsl$`, `\\wsl.localhost`), no server starts, and the status bar says `off: network folder`.

## Extensions

OpenIDE can install a VS Code extension from a `.vsix` file and run it. This is a first step.

- **What works**: commands, in the command palette (Ctrl+Shift+P); messages; items in the status bar; output channels (Ctrl+Shift+U); settings; what an extension stores for itself; and all that it does without the editor, such as starting a server or a program. Checked with [Live Server](https://open-vsx.org/extension/ritwickdey/LiveServer) 5.7.10 and World Clock 1.2.1.
- **What is not there yet**: themes and file icons, languages and snippets, trees, web pages, menus and keys of extensions, lists and fields to choose or type in, secrets, terminals and tasks. An extension does not see which files are open and cannot change them in the editor. There is no marketplace and no update. What an extension asks for in vain is in the channel Extension Host of the Output panel, as `Not implemented`.

- **Install**: open Extensions (Ctrl+Shift+X) and press `+`, or run Install Extension from VSIX in the command palette. OpenIDE reads the file and then asks, with the name, the version and the publisher that the file names. **Nobody checks who the publisher is**: install only files whose source you trust. Another version of an extension takes the place of the one that is there. The other extensions of a pack are not installed, and the row of an extension says if one that it needs is missing.
- **An extension runs with your rights.** It can read and change your files, start programs and use the network. OpenIDE does not lock it in. The variables that hold the keys of your providers are not passed on, but an extension could read OpenIDE's settings file by itself.
- **OpenIDE asks once for each folder** before extensions run there. The answers are in `config.json` under `extension_folders`. Change Extension Permission for This Folder in the command palette asks again. Escape answers nothing, and the question comes again after the next start. This question and those about installing and uninstalling take no key or click in their first half second, as you may still be typing. In a folder on the network no extension runs, and without a folder there is no question.
- **Disable** keeps an extension installed but does not run it, in any folder, until you press Enable. The names are in `config.json` under `disabled_extensions`. **Uninstall** asks first. What the extension stored stays in `extensions-data` beside the settings file; its own files go at the next start of OpenIDE.
- **Items in the status bar** get the room that OpenIDE's own leave: one that does not fit is not shown, in a narrow window none is. Nor is one without a text, as in VS Code. Point at one to see whose it is. Icons in them are left out. A click counts once the item has been in its place for half a second, Space once it has had the keyboard as long; it runs a command of an extension, or one of the few of OpenIDE that extensions may run. There are at most 50.
- **Settings of extensions** are in a file of their own, `extensions-data/User/settings.json` beside `config.json`. Open Extension Settings File in the command palette opens it, and what you save there counts at once. Extensions also see the font size, tab size, wrapping and saving that you chose for the editor, unless that file says something else. Settings for one folder are not there yet: a `.vscode/settings.json` does not count, and an extension that wants to write there gets an error.
- All extensions run in one process, which starts again after each of these changes. The status bar says how many run. If the process stops by itself, OpenIDE starts it again up to three times within three minutes; after that, run Restart Extension Host.
- While an extension is being installed or uninstalled, OpenIDE does not close, open another folder or stage files, for at most a minute.
- A file may have 200 MB, 50,000 entries and 1 GB unpacked, and 200 extensions can be installed. One that needs a newer VS Code than 1.151 is refused.

Known limits of extensions:

- Two windows share what extensions store and their settings, and the later write wins.
- When an extension removes one of its settings, comments beside it in the file can go too.
- A program that an extension started detached from its own process goes on when the extensions stop or OpenIDE closes. Others end with the extensions. If the process of the extensions crashes or has to be killed, all of them end.
- Installing or uninstalling can fail while another window runs the same extension. After one window removed or replaced an extension, the next OpenIDE that starts deletes its old folder, also if the extension still runs in another window.
- What an extension writes into the open folder while an agent works is listed in follow mode as the agent's change.
- If the process of the extensions hangs without ending, only Restart Extension Host helps.
- They run on Bun, not on Node. An extension that needs a part of Node that Bun lacks can fail.
- Live Server: if its port is taken it stays at `Starting...`, as it wants to write another port into the settings of the folder. Set `liveServer.settings.port` in the settings file of extensions and run Restart Extension Host.

## Known limits

- Files must be UTF-8 text of at most 5 MB.
- A search shows the first 10,000 results and only finds matches within one line. It skips what `.gitignore` names, binary files, files over 5 MB and files that are not UTF-8.
- Find in the open file also finds matches within one line only. It counts and steps through the first 100,000; Replace All replaces all of them.
- The window does not get smaller than 640 by 400 points. At that width both side panels at their usual size leave only a strip of the editor: close one of them (Ctrl+B is the left one) or make them narrower.
- There are at most two editor groups, side by side: none below another, and no file in both. A tab dragged level along its strip only changes its place there: pull it out of the strip to take it to the other group. Nothing marks the right half of the text while a tab is over it, and a tab cannot be dragged to the left half to split, nor out of the window. In a window without room for two groups of 120 points each gets half of what there is.
- The bars beside changed lines show only in the group you are in. Follow mode brings changes up in that group too, and a change to a file that is open in the other group shows only in the list of changes.
- After a restart all tabs are in one group.
- Replace All in the Search view asks first and changes the files on disk. A file with unsaved edits is changed in the editor only and not saved, except by auto save if that is on, and a file that changed since the search is left alone. A file that has to be written in place (see "Saving" below) can be damaged if that breaks off, for example because the network goes or the disk is full: the message then names it first and says so. Its old text is gone from the disk, so get it back from Git or a backup. There is no undo for all files at once; a file that was open can be undone in its tab. It is off when a search found more than 10,000 results, and works on at most 2,000 files.
- A file changed by Replace All keeps its access rights, but is no longer the same file as its hard links: those keep the old text. On Windows it also keeps its attributes, creation time and alternate data streams.
- What another program writes into a file in the instant between Replace's last look at it and its own write is lost.
- A paste in the file tree never replaces: the copy gets another name. It takes files as they are on disk, without unsaved text. It leaves out links and names that Windows does not take, stops at 10,000 files and folders or 2 GB, and ends when the window closes or another folder opens; if that happens in its last step, some of the entries can be in place already. A file that cannot be read leaves out the folder it is in. On Windows the copies do not keep times, attributes and alternate data streams, so also not the mark that a file came from the internet.
- Copy and paste in the file tree should also work from and to the Windows Explorer, but that was not tried in a real window yet.
- One click on a file opens it and leaves the keyboard in the file tree, so F2, Delete, Ctrl+C and Ctrl+V act on the file. A double click or Enter goes on to the editor.
- The file tree does not delete links: remove them in the terminal, so that what they lead to stays. It does not create, rename, move or delete anything in a linked folder outside the open one.
- If OpenIDE or the computer stops in the middle of a Replace or a paste, a file or folder named `.openide-tmp-` and a number can stay in the folder; the same goes for a save that a crash or a power cut breaks off. OpenIDE does not show it, and the agent's file tools pass over it (a command it runs can still see it). **It may be the only whole copy of a file**: open it in another program and look at it before you delete it. A name that ends in `-old` and a number is the file as it was, one without is the new text or a part of it. If the file it belongs to is missing or damaged, rename the one you want to that name.
- In a folder on a network drive the agent cannot run commands, and a terminal with `cmd.exe` starts in the Windows folder.
- A tab character always shows four columns wide.
- Auto save, of either kind, leaves out OpenIDE's own `config.json` and `keybindings.json`, as half a line there would count at once. Save them yourself.
- With auto save on, a file that Replace All or Ctrl+I changed in the editor is saved soon after like any other edit.
- Tidying on save also removes the two spaces that make a line break in Markdown. It is off unless you turn it on.
- Font size and line wrapping count for the editor and for the diffs of follow mode. The agent's questions, the review of a Ctrl+I edit, the chat and the terminal keep their own size.
- With two OpenIDE windows open, a setting changed in one replaces what the other saved since the first one started. Only the answers about language servers are taken from the file each time.
- Untitled files and files outside the open folder are not searched by Ctrl+Shift+F and not followed. A change that another program makes to a file outside the folder shows when you come back to the window.
- Untitled files are not kept when OpenIDE closes; it asks first.
- Only the folder that was open last gets its tabs back, at most 100 and 20 MB of text, and only if OpenIDE was closed properly: after a crash it starts without tabs. Starting with a file or another folder opens without the last tabs and forgets them. The paths of the open files are kept in the settings file, also of files outside the folder. A file that is gone, cannot be edited, is now a link, or lies on a network drive outside the folder is left out without a message.
- Follow mode shows no new change while the editor or the file tree has the keyboard, also after a click on a file there, or the tab in front has unsaved changes. A diff that is already up stays beside the file tree until the changes stop; it goes when you work in the editor. It also waits while a change of Source Control is open.
- Source Control needs Git on the `PATH`. If the repository's `.git` is not a folder directly in the open one (the open folder is below the repository's root, or is a worktree or a submodule), a commit made in a terminal shows only when you come back to the window or press Refresh.
- OpenIDE does not run Git for a repository whose files in `.git` name a network path (`\\server\share`), for example in `include.path`, in `core.hooksPath` or as the place of a worktree: opening the folder would contact that computer. The same goes for names there that it cannot check for sure (a name that starts with a space, a link in place of `.git` or of a file or folder in it, also `.git/hooks`, a staged file whose name leads out of the repository or, on Windows, has a `\` in it). Source Control then says so. The settings and the staged files of a checked-in submodule are not checked, and Git reads them once Source Control is open.
- Links are not followed when a folder opens: on Windows a link shows as a file or a folder by its own kind, and what is behind it is read when you open it. A folder whose `.gitignore`, `.ignore`, `.git` or `.jj` is a link is left out of searches and quick open; if that is the open folder or one above it, no `.gitignore` counts, and OpenIDE says so. Links in your home folder itself and above it do not matter, except in a folder above it that you open.
- If OpenIDE crashes or is ended from outside just as it starts a program such as Git, one process of that program that never runs can stay behind. The same can happen on closing if such a start hangs for more than 2 seconds. End it in the Task Manager.
- `.git/info/exclude` is not read: files that only it names show in the file tree, in quick open, in searches and in follow mode.
- Looking for changes can run programs that the repository's own git settings name, as `git status` in a terminal does. So OpenIDE looks only after you have opened Source Control in that folder. If the view is still open from another folder, press Show Changes.
- Source Control lists at most 5,000 files. It shows no changes of files over 512 kB, of binary files, of links and of other repositories in the folder, and compares with the file on disk, not with unsaved text.
- Source Control compares a file as it is on disk with what Git stores. For a file that Git converts, such as one in Git LFS or with `working-tree-encoding`, the change can show differences that Git does not see.
- If a filter that the repository's Git settings name writes into the folder, each look for changes causes the next, for as long as that folder is open.
- A paste of several lines into WSL always asks first.
- With git's `core.autocrlf=true`, a file with LF line endings that is reverted to the last commit can come back with CRLF.
- Saving writes a new file and puts it in the old one's place, so a file with half of its text is not left under its name. If OpenIDE or the computer stops in between, the file can be missing under its name, with its old and its new text beside it under names that start with `.openide-tmp-`; see above. If Windows breaks off halfway, OpenIDE puts the old file back, or keeps both and tells you where they are, in a message that stays until you dismiss it. The same message names a copy that could not be deleted. On Windows the file keeps its access rights, creation time and alternate data streams, but its owner may become you. These files are written in place instead, and can be damaged if that breaks off halfway: hard links, files with an attribute such as hidden, system or compressed, files that a cloud drive manages, files that you may not delete, files that Windows does not let be replaced or whose access rights cannot be copied, for example because another program holds them open, and files in a folder where you may not make new ones.
- The agent must have read all of a file before it may replace it as a whole, and again if the file changed since. Of files over 100 kB it reads only the start, so those it can only edit in parts.
- In a very narrow window the review of a Ctrl+I edit is too narrow to read.
- The chat is not kept when OpenIDE closes.
- If the key store cannot be read, OpenIDE says so and sends nothing, also to a server that needs no key. A key from an environment variable still works.
- If the settings file cannot be read, OpenIDE leaves it alone, says so, and saves no settings until you correct it with Open User Settings (JSON) and save it there, or until OpenIDE is started again with a file it can read; a repair in another program is not noticed before that.

## Licence

Licensed under MIT. See [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md) for the work it builds on.
