local host = __host
__host = nil
local RES = GetCurrentResourceName()
local KINDS = { js = true, cs = true }

local function rtfunc(kind, res, id)
	return function(...)
		return msgpack.unpack_args(host.rt_ref(kind, res, id, source, msgpack.pack_args(...)))
	end
end

local makeref = __vimp_makeref
function __vimp_makeref(r)
	local res, kind, id = r:match('^(.*):(%l%l)(%d+)$')
	if res and KINDS[kind] then return rtfunc(kind, res, id) end
	return makeref(r)
end

local callref = __vimp_callref
function __vimp_callref(id, payload)
	local kind, n = tostring(id):match('^(%l%l)(%d+)$')
	if kind and KINDS[kind] then return host.rt_ref(kind, RES, n, nil, payload) end
	return callref(id, payload)
end

function __vimp_rt_in(op, a, b, payload)
	if op == 'call' then
		local fn = _G[a]
		if fn == nil then error(('%s is not a function'):format(a), 0) end
		return msgpack.pack_args(fn(msgpack.unpack_args(payload)))
	elseif op == 'export' then
		return msgpack.pack_args(exports[a][b](msgpack.unpack_args(payload)))
	elseif op == 'ref' then
		return host.call_ref(a, payload)
	elseif op == 'has' then
		return msgpack.pack(type(_G[a]) == 'function')
	end
	error('unknown request ' .. tostring(op), 0)
end

function __vimp_rt_async(name, done, ...)
	local fn = _G[name]
	if type(fn) ~= 'function' then error(('%s is not a function'):format(name), 0) end
	local args = table.pack(...)
	CreateThread(function()
		local r = table.pack(pcall(fn, table.unpack(args, 1, args.n)))
		done(table.unpack(r, 1, r.n))
	end)
end

function __vimp_rt_invoke(hash, ...)
	if not Citizen.InvokeNative then error('no natives by hash here', 0) end
	return Citizen.InvokeNative(hash, ...)
end
