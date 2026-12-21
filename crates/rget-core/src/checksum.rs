use std::fmt;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;

use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Algo {
    Sha256,
    Sha1,
    Md5,
}

impl Algo {
    fn hex_len(self) -> usize {
        match self {
            Algo::Sha256 => 64,
            Algo::Sha1 => 40,
            Algo::Md5 => 32,
        }
    }
}

impl fmt::Display for Algo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Algo::Sha256 => "sha256",
            Algo::Sha1 => "sha1",
            Algo::Md5 => "md5",
        })
    }
}

/// An expected checksum, written as `ALGO=HEX` (or `ALGO:HEX`), e.g. `sha256=4a3b...`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Checksum {
    pub algo: Algo,
    /// Lowercase hex digest.
    pub hex: String,
}

impl FromStr for Checksum {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (algo, hex) = s
            .split_once(['=', ':'])
            .ok_or_else(|| format!("expected ALGO=HEX, got {s:?}"))?;
        let algo = match algo.trim().to_ascii_lowercase().replace('-', "").as_str() {
            "sha256" => Algo::Sha256,
            "sha1" => Algo::Sha1,
            "md5" => Algo::Md5,
            other => {
                return Err(format!(
                    "unsupported checksum algorithm {other:?} (use sha256, sha1 or md5)"
                ));
            }
        };
        let hex = hex.trim().to_ascii_lowercase();
        if hex.len() != algo.hex_len() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "{algo} checksum must be {} hex characters",
                algo.hex_len()
            ));
        }
        Ok(Checksum { algo, hex })
    }
}

impl fmt::Display for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.algo, self.hex)
    }
}

/// Hashes a file in one pass: always SHA-256, plus `extra` if it is a different algorithm.
/// Returns `(sha256_hex, extra_hex)`.
/// Hex digest of a file with one algorithm.
pub fn hash_file(path: &Path, algo: Algo) -> std::io::Result<String> {
    fn digest<D: Digest>(mut file: std::fs::File) -> std::io::Result<String> {
        let mut h = D::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                return Ok(hex::encode(h.finalize()));
            }
            h.update(&buf[..n]);
        }
    }
    let file = std::fs::File::open(path)?;
    match algo {
        Algo::Sha256 => digest::<Sha256>(file),
        Algo::Sha1 => digest::<Sha1>(file),
        Algo::Md5 => digest::<Md5>(file),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let c: Checksum = "SHA256=E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855"
            .parse()
            .unwrap();
        assert_eq!(c.algo, Algo::Sha256);
        assert!(c.hex.starts_with("e3b0"));
        assert!(
            "md5:d41d8cd98f00b204e9800998ecf8427e"
                .parse::<Checksum>()
                .is_ok()
        );
        assert!(
            "sha-1=da39a3ee5e6b4b0d3255bfef95601890afd80709"
                .parse::<Checksum>()
                .is_ok()
        );
        assert!("sha256=abc".parse::<Checksum>().is_err());
        assert!("crc32=abcd1234".parse::<Checksum>().is_err());
        assert!("nohash".parse::<Checksum>().is_err());
    }

    #[test]
    fn hash_empty_file() {
        let f = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(
            hash_file(f.path(), Algo::Sha256).unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hash_file(f.path(), Algo::Sha1).unwrap(),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hash_file(f.path(), Algo::Md5).unwrap(),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
    }
}
