import { expect, test } from 'bun:test';
import http from 'node:http';
import './bun-gaps.js';

test('a_server_that_listens_has_its_key', async () => {
	const server = http.createServer();
	expect(server._connectionKey).toBeUndefined();
	await new Promise(done => server.listen(0, '127.0.0.1', done));
	const { port } = server.address();
	expect(server._connectionKey).toBe(`4:127.0.0.1:${port}`);

	const second = http.createServer();
	await new Promise(done => second.on('error', done).listen(port, '127.0.0.1'));
	expect(second._connectionKey).toBeUndefined();
	await new Promise(done => server.close(done));
});
