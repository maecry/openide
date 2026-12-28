import { afterAll, expect, test } from 'bun:test';
import { mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createAsyncRotatingLogger, setFlushOn } from './index.js';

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

test('a_single_file_stops', () => {
	const log = createAsyncRotatingLogger('d', join(dir, 'd.log'), 4, 1);
	log.clearFormatters();
	log.info('123');
	log.info('45');
	log.info('6');
	expect(read('d.log')).toBe('123');
});
