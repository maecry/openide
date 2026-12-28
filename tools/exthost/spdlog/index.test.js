import { afterAll, expect, mock, test } from 'bun:test';
import * as fs from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const { mkdtempSync, readdirSync, readFileSync, renameSync, rmSync } = fs;
// A file that another program holds.
let held;
mock.module('node:fs', () => ({
	...fs,
	renameSync: (from, to) => {
		if (from === held) {
			throw new Error('held');
		}
		renameSync(from, to);
	},
}));
const { createAsyncRotatingLogger, setFlushOn } = await import('./index.js');

const dir = mkdtempSync(join(tmpdir(), 'spdlog-'));
afterAll(() => rmSync(dir, { recursive: true }));
const read = name => readFileSync(join(dir, name), 'utf8');

test('text_is_there_after_the_call', () => {
	setFlushOn(0);
	const log = createAsyncRotatingLogger('a', join(dir, 'new', 'a.log'), 1000, 6);
	log.setPattern('%Y-%m-%d %H:%M:%S.%e [%l] %v');
	log.setLevel(2);
	log.debug('left out');
	log.info('hello');
	const line = /^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d{3} \[info\] hello\n$/;
	expect(read('new/a.log')).toMatch(line);
	log.warn('ä');
	expect(read('new/a.log')).toEndWith(' [warning] ä\n');
});

test('a_bare_logger_adds_nothing', () => {
	const log = createAsyncRotatingLogger('b', join(dir, 'b.log'), 1000, 1);
	log.clearFormatters();
	log.info('one');
	log.critical('ö\n');
	expect(read('b.log')).toBe('oneö\n');
});

test('a_full_file_moves_on', () => {
	const log = createAsyncRotatingLogger('c', join(dir, 'c.log'), 4, 3);
	log.clearFormatters();
	for (const text of ['1111', '2222', '3333', '4444']) {
		log.info(text);
	}
	expect(readdirSync(dir).filter(name => name.startsWith('c')).sort()).toEqual(['c.1.log', 'c.2.log', 'c.log']);
	expect([read('c.log'), read('c.1.log'), read('c.2.log')]).toEqual(['4444', '3333', '2222']);
});

test('a_held_file_loses_no_older_one', () => {
	const log = createAsyncRotatingLogger('e', join(dir, 'e.log'), 4, 4);
	log.clearFormatters();
	const all = () => readdirSync(dir).filter(name => name.startsWith('e.')).map(read).sort();
	let at = 1000;
	const next = () => log.info(`${++at}`);
	for (let n = 0; n < 4; n++) {
		next();
	}
	for (const name of ['e.log', 'e.1.log', 'e.2.log']) {
		const before = all();
		held = join(dir, name);
		log.info('lost');
		log.info('lost');
		log.info('lost');
		// The oldest may go, as it does when nothing is held.
		expect(all().length).toBeGreaterThanOrEqual(3);
		expect(all()).toEqual(before.slice(-all().length));
		held = undefined;
		next();
		expect(read('e.log')).toBe(`${at}`);
		expect(all()).toHaveLength(4);
	}
	expect(readdirSync(dir).filter(name => name.startsWith('e.')).sort()).toEqual(['e.1.log', 'e.2.log', 'e.3.log', 'e.log']);
});

test('a_single_file_stops', () => {
	const log = createAsyncRotatingLogger('d', join(dir, 'd.log'), 4, 1);
	log.clearFormatters();
	log.info('123');
	log.info('45');
	log.info('6');
	expect(read('d.log')).toBe('123');
});
