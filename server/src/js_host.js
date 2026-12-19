'use strict';

const fs = require('fs');
const path = require('path');
const vm = require('vm');
const { Console } = require('console');
const { Writable } = require('stream');
const { createRequire } = require('module');
const { Worker, MessageChannel, receiveMessageOnPort } = require('worker_threads');

const CALL = 1;
const REPLY = 2;
const FAIL = 3;
const EMPTY = Buffer.alloc(0);

Object.defineProperty(process, 'stdout', { configurable: true, enumerable: true, get: () => process.stderr });

function asBuf(f) {
	if (f === undefined || f === null) return EMPTY;
	if (typeof f === 'string') return Buffer.from(f, 'utf8');
	if (Buffer.isBuffer(f)) return f;
	return Buffer.from(f.buffer, f.byteOffset, f.byteLength);
}

function send(kind, id, fields) {
	const bufs = fields.map(asBuf);
	let len = 6;
	for (const b of bufs) len += 4 + b.length;
	const out = Buffer.allocUnsafe(4 + len);
	out.writeUInt32LE(len, 0);
	out.writeUInt8(kind, 4);
	out.writeUInt32LE(id >>> 0, 5);
	out.writeUInt8(bufs.length, 9);
	let at = 10;
	for (const b of bufs) {
		out.writeUInt32LE(b.length, at);
		b.copy(out, at + 4);
		at += 4 + b.length;
	}
	let done = 0;
	while (done < out.length) done += fs.writeSync(1, out, done, out.length - done);
}

function parse(u8) {
	const b = Buffer.from(u8.buffer, u8.byteOffset, u8.byteLength);
	const kind = b.readUInt8(0);
	const id = b.readUInt32LE(1);
	const n = b.readUInt8(5);
	const fields = [];
	let at = 6;
	for (let i = 0; i < n; i++) {
		const len = b.readUInt32LE(at);
		fields.push(b.subarray(at + 4, at + 4 + len));
		at += 4 + len;
	}
	return { kind, id, fields };
}

const text = (b) => (b ? b.toString('utf8') : '');

const READER = `
const { workerData } = require('worker_threads');
const fs = require('fs');
const { signal, port } = workerData;
const chunk = Buffer.allocUnsafe(1 << 16);
const nap = new Int32Array(new SharedArrayBuffer(4));
let pending = [], have = 0, need = -1;
const wake = () => { Atomics.add(signal, 0, 1); Atomics.notify(signal, 0); };
const whole = () => {
	const b = pending.length === 1 ? pending[0] : Buffer.concat(pending, have);
	pending = [b];
	return b;
};
for (;;) {
	let n = 0;
	try {
		n = fs.readSync(0, chunk, 0, chunk.length, null);
	} catch (e) {
		if (e.code === 'EAGAIN') { Atomics.wait(nap, 0, 0, 1); continue; }
		n = 0;
	}
	if (n === 0) { port.postMessage(null); wake(); break; }
	pending.push(Buffer.from(chunk.subarray(0, n)));
	have += n;
	for (;;) {
		if (need < 0) {
			if (have < 4) break;
			need = whole().readUInt32LE(0) + 4;
		}
		if (have < need) break;
		const b = whole();
		const f = new Uint8Array(need - 4);
		f.set(b.subarray(4, need));
		port.postMessage(f, [f.buffer]);
		const rest = b.subarray(need);
		pending = rest.length ? [rest] : [];
		have = rest.length;
		need = -1;
		wake();
	}
}
`;

const signal = new Int32Array(new SharedArrayBuffer(4));
const { port1, port2 } = new MessageChannel();
const reader = new Worker(READER, { eval: true, workerData: { signal, port: port2 }, transferList: [port2] });
reader.on('error', (e) => {
	process.stderr.write(`the reader stopped: ${e && e.stack ? e.stack : e}\n`);
	process.exit(1);
});

function nextFrame() {
	for (;;) {
		const seen = Atomics.load(signal, 0);
		const m = receiveMessageOnPort(port1);
		if (m) return m.message;
		Atomics.wait(signal, 0, seen);
	}
}

const stash = new Map();
let nextId = 0;

function host(op, res, a, b, payload) {
	nextId = (nextId + 1) >>> 0;
	const id = nextId;
	send(CALL, id, [op, res, a, b, payload]);
	for (;;) {
		const got = stash.get(id);
		if (got) {
			stash.delete(id);
			return answer(got);
		}
		const m = nextFrame();
		if (m === null) process.exit(0);
		const f = parse(m);
		if (f.kind === CALL) serve(f);
		else if (f.id === id) return answer(f);
		else stash.set(f.id, f);
	}
}

function answer(f) {
	if (f.kind === FAIL) throw new Error(text(f.fields[0]));
	return f.fields[0] || EMPTY;
}

function serve(f) {
	const op = text(f.fields[0]);
	const fn = OPS[op];
	try {
		if (!fn) throw new Error(`unknown request ${op}`);
		send(REPLY, f.id, [fn(f.fields.slice(1))]);
	} catch (e) {
		send(FAIL, f.id, [errorText(e)]);
	}
}

port1.on('message', (m) => {
	if (m === null) process.exit(0);
	const f = parse(m);
	if (f.kind === CALL) serve(f);
	else stash.set(f.id, f);
});

function errorText(e) {
	if (e && e.stack) return String(e.stack);
	return String(e);
}

const now = () => Number(process.hrtime.bigint()) / 1000;

const NODE_GLOBALS = [
	'Buffer',
	'process',
	'URL',
	'URLSearchParams',
	'TextEncoder',
	'TextDecoder',
	'AbortController',
	'AbortSignal',
	'Event',
	'EventTarget',
	'MessageChannel',
	'MessagePort',
	'BroadcastChannel',
	'Blob',
	'File',
	'FormData',
	'Headers',
	'Request',
	'Response',
	'fetch',
	'WebSocket',
	'crypto',
	'performance',
	'structuredClone',
	'queueMicrotask',
	'atob',
	'btoa',
	'navigator',
];

function nodeGlobals(res, g) {
	const name = res.name;
	for (const k of NODE_GLOBALS) if (k in globalThis) g[k] = globalThis[k];
	res.timers = new Set();
	const track = (make, once) => (fn, ms, ...args) => {
		if (typeof fn !== 'function') throw new TypeError('the callback must be a function');
		const t = make(() => {
			if (once) res.timers.delete(t);
			api.guarded(res, '', fn, args);
		}, ms);
		res.timers.add(t);
		return t;
	};
	g.setTimeout = track(setTimeout, true);
	g.setInterval = track(setInterval, false);
	g.setImmediate = (fn, ...args) => {
		const t = setImmediate(() => {
			res.timers.delete(t);
			api.guarded(res, '', fn, args);
		});
		res.timers.add(t);
		return t;
	};
	const untrack = (clear) => (t) => {
		res.timers.delete(t);
		clear(t);
	};
	g.clearTimeout = untrack(clearTimeout);
	g.clearInterval = untrack(clearInterval);
	g.clearImmediate = untrack(clearImmediate);
	const out = new Writable({
		write(chunk, enc, cb) {
			const s = String(chunk).replace(/\r?\n$/, '');
			try {
				host('print', name, s, '', EMPTY);
			} catch (e) {
				process.stderr.write(`[${name}] ${s}\n`);
			}
			cb();
		},
	});
	g.console = new Console({ stdout: out, stderr: out, colorMode: false });
}

const api = vimpJs({
	side: 'server',
	host,
	utf8: (s) => Buffer.from(s, 'utf8'),
	text: (b) => Buffer.from(b.buffer, b.byteOffset, b.byteLength).toString('utf8'),
	bytes: (b) => Buffer.from(b),
	now,
	globals: nodeGlobals,
	stopped: (res) => {
		for (const t of res.timers || []) {
			clearTimeout(t);
			clearInterval(t);
			clearImmediate(t);
		}
		if (res.timers) res.timers.clear();
	},
});

process.on('uncaughtException', (e) => process.stderr.write(`uncaught: ${errorText(e)}\n`));
process.on('unhandledRejection', (e) => process.stderr.write(`unhandled promise rejection: ${errorText(e)}\n`));

const OPS = {
	hello: () => process.version,
	start: ([name, dir, natives]) => {
		const n = text(name);
		const g = {};
		const res = api.makeResource(n, g, text(natives).split('\n'));
		g.require = createRequire(path.join(text(dir), '__vimp_resource__.js'));
		res.ctx = vm.createContext(g, { name: `resource ${n}` });
		g.global = vm.runInContext('globalThis', res.ctx);
		g.globalThis = g.global;
		return EMPTY;
	},
	load: ([name, file, full, src]) => {
		const res = api.resource(text(name));
		const t0 = now();
		try {
			const opts = { filename: text(full) };
			if (vm.constants && vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER) {
				opts.importModuleDynamically = vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER;
			}
			vm.runInContext(text(src), res.ctx, opts);
		} finally {
			api.charge(res, t0);
		}
		return EMPTY;
	},
	stop: ([name]) => {
		const r = api.resources.get(text(name));
		if (r) api.stop(r);
		return EMPTY;
	},
	ref: ([name, id, src, payload]) => api.callRef(text(name), text(id), text(src), payload),
	tick: () => {
		for (const res of api.resources.values()) api.tickResource(res);
		return api.takeUsage();
	},
};
