//! Persisted player outfits: `outfits.dat` beside `server.cfg`.
//!
//! One line per character: `<key>\t<node>=<hex>,<node>=<hex>...`, where the key
//! is `license:<id>` or `name:<lowercase name>` and the nodes are the outfit
//! pieces (protocol nodes 9..=11). The file is written whole to a temporary
//! file and renamed over the old one, so a crash during a write never loses
//! every outfit. A file that cannot be parsed is ignored line by line.

use std::collections::BTreeMap;
use std::path::Path;

/// File name beside `server.cfg`.
pub const FILE: &str = "outfits.dat";

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    for pair in bytes.chunks_exact(2) {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Some(out)
}

/// Serialise the outfit table into the on-disk text format.
pub fn encode(outfits: &BTreeMap<String, BTreeMap<u8, Vec<u8>>>) -> String {
    let mut out = String::from("# alt-VI persisted outfits v1\n");
    for (key, nodes) in outfits {
        if nodes.is_empty() {
            continue;
        }
        out.push_str(&key.replace(['\t', '\r', '\n'], " "));
        out.push('\t');
        let mut first = true;
        for (node, data) in nodes {
            if !first {
                out.push(',');
            }
            first = false;
            out.push_str(&format!("{}={}", node, to_hex(data)));
        }
        out.push('\n');
    }
    out
}

/// Parse the on-disk text format, skipping malformed lines.
pub fn decode(text: &str) -> BTreeMap<String, BTreeMap<u8, Vec<u8>>> {
    let mut outfits: BTreeMap<String, BTreeMap<u8, Vec<u8>>> = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, rest)) = line.split_once('\t') else { continue };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let mut nodes = BTreeMap::new();
        for piece in rest.split(',') {
            let Some((node, hex)) = piece.split_once('=') else { continue };
            let Ok(node) = node.trim().parse::<u8>() else { continue };
            let Some(data) = from_hex(hex.trim()) else { continue };
            if data.is_empty() {
                continue;
            }
            nodes.insert(node, data);
        }
        if !nodes.is_empty() {
            outfits.insert(key.to_string(), nodes);
        }
    }
    outfits
}

/// Load `outfits.dat`. A missing file is an empty table; unreadable files are
/// reported so the caller can log them without losing the running server.
pub fn load(path: &Path) -> Result<BTreeMap<String, BTreeMap<u8, Vec<u8>>>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(decode(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(format!("{}: {}", path.display(), e)),
    }
}

/// Atomically write `outfits.dat`.
pub fn save(path: &Path, outfits: &BTreeMap<String, BTreeMap<u8, Vec<u8>>>) -> Result<(), String> {
    let text = encode(outfits);
    let temporary = path.with_extension("dat.tmp");
    std::fs::write(&temporary, text).map_err(|e| format!("{}: {}", temporary.display(), e))?;
    std::fs::rename(&temporary, path).map_err(|e| format!("{}: {}", path.display(), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let mut outfits = BTreeMap::new();
        let mut nodes = BTreeMap::new();
        nodes.insert(9u8, vec![0, 1, 2, 255]);
        nodes.insert(10u8, vec![0xab, 0xcd]);
        outfits.insert("license:abc123".to_string(), nodes);
        let text = encode(&outfits);
        assert_eq!(decode(&text), outfits);
    }

    #[test]
    fn ignores_garbage_lines() {
        let parsed = decode("# c\n\nbad line\nlicense:x\t9=zzzz,10=00ff\n");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed["license:x"][&10], vec![0x00, 0xff]);
    }
}
