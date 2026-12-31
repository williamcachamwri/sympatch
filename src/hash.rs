/// Short deterministic BLAKE3 hash (16 lowercase hex chars = 64 bits) of exact file bytes.
pub fn file_hash(content: &str) -> String {
    let digest = blake3::hash(content.as_bytes());
    let hex = digest.to_hex();
    hex[..16].to_string()
}

/// Short deterministic BLAKE3 hash of a symbol's source text.
///
/// Normalizes `\r\n` to `\n` so cross-platform line-ending changes alone do not
/// invalidate symbol hashes, while preserving all code and internal indentation.
pub fn symbol_hash(symbol_source: &str) -> String {
    let normalized = symbol_source.replace("\r\n", "\n");
    let digest = blake3::hash(normalized.as_bytes());
    let hex = digest.to_hex();
    hex[..16].to_string()
}

/// Full 64-hex-char BLAKE3 hash for collision-free lock file naming.
pub fn path_lock_key(canonical_path: &str) -> String {
    blake3::hash(canonical_path.as_bytes()).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_hash_is_deterministic_and_16_hex() {
        let h1 = file_hash("fn main() {}\n");
        let h2 = file_hash("fn main() {}\n");
        let h3 = file_hash("fn main() { }\n");
        assert_eq!(h1, h2);
        assert_ne!(h1, h3);
        assert_eq!(h1.len(), 16);
        assert!(h1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn symbol_hash_normalizes_crlf_and_lf() {
        let lf = "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}";
        let crlf = "fn add(a: i32, b: i32) -> i32 {\r\n    a + b\r\n}";
        assert_eq!(symbol_hash(lf), symbol_hash(crlf));
    }

    #[test]
    fn symbol_hash_changes_on_code_edit() {
        let a = "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}";
        let b = "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}";
        assert_ne!(symbol_hash(a), symbol_hash(b));
    }
}
