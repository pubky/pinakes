//! The first file of a ZIP archive read as a stream ([`first_entry`]), as GLEIF publishes its
//! files (one CSV file in each `.zip`): its local header is read, then its data, stored or
//! deflated, until the deflate stream ends. Nothing trusts the sizes the header states (a file
//! written as a stream carries zeros there, a ZIP64 one `0xFFFFFFFF`): the caller caps what it
//! reads. A malformed archive is an error, never a panic, and no central directory is needed, so
//! a download is read while it arrives.
use super::failure::Failure;
use anyhow::{bail, Result};
use std::io::{self, BufRead, BufReader, Read};

/// The signature of a local file header.
const LOCAL_HEADER: u32 = 0x0403_4b50;
/// The longest file name read (bytes); a longer one is no file of ours.
const NAME_CAP: usize = 1024;

/// The first file's name and its data as a reader, decompressed; at most `cap` bytes of it are
/// read (more fails with `size`). `at` names the archive in a failure. Only the methods every
/// ZIP writer uses: deflate (8), and stored (0) with its size in the header; an encrypted file is
/// refused.
pub fn first_entry<R: Read + Send + 'static>(
    mut inner: R,
    cap: u64,
    at: &str,
) -> Result<(String, Box<dyn Read + Send>)> {
    let broken = || Failure::new("archive").at(at.to_owned());
    let mut header = [0u8; 30];
    inner.read_exact(&mut header).map_err(|_| broken())?;
    let u16_at = |i: usize| u16::from_le_bytes([header[i], header[i + 1]]);
    let signature = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    if signature != LOCAL_HEADER {
        bail!(broken());
    }
    let flags = u16_at(6);
    let method = u16_at(8);
    let stored_size = u32::from_le_bytes([header[18], header[19], header[20], header[21]]);
    let name_len = usize::from(u16_at(26));
    let extra_len = u64::from(u16_at(28));
    // Bit 0: encrypted.
    if flags & 1 != 0 || name_len > NAME_CAP {
        bail!(broken());
    }
    let mut name = vec![0u8; name_len];
    inner.read_exact(&mut name).map_err(|_| broken())?;
    let name = String::from_utf8_lossy(&name).into_owned();
    let skipped =
        io::copy(&mut (&mut inner).take(extra_len), &mut io::sink()).map_err(|_| broken())?;
    if skipped != extra_len {
        bail!(broken());
    }
    let data: Box<dyn Read + Send> = match method {
        // Stored data ends where its header says: only with the size written there (not after
        // the data, bit 3, nor in a ZIP64 field).
        0 if flags & 8 == 0 && stored_size != u32::MAX => {
            Box::new(inner.take(u64::from(stored_size)))
        }
        // The deflate stream ends by itself; what follows it (a data descriptor, the next
        // header) is never read.
        8 => Box::new(flate2::bufread::DeflateDecoder::new(BufReader::new(inner))),
        _ => bail!(broken()),
    };
    Ok((
        name,
        Box::new(Capped {
            inner: data,
            left: cap,
            at: at.to_owned(),
        }),
    ))
}

/// A reader that fails (`size`) past `left` bytes, and turns a broken stream into `archive`.
struct Capped {
    inner: Box<dyn Read + Send>,
    left: u64,
    at: String,
}
impl Read for Capped {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = match self.inner.read(buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
            Err(e) => {
                // A download's own failure stays what it is; a stream that does not inflate is
                // a broken archive.
                if e.get_ref().is_some_and(|r| r.is::<Failure>()) {
                    return Err(e);
                }
                return Err(io::Error::other(
                    Failure::new("archive").at(self.at.clone()),
                ));
            }
        };
        if n as u64 > self.left {
            return Err(io::Error::other(Failure::new("size").at(self.at.clone())));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// A buffered reader of [`first_entry`]'s data.
pub fn buffered(data: Box<dyn Read + Send>) -> impl BufRead + Send {
    BufReader::with_capacity(1 << 16, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A ZIP archive of one file: deflated as `zip -` writes a stream (no sizes in the header, a
    /// data descriptor after the data), or stored with its sizes.
    pub fn zipped(name: &str, data: &[u8], deflate: bool) -> Vec<u8> {
        let mut out = vec![];
        out.extend(LOCAL_HEADER.to_le_bytes());
        out.extend(20u16.to_le_bytes());
        // Deflated: written as a stream (a data descriptor follows, no sizes); stored: its sizes.
        out.extend((if deflate { 8u16 } else { 0 }).to_le_bytes());
        out.extend((if deflate { 8u16 } else { 0 }).to_le_bytes());
        out.extend([0u8; 4]); // time, date
        out.extend([0u8; 4]); // crc
        let size = if deflate { 0 } else { data.len() as u32 };
        out.extend(size.to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend((name.len() as u16).to_le_bytes());
        out.extend(4u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend([0xFFu8; 4]); // an extra field
        if deflate {
            let mut e = flate2::write::DeflateEncoder::new(vec![], flate2::Compression::fast());
            e.write_all(data).unwrap();
            out.extend(e.finish().unwrap());
        } else {
            out.extend(data);
        }
        out.extend(b"PK\x07\x08 descriptor and central directory follow");
        out
    }

    fn read(archive: Vec<u8>, cap: u64) -> Result<(String, Vec<u8>)> {
        let (name, mut data) = first_entry(io::Cursor::new(archive), cap, "test")?;
        let mut out = vec![];
        data.read_to_end(&mut out)?;
        Ok((name, out))
    }

    #[test]
    fn the_first_file_reads_stored_or_deflated() {
        let text =
            b"LEI,Entity.LegalName\n5493001KJTIIGC8Y1R12,Bloomberg Finance L.P.\n".repeat(50);
        for deflate in [true, false] {
            let (name, data) = read(zipped("x.csv", &text, deflate), 1 << 20).unwrap();
            assert_eq!(name, "x.csv");
            assert_eq!(data, text);
        }
    }

    #[test]
    fn a_cap_or_a_broken_archive_fails_without_a_panic() {
        let text = vec![b'x'; 10_000];
        let failed = read(zipped("x.csv", &text, true), 1000).unwrap_err();
        let class = |e: &anyhow::Error| {
            e.chain()
                .find_map(|c| {
                    c.downcast_ref::<Failure>().or_else(|| {
                        c.downcast_ref::<io::Error>()
                            .and_then(|e| e.get_ref())
                            .and_then(|r| r.downcast_ref::<Failure>())
                    })
                })
                .map(|f| f.class)
        };
        assert_eq!(class(&failed), Some("size"));
        // Not a ZIP, cut short, encrypted, another method, a deflate stream that breaks.
        let mut encrypted = zipped("x.csv", b"abc", true);
        encrypted[6] |= 1;
        let mut bzip2 = zipped("x.csv", b"abc", true);
        bzip2[8] = 12;
        // Stored, its size after the data only.
        let mut streamed = zipped("x.csv", b"abc", false);
        streamed[6] = 8;
        let mut garbled = zipped("x.csv", &text, true);
        let n = garbled.len();
        garbled[40..n - 50].iter_mut().for_each(|b| *b = 0xFF);
        for bad in [
            b"not a zip archive at all, but long enough".to_vec(),
            zipped("x.csv", b"abc", true)[..20].to_vec(),
            encrypted,
            bzip2,
            streamed,
            garbled,
        ] {
            let failed = read(bad, 1 << 20).unwrap_err();
            assert_eq!(class(&failed), Some("archive"), "{failed:#}");
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut gen = super::super::testgen::Gen::new("zip_random_bytes", 0x5a17);
        for _ in 0..2000 {
            let mut bytes = zipped("x.csv", b"a,b\n1,2\n", gen.chance(2));
            for _ in 0..1 + gen.below(8) {
                let i = gen.below(bytes.len());
                bytes[i] = gen.next() as u8;
            }
            bytes.truncate(gen.below(bytes.len() + 1));
            let _ = read(bytes, 1 << 16);
        }
    }
}
