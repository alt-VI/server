'use strict';

function vimpJs(env) {
	const SERVER = env.side === 'server';
	const EMPTY = new Uint8Array(0);
	const errorText = (e) => (e && e.stack ? String(e.stack) : String(e));

	function asBytes(b) {
		if (b === undefined || b === null) return EMPTY;
		if (typeof b === 'string') return env.utf8(b);
		if (b instanceof Uint8Array) return b;
		if (b instanceof ArrayBuffer) return new Uint8Array(b);
		if (ArrayBuffer.isView(b)) return new Uint8Array(b.buffer, b.byteOffset, b.byteLength);
		throw new TypeError('bytes expected');
	}

	const EXT_FUNCREF = 10;
	const EXT_VEC2 = 20;

	class Writer {
		constructor(res) {
			this.res = res;
			this.b = new Uint8Array(256);
			this.v = new DataView(this.b.buffer);
			this.n = 0;
		}
		room(k) {
			if (this.n + k <= this.b.length) return;
			let size = this.b.length * 2;
			while (size < this.n + k) size *= 2;
			const nb = new Uint8Array(size);
			nb.set(this.b.subarray(0, this.n));
			this.b = nb;
			this.v = new DataView(nb.buffer);
		}
		byte(x) {
			this.room(1);
			this.b[this.n++] = x;
		}
		bytes(u8) {
			this.room(u8.length);
			this.b.set(u8, this.n);
			this.n += u8.length;
		}
		u16(x) {
			this.room(2);
			this.v.setUint16(this.n, x);
			this.n += 2;
		}
		u32(x) {
			this.room(4);
			this.v.setUint32(this.n, x);
			this.n += 4;
		}
		head(len, fix, fixMax, c16, c32) {
			if (len <= fixMax) this.byte(fix | len);
			else if (len <= 0xffff) {
				this.byte(c16);
				this.u16(len);
			} else {
				this.byte(c32);
				this.u32(len);
			}
		}
		int(x) {
			this.room(9);
			const b = this.b;
			const v = this.v;
			if (x >= 0) {
				if (x < 128) b[this.n++] = x;
				else if (x < 0x100) {
					b[this.n++] = 0xcc;
					b[this.n++] = x;
				} else if (x < 0x10000) {
					b[this.n++] = 0xcd;
					v.setUint16(this.n, x);
					this.n += 2;
				} else if (x < 0x100000000) {
					b[this.n++] = 0xce;
					v.setUint32(this.n, x);
					this.n += 4;
				} else {
					b[this.n++] = 0xcf;
					v.setBigUint64(this.n, BigInt(x));
					this.n += 8;
				}
				return;
			}
			if (x >= -32) b[this.n++] = x & 0xff;
			else if (x >= -128) {
				b[this.n++] = 0xd0;
				v.setInt8(this.n++, x);
			} else if (x >= -32768) {
				b[this.n++] = 0xd1;
				v.setInt16(this.n, x);
				this.n += 2;
			} else if (x >= -2147483648) {
				b[this.n++] = 0xd2;
				v.setInt32(this.n, x);
				this.n += 4;
			} else {
				b[this.n++] = 0xd3;
				v.setBigInt64(this.n, BigInt(x));
				this.n += 8;
			}
		}
		ext(type, data) {
			const n = data.length;
			if (n === 1) this.byte(0xd4);
			else if (n === 2) this.byte(0xd5);
			else if (n === 4) this.byte(0xd6);
			else if (n === 8) this.byte(0xd7);
			else if (n === 16) this.byte(0xd8);
			else if (n <= 0xff) {
				this.byte(0xc7);
				this.byte(n);
			} else if (n <= 0xffff) {
				this.byte(0xc8);
				this.u16(n);
			} else {
				this.byte(0xc9);
				this.u32(n);
			}
			this.byte(type & 0xff);
			this.bytes(data);
		}
		value(x, depth) {
			if (depth > 64) throw new Error('msgpack: value nested too deep (a cycle?)');
			switch (typeof x) {
				case 'undefined':
					return this.byte(0xc0);
				case 'boolean':
					return this.byte(x ? 0xc3 : 0xc2);
				case 'number':
					if (Number.isSafeInteger(x) && !Object.is(x, -0)) return this.int(x);
					this.room(9);
					this.b[this.n++] = 0xcb;
					this.v.setFloat64(this.n, x);
					this.n += 8;
					return;
				case 'bigint':
					this.room(9);
					if (x >= 0n) {
						this.b[this.n++] = 0xcf;
						this.v.setBigUint64(this.n, BigInt.asUintN(64, x));
					} else {
						this.b[this.n++] = 0xd3;
						this.v.setBigInt64(this.n, BigInt.asIntN(64, x));
					}
					this.n += 8;
					return;
				case 'string': {
					const s = env.utf8(x);
					if (s.length <= 31) this.byte(0xa0 | s.length);
					else if (s.length <= 0xff) {
						this.byte(0xd9);
						this.byte(s.length);
					} else this.head(s.length, 0, -1, 0xda, 0xdb);
					return this.bytes(s);
				}
				case 'function':
					return this.ext(EXT_FUNCREF, env.utf8(refOf(this.res, x)));
				case 'symbol':
					return this.byte(0xc0);
			}
			if (x === null) return this.byte(0xc0);
			if (x instanceof Uint8Array || x instanceof ArrayBuffer) {
				const b = asBytes(x);
				if (b.length <= 0xff) {
					this.byte(0xc4);
					this.byte(b.length);
				} else this.head(b.length, 0, -1, 0xc5, 0xc6);
				return this.bytes(b);
			}
			if (Array.isArray(x)) {
				this.head(x.length, 0x90, 15, 0xdc, 0xdd);
				for (const e of x) this.value(e, depth + 1);
				return;
			}
			if (x instanceof Map) {
				this.head(x.size, 0x80, 15, 0xde, 0xdf);
				for (const [k, e] of x) {
					this.value(k, depth + 1);
					this.value(e, depth + 1);
				}
				return;
			}
			if (typeof x.then === 'function') return this.byte(0xc0);
			if (typeof x.toJSON === 'function') return this.value(x.toJSON(), depth + 1);
			const keys = Object.keys(x).filter((k) => x[k] !== undefined);
			this.head(keys.length, 0x80, 15, 0xde, 0xdf);
			for (const k of keys) {
				this.value(k, depth + 1);
				this.value(x[k], depth + 1);
			}
		}
		done() {
			return this.b.subarray(0, this.n);
		}
	}

	function packArgs(res, args) {
		const w = new Writer(res);
		w.head(args.length, 0x90, 15, 0xdc, 0xdd);
		for (const a of args) w.value(a, 0);
		return w.done();
	}

	function packValue(res, x) {
		const w = new Writer(res);
		w.value(x, 0);
		return w.done();
	}

	class Reader {
		constructor(res, b) {
			this.res = res;
			this.b = b;
			this.v = new DataView(b.buffer, b.byteOffset, b.byteLength);
			this.i = 0;
		}
		need(n) {
			if (this.i + n > this.b.length) throw new Error('msgpack: cut short');
		}
		u8() {
			this.need(1);
			return this.b[this.i++];
		}
		u16() {
			this.need(2);
			const x = this.v.getUint16(this.i);
			this.i += 2;
			return x;
		}
		u32() {
			this.need(4);
			const x = this.v.getUint32(this.i);
			this.i += 4;
			return x;
		}
		take(n) {
			this.need(n);
			const s = this.b.subarray(this.i, this.i + n);
			this.i += n;
			return s;
		}
		num(get, n) {
			this.need(n);
			const x = get.call(this.v, this.i);
			this.i += n;
			return x;
		}
		big(x) {
			return x >= -(2n ** 53n) && x <= 2n ** 53n ? Number(x) : x;
		}
		value(depth) {
			if (depth > 64) throw new Error('msgpack: nested too deep');
			const t = this.u8();
			const D = DataView.prototype;
			if (t <= 0x7f) return t;
			if (t >= 0xe0) return t - 0x100;
			if (t >= 0x80 && t <= 0x8f) return this.map(t & 0x0f, depth);
			if (t >= 0x90 && t <= 0x9f) return this.arr(t & 0x0f, depth);
			if (t >= 0xa0 && t <= 0xbf) return env.text(this.take(t & 0x1f));
			switch (t) {
				case 0xc0:
					return null;
				case 0xc2:
					return false;
				case 0xc3:
					return true;
				case 0xc4:
					return env.bytes(this.take(this.u8()));
				case 0xc5:
					return env.bytes(this.take(this.u16()));
				case 0xc6:
					return env.bytes(this.take(this.u32()));
				case 0xc7:
					return this.ext(this.u8());
				case 0xc8:
					return this.ext(this.u16());
				case 0xc9:
					return this.ext(this.u32());
				case 0xca:
					return this.num(D.getFloat32, 4);
				case 0xcb:
					return this.num(D.getFloat64, 8);
				case 0xcc:
					return this.u8();
				case 0xcd:
					return this.u16();
				case 0xce:
					return this.u32();
				case 0xcf:
					return this.big(this.num(D.getBigUint64, 8));
				case 0xd0:
					return this.num(D.getInt8, 1);
				case 0xd1:
					return this.num(D.getInt16, 2);
				case 0xd2:
					return this.num(D.getInt32, 4);
				case 0xd3:
					return this.big(this.num(D.getBigInt64, 8));
				case 0xd4:
					return this.ext(1);
				case 0xd5:
					return this.ext(2);
				case 0xd6:
					return this.ext(4);
				case 0xd7:
					return this.ext(8);
				case 0xd8:
					return this.ext(16);
				case 0xd9:
					return env.text(this.take(this.u8()));
				case 0xda:
					return env.text(this.take(this.u16()));
				case 0xdb:
					return env.text(this.take(this.u32()));
				case 0xdc:
					return this.arr(this.u16(), depth);
				case 0xdd:
					return this.arr(this.u32(), depth);
				case 0xde:
					return this.map(this.u16(), depth);
				case 0xdf:
					return this.map(this.u32(), depth);
			}
			throw new Error(`msgpack: unknown type 0x${t.toString(16)}`);
		}
		arr(n, depth) {
			const a = new Array(n);
			for (let i = 0; i < n; i++) a[i] = this.value(depth + 1);
			return a;
		}
		map(n, depth) {
			const o = {};
			for (let i = 0; i < n; i++) {
				const k = this.value(depth + 1);
				const x = this.value(depth + 1);
				if (k !== null && k !== undefined) o[String(k)] = x;
			}
			return o;
		}
		ext(n) {
			const type = (this.u8() << 24) >> 24;
			const data = this.take(n);
			if (type === EXT_FUNCREF) return refFunction(this.res, env.text(data));
			if (type >= EXT_VEC2 && type <= EXT_VEC2 + 3) {
				const count = type - EXT_VEC2 + 2;
				const f = new DataView(data.buffer, data.byteOffset, data.byteLength);
				const vec = [];
				for (let i = 0; i < count; i++) vec.push(i * 4 + 4 <= data.length ? f.getFloat32(i * 4, true) : 0);
				return vec;
			}
			return null;
		}
	}

	function unpackArgs(res, b) {
		if (!b || b.length === 0) return [];
		const v = new Reader(res, b).value(0);
		return Array.isArray(v) ? v : [v];
	}

	const resources = new Map();

	function refOf(res, fn) {
		if (typeof fn.__cfx_functionReference === 'string') return fn.__cfx_functionReference;
		if (!res) throw new Error('a function cannot be sent from here');
		let id = res.refIds.get(fn);
		if (id === undefined) {
			id = ++res.nextRef;
			res.refIds.set(fn, id);
			res.refs.set(id, fn);
		}
		return `${res.name}:js${id}`;
	}

	function refFunction(res, ref) {
		const own = /^(.*):js(\d+)$/.exec(ref);
		if (own && resources.has(own[1])) {
			const fn = resources.get(own[1]).refs.get(Number(own[2]));
			if (fn) return fn;
		}
		const f = (...args) => {
			const owner = res && !res.stopped ? res : anyResource();
			const out = unpackArgs(owner, env.host('ref', owner ? owner.name : '', ref, '', packArgs(owner, args)));
			return settle(out);
		};
		Object.defineProperty(f, '__cfx_functionReference', { value: ref });
		return f;
	}

	function once(fn) {
		Object.defineProperty(fn, '__vimp_once', { value: true });
		return fn;
	}

	function anyResource() {
		for (const r of resources.values()) if (!r.stopped) return r;
		return null;
	}

	function settle(out) {
		const first = out[0];
		if (first && typeof first === 'object' && typeof first.__cfx_async_retval === 'function') {
			return new Promise((resolve, reject) => {
				first.__cfx_async_retval(
					once((r, e) => {
						if (e !== undefined && e !== null && e !== false) reject(new Error(String(e)));
						else resolve(Array.isArray(r) ? r[0] : r);
					}),
				);
			});
		}
		return first;
	}

	const usage = new Map();

	function charge(res, t0) {
		if (t0 === undefined) return;
		usage.set(res.name, (usage.get(res.name) || 0) + (env.now() - t0));
	}

	function report(res, where, e) {
		try {
			env.host('print', res.name, `error: ${where}${errorText(e)}`, '', EMPTY);
		} catch (_) {
		}
	}

	function guarded(res, where, fn, args) {
		if (res.stopped) return undefined;
		const t0 = env.now ? env.now() : undefined;
		try {
			const r = fn(...args);
			if (r && typeof r.then === 'function') r.then(undefined, (e) => report(res, where, e));
			return r;
		} catch (e) {
			report(res, where, e);
			return undefined;
		} finally {
			charge(res, t0);
		}
	}

	const OWN = new Set([
		'AddEventHandler',
		'RemoveEventHandler',
		'RegisterNetEvent',
		'RegisterServerEvent',
		'AddNetEventHandler',
		'TriggerEvent',
		'TriggerClientEvent',
		'TriggerLatentClientEvent',
		'TriggerServerEvent',
		'TriggerLatentServerEvent',
		'Player',
		'Entity',
		'GlobalState',
		'LocalPlayer',
		'Wait',
		'CreateThread',
		'CreateThreadNow',
		'SetTimeout',
		'ClearTimeout',
		'Citizen',
	]);

	function nativeFn(res, n) {
		return (...args) => {
			const out = res.call(n, args);
			return out.length > 1 ? out : out[0];
		};
	}

	function native(name, n) {
		const res = resources.get(name);
		if (!res || res.stopped || typeof n !== 'string' || !/^[A-Z]/.test(n) || OWN.has(n)) return undefined;
		const has = unpackArgs(res, env.host('has', name, n, '', EMPTY))[0] === true;
		return has ? nativeFn(res, n) : undefined;
	}

	function makeResource(name, g, natives) {
		const old = resources.get(name);
		if (old) stop(old);
		const res = {
			name,
			stopped: false,
			refs: new Map(),
			refIds: new Map(),
			nextRef: 0,
			ticks: new Map(),
			busy: new Set(),
			nextTick: 0,
			handlers: [],
			g,
		};
		const call = (fname, args) => unpackArgs(res, env.host('call', name, fname, '', packArgs(res, args)));
		res.call = call;

		for (const n of natives || []) {
			if (n && !OWN.has(n)) g[n] = nativeFn(res, n);
		}

		const addHandler = (event, fn, net) => {
			if (typeof fn !== 'function') {
				if (net) call('RegisterNetEvent', [event]);
				return undefined;
			}
			const h = call(net ? 'RegisterNetEvent' : 'AddEventHandler', [event, fn])[0];
			res.handlers.push({ event, fn, h });
			return h;
		};
		g.addEventListener = (event, fn, netSafe) => addHandler(event, fn, netSafe === true);
		g.on = (event, fn) => addHandler(event, fn, false);
		g.AddEventHandler = g.on;
		g.addNetEventListener = (event, fn) => addHandler(event, fn, true);
		g.onNet = g.addNetEventListener;
		g.AddNetEventHandler = g.onNet;
		g.RegisterNetEvent = (event, fn) => addHandler(event, fn, true);
		if (SERVER) g.RegisterServerEvent = g.RegisterNetEvent;
		g.removeEventListener = (event, fn) => {
			const i = res.handlers.findIndex((x) => x.event === event && (x.fn === fn || x.h === fn));
			if (i < 0) return;
			const [x] = res.handlers.splice(i, 1);
			if (x.h) call('RemoveEventHandler', [x.h]);
		};
		g.off = g.removeEventListener;
		g.RemoveEventHandler = (h) => {
			const i = res.handlers.findIndex((x) => x.h === h || (h && x.h && x.h.key === h.key && x.h.name === h.name));
			if (i >= 0) res.handlers.splice(i, 1);
			call('RemoveEventHandler', [h]);
		};
		g.emit = (event, ...args) => {
			call('TriggerEvent', [event, ...args]);
		};
		g.TriggerEvent = g.emit;
		if (SERVER) {
			g.emitNet = (event, target, ...args) => {
				call('TriggerClientEvent', [event, target, ...args]);
			};
			g.TriggerClientEvent = g.emitNet;
			g.TriggerLatentClientEvent = (event, target, bps, ...args) => {
				call('TriggerLatentClientEvent', [event, target, bps, ...args]);
			};
			g.emitNetLatent = g.TriggerLatentClientEvent;
		} else {
			g.emitNet = (event, ...args) => {
				call('TriggerServerEvent', [event, ...args]);
			};
			g.TriggerServerEvent = g.emitNet;
			g.TriggerLatentServerEvent = (event, bps, ...args) => {
				call('TriggerLatentServerEvent', [event, bps, ...args]);
			};
			g.emitNetLatent = g.TriggerLatentServerEvent;
		}

		g.setTick = (fn) => {
			if (typeof fn !== 'function') throw new TypeError('setTick takes a function');
			const id = ++res.nextTick;
			res.ticks.set(id, fn);
			return id;
		};
		g.clearTick = (id) => {
			res.ticks.delete(id);
			res.busy.delete(id);
		};

		const own = new Map();
		const exportsFn = (exportName, fn) => {
			if (typeof fn !== 'function') throw new TypeError('exports(name, fn): fn must be a function');
			own.set(exportName, fn);
			call('exports', [exportName, fn]);
		};
		const proxies = new Map();
		g.exports = new Proxy(exportsFn, {
			get(t, other) {
				if (typeof other !== 'string') return undefined;
				if (proxies.has(other)) return proxies.get(other);
				const p = new Proxy(
					{},
					{
						get(_, fname) {
							if (typeof fname !== 'string' || fname === 'then') return undefined;
							return (...args) => {
								if (other === name && own.has(fname)) return own.get(fname)(...args);
								return settle(unpackArgs(res, env.host('export', name, other, fname, packArgs(res, args))));
							};
						},
					},
				);
				proxies.set(other, p);
				return p;
			},
			apply(t, self, args) {
				return exportsFn(...args);
			},
		});

		const bags = new Map();
		const bag = (bagName) => {
			if (bags.has(bagName)) return bags.get(bagName);
			const set = (key, value, replicated) => {
				call('SetStateBagValue', [bagName, String(key), packValue(res, value), 0, replicated === true]);
			};
			const p = new Proxy(
				{},
				{
					get(_, key) {
						if (key === 'set') return set;
						if (typeof key !== 'string') return undefined;
						return call('GetStateBagValue', [bagName, key])[0] ?? undefined;
					},
					set(_, key, value) {
						call('SetStateBagValue', [bagName, String(key), packValue(res, value), 0, SERVER]);
						return true;
					},
					has(_, key) {
						return typeof key === 'string' && call('StateBagHasKey', [bagName, key])[0] === true;
					},
				},
			);
			bags.set(bagName, p);
			return p;
		};
		g.GlobalState = bag('global');
		g.Player = (id) => ({ state: bag(`player:${id}`) });
		g.Entity = (id) => ({ state: bag(`entity:${id}`) });
		if (!SERVER) {
			g.LocalPlayer = {
				get state() {
					return bag(`player:${call('GetPlayerServerId', [call('PlayerId', [])[0]])[0]}`);
				},
			};
		}

		if (SERVER) {
			const list = (x) => (Array.isArray(x) ? x : []);
			g.getPlayers = () => list(call('GetPlayers', [])[0]);
			g.getPlayerIdentifiers = (id) => list(call('GetPlayerIdentifiers', [id])[0]);
			g.getPlayerTokens = (id) => (typeof g.GetPlayerTokens === 'function' ? g.GetPlayerTokens(id) || [] : []);
		}

		const print = (s) => env.host('print', name, String(s).replace(/\r?\n$/, ''), '', EMPTY);
		g.Citizen = {
			trace: print,
			makeRefFunction: (fn) => refOf(res, fn),
			invokeFunctionReference: (ref, args) => env.host('ref', name, ref, '', asBytes(args)),
			invokeNative: (hash, ...args) => {
				const out = call('__vimp_rt_invoke', [hash, ...args]);
				return out.length > 1 ? out : out[0];
			},
		};
		g.msgpack_pack = (x) => env.bytes(packValue(res, x));
		g.msgpack_unpack = (b) => new Reader(res, asBytes(b)).value(0);
		g.source = undefined;

		resources.set(name, res);
		env.globals(res, g);
		return res;
	}

	function stop(res) {
		res.stopped = true;
		res.ticks.clear();
		res.busy.clear();
		env.stopped(res);
		if (resources.get(res.name) === res) resources.delete(res.name);
	}

	function resource(name) {
		const r = resources.get(name);
		if (!r || r.stopped) throw new Error(`no JS resource ${name}`);
		return r;
	}

	function callRef(name, id, src, payload) {
		const res = resource(name);
		const fn = res.refs.get(Number(id));
		if (!fn) throw new Error(`no such function reference ${name}:js${id}`);
		if (fn.__vimp_once) {
			res.refs.delete(Number(id));
			res.refIds.delete(fn);
		}
		const args = unpackArgs(res, payload);
		const prev = res.g.source;
		res.g.source = src === '' ? undefined : Number(src);
		let r;
		try {
			r = fn(...args);
		} finally {
			res.g.source = prev;
		}
		if (r && typeof r.then === 'function') {
			const promise = r;
			const later = once((cb) => {
				promise.then(
					(x) => cb([x]),
					(e) => cb(false, errorText(e)),
				);
			});
			return packArgs(res, [{ __cfx_async_retval: later }]);
		}
		return r === undefined ? packArgs(res, []) : packArgs(res, [r]);
	}

	function tickResource(res) {
		if (res.stopped || res.ticks.size === 0) return;
		for (const [id, fn] of res.ticks) {
			if (res.busy.has(id)) continue;
			const r = guarded(res, 'setTick: ', fn, []);
			if (r && typeof r.then === 'function') {
				res.busy.add(id);
				const done = () => res.busy.delete(id);
				r.then(done, done);
			}
		}
	}

	function takeUsage() {
		const lines = [];
		for (const [n, us] of usage) lines.push(`${n}\t${Math.round(us)}`);
		usage.clear();
		return lines.join('\n');
	}

	return {
		resources,
		resource,
		makeResource,
		stop,
		callRef,
		tickResource,
		takeUsage,
		native,
		guarded,
		charge,
		report,
		errorText,
		asBytes,
	};
}
