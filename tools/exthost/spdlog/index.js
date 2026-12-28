// The part of @vscode/spdlog that VS Code's extension host uses. The text of every output channel goes through here.
import { appendFileSync, mkdirSync, renameSync, statSync } from 'node:fs';
import { dirname, parse, join } from 'node:path';

const LEVELS = ['trace', 'debug', 'info', 'warning', 'error', 'critical'];

// Each call writes at once.
export function setFlushOn() { }

export function createAsyncRotatingLogger(_name, path, maxSize, count) {
	mkdirSync(dirname(path), { recursive: true });
	const { dir, name, ext } = parse(path);
	const old = n => join(dir, `${name}.${n}${ext}`);
	const moving = join(dir, `${name}.moving${ext}`);
	const sizeOf = file => statSync(file, { throwIfNoEntry: false })?.size;
	let level = 0;
	let bare = false;
	let size = sizeOf(path) ?? 0;

	const moveOn = () => {
		// Another program can hold any of the files, and then the next line tries again from where this one stopped:
		// the file is out of the way first, and the older ones move only up to the first free number.
		if (sizeOf(moving) === undefined) {
			renameSync(path, moving);
		}
		let free = 1;
		while (free < count - 1 && sizeOf(old(free)) !== undefined) {
			free++;
		}
		for (let n = free; n > 1; n--) {
			renameSync(old(n - 1), old(n));
		}
		renameSync(moving, old(1));
		size = sizeOf(path) ?? 0;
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
