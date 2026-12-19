//! Lua values to bytes and back: msgpack (what FiveM puts on the wire and between resources) and
//! JSON (FiveM's `json` library). Vectors travel as msgpack extensions 20-22 (vector2-4),
//! functions as extension 10 ("resource:id", called back through the host).

use mlua::{Lua, MultiValue, Result, Table, Value};

const EXT_FUNCREF: i8 = 10;
const EXT_VEC2: i8 = 20;

/// Is this table a sequence 1..n (packed as an array)? An empty table is an array.
fn seq_len(t: &Table) -> Option<usize> {
    let n = t.raw_len();
    let mut count = 0usize;
    for pair in t.clone().pairs::<Value, Value>() {
        let (k, _) = pair.ok()?;
        match k {
            Value::Integer(i) if i >= 1 && (i as usize) <= n => count += 1,
            _ => return None,
        }
    }
    (count == n).then_some(n)
}

/// The numbers of a CfxLua vector (a type mlua does not know: `Value::Other`), asked of the prelude
/// (`__vimp_vecparts`): (2, 3 or 4, or 5 for a quaternion; x, y, z, w). None: not a vector.
fn native_vec(lua: &Lua, v: &Value) -> Option<(usize, [f64; 4])> {
    let f: mlua::Function = lua.globals().get("__vimp_vecparts").ok()?;
    let (n, x, y, z, w): (usize, Option<f64>, Option<f64>, Option<f64>, Option<f64>) = f.call(v.clone()).ok()?;
    (2..=5).contains(&n).then(|| (n, [x.unwrap_or(0.0), y.unwrap_or(0.0), z.unwrap_or(0.0), w.unwrap_or(0.0)]))
}

fn vec_size(t: &Table) -> Option<i64> {
    t.metatable()?.raw_get::<Option<i64>>("__vimp_vec").ok().flatten()
}

fn put_len(out: &mut Vec<u8>, n: usize, fix: u8, fix_max: usize, b16: u8, b32: u8) {
    if n <= fix_max {
        out.push(fix | n as u8);
    } else if n <= 0xFFFF {
        out.push(b16);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        out.push(b32);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    }
}

fn put_bin_like(out: &mut Vec<u8>, b: &[u8], str_: bool) {
    let n = b.len();
    if str_ {
        if n < 32 {
            out.push(0xa0 | n as u8);
        } else if n <= 0xFF {
            out.extend_from_slice(&[0xd9, n as u8]);
        } else if n <= 0xFFFF {
            out.push(0xda);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            out.push(0xdb);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }
    out.extend_from_slice(b);
}

fn put_ext(out: &mut Vec<u8>, ty: i8, data: &[u8]) {
    let n = data.len();
    match n {
        1 => out.push(0xd4),
        2 => out.push(0xd5),
        4 => out.push(0xd6),
        8 => out.push(0xd7),
        16 => out.push(0xd8),
        _ if n <= 0xFF => out.extend_from_slice(&[0xc7, n as u8]),
        _ if n <= 0xFFFF => {
            out.push(0xc8);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        _ => {
            out.push(0xc9);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }
    out.push(ty as u8);
    out.extend_from_slice(data);
}

fn put_int(out: &mut Vec<u8>, i: i64) {
    if (0..128).contains(&i) {
        out.push(i as u8);
    } else if (-32..0).contains(&i) {
        out.push(i as i8 as u8);
    } else if i >= 0 && i <= u32::MAX as i64 {
        out.push(0xce);
        out.extend_from_slice(&(i as u32).to_be_bytes());
    } else if i < 0 && i >= i32::MIN as i64 {
        out.push(0xd2);
        out.extend_from_slice(&(i as i32).to_be_bytes());
    } else {
        out.push(0xd3);
        out.extend_from_slice(&i.to_be_bytes());
    }
}

/// Packs one value. `depth` guards against cycles.
pub fn pack_value(lua: &Lua, v: &Value, out: &mut Vec<u8>, depth: u32) -> Result<()> {
    if depth > 64 {
        return Err(mlua::Error::runtime("msgpack: table nested too deep (a cycle?)"));
    }
    match v {
        Value::Nil => out.push(0xc0),
        Value::Boolean(b) => out.push(if *b { 0xc3 } else { 0xc2 }),
        Value::Integer(i) => put_int(out, *i),
        Value::Number(n) => {
            out.push(0xcb);
            out.extend_from_slice(&n.to_be_bytes());
        }
        Value::String(s) => {
            let b = s.as_bytes();
            put_bin_like(out, &b, true);
        }
        Value::Function(f) => {
            let reffunc: mlua::Function = lua.globals().get("__vimp_reffunc")?;
            let id: String = reffunc.call(f.clone())?;
            put_ext(out, EXT_FUNCREF, id.as_bytes());
        }
        Value::Table(t) => {
            if let Some(n) = vec_size(t) {
                let mut data = Vec::new();
                for i in 1..=n {
                    let x: f64 = t.raw_get(i).unwrap_or(0.0);
                    data.extend_from_slice(&(x as f32).to_le_bytes());
                }
                put_ext(out, EXT_VEC2 + (n as i8 - 2), &data);
            } else if let Ok(Some(r)) = t.raw_get::<Option<String>>("__cfx_functionReference") {
                put_ext(out, EXT_FUNCREF, r.as_bytes());
            } else if let Some(n) = seq_len(t) {
                put_len(out, n, 0x90, 15, 0xdc, 0xdd);
                for i in 1..=n {
                    let x: Value = t.raw_get(i)?;
                    pack_value(lua, &x, out, depth + 1)?;
                }
            } else {
                let pairs: Vec<(Value, Value)> = t.clone().pairs::<Value, Value>().collect::<Result<_>>()?;
                put_len(out, pairs.len(), 0x80, 15, 0xde, 0xdf);
                for (k, x) in pairs {
                    pack_value(lua, &k, out, depth + 1)?;
                    pack_value(lua, &x, out, depth + 1)?;
                }
            }
        }
        Value::Other(_) => match native_vec(lua, v) {
            Some((n, c)) => {
                let mut data = Vec::new();
                for x in &c[..n.min(4)] {
                    data.extend_from_slice(&(*x as f32).to_le_bytes());
                }
                put_ext(out, EXT_VEC2 + (n as i8 - 2), &data);
            }
            None => out.push(0xc0),
        },
        // Coroutines, userdata: nothing a script can send.
        _ => out.push(0xc0),
    }
    Ok(())
}

/// msgpack.pack_args(...): the arguments as one array.
pub fn pack_args(lua: &Lua, args: &MultiValue) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    put_len(&mut out, args.len(), 0x90, 15, 0xdc, 0xdd);
    for v in args.iter() {
        pack_value(lua, v, &mut out, 0)?;
    }
    Ok(out)
}

struct Rd<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.i + n > self.b.len() {
            return Err(mlua::Error::runtime("msgpack: truncated"));
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn be(&mut self, n: usize) -> Result<u64> {
        Ok(self.take(n)?.iter().fold(0u64, |a, &b| (a << 8) | b as u64))
    }
}

fn read_value(lua: &Lua, r: &mut Rd, depth: u32) -> Result<Value> {
    if depth > 64 {
        return Err(mlua::Error::runtime("msgpack: nested too deep"));
    }
    let t = r.u8()?;
    let arr = |lua: &Lua, r: &mut Rd, n: usize| -> Result<Value> {
        let tb = lua.create_table_with_capacity(n.min(1024), 0)?;
        for i in 1..=n {
            tb.raw_set(i, read_value(lua, r, depth + 1)?)?;
        }
        Ok(Value::Table(tb))
    };
    let map = |lua: &Lua, r: &mut Rd, n: usize| -> Result<Value> {
        let tb = lua.create_table_with_capacity(0, n.min(1024))?;
        for _ in 0..n {
            let k = read_value(lua, r, depth + 1)?;
            let v = read_value(lua, r, depth + 1)?;
            if !matches!(k, Value::Nil) {
                tb.raw_set(k, v)?;
            }
        }
        Ok(Value::Table(tb))
    };
    let ext = |lua: &Lua, r: &mut Rd, n: usize| -> Result<Value> {
        let ty = r.u8()? as i8;
        let data = r.take(n)?;
        if ty == EXT_FUNCREF {
            let make: mlua::Function = lua.globals().get("__vimp_makeref")?;
            return make.call(lua.create_string(data)?);
        }
        if (EXT_VEC2..=EXT_VEC2 + 3).contains(&ty) {
            let n = (ty - EXT_VEC2 + 2) as usize;
            let f = |i: usize| data.get(i * 4..i * 4 + 4).map(|b| f32::from_le_bytes(b.try_into().unwrap()) as f64).unwrap_or(0.0);
            // 23 is a quaternion (FiveM's number for it): x, y, z, w on the wire, quat(w, x, y, z).
            if n == 5 {
                let ctor: mlua::Function = lua.globals().get("quat")?;
                return ctor.call((f(3), f(0), f(1), f(2)));
            }
            let ctor: mlua::Function = lua.globals().get(format!("vector{n}"))?;
            let args: Vec<f64> = (0..n).map(f).collect();
            return ctor.call(MultiValue::from_iter(args.into_iter().map(Value::Number)));
        }
        Ok(Value::Nil)
    };
    Ok(match t {
        0x00..=0x7f => Value::Integer(t as i64),
        0xe0..=0xff => Value::Integer(t as i8 as i64),
        0x80..=0x8f => return map(lua, r, (t & 0x0f) as usize),
        0x90..=0x9f => return arr(lua, r, (t & 0x0f) as usize),
        0xa0..=0xbf => Value::String(lua.create_string(r.take((t & 0x1f) as usize)?)?),
        0xc0 => Value::Nil,
        0xc2 => Value::Boolean(false),
        0xc3 => Value::Boolean(true),
        0xc4 | 0xd9 => {
            let n = r.be(1)? as usize;
            Value::String(lua.create_string(r.take(n)?)?)
        }
        0xc5 | 0xda => {
            let n = r.be(2)? as usize;
            Value::String(lua.create_string(r.take(n)?)?)
        }
        0xc6 | 0xdb => {
            let n = r.be(4)? as usize;
            Value::String(lua.create_string(r.take(n)?)?)
        }
        0xc7 => {
            let n = r.be(1)? as usize;
            return ext(lua, r, n);
        }
        0xc8 => {
            let n = r.be(2)? as usize;
            return ext(lua, r, n);
        }
        0xc9 => {
            let n = r.be(4)? as usize;
            return ext(lua, r, n);
        }
        0xca => Value::Number(f32::from_bits(r.be(4)? as u32) as f64),
        0xcb => Value::Number(f64::from_bits(r.be(8)?)),
        0xcc => Value::Integer(r.be(1)? as i64),
        0xcd => Value::Integer(r.be(2)? as i64),
        0xce => Value::Integer(r.be(4)? as i64),
        0xcf => Value::Integer(r.be(8)? as i64),
        0xd0 => Value::Integer(r.be(1)? as u8 as i8 as i64),
        0xd1 => Value::Integer(r.be(2)? as u16 as i16 as i64),
        0xd2 => Value::Integer(r.be(4)? as u32 as i32 as i64),
        0xd3 => Value::Integer(r.be(8)? as i64),
        0xd4 => return ext(lua, r, 1),
        0xd5 => return ext(lua, r, 2),
        0xd6 => return ext(lua, r, 4),
        0xd7 => return ext(lua, r, 8),
        0xd8 => return ext(lua, r, 16),
        0xdc => {
            let n = r.be(2)? as usize;
            return arr(lua, r, n);
        }
        0xdd => {
            let n = r.be(4)? as usize;
            return arr(lua, r, n);
        }
        0xde => {
            let n = r.be(2)? as usize;
            return map(lua, r, n);
        }
        0xdf => {
            let n = r.be(4)? as usize;
            return map(lua, r, n);
        }
        _ => return Err(mlua::Error::runtime(format!("msgpack: bad byte 0x{t:02x}"))),
    })
}

/// msgpack.unpack(s): the first value.
pub fn unpack(lua: &Lua, b: &[u8]) -> Result<Value> {
    if b.is_empty() {
        return Ok(Value::Nil);
    }
    read_value(lua, &mut Rd { b, i: 0 }, 0)
}

/// msgpack.unpack_args(s): an array, spread as values (nil holes kept).
pub fn unpack_args(lua: &Lua, b: &[u8]) -> Result<MultiValue> {
    if b.is_empty() {
        return Ok(MultiValue::new());
    }
    let mut r = Rd { b, i: 0 };
    let t = r.u8()?;
    let n = match t {
        0x90..=0x9f => (t & 0x0f) as usize,
        0xdc => r.be(2)? as usize,
        0xdd => r.be(4)? as usize,
        _ => {
            r.i = 0;
            return Ok(MultiValue::from_iter([read_value(lua, &mut r, 0)?]));
        }
    };
    let mut v = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        v.push(read_value(lua, &mut r, 0)?);
    }
    Ok(MultiValue::from_iter(v))
}

// ---- JSON ---------------------------------------------------------------------------------------

pub(crate) fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn json_encode(lua: &Lua, v: &Value, out: &mut String, depth: u32) -> Result<()> {
    if depth > 64 {
        return Err(mlua::Error::runtime("json: nested too deep"));
    }
    match v {
        Value::Nil => out.push_str("null"),
        Value::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Integer(i) => out.push_str(&i.to_string()),
        Value::Number(n) if n.is_finite() => {
            if n.fract() == 0.0 && n.abs() < 1e15 {
                out.push_str(&format!("{}", *n as i64));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::Number(_) => out.push_str("null"),
        Value::String(s) => json_str(out, &s.to_string_lossy()),
        // A CfxLua vector: an object of its numbers, as FiveM's json writes it.
        Value::Other(_) => match native_vec(lua, v) {
            Some((n, c)) => {
                out.push('{');
                for (i, k) in ["x", "y", "z", "w"].iter().enumerate().take(n.min(4)) {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&format!("\"{k}\":"));
                    json_encode(lua, &Value::Number(c[i]), out, depth + 1)?;
                }
                out.push('}');
            }
            None => out.push_str("null"),
        },
        Value::Table(t) => {
            if let Some(n) = vec_size(t) {
                out.push('[');
                for i in 1..=n {
                    if i > 1 {
                        out.push(',');
                    }
                    let x: Value = t.raw_get(i)?;
                    json_encode(lua, &x, out, depth + 1)?;
                }
                out.push(']');
            } else if let Some(n) = seq_len(t).filter(|&n| n > 0) {
                out.push('[');
                for i in 1..=n {
                    if i > 1 {
                        out.push(',');
                    }
                    let x: Value = t.raw_get(i)?;
                    json_encode(lua, &x, out, depth + 1)?;
                }
                out.push(']');
            } else {
                // An empty table is `[]` in FiveM's json (cjson); others are objects.
                if t.raw_len() == 0 && t.clone().pairs::<Value, Value>().next().is_none() {
                    out.push_str("[]");
                    return Ok(());
                }
                out.push('{');
                let mut first = true;
                for pair in t.clone().pairs::<Value, Value>() {
                    let (k, x) = pair?;
                    if matches!(x, Value::Function(_)) {
                        continue;
                    }
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    let key = match &k {
                        Value::String(s) => s.to_string_lossy().to_string(),
                        Value::Integer(i) => i.to_string(),
                        Value::Number(n) => n.to_string(),
                        _ => continue,
                    };
                    json_str(out, &key);
                    out.push(':');
                    json_encode(lua, &x, out, depth + 1)?;
                }
                out.push('}');
            }
        }
        _ => out.push_str("null"),
    }
    Ok(())
}

pub fn json_decode(lua: &Lua, s: &str) -> Result<Value> {
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    let v = jval(lua, &b, &mut i, 0)?;
    Ok(v)
}

fn ws(b: &[char], i: &mut usize) {
    while *i < b.len() && b[*i].is_whitespace() {
        *i += 1;
    }
}

fn jerr(i: usize) -> mlua::Error {
    mlua::Error::runtime(format!("json: bad input at {i}"))
}

fn jval(lua: &Lua, b: &[char], i: &mut usize, depth: u32) -> Result<Value> {
    if depth > 128 {
        return Err(jerr(*i));
    }
    ws(b, i);
    let c = *b.get(*i).ok_or_else(|| jerr(*i))?;
    match c {
        '{' => {
            *i += 1;
            let t = lua.create_table()?;
            ws(b, i);
            if b.get(*i) == Some(&'}') {
                *i += 1;
                return Ok(Value::Table(t));
            }
            loop {
                ws(b, i);
                let Value::String(k) = jval(lua, b, i, depth + 1)? else { return Err(jerr(*i)) };
                ws(b, i);
                if b.get(*i) != Some(&':') {
                    return Err(jerr(*i));
                }
                *i += 1;
                let v = jval(lua, b, i, depth + 1)?;
                t.raw_set(k, v)?;
                ws(b, i);
                match b.get(*i) {
                    Some(',') => *i += 1,
                    Some('}') => {
                        *i += 1;
                        return Ok(Value::Table(t));
                    }
                    _ => return Err(jerr(*i)),
                }
            }
        }
        '[' => {
            *i += 1;
            let t = lua.create_table()?;
            let mut n = 1;
            ws(b, i);
            if b.get(*i) == Some(&']') {
                *i += 1;
                return Ok(Value::Table(t));
            }
            loop {
                let v = jval(lua, b, i, depth + 1)?;
                t.raw_set(n, v)?;
                n += 1;
                ws(b, i);
                match b.get(*i) {
                    Some(',') => *i += 1,
                    Some(']') => {
                        *i += 1;
                        return Ok(Value::Table(t));
                    }
                    _ => return Err(jerr(*i)),
                }
            }
        }
        '"' => {
            *i += 1;
            let mut s = String::new();
            while let Some(&c) = b.get(*i) {
                *i += 1;
                match c {
                    '"' => return Ok(Value::String(lua.create_string(&s)?)),
                    '\\' => {
                        let e = *b.get(*i).ok_or_else(|| jerr(*i))?;
                        *i += 1;
                        match e {
                            'n' => s.push('\n'),
                            't' => s.push('\t'),
                            'r' => s.push('\r'),
                            'b' => s.push('\u{8}'),
                            'f' => s.push('\u{c}'),
                            'u' => {
                                let h: String = b.get(*i..*i + 4).ok_or_else(|| jerr(*i))?.iter().collect();
                                *i += 4;
                                let cp = u32::from_str_radix(&h, 16).map_err(|_| jerr(*i))?;
                                s.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                            }
                            o => s.push(o),
                        }
                    }
                    c => s.push(c),
                }
            }
            Err(jerr(*i))
        }
        't' | 'f' | 'n' => {
            for (w, v) in [("true", Value::Boolean(true)), ("false", Value::Boolean(false)), ("null", Value::Nil)] {
                let wc: Vec<char> = w.chars().collect();
                if b.get(*i..*i + wc.len()) == Some(&wc[..]) {
                    *i += wc.len();
                    return Ok(v);
                }
            }
            Err(jerr(*i))
        }
        _ => {
            let st = *i;
            while *i < b.len() && (b[*i].is_ascii_digit() || "+-.eE".contains(b[*i])) {
                *i += 1;
            }
            let num: String = b[st..*i].iter().collect();
            if let Ok(n) = num.parse::<i64>() {
                return Ok(Value::Integer(n));
            }
            num.parse::<f64>().map(Value::Number).map_err(|_| jerr(st))
        }
    }
}

/// Registers `msgpack` and `json` in `lua`.
pub fn install(lua: &Lua) -> Result<()> {
    let mp = lua.create_table()?;
    mp.set(
        "pack",
        lua.create_function(|lua, v: Value| {
            let mut out = Vec::new();
            pack_value(lua, &v, &mut out, 0)?;
            lua.create_string(&out)
        })?,
    )?;
    mp.set("unpack", lua.create_function(|lua, s: mlua::LuaString| unpack(lua, &s.as_bytes()))?)?;
    mp.set(
        "pack_args",
        lua.create_function(|lua, args: MultiValue| lua.create_string(&pack_args(lua, &args)?))?,
    )?;
    mp.set("unpack_args", lua.create_function(|lua, s: mlua::LuaString| unpack_args(lua, &s.as_bytes()))?)?;
    lua.globals().set("msgpack", mp)?;
    let js = lua.create_table()?;
    js.set(
        "encode",
        lua.create_function(|lua, v: Value| {
            let mut out = String::new();
            json_encode(lua, &v, &mut out, 0)?;
            Ok(out)
        })?,
    )?;
    js.set("decode", lua.create_function(|lua, s: String| Ok(json_decode(lua, &s).unwrap_or(Value::Nil)))?)?;
    lua.globals().set("json", js)?;
    Ok(())
}
