// Runs in the extension host before all else (`--preload`): what Bun lacks of Node, and published extensions look at.
const http = require('node:http');
const https = require('node:https');

// Node's servers have it from the moment they listen, and so has Bun's `net.Server`, but not the one for HTTP. Live
// Server takes a server without it for one whose port is taken.
// Not all as in Node: there it stays after `close()` and has the address and port that were asked for (port 0 too), here
// it is made from the real ones and is gone once the server is closed.
for (const { Server } of [http, https]) {
	if (!('_connectionKey' in Server.prototype)) {
		Object.defineProperty(Server.prototype, '_connectionKey', {
			configurable: true,
			get() {
				const at = this.address();
				if (at === null || typeof at !== 'object') {
					return at === null ? undefined : `-1:${at}:-1`;
				}
				return `${at.family === 'IPv6' ? 6 : 4}:${at.address}:${at.port}`;
			},
			set(value) {
				Object.defineProperty(this, '_connectionKey', { value, configurable: true, writable: true });
			},
		});
	}
}
