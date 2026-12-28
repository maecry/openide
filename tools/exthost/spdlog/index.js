// The part of @vscode/spdlog that VS Code's extension host uses. The text of every output channel goes through here.
import { appendFileSync, mkdirSync, renameSync, statSync } from 'node:fs';
import { dirname, parse, join } from 'node:path';

const LEVELS = ['trace', 'debug', 'info', 'warning', 'error', 'critical'];

// Each call writes at once.
export function setFlushOn() { }

export function createAsyncRotatingLogger(_name, path, maxSize, count) {
	mkdirSync(dirname(path), { recursive: true });
	const { dir, name, ext } = parse(path);
	const old = n => n ? join(dir, `${name}.${n}${ext}`) : path;
	let level = 0;
	let bare = false;
	let size = statSync(path, { throwIfNoEntry: false })?.size ?? 0;

	const moveOn = () => {
		for (let n = count - 1; n > 0; n--) {
			if (statSync(old(n - 1), { throwIfNoEntry: false })) {
				renameSync(old(n - 1), old(n));
			}
		}
		size = 0;
	};
	// Not in the background: the app is told places in the file, so the text must be there by then.
	const log = (at, text) => {
		if (at < level) {
			return;
		}
		if (!bare) {
			const now = new Date();
			const local = new Date(now.getTime() - now.getTimezoneOffset() * 60_000);
			text = `${local.toISOString().slice(0, 23).replace('T', ' ')} [${LEVELS[at]}] ${text}\n`;
		}
		const bytes = Buffer.from(text);
		try {
			if (size > 0 && size + bytes.length > maxSize) {
				if (count > 1) {
					moveOn();
				} else {
					size = Infinity;
					return;
				}
			}
			appendFileSync(path, bytes);
			size += bytes.length;
		} catch {
			// A full disk must not end the host.
		}
	};
	return {
		trace: text => log(0, text),
		debug: text => log(1, text),
		info: text => log(2, text),
		warn: text => log(3, text),
		error: text => log(4, text),
		critical: text => log(5, text),
		setLevel: to => { level = to; },
		// The host has only one pattern, the one above.
		setPattern: () => { bare = false; },
		clearFormatters: () => { bare = true; },
		flush() { },
		drop() { },
	};
}
