//! The format of a cached audio stream: 64 KiB blocks, each sealed with XChaCha20-Poly1305, so a
//! track can be read and sought from the disk without decrypting all of it, and a damaged or
//! truncated file is noticed.
//!
//! ```text
//! header (32 bytes): "NEIC", version, 3 zero bytes, nonce prefix (16), plain length (u64 LE)
//! blocks:            ciphertext of up to 64 KiB + 16 bytes of tag, in order
//! ```
//!
//! A block's nonce is the prefix followed by its index; the header is authenticated with every
//! block. The key is a random file beside the settings. It keeps cache files from being usable
//! audio when copied elsewhere; it is no protection against whoever can read the home directory.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write as _},
    path::Path,
};

use chacha20poly1305::{
    KeyInit as _, XChaCha20Poly1305, XNonce,
    aead::{Aead as _, Payload},
};

use super::Error;

pub const BLOCK_BYTES: usize = 64 * 1024;
const TAG_BYTES: usize = 16;
const HEADER_BYTES: usize = 32;
const PREFIX_BYTES: usize = 16;
const MAGIC: &[u8; 4] = b"NEIC";
const VERSION: u8 = 1;

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    #[cfg(target_os = "linux")]
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    #[cfg(target_os = "windows")]
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes)
}

#[derive(Clone)]
pub struct CacheKey(XChaCha20Poly1305);

impl CacheKey {
    fn new(bytes: [u8; 32]) -> Self {
        Self(XChaCha20Poly1305::new(&bytes.into()))
    }

    /// The key in `path`, made first (mode 0600) if there is none. A file of the wrong size is
    /// replaced: what was sealed with it can only be downloaded again.
    pub fn load_or_create(path: &Path) -> Result<Self, Error> {
        let fail = |source| Error::PrivateFile {
            path: path.to_owned(),
            source,
        };
        match fs::read(path) {
            Ok(bytes) => match <[u8; 32]>::try_from(bytes.as_slice()) {
                Ok(bytes) => return Ok(Self::new(bytes)),
                Err(_) => fs::remove_file(path).map_err(fail)?,
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(fail(err)),
        }
        let bytes = random::<32>().map_err(fail)?;
        let mut file = super::private::options().open(path).map_err(fail)?;
        file.write_all(&bytes).map_err(fail)?;
        file.sync_all().map_err(fail)?;
        Ok(Self::new(bytes))
    }

    /// `plain` in the cached format.
    pub fn seal(&self, plain: &[u8]) -> io::Result<Vec<u8>> {
        let mut header = [0; HEADER_BYTES];
        header[..4].copy_from_slice(MAGIC);
        header[4] = VERSION;
        header[8..24].copy_from_slice(&random::<PREFIX_BYTES>()?);
        header[24..].copy_from_slice(&(plain.len() as u64).to_le_bytes());

        let blocks = plain.len().div_ceil(BLOCK_BYTES);
        let mut sealed = Vec::with_capacity(HEADER_BYTES + plain.len() + blocks * TAG_BYTES);
        sealed.extend_from_slice(&header);
        for (index, block) in plain.chunks(BLOCK_BYTES).enumerate() {
            let payload = Payload {
                msg: block,
                aad: &header,
            };
            let block = self
                .0
                .encrypt(&nonce(&header, index as u64), payload)
                .map_err(|_| io::Error::other("could not encrypt a cache block"))?;
            sealed.extend_from_slice(&block);
        }
        Ok(sealed)
    }
}

fn nonce(header: &[u8; HEADER_BYTES], index: u64) -> XNonce {
    let mut nonce = [0; 24];
    nonce[..PREFIX_BYTES].copy_from_slice(&header[8..24]);
    nonce[PREFIX_BYTES..].copy_from_slice(&index.to_le_bytes());
    nonce.into()
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Reads a sealed file as the audio it holds, a block at a time.
pub struct BlockReader {
    file: fs::File,
    key: CacheKey,
    header: [u8; HEADER_BYTES],
    len: u64,
    pos: u64,
    /// The decrypted block and its index.
    block: Vec<u8>,
    index: Option<u64>,
}

impl BlockReader {
    /// Fails on a file of another format or size, or sealed with another key.
    pub fn open(path: &Path, key: CacheKey) -> io::Result<Self> {
        let mut file = fs::File::open(path)?;
        let mut header = [0; HEADER_BYTES];
        file.read_exact(&mut header)?;
        if &header[..4] != MAGIC || header[4] != VERSION {
            return Err(invalid("not a cached stream"));
        }
        let mut len = [0; 8];
        len.copy_from_slice(&header[24..]);
        let len = u64::from_le_bytes(len);
        let expected = len
            .div_ceil(BLOCK_BYTES as u64)
            .checked_mul(TAG_BYTES as u64)
            .and_then(|tags| tags.checked_add(len))
            .and_then(|body| body.checked_add(HEADER_BYTES as u64));
        if len == 0 || expected != Some(file.metadata()?.len()) {
            return Err(invalid("a cached stream of the wrong size"));
        }
        let mut reader = Self {
            file,
            key,
            header,
            len,
            pos: 0,
            block: Vec::new(),
            index: None,
        };
        // Finds out now about a key that does not fit.
        reader.load(0)?;
        Ok(reader)
    }

    /// The length of the audio, not of the file.
    pub fn size(&self) -> u64 {
        self.len
    }

    fn load(&mut self, index: u64) -> io::Result<()> {
        if self.index == Some(index) {
            return Ok(());
        }
        let start = index * BLOCK_BYTES as u64;
        let plain = (self.len - start).min(BLOCK_BYTES as u64) as usize;
        let at = HEADER_BYTES as u64 + index * (BLOCK_BYTES + TAG_BYTES) as u64;
        let mut sealed = vec![0; plain + TAG_BYTES];
        self.file.seek(SeekFrom::Start(at))?;
        self.file.read_exact(&mut sealed)?;
        let payload = Payload {
            msg: &sealed,
            aad: &self.header,
        };
        self.index = None;
        self.block = self
            .key
            .0
            .decrypt(&nonce(&self.header, index), payload)
            .map_err(|_| invalid("a damaged cache block"))?;
        self.index = Some(index);
        Ok(())
    }
}

impl Read for BlockReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        self.load(self.pos / BLOCK_BYTES as u64)?;
        let offset = (self.pos % BLOCK_BYTES as u64) as usize;
        let n = (self.block.len() - offset).min(buf.len());
        buf[..n].copy_from_slice(&self.block[offset..offset + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for BlockReader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(pos) => Some(pos),
            SeekFrom::Current(by) => self.pos.checked_add_signed(by),
            SeekFrom::End(by) => self.len.checked_add_signed(by),
        };
        self.pos = target.ok_or_else(|| invalid("a seek before the start"))?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_dir;

    #[test]
    fn reads_and_seeks_what_was_sealed() {
        let dir = test_dir("blocks");
        let key = CacheKey::load_or_create(&dir.join("cache.key")).unwrap();
        let plain: Vec<u8> = (0..BLOCK_BYTES * 2 + 100)
            .map(|i| (i % 251) as u8)
            .collect();
        let path = dir.join("track");
        let sealed = key.seal(&plain).unwrap();
        assert!(!sealed.windows(64).any(|w| w == &plain[..64]));
        fs::write(&path, &sealed).unwrap();

        // The same key is read back.
        let again = CacheKey::load_or_create(&dir.join("cache.key")).unwrap();
        let mut reader = BlockReader::open(&path, again).unwrap();
        assert_eq!(reader.size(), plain.len() as u64);
        let mut all = Vec::new();
        reader.read_to_end(&mut all).unwrap();
        assert_eq!(all, plain);

        // Across a block boundary, and from the end.
        reader
            .seek(SeekFrom::Start(BLOCK_BYTES as u64 - 2))
            .unwrap();
        let mut four = [0; 4];
        reader.read_exact(&mut four).unwrap();
        assert_eq!(four, plain[BLOCK_BYTES - 2..BLOCK_BYTES + 2]);
        reader.seek(SeekFrom::End(-4)).unwrap();
        reader.read_exact(&mut four).unwrap();
        assert_eq!(four, plain[plain.len() - 4..]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn notices_damage_truncation_and_another_key() {
        let dir = test_dir("blocks-damage");
        let key = CacheKey::load_or_create(&dir.join("a.key")).unwrap();
        let other = CacheKey::load_or_create(&dir.join("b.key")).unwrap();
        let path = dir.join("track");
        let sealed = key.seal(&vec![7; BLOCK_BYTES + 10]).unwrap();

        fs::write(&path, &sealed).unwrap();
        assert!(BlockReader::open(&path, other).is_err());
        fs::write(&path, &sealed[..sealed.len() - 1]).unwrap();
        assert!(BlockReader::open(&path, key.clone()).is_err());

        // A flipped bit in the second block shows when it is reached.
        let mut damaged = sealed;
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        fs::write(&path, &damaged).unwrap();
        let mut reader = BlockReader::open(&path, key).unwrap();
        assert!(reader.read_to_end(&mut Vec::new()).is_err());

        fs::write(&path, b"an old plain stream, longer than a header").unwrap();
        let key = CacheKey::load_or_create(&dir.join("a.key")).unwrap();
        assert!(BlockReader::open(&path, key).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
